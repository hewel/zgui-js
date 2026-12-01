use serde_json::json;
use zgui::runtime::Window;

use super::semantics::SemanticModel;
use crate::{
    native_snapshot::{
        CoherentLayout, RedactionMode, SnapshotBudgets, SnapshotNodeEntry, SnapshotRequest,
        SurfaceSnapshot, capture_surface,
    },
    preview::evidence::{CaptureIdentity, NodeEvidence, NodeState, TreeEvidence},
    session::SessionRegion,
};

pub struct Snapshot {
    pub tree: TreeEvidence,
    pub native_nodes: Vec<ui_bridge::registry::SnapshotNode>,
    pub metadata_revision: u64,
}

/// Only native data is read. Neither bridge getters nor application formatters run here.
pub fn snapshot(
    window: &Window,
    region: &SessionRegion,
    generation: u64,
    ordinal: u64,
    semantics: &SemanticModel,
    identity: &CaptureIdentity,
) -> Snapshot {
    let surface = capture_surface(
        Some(window),
        region,
        SnapshotRequest {
            exclude_lock_surfaces: false,
            session_locked: false,
            include_tree: true,
            include_style_and_box: false,
            redaction: RedactionMode::PreserveMaskedFieldBullets,
            budgets: SnapshotBudgets::default(),
        },
    );
    let mut metadata_budget = 128 * 1024;
    let mut semantic_budget = 128 * 1024;
    let mut metadata_truncated = false;

    let mut build_node = |entry: SnapshotNodeEntry<Option<CoherentLayout>>| -> NodeEvidence {
        let mut semantic = semantics.project(window, entry.native);
        if let Some(semantic) = &mut semantic {
            for (value, truncated) in [
                (&mut semantic.name, &mut semantic.name_truncated),
                (&mut semantic.value, &mut semantic.value_truncated),
            ] {
                if let Some(text) = value {
                    if text.len() > semantic_budget {
                        *value = None;
                        *truncated = true;
                    } else {
                        semantic_budget -= text.len();
                    }
                }
            }
        }
        let test_id = entry.test_id.as_deref().filter(|value| {
            if value.len() > metadata_budget {
                return false;
            }
            metadata_budget -= value.len();
            true
        });
        let test_id_truncated = entry.test_id.is_some() && test_id.is_none();
        metadata_truncated |= test_id_truncated;
        let layout = entry.layout;
        NodeEvidence {
            token: format!("node-{}", entry.token),
            parent: entry.parent.map(|token| format!("node-{token}")),
            surface: region.name.clone(),
            generation,
            kind: entry.kind.into(),
            ownership: "application".into(),
            text: entry.text,
            text_truncated: entry.text_truncated,
            test_id: test_id.map(str::to_owned),
            test_id_truncated,
            role: semantic.as_ref().map(|value| value.role.clone()),
            name: semantic.as_ref().and_then(|value| value.name.clone()),
            source: serde_json::Value::Null,
            value: semantic.as_ref().and_then(|value| value.value.clone()),
            name_truncated: semantic.as_ref().is_some_and(|value| value.name_truncated),
            value_truncated: semantic.as_ref().is_some_and(|value| value.value_truncated),
            state: NodeState {
                enabled: layout.as_ref().and_then(|l| l.enabled),
                visible: layout.as_ref().and_then(|l| l.visible),
                focused: entry.focused,
            },
            bounds_logical: layout.as_ref().and_then(|l| l.bounds_logical.clone()),
            bounds_device: layout.as_ref().and_then(|l| l.bounds_device.clone()),
            bounds_kind: "native-window-border-box".into(),
            scroll_metrics: layout.and_then(|l| l.scroll_metrics),
            pointer_reachability_verified: false,
            extra: serde_json::Map::new(),
        }
    };

    let (nodes, native_nodes, metadata_revision, nodes_truncated, text_truncated) = match surface {
        SurfaceSnapshot::Coherent {
            tree: Some(tree), ..
        } => {
            let nodes = tree
                .nodes
                .into_iter()
                .map(|entry| {
                    build_node(SnapshotNodeEntry {
                        native: entry.native,
                        token: entry.token,
                        parent: entry.parent,
                        kind: entry.kind,
                        test_id: entry.test_id,
                        classes: entry.classes,
                        source: entry.source,
                        role: entry.role,
                        text: entry.text,
                        text_truncated: entry.text_truncated,
                        redacted: entry.redacted,
                        focused: entry.focused,
                        layout: Some(entry.layout),
                    })
                })
                .collect();
            (
                nodes,
                tree.native_nodes,
                tree.metadata_revision,
                tree.nodes_truncated,
                tree.text_truncated,
            )
        }
        SurfaceSnapshot::Incoherent {
            tree: Some(tree), ..
        } => {
            let nodes = tree
                .nodes
                .into_iter()
                .map(|entry| {
                    build_node(SnapshotNodeEntry {
                        native: entry.native,
                        token: entry.token,
                        parent: entry.parent,
                        kind: entry.kind,
                        test_id: entry.test_id,
                        classes: entry.classes,
                        source: entry.source,
                        role: entry.role,
                        text: entry.text,
                        text_truncated: entry.text_truncated,
                        redacted: entry.redacted,
                        focused: entry.focused,
                        layout: None,
                    })
                })
                .collect();
            (
                nodes,
                tree.native_nodes,
                tree.metadata_revision,
                tree.nodes_truncated,
                tree.text_truncated,
            )
        }
        _ => (Vec::new(), Vec::new(), 0, false, false),
    };

    let mut extra = serde_json::Map::new();
    extra.insert("layoutVersion".into(), json!(ordinal));
    extra.insert("roots".into(), json!(["node-0"]));
    extra.insert(
        "truncation".into(),
        json!({
            "nodes": nodes_truncated,
            "text": text_truncated,
            "metadata": metadata_truncated,
            "maxNodes": 4096,
            "maxTextBytes": 131072,
            "maxMetadataBytes": 131072,
            "maxSemanticTextBytes": 131072,
        }),
    );
    extra.insert(
        "semanticProjection".into(),
        serde_json::to_value(semantics.snapshot()).expect("semantic snapshot serializes"),
    );
    let tree = TreeEvidence {
        schema_version: 1,
        build_id: identity.build_id.clone(),
        surface: region.name.clone(),
        generation,
        frame_ordinal: ordinal,
        metadata_revision,
        presentation_sequence: identity.presentation_sequence,
        resource_revision: identity.resource_revision,
        surface_configuration: identity.surface_configuration,
        style_revision: identity.style_revision,
        nodes,
        extra,
    };
    Snapshot {
        tree,
        native_nodes,
        metadata_revision,
    }
}
