use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::js::{self, Function, Global, L, Object, S, put};
use js_runtime::{
    JsResult,
    helpers::{throw_range_error, throw_type_error},
    js as engine,
};
use zgui::view::{DomHandle, HostHandle, NodeId, Observed, ObservedValue};

use crate::registry::{Handle, NodeRegistry};

pub(crate) type Dispatcher = dyn Fn(u64, ObservedValue, f32);

struct Observation {
    owner: u64,
    callback: Option<Global<engine::Function>>,
    #[allow(dead_code)]
    lease: zgui::view::ObservationHandle,
    last: Option<Measurement>,
    viewport: bool,
}

struct Attachment {
    owner: u64,
    callback: Option<Global<engine::Function>>,
    attached: bool,
}

pub(crate) struct Geometry {
    dom: DomHandle,
    root: NodeId,
    host: HostHandle,
    observations: HashMap<u64, Observation>,
    attachments: HashMap<u64, Attachment>,
    next: u64,
    limit: usize,
}

pub(crate) enum Quantity {
    Node(Observed),
    Viewport,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Measurement {
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    Size {
        width: f64,
        height: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        content_width: f64,
        content_height: f64,
        port_width: f64,
        port_height: f64,
    },
    Viewport {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        scale: f64,
    },
}

impl Geometry {
    pub(crate) fn new(dom: DomHandle, root: NodeId, host: HostHandle, limit: usize) -> Self {
        Self {
            dom,
            root,
            host,
            observations: HashMap::new(),
            attachments: HashMap::new(),
            next: 1,
            limit,
        }
    }

    pub(crate) fn has_attachments(&self) -> bool {
        !self.attachments.is_empty()
    }

    pub(crate) fn reserve(&mut self, ctx: &mut S<'_, '_>) -> JsResult<u64> {
        if self.observations.len() >= self.limit {
            return Err(throw_range_error(
                ctx,
                "native geometry observation limit reached",
            ));
        }
        let id = self.next;
        self.next = id.checked_add(1).ok_or_else(|| {
            throw_range_error(ctx, "native geometry observation identifiers exhausted")
        })?;
        Ok(id)
    }

    pub(crate) fn kind(ctx: &mut S<'_, '_>, name: &str) -> JsResult<Quantity> {
        match name {
            "borderBox" => Ok(Quantity::Node(Observed::BorderBox)),
            "borderSize" => Ok(Quantity::Node(Observed::BorderSize)),
            "contentSize" => Ok(Quantity::Node(Observed::ContentSize)),
            "scrollPosition" => Ok(Quantity::Node(Observed::ScrollPosition)),
            "viewport" => Ok(Quantity::Viewport),
            _ => Err(throw_type_error(
                ctx,
                "unsupported native geometry quantity",
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        id: u64,
        owner: Handle,
        native: NodeId,
        what: Quantity,
        callback: Function<'js>,
        dispatcher: Rc<Dispatcher>,
    ) {
        let (native, what, viewport) = match what {
            Quantity::Node(what) => (native, what, false),
            Quantity::Viewport => (self.dom.root(self.root), Observed::BorderBox, true),
        };
        let host = self.host.clone();
        let lease = self.dom.observe(
            native,
            what,
            Rc::new(move |value| dispatcher(id, value, host.scale())),
        );
        self.observations.insert(
            id,
            Observation {
                owner: owner.token(),
                callback: Some(Global::new(ctx, callback)),
                lease,
                last: None,
                viewport,
            },
        );
    }

    pub(crate) fn track_attachment<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        id: u64,
        owner: Handle,
        attached: bool,
        callback: Function<'js>,
    ) {
        self.attachments.insert(
            id,
            Attachment {
                owner: owner.token(),
                callback: Some(Global::new(ctx, callback)),
                attached,
            },
        );
    }

    pub(crate) fn attachment_changes(&self, registry: &NodeRegistry) -> Vec<u64> {
        self.attachments
            .iter()
            .filter_map(|(&id, record)| {
                (record.attached != registry.attached(record.owner)).then_some(id)
            })
            .collect()
    }

    pub(crate) fn prepare_attachment<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        id: u64,
        registry: &NodeRegistry,
    ) -> Option<(Function<'js>, bool)> {
        let record = self.attachments.get_mut(&id)?;
        let callback = record.callback.as_ref()?;
        let attached = registry.attached(record.owner);
        if attached == record.attached {
            return None;
        }
        record.attached = attached;
        Some((L::new(ctx, callback), attached))
    }

    pub(crate) fn prepare<'js>(
        &mut self,
        ctx: &mut S<'js, '_>,
        id: u64,
        value: ObservedValue,
        scale: f32,
    ) -> JsResult<Option<(Function<'js>, Measurement)>> {
        let Some(record) = self.observations.get_mut(&id) else {
            return Ok(None);
        };
        let Some(callback) = record.callback.as_ref() else {
            return Ok(None);
        };
        if self
            .attachments
            .get(&id)
            .is_some_and(|record| !record.attached)
        {
            return Ok(None);
        }
        let measurement = Measurement::of(ctx, value, scale)?;
        let measurement = if record.viewport {
            match measurement {
                Measurement::Rect {
                    x,
                    y,
                    width,
                    height,
                } => Measurement::Viewport {
                    x,
                    y,
                    width,
                    height,
                    scale: f64::from(scale),
                },
                _ => return Err(throw_type_error(ctx, "unsupported native viewport sample")),
            }
        } else {
            measurement
        };
        if record.last == Some(measurement) {
            return Ok(None);
        }
        record.last = Some(measurement);
        Ok(Some((L::new(ctx, callback), measurement)))
    }

