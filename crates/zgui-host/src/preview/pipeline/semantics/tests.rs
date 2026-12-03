use super::*;
use zgui::{
    reactive::{RwSignal, prelude::{Get, Set}},
    runtime::App,
    view::{A11yBinding, AnyView, IntoView, NodeRef, ShowProps, View},
    vocab::{A11y, Role},
};
use zgui_a11y::{A11yBuilder, World, to_a11y};
use zgui_dom::{Document, EverythingMatters, NodeIndex, NodeKey};
use zgui_layout::tree::store::LayoutStore;
use zgui_platform_headless::Harness;

struct Provider {
    document: Document,
    layout: LayoutStore,
    builder: A11yBuilder,
    root: NodeIndex,
}

impl Provider {
    fn new() -> Self { Self::with_id(0) }
    fn with_id(id: u16) -> Self {
        let document = Document::with_id(zgui_dom::DocumentId::new(id).unwrap());
        let root = document.edit(&EverythingMatters, |edit| {
            let root = edit.create_element("root".into());
            edit.insert_before(document.document_index(), root, None);
            root
        }).unwrap();
        let layout = LayoutStore::new(document.store().document());
        Self { document, layout, builder: A11yBuilder::new(), root }
    }
    fn button(&self, parent: NodeIndex, name: &str) -> (NodeIndex, NodeIndex) {
        self.document.edit(&EverythingMatters, |edit| {
            let button = edit.create_element("control".into());
            edit.insert_before(parent, button, None);
            edit.set_semantics(button, Some(A11y::new(Role::Button).into()));
            let text = edit.create_text(name);
            edit.insert_before(button, text, None);
            (button, text)
        }).unwrap()
    }
    fn id(&self, node: NodeIndex) -> LocalNodeId { to_a11y(self.document.store().key_of(node)) }
    fn update(&mut self, focus: Option<NodeKey>) -> TreeUpdate {
        self.builder.collect(&mut self.document);
        let world = World { document: &self.document, layout: &self.layout, placements: &zgui::scene::Placements::EMPTY, scale: 1.0, focus, scroll: None };
        self.builder.build(&world)
    }
    fn focus_update(&self, focus: Option<NodeKey>) -> TreeUpdate {
        let world = World { document: &self.document, layout: &self.layout, placements: &zgui::scene::Placements::EMPTY, scale: 1.0, focus, scroll: None };
        self.builder.focus_update(&world)
    }
}

fn apply(model: &mut SemanticModel, updates: Vec<TreeUpdate>, host_focused: bool) {
    model.consume_updates(model.updates_consumed + updates.len() as u64, updates, host_focused).unwrap();
}

fn retained(model: &SemanticModel, id: LocalNodeId) -> Option<Node<'_>> {
    model.tree.as_ref()?.state().node_by_tree_local_id(id, TreeId::ROOT)
}

#[test]
fn deltas_focus_labels_and_root_replacement() {
    let mut p = Provider::new();
    let (branch, text) = p.button(p.root, "Before");
    let (nested, _) = p.button(branch, "Nested");
    let (stable, _) = p.button(p.root, "Stable");
    let (branch_id, nested_id, stable_id) = (p.id(branch), p.id(nested), p.id(stable));
    let (branch_key, stable_key) = (p.document.store().key_of(branch), p.document.store().key_of(stable));
    let mut model = SemanticModel::default();
    apply(&mut model, vec![p.update(Some(branch_key))], true);

    // Incremental text edit + focus-only delta + host focus toggle.
    p.document.edit(&EverythingMatters, |e| e.set_text(text, "After")).unwrap();
    let delta = p.update(Some(branch_key));
    assert!(delta.tree.is_none() && !delta.nodes.iter().any(|(id, _)| *id == stable_id));
    apply(&mut model, vec![delta, p.focus_update(Some(stable_key))], true);
    assert_eq!(retained(&model, branch_id).unwrap().label().as_deref(), Some("After"));
    assert!(retained(&model, stable_id).unwrap().is_focused());
    apply(&mut model, Vec::new(), false);
    assert!(model.snapshot().focus.is_none());

    // Subtree removal retires descendants; root replacement discards prior document tree.
    p.document.edit(&EverythingMatters, |e| e.remove(branch)).unwrap();
    apply(&mut model, vec![p.update(Some(stable_key))], true);
    assert!(retained(&model, branch_id).is_none() && retained(&model, nested_id).is_none());

    let mut next = Provider::with_id(1);
    let (new_btn, _) = next.button(next.root, "New");
    let new_id = next.id(new_btn);
    apply(&mut model, vec![next.update(None)], true);
    assert!(retained(&model, stable_id).is_none());
    assert_eq!(retained(&model, new_id).unwrap().label().as_deref(), Some("New"));
}

