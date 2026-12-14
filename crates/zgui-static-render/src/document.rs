use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use zgui_bits::DamageSet;
use zgui_dom::{
    Document, Edit, EverythingMatters, NodeIndex, NodeKey,
    host::replaced::{IntrinsicTable, ReplacedId, ReplacedMux},
    mutate::edit::style::InlineStyle,
};
use zgui_edit::{EditText, document::Projection};
use zgui_geom::{CssPx, Device, DevicePx, Matrix4, Point, Size};
use zgui_interned::{AttrName, ClassName, ElementName};
use zgui_layout::{
    DeviceStyle, HitIndex, LayoutStore, LayoutTree, Paragraphs, boxtree,
    fragment::{
        build::Tables,
        diff::{self, DiffScratch, DocumentMarks},
        hit::element_of,
    },
    scroll_region::ScrollOffsets,
};
use zgui_scene::{Anchoring, Placements, PropertyOwner, Scene, SpatialNode, TextPaint};
use zgui_style::{AnimationTime, SheetOrigin, SheetSource, StyleEngine, Viewport};
use zgui_text_parley::Shaper;
use zgui_vocab::{PropKey, PropValue, Role, Semantics, UiState, prop::drawing};

use crate::{
    resources::{Images, Resources},
    selection::SelectionIndex,
    wire::{
        ColorScheme, Extent, Fault, LayoutMetricsDto, MissingAsset, Nodes, Prepare, Result,
        StaticNode, Tag, TextAa,
    },
};

pub(crate) struct Frame {
    pub document: Document,
    pub layout: LayoutStore,
    pub scene: Scene,
    pub vectors: zgui_paint::VectorCache,
    pub placements: Placements,
    pub text: Paragraphs<Shaper>,
    pub scale: f32,
    pub viewport: Extent,
    pub scheme: ColorScheme,
    pub text_aa: TextAa,
    pub surface: Size<DevicePx, Device>,
    pub root_key: String,
    pub keys: BTreeMap<String, NodeKey>,
    owners: HashMap<NodeKey, String>,
    pub(super) hit: HitIndex,
    pub(super) selection: OnceCell<SelectionIndex>,
    under_secure: HashSet<NodeKey>,
    related_secure: HashSet<NodeKey>,
    pub secure_keys: Vec<String>,
    pub image_nodes: Vec<(NodeKey, String)>,
}

