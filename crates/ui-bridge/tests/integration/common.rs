use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    rc::Rc,
};

use js_runtime::helpers::set_prop;
use js_runtime::{JsResult, JsRuntime, RuntimeLimits, js};
use ui_bridge::{
    BridgeOptions, BridgeStep, DispatchOutcome, HostPort, UiBridge,
    registry::{Handle, NodeRegistry},
};
use zgui::{
    geom::{Device, DevicePx, Point, Rect, Size},
    view::{
        AttrName, DiscardCommands, DomHandle, ElementName, EventControl, EventCx, HostHandle,
        NodeId, stub::StubHost,
    },
    vocab::{DefaultAction, EventKind, Modifiers, Payload, Phase, Propagation, Timestamp},
};
use zgui_dom::{Document, side::listeners::Listener};
use zgui_view_dom::DocumentDom;

pub fn set_global<'s>(
    s: &mut js::Scope<'s, '_>,
    key: &str,
    value: js::Local<'s, js::Value>,
) -> JsResult<()> {
    let global = s.global();
    set_prop(s, global, key, value)
}

pub fn eval<'s>(s: &mut js::Scope<'s, '_>, source: &str) -> JsResult<js::Local<'s, js::Value>> {
    s.eval(source, "ui-bridge-test.js")
}

pub struct BridgeFixture {
    pub bridge: Rc<UiBridge>,
    pub engine: JsRuntime,
    pub document: Rc<RefCell<Document>>,
    pub backend: Rc<DocumentDom>,
    pub dom: DomHandle,
    pub host: Rc<StubHost>,
    pub root: NodeId,
}

impl BridgeFixture {
    pub fn new(session: u64, limit: usize) -> Self {
        Self::with_options(session, limit, BridgeOptions::default())
    }

    pub fn strict(session: u64, limit: usize) -> Self {
        Self::with_options(
            session,
            limit,
            BridgeOptions {
                strict_styles: true,
                ..BridgeOptions::default()
            },
        )
    }

    pub fn with_options(session: u64, limit: usize, options: BridgeOptions) -> Self {
        let document = Rc::new(RefCell::new(Document::new()));
        let backend = Rc::new(DocumentDom::new(document.clone()));
        let host = Rc::new(StubHost::default());
        Self::on(document, backend, host, session, 1, limit, options)
    }

    pub fn on(
        document: Rc<RefCell<Document>>,
        backend: Rc<DocumentDom>,
        host: Rc<StubHost>,
        session: u64,
        generation: u64,
        limit: usize,
        options: BridgeOptions,
    ) -> Self {
        let dom = DomHandle::from_rc(backend.clone());
        let root = dom.create_element(ElementName::new("column"));
        dom.insert(backend.root_node(), root, None);
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let bridge = UiBridge::new_with_options(
            NodeRegistry::new(dom.clone(), root, session, generation, limit),
            HostHandle::from_rc(host.clone()),
            HostPort::queued(),
            options,
        );
        engine
            .with_context(|ctx| {
                bridge.install(ctx)?;
                let root = bridge.root(ctx)?;
                set_global(ctx, "root", root.into())
            })
            .unwrap();
        Self {
            bridge,
            engine,
            document,
            backend,
            dom,
            host,
            root,
        }
    }

    pub fn script(&mut self, script: &str) -> String {
        self.bridge
            .run_turn(self.engine.turn(), |_, js| js.evaluate_script(script))
            .unwrap()
    }

    pub fn try_script(&mut self, script: &str) -> Result<String, js_runtime::Diagnostic> {
        self.bridge
            .run_turn(self.engine.turn(), |_, js| js.evaluate_script(script))
    }

    pub fn child(&self, index: usize) -> NodeId {
        self.backend.children(self.root)[index]
    }

    pub fn flush(&mut self) -> usize {
        let mut count = 0;
        while self
            .bridge
            .flush_notification(self.engine.turn(), |js, cb| {
                js.with_context(|ctx| cb.call(ctx))
            })
            .unwrap()
        {
            count += 1;
        }
        count
    }

    pub fn attribute(&self, node: NodeId, name: &str) -> Option<String> {
        self.backend.attribute(node, AttrName::new(name))
    }