#[test]
fn missing_baseline_and_lost_update_fail_closed() {
    let mut p = Provider::new();
    p.button(p.root, "Kept");
    let baseline = p.update(None);
    let mut missing = SemanticModel::default();
    assert_eq!(missing.consume_updates(2, vec![baseline.clone()], true).unwrap_err().code, "E_SEMANTIC_BASELINE_LOST");
    assert!(missing.snapshot().baseline_lost && !missing.snapshot().available);
    assert_eq!(SemanticModel::default().consume_updates(1, vec![p.focus_update(None)], true).unwrap_err().code, "E_SEMANTIC_BASELINE_LOST");

    let mut model = SemanticModel::default();
    apply(&mut model, vec![baseline], true);
    assert_eq!(model.consume_updates(2, Vec::new(), true).unwrap_err().code, "E_SEMANTIC_BASELINE_LOST");
    assert!(model.snapshot().nodes.is_empty());
    p.builder.forget();
    assert!(model.consume_updates(2, vec![p.update(None)], true).is_err());
}

#[test]
fn snapshot_bounds_unicode_text_and_node_counts_without_mutating_state() {
    let mut p = Provider::new();
    p.button(p.root, &"界".repeat(MAX_FIELD_BYTES));
    for i in 0..MAX_NODES { p.button(p.root, &format!("Button {i}")); }
    let mut model = SemanticModel::default();
    apply(&mut model, vec![p.update(None)], true);
    let snap = model.snapshot();
    assert_eq!(snap.nodes.len(), MAX_NODES);
    assert!(snap.truncation.nodes && snap.truncation.text);
    assert!(snap.nodes[2].semantics.name_truncated && snap.nodes[2].semantics.name.as_ref().unwrap().len() <= MAX_FIELD_BYTES);
    let bytes: usize = snap.nodes.iter().map(|r| r.semantics.name.as_ref().map_or(0, String::len) + r.semantics.value.as_ref().map_or(0, String::len)).sum();
    assert!(bytes <= MAX_TEXT_BYTES);
    assert!(model.tree.as_ref().unwrap().state().root().children().next().unwrap().children().count() > MAX_NODES);
}

#[test]
fn live_native_mapping_and_exact_projection_guards() {
    let shown = RwSignal::new_local(true);
    let button = NodeRef::new();
    let oversized = "é".repeat(MAX_FIELD_BYTES);
    let app = App::new().with_size(400.0, 300.0)
        .with_stylesheet("root { display: block; width: 400px; height: 300px } control { display: block; width: 100px; height: 24px }")
        .with_renderer(Box::new(|_, target| {
            let mut r = zgui_testkit_scene::CaptureRenderer::new();
            zgui::render::Renderer::configure(&mut r, target);
            Ok(Box::new(r))
        }))
        .into_handler(move |cx| Box::new(zgui::elements::column()
            .child(ShowProps::builder().when(move || shown.get()).children(move || {
                AnyView::new(zgui::elements::control().node_ref(button).a11y(A11yBinding::new(Role::Button).label("Native")))
            }).build().render())
            .child(zgui::elements::control().class("long").a11y(A11yBinding::new(Role::Button).label(oversized.clone())))
            .child(zgui::elements::control().class("declared").a11y(A11yBinding::new(Role::TextInput).value("authored")))
            .into_view().build(cx))).unwrap();
    let mut harness = Harness::new(app);
    harness.settle(8);
    let surface = harness.platform().offscreens()[0].clone();
    let window = &harness.app().windows()[0];
    let native = button.get_untracked().unwrap();
    let foreign = Provider::with_id((window.document_id().get() + 1) % 4096);
    let foreign_handle = zgui_view_dom::id::to_view(foreign.document.store().key_of(foreign.root));
    assert!(window.semantic_node_id(foreign_handle).is_none());

    let mut model = SemanticModel::default();
    model.consume(&surface, window).unwrap();
    assert_eq!(model.project(window, native).unwrap().name.as_deref(), Some("Native"));
    assert!(model.project(window, foreign_handle).is_none());
    let long = model.project(window, window.nodes_with_class("long")[0]).unwrap();
    assert!(long.name_truncated && long.name.is_none());
    assert_eq!(model.project(window, window.nodes_with_class("declared")[0]).unwrap().value, None);

    // Retired + replaced handle isolation, and external a11y log drain fails closed.
    shown.set(false); harness.settle(8);
    assert!(model.project(&harness.app().windows()[0], native).is_none());
    model.consume(&surface, &harness.app().windows()[0]).unwrap();
    shown.set(true); harness.settle(8);
    let replacement = button.get_untracked().unwrap();
    assert_ne!(replacement, native);
    model.consume(&surface, &harness.app().windows()[0]).unwrap();
    assert!(model.project(&harness.app().windows()[0], native).is_none());
    assert_eq!(model.project(&harness.app().windows()[0], replacement).unwrap().name.as_deref(), Some("Native"));

    shown.set(false); harness.settle(8);
    assert!(!surface.take_a11y_log().is_empty());
    assert_eq!(model.consume(&surface, &harness.app().windows()[0]).unwrap_err().code, "E_SEMANTIC_BASELINE_LOST");
}