impl Frame {
    pub fn build(
        spec: &Prepare,
        resources: &Resources,
        images: &Images,
        viewport: Extent,
        patch: &[(String, String)],
        scale: f32,
        frame_time: crate::FrameTime,
    ) -> Result<Self> {
        viewport.validate(scale)?;
        let css_width = viewport.width as f32;
        let css_height = viewport.height as f32;
        let surface = Size::new(DevicePx(css_width * scale), DevicePx(css_height * scale));
        let scheme = match spec.color_scheme {
            ColorScheme::Light => zgui_style::ColorScheme::Light,
            ColorScheme::Dark => zgui_style::ColorScheme::Dark,
        };
        let style_viewport = Viewport::new(CssPx(css_width), CssPx(css_height))
            .at_scale(scale)
            .in_scheme(scheme);
        let mut document = Document::new();
        // Construct StyleEngine before lowering inline declarations so `zgui_css::enable_css_features()`
        // has already enabled pref-gated properties (e.g. `user-select`) on the first cold `prepare`.
        let mut engine = StyleEngine::new(&document, resources.fonts.clone(), style_viewport);
        let intrinsics = IntrinsicTable::new();
        document
            .install_replaced_content(Arc::new(ReplacedMux::new(vec![Arc::clone(&intrinsics)])));
        let mut records = Vec::new();
        let mut seen = HashSet::new();
        document
            .edit(&EverythingMatters, |edit| {
                let root = edit.create_element(ElementName::new("root"));
                edit.insert_before(document.document_index(), root, None);
                let mut pending = vec![(root, &spec.root, false)];
                while let Some((parent, node, ancestor_secure)) = pending.pop() {
                    if !seen.insert(node.key.as_str()) {
                        return Err(Fault::invalid(format!("duplicate node key {:?}", node.key)));
                    }
                    let index =
                        lower(edit, parent, node, if parent == root { patch } else { &[] })?;
                    let secure = marked_secure(node)
                        || node.attrs.get("role").is_some_and(|role| {
                            matches!(role.as_str(), "passwordInput" | "password-input")
                        });
                    let under = ancestor_secure || secure;
                    records.push((node, index, secure, under));
                    pending.extend(
                        node.children
                            .iter()
                            .rev()
                            .map(|child| (index, child, under)),
                    );
                }
                Ok(())
            })
            .map_err(|_| Fault::invalid("document transaction was poisoned"))??;
        let store = document.store();
        let mut keys = BTreeMap::new();
        let mut owners = HashMap::with_capacity(records.len());
        let mut secure_keys = Vec::new();
        let mut under_secure = HashSet::new();
        let mut related_secure = HashSet::new();
        let mut image_nodes = Vec::new();
        for (node, index, secure, under) in records {
            let key = store.key_of(index);
            keys.insert(node.key.clone(), key);
            owners.insert(key, node.key.clone());
            if under {
                under_secure.insert(key);
                related_secure.insert(key);
            }
            if secure {
                secure_keys.push(node.key.clone());
                let mut parent = store.core(index).parent();
                while let Some(index) = parent {
                    related_secure.insert(store.key_of(index));
                    parent = store.core(index).parent();
                }
            }
            if node.tag == Tag::Image {
                if let Some(src) = node.src.as_ref().or_else(|| node.attrs.get("src")) {
                    let intrinsic = images
                        .get(src)
                        .and_then(|entry| entry.as_ref().ok())
                        .map(|image| image.data.intrinsic())
                        .unwrap_or_default();
                    intrinsics.set(ReplacedId::new(key), intrinsic);
                    image_nodes.push((key, src.clone()));
                } else {
                    image_nodes.push((key, String::new()));
                }
            }
        }
        secure_keys.sort_unstable();

        for css in &spec.stylesheets {
            zgui_static_core::audit_stylesheet_image_urls(css).map_err(Fault::denied)?;
            let (_, reports) =
                engine.add_sheet(&document, SheetOrigin::Author, SheetSource::Text(css));
            for report in reports.iter() {
                tracing::warn!("{}", report.message);
            }
        }
        let mut text = Paragraphs::new(Shaper::new(Arc::clone(&resources.fonts)));
        engine.animation_tick(&document, AnimationTime(0.0));
        engine.restyle(&mut document, None);
        apply_brushes(&mut text, &engine);
        // Start the cascade at zero above so a direct seek doesn't shift animation delays.
        let tick = engine.animation_tick(&document, AnimationTime(frame_time.seconds));
        if !tick.elements.is_empty() {
            for animation in &tick.elements {
                engine.mark_animation_restyle(&document, animation.index);
            }
            engine.restyle(&mut document, None);
            apply_brushes(&mut text, &engine);
        }
        let mut layout = LayoutStore::new(document.store().document());
        let mut scene = Scene::new();
        scene.set_frame_clock(zgui_scene::FrameClock {
            scale,
            seconds: frame_time.seconds as f32,
            delta: frame_time.delta as f32,
        });
        // Give even upright and fixed boxes a movable document space without changing the device
        // viewport slot (which the GPU and clip tables intentionally treat as identity).
        let viewport_space = scene.spatial.viewport();
        let document_matrix = scene
            .spatial
            .resolve(scene.spatial.document())
            .unwrap_or(Matrix4::IDENTITY);
        scene.spatial.establish(
            PropertyOwner::DOCUMENT,
            SpatialNode {
                parent: Some(viewport_space),
                local: document_matrix,
                anchoring: Anchoring::Scrolling,
            },
        );
        let mut hit = HitIndex::new();
        if let Some(root) = boxtree::build(&mut layout, &document) {
            let device = DeviceStyle {
                scale,
                ..DeviceStyle::default()
            };
            LayoutTree::new(&mut layout, &mut text, device)
                .relayout_root(zgui_layout::tree::viewport_of(surface));
            let mut tables = Tables {
                clips: &mut scene.clips,
                spatial: &mut scene.spatial,
                drawn: &Placements::EMPTY,
                device,
                scroll: &ScrollOffsets::new(),
                placements: &[],
                transform_overrides: &[],
            };
            diff::rebuild_in(
                &mut DiffScratch::default(),
                &mut layout,
                &mut hit,
                &mut tables,
                &mut DocumentMarks::for_document(&mut document),
                root,
                &mut DamageSet::new(),
            );
            // Clear frame-scoped synthesised anonymous-style thread-locals on persistent daemons.
            layout.recycle();
        }
        let placements = Placements::of(&scene.spatial);
        scene.text_paints = text.paints_mut().clone();
        Ok(Self {
            document,
            layout,
            scene,
            vectors: zgui_paint::VectorCache::new(),
            placements,
            text,
            scale,
            viewport,
            scheme: spec.color_scheme,
            text_aa: spec.text_aa,
            surface,
            root_key: spec.root.key.clone(),
            keys,
            owners,
            hit,
            selection: OnceCell::new(),
            under_secure,
            related_secure,
            secure_keys,
            image_nodes,
        })
    }

