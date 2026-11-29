//! Runtime offscreen node PNG capture (`captureNodePng`).

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rquickjs::{
    Class, Ctx, Exception, Function, Object, Persistent, TypedArray, Value,
    function::{Func, Opt},
};
use zgui::view::{DocumentId, NodeId};

use super::{Work, data_property, owner, service_error};

const MAX_PENDING_NODE_CAPTURES: usize = 64;
const MIN_CAPTURE_SCALE: f64 = 0.25;
const MAX_CAPTURE_SCALE: f64 = 4.0;

/// Resolved target region details returned by the session's node resolver.
pub(crate) struct ResolvedCaptureTarget {
    pub document: DocumentId,
    pub native: NodeId,
    pub is_lock_surface: bool,
    pub is_secure_subtree: bool,
}

pub(crate) enum CaptureTargetError {
    StaleOrForeign(String),
}

pub(crate) type CaptureTargetResolver = Rc<
    dyn Fn(&Class<'_, ui_bridge::NativeNode>) -> Result<ResolvedCaptureTarget, CaptureTargetError>,
>;

struct PendingCapture {
    resolve: Persistent<Function<'static>>,
    reject: Persistent<Function<'static>>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone)]
pub(crate) struct NodeCaptureOp {
    pub id: u64,
    pub document: DocumentId,
    pub native: NodeId,
    pub scale: Option<f64>,
    pub opaque: Option<bool>,
    pub cancelled: Arc<AtomicBool>,
}

pub(crate) struct NodeCaptureCompletion {
    pub id: u64,
    pub result: Result<Vec<u8>, (&'static str, String)>,
}

pub(super) struct NodeCaptureState {
    allow_capture: bool,
    offscreen_supported: bool,
    resolver: std::cell::OnceCell<CaptureTargetResolver>,
    pending: RefCell<HashMap<u64, PendingCapture>>,
    ops: RefCell<VecDeque<NodeCaptureOp>>,
    completions: RefCell<VecDeque<NodeCaptureCompletion>>,
}

impl NodeCaptureState {
    pub fn new(allow_capture: bool, offscreen_supported: bool) -> Self {
        Self {
            allow_capture,
            offscreen_supported,
            resolver: std::cell::OnceCell::new(),
            pending: RefCell::new(HashMap::new()),
            ops: RefCell::new(VecDeque::new()),
            completions: RefCell::new(VecDeque::new()),
        }
    }

    pub fn set_resolver(&self, resolver: CaptureTargetResolver) {
        let _ = self.resolver.set(resolver);
    }

    pub fn pending_count(&self) -> usize {
        self.pending.borrow().len()
    }

    pub fn has_ops(&self) -> bool {
        !self.ops.borrow().is_empty()
    }

    pub fn has_completions(&self) -> bool {
        !self.completions.borrow().is_empty()
    }

    pub fn next_completion(&self) -> Option<NodeCaptureCompletion> {
        self.completions.borrow_mut().pop_front()
    }

    pub fn clear(&self) {
        for (_, pending) in self.pending.borrow_mut().drain() {
            pending.cancelled.store(true, Ordering::Release);
        }
        self.ops.borrow_mut().clear();
        self.completions.borrow_mut().clear();
    }
}

impl Work {
    pub(crate) fn set_capture_target_resolver(&self, resolver: CaptureTargetResolver) {
        self.node_capture.set_resolver(resolver);
    }

    pub(crate) fn has_pending_node_capture_ops(&self) -> bool {
        self.mode.get() == super::Mode::Mounted && self.node_capture.has_ops()
    }

    pub(crate) fn take_node_capture_ops(&self) -> Vec<NodeCaptureOp> {
        self.node_capture.ops.borrow_mut().drain(..).collect()
    }

    pub(crate) fn requeue_node_capture_op(&self, op: NodeCaptureOp) {
        if !op.cancelled.load(Ordering::Acquire)
            && self.node_capture.pending.borrow().contains_key(&op.id)
        {
            self.node_capture.ops.borrow_mut().push_back(op);
        }
    }

    pub(crate) fn complete_node_capture(
        &self,
        id: u64,
        result: Result<Vec<u8>, (&'static str, String)>,
    ) {
        if !self.node_capture.pending.borrow().contains_key(&id) {
            return;
        }
        self.node_capture
            .completions
            .borrow_mut()
            .push_back(NodeCaptureCompletion { id, result });
        (self.wake)();
    }

    pub(super) fn install_node_capture<'js>(
        self: &Rc<Self>,
        services: &Object<'js>,
    ) -> rquickjs::Result<()> {
        let weak = Rc::downgrade(self);
        services.prop(
            "captureNodePng",
            data_property(Func::from(
                move |ctx: Ctx<'js>, node: Opt<Value<'js>>, options: Opt<Value<'js>>| {
                    let work = owner(&weak, &ctx)?;
                    work.start_capture_node_png(&ctx, node.0, options.0)
                },
            )),
        )?;
        Ok(())
    }

    fn start_capture_node_png<'js>(
        self: &Rc<Self>,
        ctx: &Ctx<'js>,
        node: Option<Value<'js>>,
        options: Option<Value<'js>>,
    ) -> rquickjs::Result<Object<'js>> {
        self.require_creation(ctx)?;

        let node_class = node
            .and_then(|val| val.into_object())
            .and_then(|obj| Class::<ui_bridge::NativeNode>::from_object(&obj))
            .ok_or_else(|| Exception::throw_type(ctx, "captureNodePng requires a NativeNode"))?;

        let (scale, opaque) = parse_capture_options(ctx, options)?;

        if !self.node_capture.allow_capture {
            let err = service_error(
                ctx,
                "E_CAPABILITY",
                "captureNodePng requires capabilities.offscreenCapture in manifest",
            )?;
            return Err(ctx.throw(err.into()));
        }

        if self
            .cleanup_shell
            .get()
            .is_some_and(|shell| shell.lock_is_retained())
        {
            let err = service_error(
                ctx,
                "E_CAPABILITY",
                "captureNodePng is forbidden while a session lock is active",
            )?;
            return Err(ctx.throw(err.into()));
        }

        let resolver = self
            .node_capture
            .resolver
            .get()
            .ok_or_else(|| Exception::throw_internal(ctx, "capture target resolver unavailable"))?;
        let resolved = match resolver(&node_class) {
            Ok(target) => target,
            Err(CaptureTargetError::StaleOrForeign(reason)) => {
                return Err(Exception::throw_reference(ctx, &reason));
            }
        };

        if resolved.is_lock_surface {
            let err = service_error(
                ctx,
                "E_CAPABILITY",
                "captureNodePng is forbidden on SessionLockSurface nodes",
            )?;
            return Err(ctx.throw(err.into()));
        }

        if resolved.is_secure_subtree {
            let err = service_error(
                ctx,
                "E_CAPABILITY",
                "captureNodePng refuses to capture secure password controls",
            )?;
            return Err(ctx.throw(err.into()));
        }

        if self.node_capture.pending.borrow().len() >= MAX_PENDING_NODE_CAPTURES {
            return Err(Exception::throw_range(
                ctx,
                "offscreen node capture request limit reached",
            ));
        }

        let id = self.id(ctx)?;
        let (promise, resolve, reject) = ctx.promise()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.node_capture.pending.borrow_mut().insert(
            id,
            PendingCapture {
                resolve: Persistent::save(ctx, resolve),
                reject: Persistent::save(ctx, reject),
                cancelled: Arc::clone(&cancelled),
            },
        );

        if !self.node_capture.offscreen_supported {
            self.node_capture
                .completions
                .borrow_mut()
                .push_back(NodeCaptureCompletion {
                    id,
                    result: Err((
                        "E_UNSUPPORTED",
                        "offscreen node capture requires --headless or preview mode".into(),
                    )),
                });
            (self.wake)();
        } else {
            self.node_capture.ops.borrow_mut().push_back(NodeCaptureOp {
                id,
                document: resolved.document,
                native: resolved.native,
                scale,
                opaque,
                cancelled,
            });
            (self.wake)();
        }

        let weak = Rc::downgrade(self);
        let cancel = Func::from(move |ctx: Ctx<'js>| {
            if let Some(work) = weak.upgrade() {
                work.cancel_node_capture_request(&ctx, id)?;
            }
            Ok::<(), rquickjs::Error>(())
        });
        let request = Object::new(ctx.clone())?;
        request.prop("promise", data_property(promise))?;
        request.prop("cancel", data_property(cancel))?;
        Ok(request)
    }

    fn cancel_node_capture_request<'js>(&self, ctx: &Ctx<'js>, id: u64) -> rquickjs::Result<()> {
        let Some(pending) = self.node_capture.pending.borrow_mut().remove(&id) else {
            return Ok(());
        };
        pending.cancelled.store(true, Ordering::Release);
        self.node_capture
            .ops
            .borrow_mut()
            .retain(|op| op.id != id);
        self.node_capture
            .completions
            .borrow_mut()
            .retain(|entry| entry.id != id);
        let error = service_error(ctx, "Cancelled", "node capture request cancelled")?;
        pending.reject.restore(ctx)?.call::<_, ()>((error,))
    }

    pub(crate) fn next_node_capture_completion(&self) -> Option<NodeCaptureCompletion> {
        if self.mode.get() != super::Mode::Mounted {
            return None;
        }
        self.node_capture.next_completion()
    }

    pub(crate) fn settle_node_capture<'js>(
        &self,
        ctx: &Ctx<'js>,
        completion: NodeCaptureCompletion,
    ) -> rquickjs::Result<()> {
        let Some(pending) = self.node_capture.pending.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        if pending.cancelled.load(Ordering::Acquire) {
            return Ok(());
        }
        match completion.result {
            Ok(bytes) => {
                let array = TypedArray::<u8>::new_copy(ctx.clone(), &bytes)?;
                pending
                    .resolve
                    .restore(ctx)?
                    .call::<_, Value<'js>>((array,))?;
                Ok(())
            }
            Err((code, message)) => {
                let error = service_error(ctx, code, &message)?;
                pending.reject.restore(ctx)?.call::<_, ()>((error,))
            }
        }
    }
}