    pub(crate) fn cancel(&mut self, id: u64) -> Option<u64> {
        self.observations.remove(&id);
        self.attachments.remove(&id).map(|record| record.owner)
    }

    pub(crate) fn remove_nodes(&mut self, invalid: &[Handle]) {
        if invalid.is_empty() || self.observations.is_empty() {
            return;
        }
        let tokens: HashSet<u64> = invalid.iter().map(|handle| handle.token()).collect();
        self.observations
            .retain(|_, record| !tokens.contains(&record.owner));
        self.attachments
            .retain(|_, record| !tokens.contains(&record.owner));
    }

    pub(crate) fn clear(&mut self) {
        self.clear_js_handles();
        self.clear_leases();
    }

    pub(crate) fn clear_js_handles(&mut self) {
        for record in self.observations.values_mut() {
            record.callback.take();
        }
        for record in self.attachments.values_mut() {
            record.callback.take();
        }
    }

    pub(crate) fn clear_leases(&mut self) {
        // Dropping multiple panicking leases in one unwind can abort the process.
        for (_, record) in self.observations.drain() {
            js::catch_cleanup(|| drop(record));
        }
        self.attachments.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.observations
            .values()
            .filter(|record| record.callback.is_some())
            .count()
    }
}

impl Drop for Geometry {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Measurement {
    fn of(ctx: &mut S<'_, '_>, value: ObservedValue, scale: f32) -> JsResult<Self> {
        let scale = f64::from(scale);
        if !scale.is_finite() || scale <= 0.0 {
            return Err(throw_range_error(
                ctx,
                "native window scale must be finite and positive",
            ));
        }
        let mut css = |component: f32| -> JsResult<f64> {
            let value = f64::from(component) / scale;
            if !value.is_finite() {
                return Err(throw_range_error(ctx, "native geometry must be finite"));
            }
            Ok(value)
        };
        match value {
            ObservedValue::BorderBox(rect) => Ok(Self::Rect {
                x: css(rect.origin.x.0)?,
                y: css(rect.origin.y.0)?,
                width: css(rect.size.width.0)?,
                height: css(rect.size.height.0)?,
            }),
            ObservedValue::BorderSize(size) | ObservedValue::ContentSize(size) => Ok(Self::Size {
                width: css(size.width.0)?,
                height: css(size.height.0)?,
            }),
            ObservedValue::ScrollPosition(position) => Ok(Self::Scroll {
                x: css(position.offset.x.0)?,
                y: css(position.offset.y.0)?,
                content_width: css(position.content_size.width.0)?,
                content_height: css(position.content_size.height.0)?,
                port_width: css(position.scrollport.width.0)?,
                port_height: css(position.scrollport.height.0)?,
            }),
            _ => Err(throw_type_error(ctx, "unsupported native geometry sample")),
        }
    }

    pub(crate) fn into_js<'js>(self, ctx: &mut S<'js, '_>) -> JsResult<Object<'js>> {
        let object = engine::Object::new(ctx)?;
        match self {
            Self::Rect {
                x,
                y,
                width,
                height,
            }
            | Self::Viewport {
                x,
                y,
                width,
                height,
                ..
            } => {
                put!(ctx, object, "x", x)?;
                put!(ctx, object, "y", y)?;
                put!(ctx, object, "width", width)?;
                put!(ctx, object, "height", height)?;
            }
            Self::Size { width, height } => {
                put!(ctx, object, "width", width)?;
                put!(ctx, object, "height", height)?;
            }
            Self::Scroll {
                x,
                y,
                content_width,
                content_height,
                port_width,
                port_height,
            } => {
                let offset = engine::Object::new(ctx)?;
                put!(ctx, offset, "x", x)?;
                put!(ctx, offset, "y", y)?;
                put!(ctx, object, "offset", offset)?;
                let content = engine::Object::new(ctx)?;
                put!(ctx, content, "width", content_width)?;
                put!(ctx, content, "height", content_height)?;
                put!(ctx, object, "contentSize", content)?;
                let port = engine::Object::new(ctx)?;
                put!(ctx, port, "width", port_width)?;
                put!(ctx, port, "height", port_height)?;
                put!(ctx, object, "scrollport", port)?;
            }
        }
        if let Self::Viewport { scale, .. } = self {
            put!(ctx, object, "scale", scale)?;
        }
        Ok(object)
    }
}