    pub fn logical_size(&self) -> (f64, f64) {
        if let Some(&node) = self.keys.get(&self.root_key)
            && let Some(metric) = self.metrics(node)
        {
            let scale = f64::from(self.scale);
            let width = f64::from(metric.border_box.size.width.0) / scale;
            let height = f64::from(metric.border_box.size.height.0) / scale;
            if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
                return (width, height);
            }
        }
        (self.viewport.width, self.viewport.height)
    }

    pub fn content_surface(&self) -> Size<DevicePx, Device> {
        let mut width = self.surface.width.0;
        let mut height = self.surface.height.0;
        if let Some(&node) = self.keys.get(&self.root_key)
            && let Some(metric) = self.metrics(node)
        {
            let right = metric.border_box.right().0;
            let bottom = metric.border_box.bottom().0;
            if right.is_finite() {
                width = width.max(right);
            }
            if bottom.is_finite() {
                height = height.max(bottom);
            }
        }
        Size::new(DevicePx(width), DevicePx(height))
    }

    pub fn nodes(&self) -> Nodes {
        self.keys
            .iter()
            .filter_map(|(key, &node)| {
                self.metrics(node).map(|metric| {
                    (
                        key.clone(),
                        LayoutMetricsDto::from_device(metric, f64::from(self.scale)),
                    )
                })
            })
            .collect()
    }

    pub fn metrics(&self, node: NodeKey) -> Option<zgui_vocab::LayoutMetrics> {
        zgui_layout::metrics::for_node(
            &self.document,
            &self.layout,
            &self.placements,
            node,
            self.scale,
        )
    }

    pub fn missing_assets<'a>(&'a self, images: &'a Images) -> Vec<MissingAsset<'a>> {
        self.image_nodes
            .iter()
            .filter_map(|(node, src)| {
                let reason = match images.get(src) {
                    Some(Err(reason)) => reason.as_str(),
                    None => "image has no source",
                    Some(Ok(_)) => return None,
                };
                Some(MissingAsset {
                    key: self.owners.get(node)?.as_str(),
                    src: src.as_str(),
                    reason,
                })
            })
            .collect()
    }

    pub fn hit(&self, x: f64, y: f64) -> Result<Vec<&str>> {
        let point = self.device_point(x, y).ok_or_else(|| {
            Fault::invalid("hit coordinates must be finite device-representable numbers")
        })?;
        if point.x.0 < 0.0 || point.y.0 < 0.0 {
            return Ok(Vec::new());
        }
        // Do not clip against `self.surface`: `fit-content` documents routinely grow past the
        // initial viewport extent, and `HitIndex` already tests exact laid-out fragment geometry.
        let store = self.document.store();
        for fragment in self.hit.hit(point, &self.scene.clips, &self.scene.spatial) {
            let Some(node) = element_of(&self.layout, fragment) else {
                continue;
            };
            if store.is_effectively_inert(node) {
                continue;
            }
            if let Some(frag) = self.layout.fragment(fragment)
                && matches!(frag.kind, zgui_layout::FragmentKind::Scrollbar { .. })
                && self.layout.scrollbar_mode(frag.box_) == zgui_layout::ScrollbarMode::Overlay
            {
                continue;
            }
            let mut chain = Vec::new();
            self.ancestors(node, |key| {
                if let Some(name) = self.owners.get(&key) {
                    chain.push(name.as_str());
                }
                false
            });
            if !chain.is_empty() {
                chain.reverse();
                return Ok(chain);
            }
        }
        Ok(Vec::new())
    }

    pub(super) fn device_point(&self, x: f64, y: f64) -> Option<Point<DevicePx, Device>> {
        let scale = f64::from(self.scale);
        let (x, y) = ((x * scale) as f32, (y * scale) as f32);
        (x.is_finite() && y.is_finite()).then_some(Point::new(DevicePx(x), DevicePx(y)))
    }

    pub(super) fn ancestors(&self, node: NodeKey, mut visit: impl FnMut(NodeKey) -> bool) -> bool {
        let store = self.document.store();
        let mut cursor = store.index_of(node);
        while let Some(index) = cursor {
            if visit(store.key_of(index)) {
                return true;
            }
            cursor = store.core(index).parent();
        }
        false
    }

    pub fn secure_target(&self, node: NodeKey) -> bool {
        self.related_secure.contains(&node)
    }

    pub(super) fn secure_branch(&self, node: NodeKey) -> bool {
        self.under_secure.contains(&node)
    }

    pub fn secure_fragment(&self, fragment: &zgui_layout::Fragment) -> bool {
        !self.under_secure.is_empty()
            && element_of(&self.layout, fragment.key)
                .is_some_and(|node| self.ancestors(node, |key| self.under_secure.contains(&key)))
    }
}