fn parse_capture_options<'js>(
    ctx: &Ctx<'js>,
    options: Option<Value<'js>>,
) -> rquickjs::Result<(Option<f64>, Option<bool>)> {
    let Some(value) = options.filter(|val| !val.is_undefined() && !val.is_null()) else {
        return Ok((None, None));
    };
    let obj = value
        .as_object()
        .filter(|obj| !obj.is_array() && !obj.is_function())
        .ok_or_else(|| Exception::throw_type(ctx, "captureNodePng options must be an object"))?;

    let scale_val: Value<'js> = obj.get("scale")?;
    let scale = if scale_val.is_undefined() {
        None
    } else {
        let num = scale_val
            .as_number()
            .ok_or_else(|| Exception::throw_type(ctx, "captureNodePng options.scale must be a number"))?;
        if !num.is_finite() || !(MIN_CAPTURE_SCALE..=MAX_CAPTURE_SCALE).contains(&num) {
            return Err(Exception::throw_range(
                ctx,
                "captureNodePng options.scale must be a finite number between 0.25 and 4.0",
            ));
        }
        Some(num)
    };

    let opaque_val: Value<'js> = obj.get("opaque")?;
    let opaque = if opaque_val.is_undefined() {
        None
    } else {
        let flag = opaque_val
            .as_bool()
            .ok_or_else(|| Exception::throw_type(ctx, "captureNodePng options.opaque must be a boolean"))?;
        Some(flag)
    };

    Ok((scale, opaque))
}
