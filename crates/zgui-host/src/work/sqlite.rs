//! Session-owned app-scoped SQLite handles and async worker completions.
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    ops::Bound::{Excluded, Included, Unbounded},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use host_services::sqlite::{
    DEFAULT_TX_TIMEOUT_MS, MAX_BATCH_STATEMENTS, MAX_QUERY_ROWS, MAX_SQL_BYTES, MAX_TX_TIMEOUT_MS,
    SqlBatchStatement, SqlExecuteResult, SqlParams, SqlRow, SqlValue, SqliteDatabase, SqliteEvent,
    SqliteTransaction, is_valid_database_name, resolve_database_path,
};
use js_runtime::{
    JsResult, PendingException, v8,
    v8_helpers::{alloc_bytes, alloc_string, get_prop, throw_range_error, throw_type_error},
};

use super::{
    Mode, Work,
    coordinator::{ClockTag, PromiseSlot, SlotGroup, SlotSpec},
    expect_string, install_fn, owner, read_uint8_array, set_array_index, set_prop, string_to_utf8,
    throw_service_error,
};
use crate::{
    assets::{AssetSource, fixture::FixtureRuntime},
    package::Package,
};

const MAX_OPEN_DATABASES: usize = 16;
const MAX_PENDING_SQL_OPS: usize = 256;
const MAX_BLOB_PARAM_BYTES: usize = 8 * 1024 * 1024;
const MAX_SAFE_INT_F64: f64 = 9_007_199_254_740_991.0;

struct OpenDb {
    db: SqliteDatabase,
}

struct ActiveTx {
    db_id: u64,
    tx: SqliteTransaction,
    timeout_slot: Option<PromiseSlot>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct SqliteCounts {
    pub(crate) databases: usize,
    pub(crate) transactions: usize,
}

pub(super) struct SqliteState {
    package: Option<Rc<Package>>,
    capabilities: Arc<crate::package::Capabilities>,
    fixture: Option<Rc<FixtureRuntime>>,
    memory_scope: u64,
    seeded_memory_dbs: RefCell<std::collections::HashSet<String>>,
    databases: RefCell<BTreeMap<u64, OpenDb>>,
    transactions: RefCell<BTreeMap<u64, ActiveTx>>,
    pending: RefCell<HashMap<u64, PromiseSlot>>,
    ready: RefCell<Option<(u64, SqliteEvent)>>,
    db_cursor: Cell<u64>,
    next_id: Cell<u64>,
}

impl SqliteState {
    pub(super) fn new(
        package: Option<Rc<Package>>,
        capabilities: Arc<crate::package::Capabilities>,
        source: &AssetSource,
    ) -> Self {
        Self {
            package,
            capabilities,
            fixture: match source {
                AssetSource::Fixture(fixture) => Some(fixture.clone()),
                AssetSource::Live(_) => None,
            },
            memory_scope: SqliteDatabase::next_memory_scope(),
            seeded_memory_dbs: RefCell::new(std::collections::HashSet::new()),
            databases: RefCell::new(BTreeMap::new()),
            transactions: RefCell::new(BTreeMap::new()),
            pending: RefCell::new(HashMap::new()),
            ready: RefCell::new(None),
            db_cursor: Cell::new(0),
            next_id: Cell::new(1),
        }
    }

    fn alloc_id(&self, s: &mut v8::PinScope<'_, '_>) -> JsResult<u64> {
        let id = self.next_id.get();
        let next = id
            .checked_add(1)
            .ok_or_else(|| throw_range_error(s, "SQLite operation identifiers exhausted"))?;
        self.next_id.set(next);
        Ok(id)
    }

    pub(super) fn counts(&self) -> SqliteCounts {
        SqliteCounts {
            databases: self.databases.borrow().len(),
            transactions: self.transactions.borrow().len(),
        }
    }

    pub(super) fn take_event(&self) -> Option<(u64, SqliteEvent)> {
        if let Some(ev) = self.ready.borrow_mut().take() {
            return Some(ev);
        }
        let cursor = self.db_cursor.get();
        let databases = self.databases.borrow();
        for (&db_id, open) in databases
            .range((Excluded(cursor), Unbounded))
            .chain(databases.range((Unbounded, Included(cursor))))
        {
            if let Some(ev) = open.db.try_recv() {
                self.db_cursor.set(db_id);
                return Some((db_id, ev));
            }
        }
        None
    }

