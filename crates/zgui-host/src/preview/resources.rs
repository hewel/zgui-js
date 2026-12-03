//! Package authority and capture readiness over the production native image loader.
use serde_json::{Value, json};
use crate::package::Package;
use super::Error;

pub(crate) fn configure(app: zgui::runtime::App, package: &Package) -> zgui::runtime::App {
    app.with_application_id(package.manifest.id.as_str())
        .with_image_policy(zgui::runtime::ImagePolicy::package_only(package.image_assets()))
}

/// Pending allowances are exact current request IDs, never sources or stale generations.
/// A coherent placeholder may be captured without polling/publishing outstanding workers.
pub(crate) fn snapshot(window: &zgui::runtime::Window, allowed_pending: &[String], session: Option<&crate::session::Session>) -> Result<Value, Error> {
    snapshot_timed(window, allowed_pending, session).map(|(value, _)| value)
}

/// Same as [`snapshot`], also returning wall-clock microseconds spent inside `Session::validate_font_families`.
pub(crate) fn snapshot_timed(window: &zgui::runtime::Window, allowed_pending: &[String], session: Option<&crate::session::Session>) -> Result<(Value, u64), Error> {
    let snapshot = window.image_resources();
    if let Some(error) = snapshot.graphics_failure {
        return Err(Error::new("E_GRAPHICS_UPLOAD", 7, error));
    }
    if snapshot.truncated {
        return Err(Error::new("E_ASSET_FAILED", 6, "native active resource evidence exceeded 4096 records"));
    }
    if !snapshot.failures.is_empty() {
        return Err(Error::new("E_ASSET_FAILED", 6, snapshot.failures.join("; ")));
    }
    let mut pending = Vec::new();
    let mut resources = Vec::with_capacity(snapshot.resources.len());
    for resource in snapshot.resources {
        use zgui::runtime::ImageState;
        if resource.state == ImageState::Failed && resource.visible {
            return Err(Error::new("E_ASSET_FAILED", 6, format!("{} ({}): {}", resource.id, resource.source, resource.failure.as_deref().unwrap_or("native image failed"))));
        }
        let state = match resource.state {
            ImageState::Requested => "requested",
            ImageState::Loading => "loading",
            ImageState::Ready => "ready-for-current-demand",
            ImageState::Failed => "failed",
            ImageState::Canceled => "canceled",
        };
        if resource.visible && matches!(resource.state, ImageState::Requested | ImageState::Loading) {
            pending.push(resource.id.clone());
        }
        resources.push(json!({
            "id": resource.id, "source": resource.source, "generation": resource.generation,
            "visible": resource.visible, "requestedVariant": resource.requested_variant,
            "attachedVariant": resource.attached_variant, "state": state, "failure": resource.failure,
            "uploaded": resource.uploaded,
        }));
    }
    for (index, allowed) in allowed_pending.iter().enumerate() {
        if allowed_pending[..index].contains(allowed) || !pending.contains(allowed) {
            return Err(Error::new("E_ASSET_FAILED", 6, format!("pending allowance does not identify a unique current visible pending image: {allowed}")));
        }
    }
    let ready = pending.iter().all(|id| allowed_pending.contains(id));
    let owner = session.and_then(|session| session.mount_region(window.document_id()).map(|region| (session, region)));
    let mut font_validation_us = 0u64;
    let fonts = if let Some((session, region)) = &owner {
        let font_start = std::time::Instant::now();
        session.validate_font_families(window).map_err(|error| Error::new("E_FONT_FAMILY", 6, error.to_string()))?;
        font_validation_us = font_start.elapsed().as_micros() as u64;
        session.package().map(|package| package.manifest.fonts.iter().map(|font| {
            let registered = region.region.fonts.contains_family(&font.family);
            json!({"family":font.family,"path":font.path,"digest":package.manifest.artifact_digests[&font.path],
                "state":if registered { "ready" } else { "unregistered" }})
        }).collect::<Vec<_>>()).unwrap_or_default()
    } else { Vec::new() };
    let fonts_ready = owner.is_some() && fonts.iter().all(|font| font["state"] == "ready");
    Ok((json!({
        "requiredAssetsReady": ready && fonts_ready,
        "requiredFontsReady": fonts_ready,
        "fonts": fonts,
        "pendingIds": pending,
        "allowedPendingAssets": allowed_pending,
        "resources": resources,
        "droppedRetiredResources": snapshot.dropped,
        "declaredAssets": snapshot.declared_assets,
        "droppedDeclaredAssets": snapshot.dropped_declarations,
        "publicationPolicy": "complete-batch-launch-order-v1",
        "resourceRevision": window.image_resource_revision(),
    }), font_validation_us))
}