fn apply_brushes(text: &mut Paragraphs<Shaper>, engine: &StyleEngine) {
    // On a cold layout there are no standing glyphs to recolour. The cascade supplies distinct
    // keys for own text, ::before and ::after; a per-node slot would merge those runs.
    let table = text.paints_mut();
    for update in engine.text_paint_updates() {
        let key = update.paint.key.addr() as u64;
        let color = TextPaint::new(update.paint.color);
        let slot = table.slot_for(key, || color);
        table.set(slot, color);
    }
}

fn lower(
    edit: &mut Edit<'_>,
    parent: NodeIndex,
    node: &StaticNode,
    patch: &[(String, String)],
) -> Result<NodeIndex> {
    let name = ElementName::new(node.tag.name());
    let index = if node.tag == Tag::Image {
        edit.create_replaced_element(name)
    } else {
        edit.create_element(name)
    };
    edit.insert_before(parent, index, None);
    for (name, value) in &node.attrs {
        if !matches!(name.as_str(), "class" | "style" | "secure") {
            attribute(edit, index, name, value);
        }
    }
    let classes: Vec<_> = node
        .attrs
        .get("class")
        .into_iter()
        .map(String::as_str)
        .chain(node.classes.iter().map(String::as_str))
        .flat_map(str::split_ascii_whitespace)
        .map(ClassName::new)
        .collect();
    if !classes.is_empty() {
        edit.set_classes(index, &classes);
    }
    let inline = node.attrs.get("style").map(|css| InlineStyle::Text(css));
    let declarations = node
        .style
        .iter()
        .chain(patch)
        .map(|(key, val)| InlineStyle::Declaration(key, val, false));
    edit.replace_inline_style(index, inline.into_iter().chain(declarations))
        .map_err(|error| Fault::invalid(format!("node {:?}: {error}", node.key)))?;
    if let Some(src) = &node.src {
        attribute(edit, index, "src", src);
    }
    if marked_secure(node) {
        attribute(edit, index, "secure", "");
    }
    if node.attrs.contains_key("inert") {
        edit.set_state(index, UiState::INERT, true);
    }
    if node.attrs.contains_key("disabled") {
        edit.set_state(index, UiState::DISABLED, true);
    }
    if let Some(read_only) = node.read_only {
        edit.set_state(index, UiState::READ_ONLY, read_only);
    }
    if let Some(placeholder) = &node.placeholder {
        attribute(edit, index, "placeholder", placeholder);
    }
    let role = node
        .attrs
        .get("role")
        .filter(|role| matches!(role.as_str(), "passwordInput" | "password-input"));
    if node.placeholder.is_some() || role.is_some() {
        let mut semantics = Semantics::default();
        if role.is_some() {
            semantics.role = Role::PasswordInput;
        }
        semantics.placeholder = node.placeholder.as_deref().map(Into::into);
        edit.set_semantics(index, Some(semantics));
    }
    if node.tag == Tag::Vector {
        if let Some(svg) = &node.svg {
            zgui_static_core::validate_drawing(svg)
                .map_err(|error| Fault::invalid(error.to_string()))?;
        }
        for (prop, value) in [
            (drawing::DOCUMENT, node.svg.as_deref()),
            (drawing::PATHS, node.d.as_deref()),
            (drawing::VIEW_BOX, node.view_box.as_deref()),
        ] {
            if let Some(value) = value {
                edit.set_property(index, PropKey::new(prop), Some(PropValue::from(value)));
            }
        }
    }
    if matches!(node.tag, Tag::Field | Tag::Editor) {
        let text = node
            .value
            .as_deref()
            .or(node.text.as_deref())
            .unwrap_or_default();
        if !text.is_empty() {
            let masked = node.tag == Tag::Field && marked_secure(node);
            let text = EditText::of(text);
            let projection = Projection::adopt(index, Vec::new(), masked);
            for paragraph in 0..text.paragraphs().len() {
                if let Some(text) = projection.content(&text, paragraph) {
                    append_text(edit, index, &text);
                }
            }
        }
    } else if let Some(text) = &node.text {
        append_text(edit, index, text);
    }
    Ok(index)
}