    pub(super) fn has_events(&self) -> bool {
        if self.ready.borrow().is_some() {
            return true;
        }
        if let Some(ev) = self.take_event() {
            *self.ready.borrow_mut() = Some(ev);
            return true;
        }
        false
    }

    pub(super) fn stop_pending(&self) {
        self.pending.borrow_mut().clear();
        self.ready.borrow_mut().take();
    }

    pub(super) fn clear(&self) {
        for (_, tx) in std::mem::take(&mut *self.transactions.borrow_mut()) {
            tx.tx.abort();
        }
        for (_, open) in std::mem::take(&mut *self.databases.borrow_mut()) {
            open.db.close();
        }
        self.stop_pending();
    }
}

impl Work {
    pub(super) fn install_sqlite<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "openDatabase", move |s, args| {
            match args.length() {
                0 => Err(throw_type_error(
                    s,
                    "openDatabase requires a database name string",
                )),
                1 => Ok(owner(&weak, s)?
                    .open_sqlite_database(s, args.get(0))?
                    .into()),
                _ => Err(throw_type_error(
                    s,
                    "openDatabase requires exactly one string database name",
                )),
            }
        })
    }

    fn open_sqlite_database<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        name_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        let name = read_bounded_utf8(s, name_val, 128, "database name")?;
        if !is_valid_database_name(&name) {
            return Err(throw_service_error(
                s,
                "InvalidPath",
                &format!("invalid SQLite database name: {name:?}"),
            ));
        }
        let Some(package) = self.sqlite.package.as_ref() else {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                "SQLite requires a packaged application with capabilities.sqlite.databases",
            ));
        };
        if !self
            .sqlite
            .capabilities
            .sqlite
            .databases
            .iter()
            .any(|declared| declared == &name)
        {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                &format!(
                    "SQLite database {name:?} is not declared in capabilities.sqlite.databases"
                ),
            ));
        }
        if self.sqlite.databases.borrow().len() >= MAX_OPEN_DATABASES {
            return Err(throw_range_error(
                s,
                "maximum open SQLite database limit reached",
            ));
        }

        let db = if let Some(fixture) = &self.sqlite.fixture {
            let needs_seed = !self.sqlite.seeded_memory_dbs.borrow().contains(&name);
            let seeds = if needs_seed {
                fixture.sqlite_seed_statements(&name)
            } else {
                Vec::new()
            };
            let opened = SqliteDatabase::open_memory_in_scope(
                self.sqlite.memory_scope,
                &name,
                &seeds,
                self.wake.clone(),
            );
            if opened.is_ok() && needs_seed {
                self.sqlite
                    .seeded_memory_dbs
                    .borrow_mut()
                    .insert(name.clone());
            }
            opened
        } else {
            let path = resolve_database_path(&package.manifest.id, &name)
                .map_err(|err| throw_service_error(s, err.code, &err.message))?;
            SqliteDatabase::open_file(&path, self.wake.clone())
        }
        .map_err(|err| throw_service_error(s, err.code, &err.message))?;

        let db_id = self.sqlite.alloc_id(s)?;
        self.sqlite
            .databases
            .borrow_mut()
            .insert(db_id, OpenDb { db });

        let handle = v8::Object::new(s);
        let name = alloc_string(s, &name)?;
        set_prop(s, handle, "name", name.into())?;

        let weak = Rc::downgrade(self);
        install_fn(s, handle, "query", move |s, args| {
            let request =
                owner(&weak, s)?.sqlite_query(s, db_id, args.get(0), args.get(1), args.get(2))?;
            Ok(request.into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, handle, "execute", move |s, args| {
            let request = owner(&weak, s)?.sqlite_execute(s, db_id, args.get(0), args.get(1))?;
            Ok(request.into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, handle, "batch", move |s, args| {
            Ok(owner(&weak, s)?.sqlite_batch(s, db_id, args.get(0))?.into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, handle, "__beginTransaction", move |s, args| {
            Ok(owner(&weak, s)?
                .sqlite_begin_transaction(s, db_id, args.get(0))?
                .into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, handle, "close", move |s, _| {
            if let Some(work) = weak.upgrade() {
                work.close_sqlite_database(s, db_id)?;
            }
            Ok(v8::undefined(s).into())
        })?;

        Ok(handle)
    }

    fn sqlite_request_object<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        submit: impl FnOnce(u64) -> Result<(), host_services::ServiceError>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        if self.sqlite.pending.borrow().len() >= MAX_PENDING_SQL_OPS {
            return Err(throw_range_error(
                s,
                "concurrent SQLite operation limit reached",
            ));
        }
        let op_id = self.sqlite.alloc_id(s)?;
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(ClockTag::WallClock)
            .with_group(SlotGroup::SqliteDb(db_id))
            .with_on_cancel(move |_| {
                if let Some(work) = weak.upgrade() {
                    work.sqlite.pending.borrow_mut().remove(&op_id);
                }
            });
        let (slot, _, object) = self.admit_slot_request(s, spec, "SQLite request cancelled")?;
        if let Err(err) = submit(op_id) {
            self.reject_slot_error(s, slot, err.code, &err.message)?;
            return Ok(object);
        }
        self.sqlite.pending.borrow_mut().insert(op_id, slot);
        Ok(object)
    }

    fn sqlite_query<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        sql_val: v8::Local<'s, v8::Value>,
        params_val: v8::Local<'s, v8::Value>,
        options_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let sql = read_bounded_utf8(s, sql_val, MAX_SQL_BYTES, "SQL query")?;
        let params = parse_sql_params(s, params_val)?;
        let max_rows = parse_query_max_rows(s, options_val)?;
        self.sqlite_request_object(s, db_id, |op_id| {
            let dbs = self.sqlite.databases.borrow();
            let Some(open) = dbs.get(&db_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite database is closed".into(),
                });
            };
            open.db.query(op_id, sql, params, max_rows)
        })
    }

    fn sqlite_execute<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        sql_val: v8::Local<'s, v8::Value>,
        params_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let sql = read_bounded_utf8(s, sql_val, MAX_SQL_BYTES, "SQL statement")?;
        let params = parse_sql_params(s, params_val)?;
        self.sqlite_request_object(s, db_id, |op_id| {
            let dbs = self.sqlite.databases.borrow();
            let Some(open) = dbs.get(&db_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite database is closed".into(),
                });
            };
            open.db.execute(op_id, sql, params)
        })
    }

    fn sqlite_batch<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        statements_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let array = v8::Local::<v8::Array>::try_from(statements_val)
            .map_err(|_| throw_type_error(s, "batch statements must be an array"))?;
        let len = array.length();
        if len as usize > MAX_BATCH_STATEMENTS {
            return Err(throw_range_error(
                s,
                &format!("SQL batch exceeds maximum of {MAX_BATCH_STATEMENTS} statements"),
            ));
        }
        let mut statements = Vec::with_capacity(len as usize);
        for idx in 0..len {
            let item = array.get_index(s, idx).ok_or(PendingException)?;
            let obj = v8::Local::<v8::Object>::try_from(item).map_err(|_| {
                throw_type_error(s, "each SQL batch entry must be an object { sql, params? }")
            })?;
            let sql_val = get_prop(s, obj, "sql")?;
            let sql = read_bounded_utf8(s, sql_val, MAX_SQL_BYTES, "SQL batch statement")?;
            let params_val = get_prop(s, obj, "params")?;
            let params = parse_sql_params(s, params_val)?;
            statements.push(SqlBatchStatement { sql, params });
        }
        self.sqlite_request_object(s, db_id, |op_id| {
            let dbs = self.sqlite.databases.borrow();
            let Some(open) = dbs.get(&db_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite database is closed".into(),
                });
            };
            open.db.batch(op_id, statements)
        })
    }

    fn sqlite_begin_transaction<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        options_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;
        let timeout_ms = parse_tx_timeout_ms(s, options_val)?;
        if self.sqlite.pending.borrow().len() >= MAX_PENDING_SQL_OPS {
            return Err(throw_range_error(
                s,
                "concurrent SQLite operation limit reached",
            ));
        }
        let op_id = self.sqlite.alloc_id(s)?;
        let tx_id = self.sqlite.alloc_id(s)?;

        let tx_handle = {
            let dbs = self.sqlite.databases.borrow();
            let Some(open) = dbs.get(&db_id) else {
                return Err(throw_service_error(
                    s,
                    "InvalidState",
                    "SQLite database is closed",
                ));
            };
            open.db
                .begin_transaction(op_id, tx_id, Duration::from_millis(timeout_ms))
                .map_err(|err| throw_service_error(s, err.code, &err.message))?
        };

        let weak = Rc::downgrade(self);
        let begin_spec = SlotSpec::host_request(ClockTag::WallClock)
            .with_group(SlotGroup::SqliteDb(db_id))
            .with_on_cancel(move |_| {
                if let Some(work) = weak.upgrade() {
                    work.sqlite.pending.borrow_mut().remove(&op_id);
                }
            });
        let (begin_slot, begin_promise, _) = self.slots.alloc(s, begin_spec)?;
        let (timeout_slot, timeout_promise) = self
            .slots
            .alloc_reject_only(s, SlotSpec::covered(ClockTag::Virtual))?;

        self.sqlite.transactions.borrow_mut().insert(
            tx_id,
            ActiveTx {
                db_id,
                tx: tx_handle,
                timeout_slot: Some(timeout_slot),
            },
        );
        self.sqlite.pending.borrow_mut().insert(op_id, begin_slot);

        let tx_obj = v8::Object::new(s);
        set_prop(s, tx_obj, "beginPromise", begin_promise.into())?;
        set_prop(s, tx_obj, "timeoutPromise", timeout_promise.into())?;

        let weak = Rc::downgrade(self);
        install_fn(s, tx_obj, "query", move |s, args| {
            let request = owner(&weak, s)?.sqlite_tx_query(
                s,
                db_id,
                tx_id,
                args.get(0),
                args.get(1),
                args.get(2),
            )?;
            Ok(request.into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, tx_obj, "execute", move |s, args| {
            Ok(owner(&weak, s)?
                .sqlite_tx_execute(s, db_id, tx_id, args.get(0), args.get(1))?
                .into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, tx_obj, "commit", move |s, _| {
            Ok(owner(&weak, s)?
                .sqlite_tx_finish(s, db_id, tx_id, true)?
                .into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, tx_obj, "rollback", move |s, _| {
            Ok(owner(&weak, s)?
                .sqlite_tx_finish(s, db_id, tx_id, false)?
                .into())
        })?;

        let weak = Rc::downgrade(self);
        install_fn(s, tx_obj, "abort", move |s, _| {
            if let Some(work) = weak.upgrade()
                && let Some(active) = work.sqlite.transactions.borrow_mut().remove(&tx_id)
            {
                if let Some(slot) = active.timeout_slot {
                    work.slots.drop_silently(slot, &work.images);
                }
                active.tx.abort();
            }
            Ok(v8::undefined(s).into())
        })?;

        Ok(tx_obj)
    }

    fn sqlite_tx_query<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        tx_id: u64,
        sql_val: v8::Local<'s, v8::Value>,
        params_val: v8::Local<'s, v8::Value>,
        options_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let sql = read_bounded_utf8(s, sql_val, MAX_SQL_BYTES, "SQL transaction query")?;
        let params = parse_sql_params(s, params_val)?;
        let max_rows = parse_query_max_rows(s, options_val)?;
        self.sqlite_request_object(s, db_id, |op_id| {
            let txs = self.sqlite.transactions.borrow();
            let Some(active) = txs.get(&tx_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite transaction is no longer active".into(),
                });
            };
            active.tx.query(op_id, sql, params, max_rows)
        })
    }

    fn sqlite_tx_execute<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        tx_id: u64,
        sql_val: v8::Local<'s, v8::Value>,
        params_val: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        let sql = read_bounded_utf8(s, sql_val, MAX_SQL_BYTES, "SQL transaction statement")?;
        let params = parse_sql_params(s, params_val)?;
        self.sqlite_request_object(s, db_id, |op_id| {
            let txs = self.sqlite.transactions.borrow();
            let Some(active) = txs.get(&tx_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite transaction is no longer active".into(),
                });
            };
            active.tx.execute(op_id, sql, params)
        })
    }

    fn sqlite_tx_finish<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        db_id: u64,
        tx_id: u64,
        commit: bool,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.sqlite_request_object(s, db_id, |op_id| {
            let txs = self.sqlite.transactions.borrow();
            let Some(active) = txs.get(&tx_id) else {
                return Err(host_services::ServiceError {
                    code: "InvalidState",
                    message: "SQLite transaction is no longer active".into(),
                });
            };
            if commit {
                active.tx.commit(op_id)
            } else {
                active.tx.rollback(op_id)
            }
        })
    }

    fn close_sqlite_database(&self, s: &mut v8::PinScope<'_, '_>, db_id: u64) -> JsResult<()> {
        let tx_ids: Vec<u64> = self
            .sqlite
            .transactions
            .borrow()
            .iter()
            .filter_map(|(&tx_id, active)| (active.db_id == db_id).then_some(tx_id))
            .collect();
        for tx_id in tx_ids {
            if let Some(active) = self.sqlite.transactions.borrow_mut().remove(&tx_id) {
                if let Some(slot) = active.timeout_slot {
                    self.slots.drop_silently(slot, &self.images);
                }
                active.tx.abort();
            }
        }
        if let Some(open) = self.sqlite.databases.borrow_mut().remove(&db_id) {
            open.db.close();
        }
        self.cancel_slot_group(s, SlotGroup::SqliteDb(db_id), "SQLite database closed")
    }

    pub(crate) fn settle_sqlite<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        _db_id: u64,
        event: SqliteEvent,
    ) -> JsResult<()> {
        if self.mode.get() != Mode::Mounted {
            return Ok(());
        }
        match event {
            SqliteEvent::Query { op_id, result } => {
                let Some(slot) = self.sqlite.pending.borrow_mut().remove(&op_id) else {
                    return Ok(());
                };
                match result {
                    Ok(rows) => {
                        self.resolve_slot_with(s, slot, |s| {
                            sql_rows_to_js(s, rows).map(Into::into)
                        })?;
                        Ok(())
                    }
                    Err(err) => {
                        self.reject_slot_error(s, slot, err.code, &err.message)?;
                        Ok(())
                    }
                }
            }
            SqliteEvent::Execute { op_id, result } => {
                let Some(slot) = self.sqlite.pending.borrow_mut().remove(&op_id) else {
                    return Ok(());
                };
                match result {
                    Ok(exec) => {
                        self.resolve_slot_with(s, slot, |s| {
                            sql_execute_to_js(s, exec).map(Into::into)
                        })?;
                        Ok(())
                    }
                    Err(err) => {
                        self.reject_slot_error(s, slot, err.code, &err.message)?;
                        Ok(())
                    }
                }
            }
            SqliteEvent::Batch { op_id, result } => {
                let Some(slot) = self.sqlite.pending.borrow_mut().remove(&op_id) else {
                    return Ok(());
                };
                match result {
                    Ok(results) => {
                        self.resolve_slot_with(s, slot, |s| {
                            let array = v8::Array::new(s, results.len() as i32);
                            for (idx, exec) in results.into_iter().enumerate() {
                                let value = sql_execute_to_js(s, exec)?;
                                set_array_index(s, array, idx as u32, value.into())?;
                            }
                            Ok(array.into())
                        })?;
                        Ok(())
                    }
                    Err(err) => {
                        self.reject_slot_error(s, slot, err.code, &err.message)?;
                        Ok(())
                    }
                }
            }
            SqliteEvent::TxBegun {
                op_id,
                tx_id,
                result,
            } => {
                if result.is_err()
                    && let Some(active) = self.sqlite.transactions.borrow_mut().remove(&tx_id)
                    && let Some(slot) = active.timeout_slot
                {
                    self.slots.drop_silently(slot, &self.images);
                }
                let Some(slot) = self.sqlite.pending.borrow_mut().remove(&op_id) else {
                    return Ok(());
                };
                match result {
                    Ok(()) => {
                        let value = v8::undefined(s);
                        self.resolve_slot_value(s, slot, value.into())?;
                        Ok(())
                    }
                    Err(err) => {
                        self.reject_slot_error(s, slot, err.code, &err.message)?;
                        Ok(())
                    }
                }
            }
            SqliteEvent::TxSettled {
                op_id,
                tx_id,
                result,
            } => {
                if let Some(active) = self.sqlite.transactions.borrow_mut().remove(&tx_id)
                    && let Some(slot) = active.timeout_slot
                {
                    self.slots.drop_silently(slot, &self.images);
                }
                let Some(slot) = self.sqlite.pending.borrow_mut().remove(&op_id) else {
                    return Ok(());
                };
                match result {
                    Ok(()) => {
                        let value = v8::undefined(s);
                        self.resolve_slot_value(s, slot, value.into())?;
                        Ok(())
                    }
                    Err(err) => {
                        self.reject_slot_error(s, slot, err.code, &err.message)?;
                        Ok(())
                    }
                }
            }
            SqliteEvent::TxTimedOut { tx_id } => {
                let active = self.sqlite.transactions.borrow_mut().remove(&tx_id);
                if let Some(slot) = active.and_then(|active| active.timeout_slot) {
                    self.reject_slot_error(
                        s,
                        slot,
                        "E_TX_TIMEOUT",
                        "SQLite transaction timed out and was rolled back",
                    )?;
                }
                Ok(())
            }
        }
    }
}