    // Read the exact declaration block the native cascade consumes.
    pub fn style_of(&self, node: NodeId) -> (BTreeSet<String>, String) {
        let document = self.backend.document();
        let key = document.store().key_of(self.backend.index_of(node));
        let guard = document.store().lock().read();
        let Some(block) = document
            .store()
            .columns()
            .inline_style
            .get(key)
            .and_then(Option::as_ref)
        else {
            return (BTreeSet::new(), String::new());
        };
        let block = block.read_with(&guard);
        let names = block
            .declarations()
            .iter()
            .map(|decl| decl.id().name().into_owned())
            .collect();
        let mut css = String::new();
        block.to_css(&mut css).unwrap();
        (names, css)
    }
}

pub struct BridgeRunner {
    pub engine: RefCell<JsRuntime>,
    pub last_error: RefCell<Option<String>>,
    pub force_busy: Cell<bool>,
    pub force_fault: Cell<bool>,
}

impl BridgeRunner {
    pub fn new() -> Rc<Self> {
        Rc::new(Self {
            engine: RefCell::new(JsRuntime::new(RuntimeLimits::default()).unwrap()),
            last_error: RefCell::new(None),
            force_busy: Cell::new(false),
            force_fault: Cell::new(false),
        })
    }

    pub fn enter(&self, step: BridgeStep<'_>) -> DispatchOutcome {
        if self.force_fault.get() {
            return DispatchOutcome::Faulted;
        }
        if self.force_busy.get() {
            return DispatchOutcome::Busy;
        }
        let Ok(mut engine) = self.engine.try_borrow_mut() else {
            return DispatchOutcome::Busy;
        };
        if let Err(err) = step.run_turn(engine.turn(), |js, cb| js.with_context(|ctx| cb.call(ctx)))
        {
            *self.last_error.borrow_mut() = Some(err.to_string());
        }
        DispatchOutcome::Executed
    }
}

pub struct SyncFixture {
    pub bridge: Rc<UiBridge>,
    pub runner: Rc<BridgeRunner>,
    pub backend: Rc<DocumentDom>,
    pub mount: NodeId,
    pub window: NodeId,
}

impl SyncFixture {
    pub fn synchronous(session: u64, limit: usize) -> Self {
        Self::build(None, "control", session, limit, true)
    }

    pub fn queued(session: u64, limit: usize) -> Self {
        Self::build(None, "control", session, limit, false)
    }

    pub fn on(backend: Rc<DocumentDom>, mount: NodeId, session: u64, limit: usize) -> Self {
        Self::build(Some((backend, mount)), "box", session, limit, true)
    }

    fn build(
        existing: Option<(Rc<DocumentDom>, NodeId)>,
        root_tag: &'static str,
        session: u64,
        limit: usize,
        sync: bool,
    ) -> Self {
        let (backend, dom, mount) = match existing {
            Some((backend, mount)) => (backend.clone(), DomHandle::from_rc(backend), mount),
            None => {
                let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
                let dom = DomHandle::from_rc(backend.clone());
                let mount = dom.create_element(ElementName::new(root_tag));
                dom.insert(backend.root_node(), mount, None);
                (backend, dom, mount)
            }
        };
        let runner = BridgeRunner::new();
        let port = if sync {
            HostPort::synchronous(Rc::downgrade(&runner), BridgeRunner::enter)
        } else {
            HostPort::queued()
        };
        let bridge = UiBridge::new(
            NodeRegistry::new(dom.clone(), mount, session, 1, limit),
            HostHandle::new(StubHost::default()),
            port,
        );
        runner
            .engine
            .borrow_mut()
            .with_context(|ctx| {
                bridge.install(ctx)?;
                let root = bridge.root(ctx)?;
                set_global(ctx, "root", root.into())
            })
            .unwrap();
        let window = backend.root_node();
        Self {
            bridge,
            runner,
            backend,
            mount,
            window,
        }
    }

    pub fn script(&self, source: &str) {
        let mut engine = self.runner.engine.borrow_mut();
        self.bridge
            .run_turn(engine.turn(), |_, js| js.evaluate_script(source))
            .unwrap();
    }

    pub fn eval(&self, source: &str) -> String {
        self.runner
            .engine
            .borrow_mut()
            .evaluate_script(source)
            .unwrap()
    }

    pub fn flush_all(&self) -> usize {
        let mut count = 0;
        let mut engine = self.runner.engine.borrow_mut();
        while self
            .bridge
            .flush_notification(engine.turn(), |js, cb| js.with_context(|ctx| cb.call(ctx)))
            .unwrap()
        {
            count += 1;
        }
        count
    }
}

pub struct NativeDoc {
    pub document: Rc<RefCell<Document>>,
    pub backend: Rc<DocumentDom>,
    pub dom: DomHandle,
    pub mount: NodeId,
}

