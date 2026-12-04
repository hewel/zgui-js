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

use js_runtime::{
    JsResult, PendingException, v8,
    v8_helpers::{
        alloc_bytes, get_prop, throw_error, throw_range_error, throw_reference_error,
        throw_type_error,
    },
};
use zgui::view::{DocumentId, NodeId};

use super::{
    Work,
    coordinator::{ClockTag, PromiseSlot, SlotSpec},
    install_fn, owner, throw_service_error,
};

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

pub(crate) type CaptureTargetResolver =
    Rc<dyn Fn(&ui_bridge::NativeNode) -> Result<ResolvedCaptureTarget, CaptureTargetError>>;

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
    active: RefCell<HashMap<u64, PromiseSlot>>,
    ops: RefCell<VecDeque<NodeCaptureOp>>,
    completions: RefCell<VecDeque<NodeCaptureCompletion>>,
}

impl NodeCaptureState {
    pub fn new(allow_capture: bool, offscreen_supported: bool) -> Self {
        Self {
            allow_capture,
            offscreen_supported,
            resolver: std::cell::OnceCell::new(),
            active: RefCell::new(HashMap::new()),
            ops: RefCell::new(VecDeque::new()),
            completions: RefCell::new(VecDeque::new()),
        }
    }

    pub fn set_resolver(&self, resolver: CaptureTargetResolver) {
        let _ = self.resolver.set(resolver);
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
        self.active.borrow_mut().clear();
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
            && self.node_capture.active.borrow().contains_key(&op.id)
        {
            self.node_capture.ops.borrow_mut().push_back(op);
        }
    }

    pub(crate) fn complete_node_capture(
        &self,
        id: u64,
        result: Result<Vec<u8>, (&'static str, String)>,
    ) {
        if !self.node_capture.active.borrow().contains_key(&id) {
            return;
        }
        self.node_capture
            .completions
            .borrow_mut()
            .push_back(NodeCaptureCompletion { id, result });
        (self.wake)();
    }

    pub(super) fn install_node_capture<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        services: v8::Local<'s, v8::Object>,
    ) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        install_fn(s, services, "captureNodePng", move |s, args| {
            Ok(owner(&weak, s)?
                .start_capture_node_png(s, args.get(0), args.get(1))?
                .into())
        })
    }

    fn start_capture_node_png<'s>(
        self: &Rc<Self>,
        s: &mut v8::PinScope<'s, '_>,
        node: v8::Local<'s, v8::Value>,
        options: v8::Local<'s, v8::Value>,
    ) -> JsResult<v8::Local<'s, v8::Object>> {
        self.require_creation(s)?;

        let decoded = {
            v8::tc_scope!(let tc, s);
            tc.set_capture_message(false);
            let decoded = ui_bridge::decode_native_node(tc, node);
            if tc.has_terminated() {
                tc.rethrow();
                return Err(PendingException);
            }
            decoded.ok()
        };
        let node =
            decoded.ok_or_else(|| throw_type_error(s, "captureNodePng requires a NativeNode"))?;
        let (scale, opaque) = parse_capture_options(s, options)?;

        if !self.node_capture.allow_capture {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                "captureNodePng requires capabilities.offscreenCapture in manifest",
            ));
        }

        if self
            .cleanup_shell
            .get()
            .is_some_and(|shell| shell.lock_is_retained())
        {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                "captureNodePng is forbidden while a session lock is active",
            ));
        }

        let resolver = self
            .node_capture
            .resolver
            .get()
            .ok_or_else(|| throw_error(s, "capture target resolver unavailable"))?;
        let resolved = match resolver(node.as_ref()) {
            Ok(target) => target,
            Err(CaptureTargetError::StaleOrForeign(reason)) => {
                return Err(throw_reference_error(s, &reason));
            }
        };

        if resolved.is_lock_surface {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                "captureNodePng is forbidden on SessionLockSurface nodes",
            ));
        }

        if resolved.is_secure_subtree {
            return Err(throw_service_error(
                s,
                "E_CAPABILITY",
                "captureNodePng refuses to capture secure password controls",
            ));
        }

        if self.node_capture.active.borrow().len() >= MAX_PENDING_NODE_CAPTURES {
            return Err(throw_range_error(
                s,
                "offscreen node capture request limit reached",
            ));
        }

        let id = self.id(s)?;
        let weak = Rc::downgrade(self);
        let spec = SlotSpec::host_request(ClockTag::Virtual).with_on_cancel(move |_| {
            if let Some(work) = weak.upgrade() {
                work.node_capture.active.borrow_mut().remove(&id);
                work.node_capture.ops.borrow_mut().retain(|op| op.id != id);
                work.node_capture
                    .completions
                    .borrow_mut()
                    .retain(|entry| entry.id != id);
            }
        });
        let (slot, cancelled, request) =
            self.admit_slot_request(s, spec, "node capture request cancelled")?;
        self.node_capture.active.borrow_mut().insert(id, slot);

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

        Ok(request)
    }

    pub(crate) fn settle_node_capture<'s>(
        &self,
        s: &mut v8::PinScope<'s, '_>,
        completion: NodeCaptureCompletion,
    ) -> JsResult<()> {
        let Some(slot) = self.node_capture.active.borrow_mut().remove(&completion.id) else {
            return Ok(());
        };
        match completion.result {
            Ok(bytes) => {
                self.resolve_slot_with(s, slot, |s| Ok(alloc_bytes(s, &bytes)?.into()))?;
            }
            Err((code, message)) => {
                self.reject_slot_error(s, slot, code, &message)?;
            }
        }
        Ok(())
    }
}

fn parse_capture_options<'s>(
    s: &mut v8::PinScope<'s, '_>,
    options: v8::Local<'s, v8::Value>,
) -> JsResult<(Option<f64>, Option<bool>)> {
    if options.is_null_or_undefined() {
        return Ok((None, None));
    }
    let obj = v8::Local::<v8::Object>::try_from(options)
        .ok()
        .filter(|obj| !obj.is_array() && !obj.is_function())
        .ok_or_else(|| throw_type_error(s, "captureNodePng options must be an object"))?;

    let scale_val = get_prop(s, obj, "scale")?;
    let scale = if scale_val.is_undefined() {
        None
    } else {
        let num = v8::Local::<v8::Number>::try_from(scale_val)
            .map_err(|_| throw_type_error(s, "captureNodePng options.scale must be a number"))?
            .value();
        if !(MIN_CAPTURE_SCALE..=MAX_CAPTURE_SCALE).contains(&num) {
            return Err(throw_range_error(
                s,
                "captureNodePng options.scale must be a finite number between 0.25 and 4.0",
            ));
        }
        Some(num)
    };

    let opaque_val = get_prop(s, obj, "opaque")?;
    let opaque = if opaque_val.is_undefined() {
        None
    } else {
        let flag = v8::Local::<v8::Boolean>::try_from(opaque_val)
            .map_err(|_| throw_type_error(s, "captureNodePng options.opaque must be a boolean"))?;
        Some(flag.is_true())
    };

    Ok((scale, opaque))
}