fn read_bounded_utf8(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    limit: usize,
    label: &str,
) -> JsResult<String> {
    let text = v8::Local::<v8::String>::try_from(value)
        .map_err(|_| throw_type_error(s, &format!("{label} must be a string")))?;
    let len = text.utf8_length(s);
    if len > limit {
        return Err(throw_range_error(
            s,
            &format!("{label} exceeds {limit} UTF-8 bytes"),
        ));
    }
    string_to_utf8(s, text, len)
}

fn parse_sql_value(
    s: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> JsResult<SqlValue> {
    if value.is_null_or_undefined() {
        return Ok(SqlValue::Null);
    }
    if let Ok(number) = v8::Local::<v8::Number>::try_from(value) {
        let num = number.value();
        if !num.is_finite() {
            return Err(throw_range_error(s, "SQL numeric parameter must be finite"));
        }
        if num.fract() == 0.0 && (-MAX_SAFE_INT_F64..=MAX_SAFE_INT_F64).contains(&num) {
            return Ok(SqlValue::Integer(num as i64));
        }
        return Ok(SqlValue::Real(num));
    }
    if value.is_string() {
        let text = read_bounded_utf8(s, value, MAX_BLOB_PARAM_BYTES, "SQL string parameter")?;
        return Ok(SqlValue::Text(text));
    }
    if let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(value) {
        if view.byte_length() > MAX_BLOB_PARAM_BYTES {
            return Err(throw_range_error(
                s,
                "SQL blob parameter exceeds 8 MiB limit",
            ));
        }
        return read_uint8_array(s, view, MAX_BLOB_PARAM_BYTES, "SQL Uint8Array parameter")
            .map(SqlValue::Blob);
    }
    Err(throw_type_error(
        s,
        "SQL parameters must be null, finite number, string, or Uint8Array",
    ))
}

fn parse_sql_params<'s>(
    s: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> JsResult<SqlParams> {
    if value.is_null_or_undefined() {
        return Ok(SqlParams::None);
    }
    if let Ok(array) = v8::Local::<v8::Array>::try_from(value) {
        let len = array.length();
        if len > 1024 {
            return Err(throw_range_error(
                s,
                "SQL positional parameters exceed 1024 entries",
            ));
        }
        let mut params = Vec::with_capacity(len as usize);
        for idx in 0..len {
            let item = array.get_index(s, idx).ok_or(PendingException)?;
            params.push(parse_sql_value(s, item)?);
        }
        return Ok(SqlParams::Positional(params));
    }
    if let Ok(obj) = v8::Local::<v8::Object>::try_from(value) {
        let names = obj
            .get_own_property_names(
                s,
                v8::GetPropertyNamesArgsBuilder::new()
                    .property_filter(
                        v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_SYMBOLS,
                    )
                    .key_conversion(v8::KeyConversionMode::ConvertToString)
                    .build(),
            )
            .ok_or(PendingException)?;
        let len = names.length();
        let mut entries = Vec::with_capacity(len.min(1024) as usize);
        for idx in 0..len {
            let key = names.get_index(s, idx).ok_or(PendingException)?;
            let name = expect_string(s, key)?;
            let val = obj.get(s, key).ok_or(PendingException)?;
            if idx == 1024 {
                return Err(throw_range_error(
                    s,
                    "SQL named parameters exceed 1024 entries",
                ));
            }
            entries.push((name, parse_sql_value(s, val)?));
        }
        return Ok(SqlParams::Named(entries));
    }
    Err(throw_type_error(
        s,
        "SQL params must be an array of positional values or a named parameter object",
    ))
}

fn parse_query_max_rows<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Value>,
) -> JsResult<usize> {
    if options.is_null_or_undefined() {
        return Ok(MAX_QUERY_ROWS);
    }
    let obj = v8::Local::<v8::Object>::try_from(options)
        .map_err(|_| throw_type_error(s, "query options must be an object"))?;
    let max_val = get_prop(s, obj, "maxRows")?;
    if max_val.is_undefined() {
        return Ok(MAX_QUERY_ROWS);
    }
    let num = v8::Local::<v8::Number>::try_from(max_val)
        .map_err(|_| throw_type_error(s, "query options.maxRows must be a positive integer"))?
        .value();
    if !num.is_finite() || num.fract() != 0.0 || num < 1.0 || num > MAX_QUERY_ROWS as f64 {
        return Err(throw_range_error(
            s,
            &format!("query options.maxRows must be between 1 and {MAX_QUERY_ROWS}"),
        ));
    }
    Ok(num as usize)
}

