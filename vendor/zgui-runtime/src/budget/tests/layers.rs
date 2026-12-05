//! What the layer budget frees, over a real content cache.

use zgui_atlas::AtlasLimits;
use zgui_paint::content::vectors::{Drawing, LayerAnswer, LayerRequest, outlines};
use zgui_paint::emit::vector::ShapePaint;
use zgui_paint::walk::replay::hold::ResourceOwner as _;
use zgui_paint::{ContentCache, Painter};
use zgui_scene::kurbo::{Affine, BezPath};
use zgui_scene::{Scene, VectorId};

use crate::budget::caches::VectorLayersBudget;
use crate::budget::manager::{Budgeted, Tracked};
use crate::budget::tests::at;

/// A drawing of one 32 unit square of its own, fitted at one.
fn drawing() -> Drawing {
    let square = BezPath::from_svg("M0 0 L32 0 L32 32 L0 32 Z").expect("a square");
    Drawing::fitted(outlines(&[square], Affine::IDENTITY), Affine::IDENTITY)
}

/// Rasterises `drawing` for `owner` in a frame of its own, and answers the tile's key.
fn layer(content: &mut ContentCache, owner: u32, drawing: &Drawing) -> zgui_atlas::AtlasKey {
    content.begin_frame();
    let answer = content.layer(LayerRequest {
        owner: VectorId(owner),
        revision: u64::from(owner),
        drawing,
        paint: ShapePaint {
            fill: zgui_color::Color::BLACK,
            stroke: None,
            stroke_width: 1.0,
            stroke_cap: zgui_scene::kurbo::Cap::Butt,
            stroke_join: zgui_scene::kurbo::Join::Miter,
        },
        spatial: Some(zgui_geom::Affine2::IDENTITY),
    });
    content.end_frame();
    match answer {
        LayerAnswer::Sprite { key, .. } => key,
        other => panic!("expected a layer, got {other:?}"),
    }
}

#[test]
fn the_layer_budget_evicts_unheld_layers_oldest_first() {
    let mut content = ContentCache::new(AtlasLimits::default());
    let drawings = [drawing(), drawing(), drawing()];
    let keys: Vec<_> = drawings
        .iter()
        .enumerate()
        .map(|(owner, drawing)| layer(&mut content, owner as u32, drawing))
        .collect();
    let one = 32 * 32 * 4;
    assert_eq!(content.layer_bytes(), 3 * one);
    // The oldest is held, as a record drawing it would hold it.
    content.tile_owner().retain(keys[0]);
    content.begin_frame();

    let mut painter = Painter::new();
    let mut scene = Scene::new();
    let mut tracked = Tracked::default();
    let mut budget =
        VectorLayersBudget::new(&mut painter, &mut scene, &mut content, one, &mut tracked);
    assert_eq!(budget.report().resident, 3 * one);
    assert_eq!(budget.report().pinned, 0, "this frame drew none of them");
    assert_eq!(budget.evict(one, at(1)), one);
    assert!(
        !content.atlas().contains(keys[1]),
        "the oldest unheld layer goes first"
    );
    assert!(content.atlas().contains(keys[2]));
    let mut budget =
        VectorLayersBudget::new(&mut painter, &mut scene, &mut content, one, &mut tracked);
    assert_eq!(budget.evict(u64::MAX, at(1)), one);
    assert!(content.atlas().contains(keys[0]), "a held layer stays");
    assert!(!content.atlas().contains(keys[2]));
    assert_eq!(content.layer_bytes(), one);
}

#[test]
fn standalone_mipmapped_vector_layer_preserves_level0_atlas_partition() {
    use std::sync::Arc;
    use zgui_dom::host::ReplacedId;
    use zgui_geom::Size;
    use zgui_paint::walk::ReplacedContent as _;

    let mut content = ContentCache::new(AtlasLimits::default());
    // 1200x100 exceeds SHARED_SIDE (1024), so VectorLayerCache generates mipmaps and uploads via
    // `insert_standalone`. `layer_bytes()` includes mip levels (~1.33x level 0), while
    // `Atlas::resident_bytes()` and `AtlasReport::referenced_bytes` count level 0 only.
    let wide = BezPath::from_svg("M0 0 L1200 0 L1200 100 L0 100 Z").expect("wide rect");
    let drawing = Drawing::fitted(outlines(&[wide], Affine::IDENTITY), Affine::IDENTITY);
    let layer_key = layer(&mut content, 1, &drawing);
    content.tile_owner().retain(layer_key);

    let level0_layer = 1200 * 100 * 4u64;
    assert_eq!(content.layer_level0_bytes(), level0_layer);
    assert_eq!(content.layer_level0_held_bytes(), level0_layer);
    assert_eq!(
        content.resident_bytes(),
        level0_layer,
        "Atlas::resident_bytes counts level 0 only for standalone textures"
    );
    assert!(
        content.layer_bytes() > content.resident_bytes(),
        "mip-inclusive layer_bytes() exceeds level-0 Atlas::resident_bytes()"
    );

    // Also upload and reference a small image tile (2x2 RGBA8 = 16 bytes) in the same atlas.
    let doc = zgui_dom::Document::new();
    let img_node = doc
        .edit(&zgui_dom::EverythingMatters, |e| {
            e.create_element(zgui_interned::ElementName::new("image"))
        })
        .expect("image node");
    let img_id = ReplacedId::new(doc.store().key_of(img_node));
    let img_bytes = 2 * 2 * 4u64;
    content
        .set_image_shared(img_id, 42, Size::new(2, 2), Arc::new(vec![255u8; 16]))
        .expect("image attaches");
    let layout = zgui_layout::tree::store::LayoutStore::new(doc.store().document());
    let paragraphs = zgui_layout::Paragraphs::new(zgui_testkit_scene::MonoShaper::new());
    let raster = zgui_testkit_scene::MonoRaster::new();
    let mut named = Vec::new();
    {
        let frame = content.frame(&layout, &paragraphs, &raster);
        assert!(frame.source(img_id).is_some(), "image resolves into atlas");
        frame.take_named(&mut named);
    }
    assert_eq!(named.len(), 1);
    content.tile_owner().retain(named[0]);

    let atlas_report = content.report();
    assert!(
        content.layer_held_bytes() > atlas_report.referenced_bytes,
        "mip-inclusive layer_held_bytes() exceeds level-0 AtlasReport::referenced_bytes"
    );
    let total_logical = content.resident_bytes();
    let shared_page_bytes = total_logical - level0_layer;
    assert!(shared_page_bytes >= img_bytes);
    let layer_l0 = content.layer_level0_bytes();
    let glyph_and_image_resident = total_logical.saturating_sub(layer_l0);
    let glyph_and_image_pinned = atlas_report
        .referenced_bytes
        .saturating_sub(content.layer_level0_held_bytes())
        .min(glyph_and_image_resident);

    assert_eq!(glyph_and_image_resident, shared_page_bytes);
    assert_eq!(glyph_and_image_pinned, img_bytes);
    assert_eq!(glyph_and_image_resident + layer_l0, total_logical);

    let mut tracked = Tracked::default();
    let glyph_budget = crate::budget::caches::GlyphAtlasBudget::new(&mut content, &mut tracked);
    let report = glyph_budget.report();
    assert_eq!(report.resident, shared_page_bytes);
    assert_eq!(report.pinned, img_bytes);
}
