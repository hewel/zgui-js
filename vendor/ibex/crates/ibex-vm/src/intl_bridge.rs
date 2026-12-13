//! Opt-in `Intl` realm bridge (`--features intl`), wiring pure-Rust `ibex-intl` (`icu4x`)
//! into `ibex-vm` with deterministic `HostEnv` default locale and time zone.
//!
//! @ref LLP 0005.005#2-deterministic-hostenv-complete-date-unicode-p-and-opt-in-icu4x-intl — opt-in pure-Rust icu4x Intl bridge

use crate::array::{alloc_array, array_push};
use crate::builtins::BuiltinId;
use crate::coerce::{to_number, to_string_val};
use crate::object::{
    alloc_native_fn, alloc_object_with_proto, get_prop_result, put_own_prop_unchecked,
};
use crate::object_es2024::has_prop_result;
use crate::vm::{BoundCallback, Vm};
use ibex_heap::OutOfMemory;
use ibex_intl::{
    DateTimeFormatOptions, DateTimeFormatter, IntlError, NumberFormatOptions, NumberFormatter,
    NumberStyle, StyleLength, get_canonical_locales,
};
use ibex_value::{HeapPtr32, Value};

/// Maximum number of cached `icu4x` formatters per kind on a `Vm`. Keeps host memory
/// strictly bounded even if guest code creates thousands of distinct formatters.
pub const MAX_INTL_CACHE: usize = 64;

#[derive(Default)]
pub struct IntlState {
    nf_cache: Vec<(String, NumberFormatter)>,
    dtf_cache: Vec<(String, DateTimeFormatter)>,
}

impl IntlState {
    pub fn cache_len(&self) -> (usize, usize) {
        (self.nf_cache.len(), self.dtf_cache.len())
    }

    pub fn insert_nf(&mut self, nf: NumberFormatter) -> String {
        let key = nf.to_cache_key();
        if let Some(pos) = self.nf_cache.iter().position(|(k, _)| k == &key) {
            let entry = self.nf_cache.remove(pos);
            self.nf_cache.push(entry);
            return key;
        }
        if self.nf_cache.len() >= MAX_INTL_CACHE {
            self.nf_cache.remove(0);
        }
        self.nf_cache.push((key.clone(), nf));
        key
    }

    pub fn get_or_rebuild_nf(&mut self, key: &str) -> Result<&NumberFormatter, IntlError> {
        if let Some(pos) = self.nf_cache.iter().position(|(k, _)| k == key) {
            let entry = self.nf_cache.remove(pos);
            self.nf_cache.push(entry);
            return Ok(&self.nf_cache.last().unwrap().1);
        }
        let nf = NumberFormatter::from_cache_key(key)?;
        if self.nf_cache.len() >= MAX_INTL_CACHE {
            self.nf_cache.remove(0);
        }
        self.nf_cache.push((key.to_string(), nf));
        Ok(&self.nf_cache.last().unwrap().1)
    }

    pub fn insert_dtf(&mut self, dtf: DateTimeFormatter) -> String {
        let key = dtf.to_cache_key();
        if let Some(pos) = self.dtf_cache.iter().position(|(k, _)| k == &key) {
            let entry = self.dtf_cache.remove(pos);
            self.dtf_cache.push(entry);
            return key;
        }
        if self.dtf_cache.len() >= MAX_INTL_CACHE {
            self.dtf_cache.remove(0);
        }
        self.dtf_cache.push((key.clone(), dtf));
        key
    }

    pub fn get_or_rebuild_dtf(
        &mut self,
        key: &str,
        resolver: Option<ibex_intl::TimeZoneResolver>,
    ) -> Result<&DateTimeFormatter, IntlError> {
        if let Some(pos) = self.dtf_cache.iter().position(|(k, _)| k == key) {
            let entry = self.dtf_cache.remove(pos);
            self.dtf_cache.push(entry);
            return Ok(&self.dtf_cache.last().unwrap().1);
        }
        let dtf = DateTimeFormatter::from_cache_key(key, resolver)?;
        if self.dtf_cache.len() >= MAX_INTL_CACHE {
            self.dtf_cache.remove(0);
        }
        self.dtf_cache.push((key.to_string(), dtf));
        Ok(&self.dtf_cache.last().unwrap().1)
    }
}