fn parse_tx_timeout_ms<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Value>,
) -> JsResult<u64> {
    if options.is_null_or_undefined() {
        return Ok(DEFAULT_TX_TIMEOUT_MS);
    }
    let obj = v8::Local::<v8::Object>::try_from(options)
        .map_err(|_| throw_type_error(s, "transaction options must be an object"))?;
    let timeout_val = get_prop(s, obj, "timeoutMs")?;
    if timeout_val.is_undefined() {
        return Ok(DEFAULT_TX_TIMEOUT_MS);
    }
    let num = v8::Local::<v8::Number>::try_from(timeout_val)
        .map_err(|_| {
            throw_type_error(
                s,
                "transaction options.timeoutMs must be a positive integer",
            )
        })?
        .value();
    if !num.is_finite() || num.fract() != 0.0 || num < 1.0 || num > MAX_TX_TIMEOUT_MS as f64 {
        return Err(throw_range_error(
            s,
            &format!("transaction options.timeoutMs must be between 1 and {MAX_TX_TIMEOUT_MS}"),
        ));
    }
    Ok(num as u64)
}

fn sql_execute_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    exec: SqlExecuteResult,
) -> JsResult<v8::Local<'s, v8::Object>> {
    let obj = v8::Object::new(s);
    let affected = v8::Number::new(s, exec.rows_affected as f64);
    set_prop(s, obj, "rowsAffected", affected.into())?;
    let rowid = match exec.last_insert_rowid {
        Some(rowid) => v8::Number::new(s, rowid as f64).into(),
        None => v8::null(s).into(),
    };
    set_prop(s, obj, "lastInsertRowid", rowid)?;
    Ok(obj)
}

fn sql_rows_to_js<'s>(
    s: &mut v8::PinScope<'s, '_>,
    rows: Vec<SqlRow>,
) -> JsResult<v8::Local<'s, v8::Array>> {
    let array = v8::Array::new(s, rows.len() as i32);
    for (row_idx, row) in rows.into_iter().enumerate() {
        let obj = v8::Object::new(s);
        for (col, val) in row {
            let js_val = match val {
                SqlValue::Null => v8::null(s).into(),
                SqlValue::Integer(v) => v8::Number::new(s, v as f64).into(),
                SqlValue::Real(v) => v8::Number::new(s, v).into(),
                SqlValue::Text(text) => alloc_string(s, &text)?.into(),
                SqlValue::Blob(bytes) => alloc_bytes(s, &bytes)?.into(),
            };
            set_prop(s, obj, &col, js_val)?;
        }
        set_array_index(s, array, row_idx as u32, obj.into())?;
    }
    Ok(array)
}