impl NativeDoc {
    pub fn new() -> Self {
        Self::with_id(zgui_dom::DocumentId::FIRST)
    }

    pub fn with_id(id: zgui_dom::DocumentId) -> Self {
        let document = Rc::new(RefCell::new(Document::with_id(id)));
        let backend = Rc::new(DocumentDom::new(document.clone()));
        let dom = DomHandle::from_rc(backend.clone());
        let mount = dom.create_element(ElementName::new("box"));
        dom.insert(backend.root_node(), mount, None);
        Self {
            document,
            backend,
            dom,
            mount,
        }
    }

    pub fn registry(&self, session: u64, generation: u64, max_nodes: usize) -> NodeRegistry {
        NodeRegistry::new(self.dom.clone(), self.mount, session, generation, max_nodes)
    }

    pub fn count(&self) -> usize {
        self.document.borrow().len()
    }

    pub fn assert_children(&self, registry: &NodeRegistry, parent: Handle, expected: &[Handle]) {
        let mut logical = Vec::new();
        let mut child = registry.first_child(parent).unwrap();
        while let Some(node) = child {
            assert!(
                logical.len() < expected.len(),
                "duplicate or cyclic sibling chain"
            );
            assert_eq!(registry.parent(node).unwrap(), Some(parent));
            logical.push(node);
            child = registry.next_sibling(node).unwrap();
        }
        assert_eq!(logical, expected);
        let native: Vec<_> = expected
            .iter()
            .map(|&n| registry.native(n).unwrap())
            .collect();
        assert_eq!(
            self.backend.children(registry.native(parent).unwrap()),
            native
        );
    }
}

pub fn registrations(backend: &DocumentDom, node: NodeId) -> Vec<Listener> {
    let index = backend.index_of(node);
    let document = backend.document();
    let store = document.store();
    store
        .columns()
        .listeners
        .get(store.key_of(index))
        .map(|listeners| listeners.iter().copied().collect())
        .unwrap_or_default()
}

pub fn emit_capture(
    backend: &DocumentDom,
    root: NodeId,
    kind: EventKind,
    payload: &Payload,
    target: NodeId,
) -> (DefaultAction, Propagation) {
    let control = EventControl::new();
    let mut sink = DiscardCommands;
    for listener in registrations(backend, root) {
        if listener.kind != kind || !listener.options.capture {
            continue;
        }
        if control.propagation() == Propagation::StopImmediate {
            break;
        }
        let Some(handler) = backend.handler(listener.id) else {
            continue;
        };
        let mut event = EventCx::new(
            kind,
            target,
            root,
            Phase::Capture,
            Modifiers::NONE,
            Timestamp::ORIGIN,
            payload,
            &control,
            &mut sink,
        );
        handler(&mut event);
    }
    (control.default_action(), control.propagation())
}

pub fn device_rect(x: f32, y: f32, width: f32, height: f32) -> Rect<DevicePx, Device> {
    Rect::new(
        Point::new(DevicePx(x), DevicePx(y)),
        Size::new(DevicePx(width), DevicePx(height)),
    )
}