fn intl_err_to_vm(vm: &mut Vm, err: IntlError) -> Value {
    match err {
        IntlError::Type(msg) => vm.make_type_error(&msg),
        IntlError::Range(msg) => vm.make_range_error(&msg),
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum LocaleDateMode {
    DateTime,
    DateOnly,
    TimeOnly,
}

fn def_method(
    vm: &mut Vm,
    target: HeapPtr32,
    name: &str,
    id: BuiltinId,
) -> Result<(), OutOfMemory> {
    let mut scope = vm.root_scope();
    let target = scope.root(Value::from_object(target));
    let fn_ptr = alloc_native_fn(scope.vm(), id as u32, name, 0)?;
    let target = scope.get_ptr(target);
    def_val(scope.vm(), target, name, Value::from_object(fn_ptr))
}

fn def_val(vm: &mut Vm, target: HeapPtr32, name: &str, val: Value) -> Result<(), OutOfMemory> {
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    let target = vm.push_root(Value::from_object(target));
    let val = vm.push_root(val);
    let atom = vm.roots.atoms.intern(name);
    put_own_prop_unchecked(
        vm,
        vm.root_at(target).as_ptr().unwrap(),
        atom,
        vm.root_at(val),
    )
}

/// Register `globalThis.Intl` (`getCanonicalLocales`, `NumberFormat`, `DateTimeFormat`).
pub fn init_intl_intrinsics(vm: &mut Vm) -> Result<(), OutOfMemory> {
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    let op = vm.roots.intrinsics.object_proto;
    let intl_obj = alloc_object_with_proto(vm, op, 6)?;
    let r_intl = vm.push_root(Value::from_object(intl_obj));

    let op = vm.roots.intrinsics.object_proto;
    let nf_proto = alloc_object_with_proto(vm, op, 4)?;
    let r_nfp = vm.push_root(Value::from_object(nf_proto));
    def_method(
        vm,
        vm.root_at(r_nfp).as_ptr().unwrap(),
        "format",
        BuiltinId::IntlNumberFormatFormat,
    )?;
    def_method(
        vm,
        vm.root_at(r_nfp).as_ptr().unwrap(),
        "resolvedOptions",
        BuiltinId::IntlNumberFormatResolvedOptions,
    )?;
    let nf_ctor = alloc_native_fn(
        vm,
        BuiltinId::IntlNumberFormatCtor as u32,
        "NumberFormat",
        0,
    )?;
    let r_nfc = vm.push_root(Value::from_object(nf_ctor));
    let nfp_v = vm.root_at(r_nfp);
    def_val(vm, vm.root_at(r_nfc).as_ptr().unwrap(), "prototype", nfp_v)?;
    let nfc_v = vm.root_at(r_nfc);
    def_val(
        vm,
        vm.root_at(r_nfp).as_ptr().unwrap(),
        "constructor",
        nfc_v,
    )?;

    let op = vm.roots.intrinsics.object_proto;
    let dtf_proto = alloc_object_with_proto(vm, op, 4)?;
    let r_dtfp = vm.push_root(Value::from_object(dtf_proto));
    def_method(
        vm,
        vm.root_at(r_dtfp).as_ptr().unwrap(),
        "format",
        BuiltinId::IntlDateTimeFormatFormat,
    )?;
    def_method(
        vm,
        vm.root_at(r_dtfp).as_ptr().unwrap(),
        "resolvedOptions",
        BuiltinId::IntlDateTimeFormatResolvedOptions,
    )?;
    let dtf_ctor = alloc_native_fn(
        vm,
        BuiltinId::IntlDateTimeFormatCtor as u32,
        "DateTimeFormat",
        0,
    )?;
    let r_dtfc = vm.push_root(Value::from_object(dtf_ctor));
    let dtfp_v = vm.root_at(r_dtfp);
    def_val(
        vm,
        vm.root_at(r_dtfc).as_ptr().unwrap(),
        "prototype",
        dtfp_v,
    )?;
    let dtfc_v = vm.root_at(r_dtfc);
    def_val(
        vm,
        vm.root_at(r_dtfp).as_ptr().unwrap(),
        "constructor",
        dtfc_v,
    )?;

    let intl_ptr = vm.root_at(r_intl).as_ptr().unwrap();
    def_method(
        vm,
        intl_ptr,
        "getCanonicalLocales",
        BuiltinId::IntlGetCanonicalLocales,
    )?;
    let nfc_v = vm.root_at(r_nfc);
    def_val(
        vm,
        vm.root_at(r_intl).as_ptr().unwrap(),
        "NumberFormat",
        nfc_v,
    )?;
    let dtfc_v = vm.root_at(r_dtfc);
    def_val(
        vm,
        vm.root_at(r_intl).as_ptr().unwrap(),
        "DateTimeFormat",
        dtfc_v,
    )?;

    let intl_v = vm.root_at(r_intl);
    let g = vm.roots.intrinsics.global_obj;
    def_val(vm, g, "Intl", intl_v)?;

    Ok(())
}

/// Freeze `Intl` and its prototypes/constructors during `lockdown_intrinsics`.
pub fn lockdown_intl_intrinsics(vm: &mut Vm) {
    // Lockdown must not execute guest getters or proxy traps.
    use crate::inspect_fmt::read_data_prop_inert;
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    let g = Value::from_object(vm.roots.intrinsics.global_obj);
    let atom = vm.roots.atoms.intern("Intl");
    let Some(intl) = read_data_prop_inert(vm, g, atom).filter(|v| v.is_object()) else {
        return;
    };
    let start = vm.push_root(intl);
    for name in ["NumberFormat", "DateTimeFormat"] {
        let atom = vm.roots.atoms.intern(name);
        if let Some(ctor) =
            read_data_prop_inert(vm, vm.root_at(start), atom).filter(|v| v.is_object())
        {
            vm.push_root(ctor);
            if let Some(proto) =
                read_data_prop_inert(vm, ctor, vm.wk.prototype).filter(|v| v.is_object())
            {
                vm.push_root(proto);
            }
        }
    }
    for i in start..vm.roots.handles.len() {
        crate::object::freeze_intrinsic(vm, vm.root_at(i).as_ptr().unwrap());
    }
}

// Bound both guest callbacks and the number of index atoms interned for sparse lists.
const MAX_LOCALE_LIST_LEN: usize = 1024;

fn extract_locale_list(vm: &mut Vm, locales: usize) -> Result<Vec<String>, Value> {
    let v = vm.root_at(locales);
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    if v.is_string() {
        return Ok(vec![to_string_val(vm, v)?]);
    }
    if !v.is_object() {
        return Err(vm.make_type_error("Locales argument must be a string or array of strings"));
    }
    let length = get_prop_result(vm, v, vm.wk.length, None)?;
    let len = to_number(vm, length)? as usize;
    if len > MAX_LOCALE_LIST_LEN {
        return Err(vm.make_range_error("Too many locales"));
    }
    let mut out = Vec::with_capacity(len.min(32));
    for i in 0..len {
        if vm.check_deadline() {
            return Err(Value::UNDEFINED);
        }
        let atom = vm.roots.atoms.intern(&i.to_string());
        if !has_prop_result(vm, vm.root_at(locales), atom)? {
            continue;
        }
        let elem = get_prop_result(vm, vm.root_at(locales), atom, None)?;
        if !elem.is_string() && !elem.is_object() {
            return Err(vm.make_type_error("Language ID should be string or object"));
        }
        let mut scope = vm.root_scope();
        let elem = scope.root(elem);
        let live = scope.get(elem);
        out.push(to_string_val(scope.vm(), live)?);
    }
    Ok(out)
}

fn option_value(vm: &mut Vm, opts: usize, name: &str) -> Result<Value, Value> {
    let atom = vm.roots.atoms.intern(name);
    get_prop_result(vm, vm.root_at(opts), atom, None)
}

fn opt_str_prop(vm: &mut Vm, opts: usize, name: &str) -> Result<Option<String>, Value> {
    let v = option_value(vm, opts, name)?;
    if v.is_undefined() {
        Ok(None)
    } else {
        to_string_val(vm, v).map(Some)
    }
}

fn opt_bool_prop(vm: &mut Vm, opts: usize, name: &str) -> Result<Option<bool>, Value> {
    let v = option_value(vm, opts, name)?;
    // SAFETY: v belongs to this VM and no allocation intervenes after the property read.
    Ok(
        (!v.is_undefined())
            .then(|| unsafe { crate::string::value_to_bool(vm.heap.cage_base(), v) }),
    )
}

fn opt_u8_prop(vm: &mut Vm, opts: usize, name: &str) -> Result<Option<u8>, Value> {
    let v = option_value(vm, opts, name)?;
    if v.is_undefined() {
        return Ok(None);
    }
    let n = to_number(vm, v)?;
    if !n.is_finite() || !(0.0..=20.0).contains(&n) {
        return Err(vm.make_range_error(&format!("{name} value is out of range")));
    }
    Ok(Some(n.floor() as u8))
}

fn parse_args<T>(
    vm: &mut Vm,
    args: &[Value],
    parse_options: fn(&mut Vm, usize) -> Result<T, Value>,
) -> Result<(Vec<String>, T), Value> {
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    // The native argument slice is a snapshot, not updated by moving GC.
    let locales = vm.push_root(args.first().copied().unwrap_or(Value::UNDEFINED));
    let opts = vm.push_root(args.get(1).copied().unwrap_or(Value::UNDEFINED));
    Ok((extract_locale_list(vm, locales)?, parse_options(vm, opts)?))
}

fn parse_nf_options(vm: &mut Vm, opts: usize) -> Result<NumberFormatOptions, Value> {
    if vm.root_at(opts).is_undefined() {
        return Ok(NumberFormatOptions::default());
    }
    if !vm.root_at(opts).is_object() {
        return Err(vm.make_type_error("Intl.NumberFormat options must be an object"));
    }
    let style = match opt_str_prop(vm, opts, "style")?.as_deref() {
        None | Some("decimal") => NumberStyle::Decimal,
        Some("currency") => NumberStyle::Currency,
        Some("percent") => NumberStyle::Percent,
        Some(other) => {
            return Err(vm.make_range_error(&format!(
                "Value {other:?} out of range for Intl.NumberFormat options property style"
            )));
        }
    };
    let currency = opt_str_prop(vm, opts, "currency")?;
    let use_grouping = opt_bool_prop(vm, opts, "useGrouping")?;
    let minimum_fraction_digits = opt_u8_prop(vm, opts, "minimumFractionDigits")?;
    let maximum_fraction_digits = opt_u8_prop(vm, opts, "maximumFractionDigits")?;
    Ok(NumberFormatOptions {
        style,
        currency,
        use_grouping,
        minimum_fraction_digits,
        maximum_fraction_digits,
    })
}

fn parse_dtf_options(vm: &mut Vm, opts: usize) -> Result<DateTimeFormatOptions, Value> {
    let zone_resolver = vm.host_env.intl_time_zone;
    if vm.root_at(opts).is_undefined() {
        return Ok(DateTimeFormatOptions {
            zone_resolver,
            ..Default::default()
        });
    }
    if !vm.root_at(opts).is_object() {
        return Err(vm.make_type_error("Intl.DateTimeFormat options must be an object"));
    }
    let date_style = match opt_str_prop(vm, opts, "dateStyle")? {
        Some(s) => Some(StyleLength::parse(&s).map_err(|e| vm.make_range_error(&e))?),
        None => None,
    };
    let time_style = match opt_str_prop(vm, opts, "timeStyle")? {
        Some(s) => Some(StyleLength::parse(&s).map_err(|e| vm.make_range_error(&e))?),
        None => None,
    };
    Ok(DateTimeFormatOptions {
        date_style,
        time_style,
        year: opt_str_prop(vm, opts, "year")?,
        month: opt_str_prop(vm, opts, "month")?,
        day: opt_str_prop(vm, opts, "day")?,
        hour: opt_str_prop(vm, opts, "hour")?,
        minute: opt_str_prop(vm, opts, "minute")?,
        second: opt_str_prop(vm, opts, "second")?,
        time_zone: opt_str_prop(vm, opts, "timeZone")?,
        zone_resolver,
    })
}

fn lookup_intl_proto(vm: &mut Vm, ctor_name: &str) -> Result<HeapPtr32, Value> {
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    let g = Value::from_object(vm.roots.intrinsics.global_obj);
    let a_intl = vm.roots.atoms.intern("Intl");
    let intl = get_prop_result(vm, g, a_intl, None)?;
    if intl.is_object() {
        let intl = vm.push_root(intl);
        let a_ctor = vm.roots.atoms.intern(ctor_name);
        let ctor = get_prop_result(vm, vm.root_at(intl), a_ctor, None)?;
        if ctor.is_object() {
            let ctor = vm.push_root(ctor);
            let proto = get_prop_result(vm, vm.root_at(ctor), vm.wk.prototype, None)?;
            if proto.is_object() {
                return Ok(proto.as_ptr().unwrap());
            }
        }
    }
    Ok(vm.roots.intrinsics.object_proto)
}

pub(crate) fn format_number_locale(vm: &mut Vm, num: f64, args: &[Value]) -> Result<Value, Value> {
    let (locales, opts) = parse_args(vm, args, parse_nf_options)?;
    let nf = NumberFormatter::try_new(&locales, &vm.host_env.default_locale, opts)
        .map_err(|e| intl_err_to_vm(vm, e))?;
    let key = vm.intl_state.insert_nf(nf);
    let out = match vm.intl_state.get_or_rebuild_nf(&key) {
        Ok(f) => f.format(num),
        Err(e) => return Err(intl_err_to_vm(vm, e)),
    };
    let p = vm
        .alloc_str(&out)
        .map_err(|_| vm.make_range_error("Out of memory"))?;
    Ok(Value::from_string(p))
}

pub(crate) fn format_date_locale(
    vm: &mut Vm,
    ms: f64,
    args: &[Value],
    mode: LocaleDateMode,
) -> Result<Value, Value> {
    let (locales, mut opts) = parse_args(vm, args, parse_dtf_options)?;
    let has_any = opts.date_style.is_some()
        || opts.time_style.is_some()
        || opts.year.is_some()
        || opts.month.is_some()
        || opts.day.is_some()
        || opts.hour.is_some()
        || opts.minute.is_some()
        || opts.second.is_some();
    if !has_any {
        match mode {
            LocaleDateMode::DateTime => {
                opts.year = Some("numeric".to_string());
                opts.month = Some("numeric".to_string());
                opts.day = Some("numeric".to_string());
                opts.hour = Some("numeric".to_string());
                opts.minute = Some("numeric".to_string());
                opts.second = Some("numeric".to_string());
            }
            LocaleDateMode::DateOnly => {
                // Default DateTimeFormat gives numeric 4-digit year/month/day (e.g. "1/15/2025")
            }
            LocaleDateMode::TimeOnly => {
                opts.time_style = Some(StyleLength::Medium);
            }
        }
    }
    let dtf = DateTimeFormatter::try_new(
        &locales,
        &vm.host_env.default_locale,
        vm.host_env.tz_offset_minutes,
        opts,
    )
    .map_err(|e| intl_err_to_vm(vm, e))?;
    let key = vm.intl_state.insert_dtf(dtf);
    let out = match vm
        .intl_state
        .get_or_rebuild_dtf(&key, vm.host_env.intl_time_zone)
    {
        Ok(f) => f.format(ms).map_err(|e| vm.make_range_error(&e))?,
        Err(e) => return Err(intl_err_to_vm(vm, e)),
    };
    let p = vm
        .alloc_str(&out)
        .map_err(|_| vm.make_range_error("Out of memory"))?;
    Ok(Value::from_string(p))
}

fn attach_bound_format(
    vm: &mut Vm,
    obj_root: usize,
    proto_root: usize,
    fallback_id: BuiltinId,
) -> Result<(), Value> {
    let a_fmt = vm.roots.atoms.intern("format");
    let proto_v = vm.root_at(proto_root);
    let proto_fn = get_prop_result(vm, proto_v, a_fmt, None)?;
    let target_v = if proto_fn.is_object() {
        proto_fn
    } else {
        let nf = alloc_native_fn(vm, fallback_id as u32, "format", 1)
            .map_err(|_| vm.make_range_error("Out of memory"))?;
        Value::from_object(nf)
    };
    let r_target = vm.push_root(target_v);
    let bound = alloc_native_fn(
        vm,
        BuiltinId::BoundCallback as u32,
        "bound format",
        u32::MAX,
    )
    .map_err(|_| vm.make_range_error("Out of memory"))?;
    let r_bound = vm.push_root(Value::from_object(bound));
    let target_live = vm.root_at(r_target);
    let obj_live = vm.root_at(obj_root);
    vm.attach_bound_callback(
        bound,
        BoundCallback::BoundFn {
            target: target_live,
            this_arg: obj_live,
            preset_args: Vec::new(),
        },
    );
    let obj_ptr = vm.root_at(obj_root).as_ptr().unwrap();
    put_own_prop_unchecked(vm, obj_ptr, a_fmt, vm.root_at(r_bound))
        .map_err(|_| vm.make_range_error("Out of memory"))
}

fn put_str_prop(vm: &mut Vm, obj_root: usize, key: &str, val: &str) -> Result<(), Value> {
    let s = vm
        .alloc_str(val)
        .map_err(|_| vm.make_range_error("Out of memory"))?;
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    let s = vm.push_root(Value::from_string(s));
    let atom = if key.starts_with('\0') {
        vm.roots.atoms.intern_internal(key)
    } else {
        vm.roots.atoms.intern(key)
    };
    let ptr = vm.root_at(obj_root).as_ptr().unwrap();
    put_own_prop_unchecked(vm, ptr, atom, vm.root_at(s))
        .map_err(|_| vm.make_range_error("Out of memory"))
}

fn new_formatter(
    vm: &mut Vm,
    ctor: &str,
    spec: &str,
    key: &str,
    format: BuiltinId,
) -> Result<Value, Value> {
    let proto = lookup_intl_proto(vm, ctor)?;
    let r_proto = vm.push_root(Value::from_object(proto));
    let obj =
        alloc_object_with_proto(vm, proto, 4).map_err(|_| vm.make_range_error("Out of memory"))?;
    let r_obj = vm.push_root(Value::from_object(obj));
    put_str_prop(vm, r_obj, spec, key)?;
    attach_bound_format(vm, r_obj, r_proto, format)?;
    Ok(vm.root_at(r_obj))
}

fn formatter_key(vm: &mut Vm, this: usize, spec: &str, name: &str) -> Result<String, Value> {
    let atom = vm.roots.atoms.intern_internal(spec);
    let key = get_prop_result(vm, vm.root_at(this), atom, None)?;
    if !key.is_string() {
        return Err(vm.make_type_error(&format!("this is not an Intl.{name} object")));
    }
    to_string_val(vm, key)
}

pub(crate) fn dispatch_intl(
    vm: &mut Vm,
    id: BuiltinId,
    this: Value,
    args: &[Value],
) -> Result<Value, Value> {
    // Covers partial result construction as well as getter and coercion failures.
    let mut scope = vm.root_scope();
    let vm = scope.vm();
    match id {
        BuiltinId::IntlGetCanonicalLocales => {
            let locales = vm.push_root(args.first().copied().unwrap_or(Value::UNDEFINED));
            let req = extract_locale_list(vm, locales)?;
            let canonical = get_canonical_locales(&req).map_err(|e| vm.make_range_error(&e))?;
            let arr = alloc_array(
                vm,
                canonical.len().max(4),
                ibex_heap::ElementsKind::PackedValues,
            )
            .map_err(|_| vm.make_range_error("Out of memory"))?;
            let r_arr = vm.push_root(Value::from_object(arr));
            for tag in &canonical {
                let s = vm
                    .alloc_str(tag)
                    .map_err(|_| vm.make_range_error("Out of memory"))?;
                let s = vm.push_root(Value::from_string(s));
                let arr_live = vm.root_at(r_arr).as_ptr().unwrap();
                array_push(vm, arr_live, vm.root_at(s))
                    .map_err(|_| vm.make_range_error("Out of memory"))?;
                vm.pop_roots(s);
            }
            Ok(vm.root_at(r_arr))
        }
        BuiltinId::IntlNumberFormatCtor => {
            let (locales, opts) = parse_args(vm, args, parse_nf_options)?;
            let nf = NumberFormatter::try_new(&locales, &vm.host_env.default_locale, opts)
                .map_err(|e| intl_err_to_vm(vm, e))?;
            let key = vm.intl_state.insert_nf(nf);
            new_formatter(
                vm,
                "NumberFormat",
                "\0@intl_nf_spec",
                &key,
                BuiltinId::IntlNumberFormatFormat,
            )
        }
        BuiltinId::IntlNumberFormatFormat => {
            let this = vm.push_root(this);
            let arg = vm.push_root(args.first().copied().unwrap_or(Value::UNDEFINED));
            let key = formatter_key(vm, this, "\0@intl_nf_spec", "NumberFormat")?;
            let val = to_number(vm, vm.root_at(arg))?;
            let s = match vm.intl_state.get_or_rebuild_nf(&key) {
                Ok(f) => f.format(val),
                Err(e) => return Err(intl_err_to_vm(vm, e)),
            };
            let p = vm
                .alloc_str(&s)
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            Ok(Value::from_string(p))
        }
        BuiltinId::IntlNumberFormatResolvedOptions => {
            let this = vm.push_root(this);
            let key = formatter_key(vm, this, "\0@intl_nf_spec", "NumberFormat")?;
            let res = match vm.intl_state.get_or_rebuild_nf(&key) {
                Ok(f) => f.resolved_options().clone(),
                Err(e) => return Err(intl_err_to_vm(vm, e)),
            };
            let op = vm.roots.intrinsics.object_proto;
            let obj = alloc_object_with_proto(vm, op, 8)
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            let r = vm.push_root(Value::from_object(obj));
            put_str_prop(vm, r, "locale", &res.locale)?;
            put_str_prop(vm, r, "style", res.style.as_str())?;
            if let Some(ref cur) = res.currency {
                put_str_prop(vm, r, "currency", cur)?;
            }
            let a_ug = vm.roots.atoms.intern("useGrouping");
            put_own_prop_unchecked(
                vm,
                vm.root_at(r).as_ptr().unwrap(),
                a_ug,
                Value::from_bool(res.use_grouping),
            )
            .map_err(|_| vm.make_range_error("Out of memory"))?;
            let a_min = vm.roots.atoms.intern("minimumFractionDigits");
            put_own_prop_unchecked(
                vm,
                vm.root_at(r).as_ptr().unwrap(),
                a_min,
                Value::from_f64(res.minimum_fraction_digits as f64),
            )
            .map_err(|_| vm.make_range_error("Out of memory"))?;
            let a_max = vm.roots.atoms.intern("maximumFractionDigits");
            put_own_prop_unchecked(
                vm,
                vm.root_at(r).as_ptr().unwrap(),
                a_max,
                Value::from_f64(res.maximum_fraction_digits as f64),
            )
            .map_err(|_| vm.make_range_error("Out of memory"))?;
            Ok(vm.root_at(r))
        }
        BuiltinId::IntlDateTimeFormatCtor => {
            let (locales, opts) = parse_args(vm, args, parse_dtf_options)?;
            let dtf = DateTimeFormatter::try_new(
                &locales,
                &vm.host_env.default_locale,
                vm.host_env.tz_offset_minutes,
                opts,
            )
            .map_err(|e| intl_err_to_vm(vm, e))?;
            let key = vm.intl_state.insert_dtf(dtf);
            new_formatter(
                vm,
                "DateTimeFormat",
                "\0@intl_dtf_spec",
                &key,
                BuiltinId::IntlDateTimeFormatFormat,
            )
        }
        BuiltinId::IntlDateTimeFormatFormat => {
            let this = vm.push_root(this);
            let arg = vm.push_root(args.first().copied().unwrap_or(Value::UNDEFINED));
            let key = formatter_key(vm, this, "\0@intl_dtf_spec", "DateTimeFormat")?;
            let arg = vm.root_at(arg);
            let ms = if arg.is_undefined() {
                vm.host_env.clock.now_ms() as f64
            } else {
                to_number(vm, arg)?
            };
            let s = match vm
                .intl_state
                .get_or_rebuild_dtf(&key, vm.host_env.intl_time_zone)
            {
                Ok(f) => f.format(ms),
                Err(e) => return Err(intl_err_to_vm(vm, e)),
            }
            .map_err(|e| vm.make_range_error(&e))?;
            let p = vm
                .alloc_str(&s)
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            Ok(Value::from_string(p))
        }
        BuiltinId::IntlDateTimeFormatResolvedOptions => {
            let this = vm.push_root(this);
            let key = formatter_key(vm, this, "\0@intl_dtf_spec", "DateTimeFormat")?;
            let res = match vm
                .intl_state
                .get_or_rebuild_dtf(&key, vm.host_env.intl_time_zone)
            {
                Ok(f) => f.resolved_options().clone(),
                Err(e) => return Err(intl_err_to_vm(vm, e)),
            };
            let op = vm.roots.intrinsics.object_proto;
            let obj = alloc_object_with_proto(vm, op, 10)
                .map_err(|_| vm.make_range_error("Out of memory"))?;
            let r = vm.push_root(Value::from_object(obj));
            put_str_prop(vm, r, "locale", &res.locale)?;
            put_str_prop(vm, r, "calendar", &res.calendar)?;
            put_str_prop(vm, r, "timeZone", &res.time_zone)?;
            if let Some(ds) = res.date_style {
                put_str_prop(vm, r, "dateStyle", ds.as_str())?;
            }
            if let Some(ts) = res.time_style {
                put_str_prop(vm, r, "timeStyle", ts.as_str())?;
            }
            for (k, v) in [
                ("year", &res.year),
                ("month", &res.month),
                ("day", &res.day),
                ("hour", &res.hour),
                ("minute", &res.minute),
                ("second", &res.second),
            ] {
                if let Some(s) = v {
                    put_str_prop(vm, r, k, s)?;
                }
            }
            Ok(vm.root_at(r))
        }
        _ => Err(vm.make_type_error("unsupported Intl builtin")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ibex_compile::{CompileOptions, compile_source};

    #[test]
    fn intl_partial_results_release_roots_on_oom() {
        use BuiltinId::*;
        use ibex_heap::{ArrayCell, align8, object_size, sv_array_size};

        for (ctor, method, container_bytes) in [
            (
                None,
                IntlGetCanonicalLocales,
                sv_array_size(4) + align8(size_of::<ArrayCell>()),
            ),
            (
                Some(IntlNumberFormatCtor),
                IntlNumberFormatResolvedOptions,
                object_size(8),
            ),
            (
                Some(IntlDateTimeFormatCtor),
                IntlDateTimeFormatResolvedOptions,
                object_size(10),
            ),
        ] {
            let mut vm = Vm::new(crate::VmConfig::default()).unwrap();
            let input = match ctor {
                Some(id) => dispatch_intl(&mut vm, id, Value::UNDEFINED, &[]).unwrap(),
                None => Value::from_string(vm.alloc_str("en-US").unwrap()),
            };
            let caller = vm.push_root(input);
            vm.collect_major().unwrap();
            let mark = vm.roots.handles.len();
            // Leave room for the result container, but not its first string.
            vm.heap.gc_stress = true;
            vm.heap.max_heap_bytes = vm.heap.charged_bytes() + container_bytes;
            let input = vm.root_at(caller);
            let result = dispatch_intl(&mut vm, method, input, &[input]);
            assert!(result.is_err() && vm.heap.is_oom_latched());
            assert_eq!(vm.roots.handles.len(), mark);
            vm.pop_roots(caller);
        }
    }

    #[test]
    fn intl_locale_iteration_checks_deadline() {
        let mut vm = Vm::new(crate::VmConfig::default()).unwrap();
        let proto = vm.roots.intrinsics.object_proto;
        let obj = alloc_object_with_proto(&mut vm, proto, 1).unwrap();
        let list = vm.push_root(Value::from_object(obj));
        def_val(
            &mut vm,
            obj,
            "length",
            Value::from_f64(MAX_LOCALE_LIST_LEN as f64),
        )
        .unwrap();
        assert!(extract_locale_list(&mut vm, list).unwrap().is_empty());
        vm.set_deadline(Some(std::time::Instant::now()));
        assert!(extract_locale_list(&mut vm, list).is_err());
        assert!(vm.timed_out());
        vm.pop_roots(list);
    }

    #[test]
    fn intl_throwing_getters_restore_caller_roots_under_gc_stress() {
        let mut vm = Vm::new(crate::VmConfig {
            lockdown: false,
            ..Default::default()
        })
        .unwrap();
        vm.heap.gc_stress = true;
        vm.state.gc_stress = 1;
        let module = compile_source(
            r#"
            globalThis.list = {length: 1, get 0() { throw {code: 1}; }};
            Object.defineProperty(Intl.NumberFormat.prototype, 'format', {
                get() { throw {code: 2}; }
            });
            Object.defineProperty(Intl, 'DateTimeFormat', {
                get() { throw {code: 3}; }
            });
            "#,
            &CompileOptions::default(),
        )
        .unwrap();
        vm.run_module(module).unwrap();
        let global = Value::from_object(vm.roots.intrinsics.global_obj);
        let atom = vm.roots.atoms.intern("list");
        let list = get_prop_result(&mut vm, global, atom, None).unwrap();
        let caller = vm.push_root(list);
        let mark = vm.roots.handles.len();
        let before = vm.heap.minor_gcs;
        for (id, code) in [
            (BuiltinId::IntlGetCanonicalLocales, 1.0),
            (BuiltinId::IntlNumberFormatCtor, 2.0),
            (BuiltinId::IntlDateTimeFormatCtor, 3.0),
        ] {
            let args = [vm.root_at(caller)];
            let args = if matches!(id, BuiltinId::IntlGetCanonicalLocales) {
                &args[..]
            } else {
                &[]
            };
            let err = dispatch_intl(&mut vm, id, Value::UNDEFINED, args).unwrap_err();
            assert_eq!(vm.roots.handles.len(), mark);
            let atom = vm.roots.atoms.intern("code");
            let value = get_prop_result(&mut vm, err, atom, None).unwrap();
            assert_eq!(value.as_f64(), Some(code));
        }
        assert!(vm.heap.minor_gcs > before);
        vm.pop_roots(caller);
    }
}