fn append_text(edit: &mut Edit<'_>, index: NodeIndex, text: &str) {
    if !text.is_empty() {
        let child = edit.create_text(text);
        edit.insert_before(index, child, None);
    }
}

fn attribute(edit: &mut Edit<'_>, index: NodeIndex, name: &str, value: &str) {
    edit.set_attribute(index, AttrName::new(name), Some(value.into()));
}

fn marked_secure(node: &StaticNode) -> bool {
    node.secure == Some(true)
        || node
            .attrs
            .keys()
            .any(|name| name.eq_ignore_ascii_case("secure"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::ResourceConfig;

    #[test]
    fn frame_build_releases_synthesised_style_cache() {
        let resources = Resources::load(
            serde_json::from_str::<ResourceConfig>(r#"{"fontMode":"hermetic"}"#)
                .expect("default config"),
        )
        .expect("load shipped resources");
        let spec: Prepare = serde_json::from_value(serde_json::json!({
            "logicalKey": "leak-check",
            "viewport": { "width": 320.0, "height": 120.0 },
            "root": {
                "key": "root",
                "tag": "column",
                "style": [["color", "#223344"], ["font-size", "16px"]],
                "text": "synthesised anonymous text run"
            }
        }))
        .expect("parse prepare spec");
        let images = Images::new();
        let frame = Frame::build(
            &spec,
            &resources,
            &images,
            spec.viewport,
            &[],
            1.0,
            crate::FrameTime::default(),
        )
        .expect("build static frame");
        let root_key = frame.keys["root"];
        let root_index = frame
            .document
            .store()
            .index_of(root_key)
            .expect("root live");
        let parent_style = frame
            .document
            .node(root_index)
            .borrow_style_data()
            .expect("root styled")
            .styles
            .primary()
            .clone();
        drop(frame);
        assert!(
            parent_style.is_unique(),
            "Frame::build must clear zgui-layout's thread-local synthesised style cache"
        );
    }
}