#[test]
fn cross_api_rejects_fabricated_foreign_stale_and_disposed_handles() {
    let mut fx = BridgeFixture::new(70, 100);
    fx.script(
        r#"
        globalThis.live = __zgui.createElement('box');
        globalThis.victim = __zgui.createElement('box');
        globalThis.combo = __zgui.createElement('field');
        __zgui.insertNode(root, live, null);
        __zgui.insertNode(root, victim, null);
        __zgui.insertNode(root, combo, null);
        globalThis.opts = (exclude = null) => ({
            layer: 'modal', dismissOnOutsidePress: true, dismissOnEscape: true, exclude, leaving: false
        });
        globalThis.lease = __zgui.registerDismissLayer(live, () => {}, opts());
        globalThis.checkBad = (label, handle, expectError) => {
            const calls = [
                ['isAnimating', () => __zgui.isAnimating(handle)],
                ['trapFocus', () => __zgui.trapFocus(handle, true, true, true)],
                ['lockScroll', () => __zgui.lockScroll(handle)],
                ['observeBorder', () => __zgui.observeGeometry(handle, 'borderSize', () => {})],
                ['observeViewport', () => __zgui.observeGeometry(handle, 'viewport', () => {})],
                ['getWindowRect', () => __zgui.getWindowRect(handle)],
                ['getLayoutMetrics', () => __zgui.getLayoutMetrics(handle)],
                ['getTextContent', () => __zgui.getTextContent(handle)],
                ['precedesL', () => __zgui.precedes(handle, root)],
                ['precedesR', () => __zgui.precedes(root, handle)],
                ['sortSingle', () => __zgui.sortNodesInTreeOrder([handle])],
                ['sortBatch', () => __zgui.sortNodesInTreeOrder([root, handle])],
                ['nearestScroll', () => __zgui.findNearestScrollAncestor(handle)],
                ['placementScroller', () => __zgui.getSectionPlacement(handle, root)],
                ['placementSection', () => __zgui.getSectionPlacement(root, handle)],
                ['focus', () => __zgui.focus(handle)],
                ['focusReveal', () => __zgui.focus(handle, true)],
                ['scrollTo', () => __zgui.scrollTo(handle, 0, 0, 'instant')],
                ['dismissOwner', () => __zgui.registerDismissLayer(handle, () => {}, opts())],
                ['dismissExclude', () => __zgui.registerDismissLayer(live, () => {}, opts(handle))],
                ['dismissUpdate', () => lease.update(opts(handle))],
                ['ariaOwns', () => __zgui.setProperty(live, 'ariaOwns', [handle])],
                ['ariaPopupFor', () => __zgui.setProperty(live, 'ariaPopupFor', handle)],
                ['ariaActiveDescendant', () => __zgui.setProperty(combo, 'ariaActiveDescendant', handle)],
            ];
            for (const [api, fn] of calls) {
                let ok = false;
                try { fn(); } catch (err) { ok = expectError(api, err); }
                if (!ok) throw Error(`${label}/${api} was not rejected`);
            }
        };
        'seeded'
        "#,
    );

    let session_foreign = UiBridge::new(
        NodeRegistry::new(fx.dom.clone(), fx.root, 99, 1, 100),
        HostHandle::new(StubHost::default()),
        HostPort::queued(),
    );
    let gen_foreign = UiBridge::new(
        NodeRegistry::new(fx.dom.clone(), fx.root, 70, 2, 100),
        HostHandle::new(StubHost::default()),
        HostPort::queued(),
    );
    fx.engine
        .with_context(|ctx| {
            let session = session_foreign.root(ctx)?;
            let generation = gen_foreign.root(ctx)?;
            set_global(ctx, "foreignSession", session.into())?;
            set_global(ctx, "foreignGeneration", generation.into())
        })
        .unwrap();

    // 1. Fabricated, non-node, foreign-session, and foreign-generation handles -> TypeError.
    fx.script(
        r#"
        const forged = Object.assign(Object.create(Object.getPrototypeOf(victim)), victim);
        for (const [label, h] of [['forged', forged], ['plainObj', {}], ['foreignSession', foreignSession], ['foreignGeneration', foreignGeneration]]) {
            checkBad(label, h, (_, err) => err instanceof TypeError);
        }
        __zgui.removeNode(root, victim);
        'checked-foreign'
        "#,
    );
    session_foreign.dispose();
    gen_foreign.dispose();
    fx.backend.end_frame();

    // 2. Stale (retired) handle -> TypeError across all APIs.
    fx.script("checkBad('stale', victim, (_, err) => err instanceof TypeError); 'checked-stale'");
    assert_eq!(fx.bridge.focus_trap_count(), 0);
    assert_eq!(fx.bridge.scroll_lock_count(), 0);
    assert_eq!(fx.backend.observation_count(), 0);
    assert_eq!(fx.bridge.callback_count(), 1); // only `lease` on `live`

    // 3. Disposed bridge rejects queries (TypeError) and registrations (ReferenceError).
    fx.bridge.dispose();
    fx.engine
        .evaluate_script(
            r#"
            for (const fn of [
                () => __zgui.isAnimating(root),
                () => __zgui.getWindowRect(root),
                () => __zgui.getLayoutMetrics(root),
                () => __zgui.getTextContent(root),
                () => __zgui.sortNodesInTreeOrder([root]),
                () => __zgui.findNearestScrollAncestor(root),
                () => __zgui.getSectionPlacement(root, root),
            ]) {
                let ok = false;
                try { fn(); } catch (err) { ok = err instanceof TypeError; }
                if (!ok) throw Error('disposed query accepted');
            }
            for (const fn of [
                () => __zgui.trapFocus(root, true, true, true),
                () => __zgui.lockScroll(root),
            ]) {
                let ok = false;
                try { fn(); } catch (err) { ok = err instanceof ReferenceError; }
                if (!ok) throw Error('disposed registration accepted');
            }
            'checked-disposed'
            "#,
        )
        .unwrap();
}
