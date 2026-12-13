//! Dev-only, host-owned, strictly read-only Desktop Runtime Inspector & Profiler.
//!
//! Shares the native-only bounded tree/style snapshot primitives with preview
//! inspection, pairs them with `RuntimeTelemetry`, `ResourceCounts`, and
//! `CompletedFrame` phase timings, and enforces:
//! - zero app JS getter/eval execution,
//! - mandatory redaction of secure/password fields,
//! - mandatory exclusion of `SessionLockSurface` content,
//! - explicit labeling of historical/incoherent frames,
//! - zero overhead when disabled (no `FrameProbe`, no ring buffer, no socket).

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use serde::Serialize;
use serde_json::{Value, json};
use zgui::{
    platform::{SurfaceId, WakeReason, Waker},
    runtime::{FrameProbe, Runtime, Window},
    view::{AttrName, ClassName, ElementName, NodeId, ViewHost},
    vocab::{Key, KeyEvent, KeyState, Modifiers, NamedKey, PointerAction, PointerButton, PointerEvent},
};

use crate::{
    native_snapshot::{
        self, BoxModel, CoherentLayout, DEFAULT_MAX_NODES, DEFAULT_MAX_TEXT_BYTES, FrameMeta,
        RedactionMode, SnapshotBudgets, SnapshotNodeEntry, SnapshotRequest, SurfaceSnapshot,
    },
    preview::evidence::Bounds,
    session::{CheckpointTelemetry, ResourceCounts, RuntimeTelemetry, Session, SessionRegion},
    session_host::MountRegion,
};

const MAX_RING_SAMPLES: usize = 256;
const MAX_REQUEST_LINE_BYTES: usize = 4 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
pub(crate) const PICKER_SHEET_NAME: &str = "host-dev-picker";
const PICKER_ATTR_MARKER: &str = "data-zgui-picker-overlay";

const PICKER_SHEET: &str = r#"
.zgui-picker-overlay {
    position: fixed;
    left: 0;
    top: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
    z-index: 2147483646;
}
.zgui-picker-margin {
    position: fixed;
    pointer-events: none;
    background: rgba(249, 115, 22, 0.22);
    border: 1px solid rgba(249, 115, 22, 0.7);
}
.zgui-picker-padding {
    position: fixed;
    pointer-events: none;
    background: rgba(34, 197, 94, 0.24);
    border: 1px solid rgba(34, 197, 94, 0.75);
}
.zgui-picker-content {
    position: fixed;
    pointer-events: none;
    background: rgba(59, 130, 246, 0.26);
    border: 2px solid #3b82f6;
}
.zgui-picker-hud {
    position: fixed;
    pointer-events: none;
    padding: 4px 8px;
    border-radius: 6px;
    background: rgba(15, 23, 42, 0.94);
    border: 1px solid #3b82f6;
    color: #f8fafc;
    font-family: monospace;
    font-size: 11px;
}
"#;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrameSample {
    pub surface_id: u64,
    pub ordinal: u64,
    pub outcome: String,
    pub document_revision: u64,
    pub style_revision: u64,
    pub layout_revision: Option<u64>,
    pub coherent: bool,
    pub style_us: u64,
    pub layout_us: u64,
    pub paint_us: u64,
    pub total_us: u64,
    pub boxes_us: u64,
    pub measure_us: u64,
    pub fragments_us: u64,
    pub paint_emit_us: u64,
    pub upload_us: u64,
    pub draw_us: u64,
    pub a11y_us: u64,
    pub relaid_out_passes: u32,
    pub held_layout_passes: u32,
    pub repaint_only_served: u32,
    pub repaint_only_fallback: u32,
    pub damage_px: u64,
    pub bytes_uploaded: u64,
    pub draw_calls: u32,
    pub image_demand_scans: u32,
    pub image_second_pass_scans: u32,
    pub image_demand_nodes_scanned: u32,
    pub image_decodes_kicked: u32,
    pub image_probes_kicked: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckpointSample {
    pub generation: u64,
    pub mode: &'static str,
    pub queue_depth: usize,
    pub js_entry_max_us: u64,
    pub js_heap_bytes: u64,
    pub out_of_frame_count: u64,
    pub in_frame_count: u64,
    pub out_of_frame_total_us: u64,
    pub in_frame_total_us: u64,
    pub max_step_us: u64,
    pub soft_yields: u64,
    pub tail_overflows: u64,
}

#[derive(Default)]
struct ProfilerRing {
    frames: VecDeque<FrameSample>,
    checkpoints: VecDeque<CheckpointSample>,
}

impl ProfilerRing {
    fn push_frame(&mut self, sample: FrameSample) {
        if self.frames.len() >= MAX_RING_SAMPLES {
            self.frames.pop_front();
        }
        self.frames.push_back(sample);
    }

    fn push_checkpoint(&mut self, sample: CheckpointSample) {
        if self.checkpoints.len() >= MAX_RING_SAMPLES {
            self.checkpoints.pop_front();
        }
        self.checkpoints.push_back(sample);
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PickerTarget {
    pub surface: String,
    pub token: String,
    pub kind: String,
    pub test_id: Option<String>,
    pub classes: Vec<String>,
    pub source: Option<String>,
    pub box_model: BoxModel,
}

struct PickerOverlay {
    region: MountRegion,
    tree: Option<NodeId>,
}

impl PickerOverlay {
    fn show(region: MountRegion, target: &PickerTarget) -> Self {
        let dom = &region.dom;
        let tree = dom.create_element(ElementName::new("box"));
        dom.set_classes(tree, &[ClassName::new("zgui-picker-overlay")]);
        dom.set_attribute(tree, AttrName::new(PICKER_ATTR_MARKER), Some("1"));
        dom.set_attribute(tree, AttrName::new("data-testid"), Some("zgui-picker-overlay"));

        let bb = &target.box_model.border_box;
        let m = &target.box_model.margin;
        let cb = &target.box_model.content_box;

        // Margin box
        if m.top > 0.0 || m.right > 0.0 || m.bottom > 0.0 || m.left > 0.0 {
            let margin_el = dom.create_element(ElementName::new("box"));
            dom.set_classes(margin_el, &[ClassName::new("zgui-picker-margin")]);
            dom.set_attribute(
                margin_el,
                AttrName::new("style"),
                Some(&format!(
                    "left:{:.1}px;top:{:.1}px;width:{:.1}px;height:{:.1}px;",
                    (bb.x - m.left).max(0.0),
                    (bb.y - m.top).max(0.0),
                    (bb.width + m.left + m.right).max(1.0),
                    (bb.height + m.top + m.bottom).max(1.0),
                )),
            );
            dom.insert(tree, margin_el, None);
        }

        // Padding / border box
        let pad_el = dom.create_element(ElementName::new("box"));
        dom.set_classes(pad_el, &[ClassName::new("zgui-picker-padding")]);
        dom.set_attribute(
            pad_el,
            AttrName::new("style"),
            Some(&format!(
                "left:{:.1}px;top:{:.1}px;width:{:.1}px;height:{:.1}px;",
                bb.x.max(0.0),
                bb.y.max(0.0),
                bb.width.max(1.0),
                bb.height.max(1.0),
            )),
        );
        dom.insert(tree, pad_el, None);

        // Content box
        let content_el = dom.create_element(ElementName::new("box"));
        dom.set_classes(content_el, &[ClassName::new("zgui-picker-content")]);
        dom.set_attribute(
            content_el,
            AttrName::new("style"),
            Some(&format!(
                "left:{:.1}px;top:{:.1}px;width:{:.1}px;height:{:.1}px;",
                cb.x.max(0.0),
                cb.y.max(0.0),
                cb.width.max(1.0),
                cb.height.max(1.0),
            )),
        );
        dom.insert(tree, content_el, None);

        // Concise HUD label (never reads raw text content, preventing secret leaks).
        let class_tag = if target.classes.is_empty() {
            String::new()
        } else {
            format!(".{}", target.classes.iter().take(2).cloned().collect::<Vec<_>>().join("."))
        };
        let source_tag = target
            .source
            .as_deref()
            .map(|src| format!(" | {src}"))
            .unwrap_or_default();
        let hud_text = format!(
            "<{}{}> {:.0}x{:.0}{}",
            target.kind, class_tag, bb.width, bb.height, source_tag
        );
        let hud_el = dom.create_element(ElementName::new("text"));
        dom.set_classes(hud_el, &[ClassName::new("zgui-picker-hud")]);
        dom.set_attribute(hud_el, AttrName::new("data-testid"), Some("zgui-picker-hud"));
        let hud_y = if bb.y >= 28.0 { bb.y - 26.0 } else { bb.y + bb.height + 4.0 };
        dom.set_attribute(
            hud_el,
            AttrName::new("style"),
            Some(&format!("left:{:.1}px;top:{:.1}px;", bb.x.max(4.0), hud_y.max(4.0))),
        );
        dom.insert(hud_el, dom.create_text(&hud_text), None);
        dom.insert(tree, hud_el, None);

        region.host.install_stylesheet(PICKER_SHEET_NAME, PICKER_SHEET);
        let container = dom.parent(region.root).unwrap_or(region.root);
        dom.insert(container, tree, None);
        Self { region, tree: Some(tree) }
    }

    fn clear(&mut self) {
        let Some(tree) = self.tree.take() else {
            return;
        };
        self.region.dom.detach(tree);
        self.region.host.remove_stylesheet(PICKER_SHEET_NAME);
    }
}

impl Drop for PickerOverlay {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Default)]
struct PickerState {
    active: bool,
    hovered: Option<PickerTarget>,
    selected: Option<PickerTarget>,
    overlay: Option<PickerOverlay>,
}

/// Dev-only inspector state & bounded profiler ring buffer. Installed only when
/// explicitly enabled via `--dev-inspect`; absent (`None`) in non-dev/release runs.
pub(crate) struct DevInspector {
    ring: RefCell<ProfilerRing>,
    picker: RefCell<PickerState>,
}

impl DevInspector {
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self {
            ring: RefCell::new(ProfilerRing::default()),
            picker: RefCell::new(PickerState::default()),
        })
    }

    pub(crate) fn clear_overlay(&self) {
        let mut picker = self.picker.borrow_mut();
        if let Some(mut overlay) = picker.overlay.take() {
            overlay.clear();
        }
        picker.hovered = None;
    }

    pub(crate) fn picker_snapshot(&self, session_locked: bool) -> Value {
        if session_locked {
            self.clear_overlay();
            return json!({
                "active": false,
                "forbidden": true,
                "reason": "session-lock-surface-forbidden",
                "hovered": null,
                "selected": null,
            });
        }
        let picker = self.picker.borrow();
        json!({
            "active": picker.active,
            "hovered": picker.hovered,
            "selected": picker.selected,
        })
    }

    pub(crate) fn set_picker_active(
        &self,
        runtime: &Runtime,
        session: Option<&Session>,
        active: bool,
    ) -> Result<Value, &'static str> {
        let session_locked = session.is_some_and(|s| s.shell.lock_is_retained());
        if session_locked {
            let mut picker = self.picker.borrow_mut();
            picker.active = false;
            picker.hovered = None;
            picker.selected = None;
            if let Some(mut overlay) = picker.overlay.take() {
                overlay.clear();
            }
            return Err("session-lock-surface-forbidden");
        }
        {
            let mut picker = self.picker.borrow_mut();
            picker.active = active;
            if !active {
                picker.hovered = None;
                if let Some(mut overlay) = picker.overlay.take() {
                    overlay.clear();
                }
            }
        }
        for window in runtime.windows() {
            window.request_frame();
        }
        Ok(self.picker_snapshot(false))
    }

    pub(crate) fn handle_pick_command(
        &self,
        runtime: &Runtime,
        session: Option<&Session>,
        action: &str,
        surface_filter: Option<&str>,
        token: Option<&str>,
    ) -> Value {
        let session_locked = session.is_some_and(|s| s.shell.lock_is_retained());
        if session_locked {
            self.clear_overlay();
            return json!({
                "error": "session-lock-surface-forbidden",
                "picker": self.picker_snapshot(true),
            });
        }
        match action {
            "enable" => match self.set_picker_active(runtime, session, true) {
                Ok(picker) => json!({ "ok": true, "picker": picker }),
                Err(reason) => json!({ "error": reason }),
            },
            "disable" => match self.set_picker_active(runtime, session, false) {
                Ok(picker) => json!({ "ok": true, "picker": picker }),
                Err(reason) => json!({ "error": reason }),
            },
            "toggle" => {
                let next = !self.picker.borrow().active;
                match self.set_picker_active(runtime, session, next) {
                    Ok(picker) => json!({ "ok": true, "picker": picker }),
                    Err(reason) => json!({ "error": reason }),
                }
            }
            "status" => json!({ "ok": true, "picker": self.picker_snapshot(false) }),
            "select" => {
                let Some(token) = token else {
                    return json!({ "error": "pick select requires token" });
                };
                if let Some((region, target)) =
                    find_target_by_token(runtime, session, surface_filter, token)
                {
                    let mut picker = self.picker.borrow_mut();
                    if let Some(mut old) = picker.overlay.take() {
                        old.clear();
                    }
                    picker.overlay = Some(PickerOverlay::show(region.region.clone(), &target));
                    picker.selected = Some(target);
                    picker.active = false;
                    drop(picker);
                    if let Some(win) = runtime
                        .windows()
                        .iter()
                        .find(|w| w.document_id() == region.region.document)
                    {
                        win.request_frame();
                    }
                    json!({ "ok": true, "picker": self.picker_snapshot(false) })
                } else {
                    json!({ "error": "node token not found or layout incoherent", "picker": self.picker_snapshot(false) })
                }
            }
            _ => json!({ "error": "unsupported pick action" }),
        }
    }

    /// Handle Ctrl+Shift+I (toggle picker) and Escape (cancel picker).
    pub(crate) fn handle_key_event(
        &self,
        runtime: &Runtime,
        session: Option<&Session>,
        state: KeyState,
        key_ev: &KeyEvent,
        modifiers: Modifiers,
    ) -> bool {
        if state != KeyState::Pressed {
            return false;
        }
        let ctrl_shift = modifiers.contains(Modifiers::CONTROL) && modifiers.contains(Modifiers::SHIFT);
        if ctrl_shift && matches!(&key_ev.key, Key::Character(ch) if ch.eq_ignore_ascii_case("i")) {
            let next = !self.picker.borrow().active;
            let _ = self.set_picker_active(runtime, session, next);
            return true;
        }
        if self.picker.borrow().active && matches!(&key_ev.key, Key::Named(NamedKey::Escape)) {
            let _ = self.set_picker_active(runtime, session, false);
            return true;
        }
        false
    }

    /// Pure native hover hit-testing + click selection while visual picker is active.
    pub(crate) fn handle_pointer_event(
        &self,
        runtime: &Runtime,
        session: Option<&Session>,
        surface: SurfaceId,
        action: PointerAction,
        ptr: &PointerEvent,
    ) -> bool {
        if !self.picker.borrow().active {
            return false;
        }
        let Some(session) = session else {
            return false;
        };
        if session.shell.lock_is_retained() {
            let _ = self.set_picker_active(runtime, Some(session), false);
            return false;
        }
        let Some((surface_name, region)) = session
            .mount_regions()
            .into_iter()
            .find(|(_, r)| r.surface == surface)
        else {
            return false;
        };
        if region.is_lock_surface() {
            let _ = self.set_picker_active(runtime, Some(session), false);
            return false;
        }
        let Some(window) = runtime
            .windows()
            .iter()
            .find(|w| w.document_id() == region.region.document)
        else {
            return false;
        };
        let x = f64::from(ptr.position.x.0);
        let y = f64::from(ptr.position.y.0);
        let hit = hit_test_region(&surface_name, &region, window, x, y);
        match action {
            PointerAction::Moved => {
                let mut picker = self.picker.borrow_mut();
                let same_target = match (&picker.hovered, &hit) {
                    (Some(prev), Some(next)) => {
                        prev.surface == next.surface
                            && prev.token == next.token
                            && prev.box_model.border_box == next.box_model.border_box
                    }
                    (None, None) => true,
                    _ => false,
                };
                if !same_target {
                    if let Some(mut old) = picker.overlay.take() {
                        old.clear();
                    }
                    if let Some(target) = hit {
                        picker.overlay = Some(PickerOverlay::show(region.region.clone(), &target));
                        picker.hovered = Some(target);
                    } else {
                        picker.hovered = None;
                    }
                    window.request_frame();
                }
                true
            }
            PointerAction::Pressed if ptr.button == Some(PointerButton::Primary) => {
                let mut picker = self.picker.borrow_mut();
                let chosen = hit.or_else(|| picker.hovered.clone());
                if let Some(mut old) = picker.overlay.take() {
                    old.clear();
                }
                if let Some(target) = chosen {
                    picker.overlay = Some(PickerOverlay::show(region.region.clone(), &target));
                    picker.selected = Some(target);
                }
                picker.hovered = None;
                picker.active = false;
                window.request_frame();
                true
            }
            _ => true,
        }
    }

    pub(crate) fn probe(self: &Rc<Self>) -> Rc<dyn FrameProbe> {
        Rc::new(DevFrameProbe {
            inspector: Rc::clone(self),
        })
    }

    pub(crate) fn record_checkpoint(
        &self,
        generation: u64,
        mode: &'static str,
        queue_depth: usize,
        telemetry: Option<RuntimeTelemetry>,
        checkpoints: CheckpointTelemetry,
    ) {
        let (js_entry_max_us, js_heap_bytes) = telemetry.map_or((0, 0), |t| {
            (t.max_entry_duration.as_micros() as u64, t.js_heap_bytes)
        });
        self.ring.borrow_mut().push_checkpoint(CheckpointSample {
            generation,
            mode,
            queue_depth,
            js_entry_max_us,
            js_heap_bytes,
            out_of_frame_count: checkpoints.out_of_frame_count,
            in_frame_count: checkpoints.in_frame_count,
            out_of_frame_total_us: checkpoints.out_of_frame_total_us,
            in_frame_total_us: checkpoints.in_frame_total_us,
            max_step_us: checkpoints.max_step_us,
            soft_yields: checkpoints.soft_yields,
            tail_overflows: checkpoints.tail_overflows,
        });
    }

    fn record_frame(&self, window: &Window) {
        let Some(completed) = window.completed_frame() else {
            return;
        };
        let surface_id = format!("{:?}", window.surface().id());
        // Extract numeric surface id if formatted as SurfaceId(n) or fallback to ordinal hash.
        let numeric_surface = surface_id
            .trim_start_matches("SurfaceId(")
            .trim_end_matches(')')
            .parse::<u64>()
            .unwrap_or(0);
        let p = completed.phases;
        self.ring.borrow_mut().push_frame(FrameSample {
            surface_id: numeric_surface,
            ordinal: completed.ordinal,
            outcome: format!("{:?}", completed.outcome),
            document_revision: completed.document_revision,
            style_revision: completed.style_revision,
            layout_revision: completed.layout_revision,
            coherent: completed.layout_document_coherent,
            style_us: p.style_us,
            layout_us: p.layout_us,
            paint_us: p.paint_us,
            total_us: p.total_us,
            boxes_us: p.boxes_us,
            measure_us: p.measure_us,
            fragments_us: p.fragments_us,
            paint_emit_us: p.paint_emit_us,
            upload_us: p.upload_us,
            draw_us: p.draw_us,
            a11y_us: p.a11y_us,
            relaid_out_passes: p.relaid_out_passes,
            held_layout_passes: p.held_layout_passes,
            repaint_only_served: p.repaint_only_served,
            repaint_only_fallback: p.repaint_only_fallback,
            damage_px: p.damage_px,
            bytes_uploaded: p.bytes_uploaded,
            draw_calls: p.draw_calls,
            image_demand_scans: p.image_demand_scans,
            image_second_pass_scans: p.image_second_pass_scans,
            image_demand_nodes_scanned: p.image_demand_nodes_scanned,
            image_decodes_kicked: p.image_decodes_kicked,
            image_probes_kicked: p.image_probes_kicked,
        });
    }

    pub(crate) fn profiler_snapshot(&self) -> Value {
        let ring = self.ring.borrow();
        json!({
            "maxSamples": MAX_RING_SAMPLES,
            "frameCount": ring.frames.len(),
            "checkpointCount": ring.checkpoints.len(),
            "frames": ring.frames,
            "checkpoints": ring.checkpoints,
        })
    }

    /// Build a strictly read-only, native-only inspection payload.
    pub(crate) fn capture_snapshot(
        &self,
        runtime: &Runtime,
        sessions: &[&Session],
        include_tree: bool,
        include_profile: bool,
        surface_filter: Option<&str>,
        query: &TreeQuery,
    ) -> Value {
        let session_locked = any_session_locked(sessions);
        let primary = sessions.iter().copied().find(|s| !s.is_retired());
        let generation = primary.map_or(0, |s| s.generation);
        let resources: ResourceCounts = primary.map_or_else(ResourceCounts::default, Session::counts);
        let telemetry = primary.and_then(Session::live_telemetry);

        let mut surfaces = Vec::new();
        for session in sessions.iter().copied().filter(|s| !s.is_retired()) {
            for (name, region) in session.mount_regions() {
                if let Some(filter) = surface_filter
                    && filter != name
                {
                    continue;
                }
                let window = runtime
                    .windows()
                    .iter()
                    .find(|w| w.document_id() == region.region.document);
                surfaces.push(snapshot_surface(
                    &name,
                    &region,
                    window,
                    session.generation,
                    session_locked,
                    include_tree,
                    query,
                ));
            }
        }

        let memory = crate::memory_ledger::MemoryLedger::capture(runtime, sessions, session_locked);

        let mut response = json!({
            "schemaVersion": 1,
            "devOnly": true,
            "readOnly": true,
            "generation": generation,
            "sessionLocked": session_locked,
            "resources": resources,
            "memory": memory,
            "telemetry": telemetry.map(|t| json!({
                "maxEntryDurationUs": t.max_entry_duration.as_micros() as u64,
                "jsHeapBytes": t.js_heap_bytes,
                "jsHeapLiveBytes": t.js_heap_live_bytes,
                "jsMemoryLimitBytes": t.js_memory_limit_bytes,
                "jsStackLimitBytes": t.js_stack_limit_bytes,
            })),
            "checkpoints": primary.map(|s| {
                let c = s.checkpoint_telemetry();
                json!({
                    "mode": s.checkpoint_admission_mode(),
                    "outOfFrameCount": c.out_of_frame_count,
                    "inFrameCount": c.in_frame_count,
                    "outOfFrameTotalUs": c.out_of_frame_total_us,
                    "inFrameTotalUs": c.in_frame_total_us,
                    "maxStepUs": c.max_step_us,
                    "softYields": c.soft_yields,
                    "tailOverflows": c.tail_overflows,
                })
            }),
            "picker": self.picker_snapshot(session_locked),
            "surfaces": surfaces,
        });
        if include_profile {
            response["profiler"] = self.profiler_snapshot();
        }
        response
    }

    /// Build a strictly read-only cross-surface memory ledger without DOM tree serialization.
    pub(crate) fn capture_memory(&self, runtime: &Runtime, sessions: &[&Session]) -> Value {
        let redact = any_session_locked(sessions);
        json!({
            "ok": true,
            "memory": crate::memory_ledger::MemoryLedger::capture(runtime, sessions, redact),
        })
    }
}

fn any_session_locked(sessions: &[&Session]) -> bool {
    sessions.iter().any(|s| {
        s.shell.lock_is_retained()
            || s.mount_regions()
                .iter()
                .any(|(_, region)| region.is_lock_surface())
    })
}

struct DevFrameProbe {
    inspector: Rc<DevInspector>,
}

impl FrameProbe for DevFrameProbe {
    fn frame_ended(&self, window: &Window) {
        self.inspector.record_frame(window);
    }

    fn describe(&self) -> &str {
        "zgui-js dev inspector frame probe"
    }
}

fn hit_test_region(
    surface_name: &str,
    region: &SessionRegion,
    window: &Window,
    x: f64,
    y: f64,
) -> Option<PickerTarget> {
    if !native_snapshot::is_window_coherent(window) {
        return None;
    }
    let owned = region.bridge.snapshot(DEFAULT_MAX_NODES);
    let document = window.document().borrow();
    let scale = window.surface().scale_factor();
    let mut best: Option<(f64, usize, PickerTarget)> = None;
    for (order, node) in owned.nodes.iter().enumerate() {
        let Some(bounds) = ViewHost::window_box(window.host().as_ref(), node.native).map(|b| Bounds {
            x: f64::from(b.origin.x.0) / scale,
            y: f64::from(b.origin.y.0) / scale,
            width: f64::from(b.size.width.0) / scale,
            height: f64::from(b.size.height.0) / scale,
        }) else {
            continue;
        };
        if bounds.width <= 0.0
            || bounds.height <= 0.0
            || x < bounds.x
            || y < bounds.y
            || x > bounds.x + bounds.width
            || y > bounds.y + bounds.height
        {
            continue;
        }
        let index = zgui_view_dom::id::resolve(&document, node.native);
        let (classes, source) = native_snapshot::node_classes_and_source(&document, index);
        let Some(box_model) = native_snapshot::box_model_for_node(window, node.native, scale)
        else {
            continue;
        };
        let area = bounds.width * bounds.height;
        let better = best.as_ref().is_none_or(|(best_area, best_order, _)| {
            area < *best_area || (area == *best_area && order > *best_order)
        });
        if better {
            best = Some((
                area,
                order,
                PickerTarget {
                    surface: surface_name.to_owned(),
                    token: format!("node-{}", node.token),
                    kind: node.kind.to_string(),
                    test_id: node.test_id.clone(),
                    classes,
                    source,
                    box_model,
                },
            ));
        }
    }
    best.map(|(_, _, target)| target)
}

fn find_target_by_token(
    runtime: &Runtime,
    session: Option<&Session>,
    surface_filter: Option<&str>,
    token: &str,
) -> Option<(Rc<SessionRegion>, PickerTarget)> {
    let session = session?;
    for (name, region) in session.mount_regions() {
        if region.is_lock_surface() {
            continue;
        }
        if let Some(filter) = surface_filter
            && filter != name
        {
            continue;
        }
        let Some(window) = runtime
            .windows()
            .iter()
            .find(|w| w.document_id() == region.region.document)
        else {
            continue;
        };
        if !native_snapshot::is_window_coherent(window) {
            continue;
        }
        let owned = region.bridge.snapshot(DEFAULT_MAX_NODES);
        let document = window.document().borrow();
        let scale = window.surface().scale_factor();
        for node in &owned.nodes {
            if format!("node-{}", node.token) != token {
                continue;
            }
            let index = zgui_view_dom::id::resolve(&document, node.native);
            let (classes, source) = native_snapshot::node_classes_and_source(&document, index);
            let Some(box_model) = native_snapshot::box_model_for_node(window, node.native, scale)
            else {
                continue;
            };
            return Some((
                region,
                PickerTarget {
                    surface: name,
                    token: token.to_owned(),
                    kind: node.kind.to_string(),
                    test_id: node.test_id.clone(),
                    classes,
                    source,
                    box_model,
                },
            ));
        }
    }
    None
}

fn frame_meta_json(frame: FrameMeta) -> Value {
    match frame.completed {
        None => json!({
            "frameOrdinal": null,
            "frameDocumentRevision": null,
            "liveDocumentRevision": frame.live_doc_rev,
            "consumedStyleRevision": null,
            "liveStyleRevision": frame.live_style_rev,
            "consumedLayoutRevision": null,
        }),
        Some(completed) => json!({
            "frameOrdinal": completed.ordinal,
            "outcome": format!("{:?}", completed.outcome),
            "frameDocumentRevision": completed.document_revision,
            "liveDocumentRevision": frame.live_doc_rev,
            "consumedStyleRevision": completed.style_revision,
            "liveStyleRevision": frame.live_style_rev,
            "consumedLayoutRevision": completed.layout_revision,
            "phases": {
                "styleUs": completed.phases.style_us,
                "layoutUs": completed.phases.layout_us,
                "paintUs": completed.phases.paint_us,
                "totalUs": completed.phases.total_us,
                "boxesUs": completed.phases.boxes_us,
                "measureUs": completed.phases.measure_us,
                "fragmentsUs": completed.phases.fragments_us,
                "paintEmitUs": completed.phases.paint_emit_us,
                "uploadUs": completed.phases.upload_us,
                "drawUs": completed.phases.draw_us,
                "a11yUs": completed.phases.a11y_us,
                "relaidOutPasses": completed.phases.relaid_out_passes,
                "heldLayoutPasses": completed.phases.held_layout_passes,
                "repaintOnlyServed": completed.phases.repaint_only_served,
                "repaintOnlyFallback": completed.phases.repaint_only_fallback,
                "damagePx": completed.phases.damage_px,
                "bytesUploaded": completed.phases.bytes_uploaded,
                "drawCalls": completed.phases.draw_calls,
                "imageDemandScans": completed.phases.image_demand_scans,
                "imageSecondPassScans": completed.phases.image_second_pass_scans,
                "imageDemandNodesScanned": completed.phases.image_demand_nodes_scanned,
                "imageDecodesKicked": completed.phases.image_decodes_kicked,
                "imageProbesKicked": completed.phases.image_probes_kicked,
            },
        }),
    }
}

fn inspector_node_json(
    node: SnapshotNodeEntry<Option<CoherentLayout>>,
    compact: bool,
) -> Value {
    let layout = node.layout;
    let mut obj = json!({
        "token": format!("node-{}", node.token),
        "parent": node.parent.map(|t| format!("node-{t}")),
        "kind": node.kind,
        "testId": node.test_id,
        "classes": node.classes,
        "source": node.source,
        "role": node.role,
        "text": node.text,
        "textTruncated": node.text_truncated,
        "redacted": node.redacted,
        "state": {
            "enabled": layout.as_ref().and_then(|l| l.enabled),
            "visible": layout.as_ref().and_then(|l| l.visible),
            "focused": node.focused,
        },
        "boundsLogical": layout.as_ref().and_then(|l| l.bounds_logical.clone()),
    });
    if !compact {
        obj["boxModel"] = json!(layout.as_ref().and_then(|l| l.box_model.clone()));
        obj["computedStyle"] = json!(layout.as_ref().and_then(|l| l.computed_style.clone()));
        obj["scrollMetrics"] = json!(layout.and_then(|l| l.scroll_metrics));
    }
    obj
}

struct TreePageMeta {
    total_nodes: usize,
    matched_nodes: usize,
    returned_nodes: usize,
    offset: usize,
    limit: Option<usize>,
    has_more: bool,
    next_offset: Option<usize>,
    compact: bool,
    root_found: Option<bool>,
}

impl TreePageMeta {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "totalNodes": self.total_nodes,
            "matchedNodes": self.matched_nodes,
            "returnedNodes": self.returned_nodes,
            "offset": self.offset,
            "limit": self.limit,
            "hasMore": self.has_more,
            "nextOffset": self.next_offset,
            "compact": self.compact,
        });
        if let Some(found) = self.root_found {
            obj["rootFound"] = json!(found);
        }
        obj
    }
}

fn filter_tree_nodes<L>(
    nodes: Vec<SnapshotNodeEntry<L>>,
    query: &TreeQuery,
) -> (Vec<SnapshotNodeEntry<L>>, TreePageMeta) {
    let total_nodes = nodes.len();
    let has_root_selector = query.root.is_some() || query.root_test_id.is_some();
    let mut depth_of: HashMap<u64, usize> = HashMap::with_capacity(total_nodes.min(256));
    let mut root_found = false;
    let mut matched = Vec::new();

    for node in nodes {
        let depth = if has_root_selector {
            if !root_found {
                let is_root = query
                    .root
                    .as_deref()
                    .is_some_and(|tok| format!("node-{}", node.token) == tok)
                    || query
                        .root_test_id
                        .as_deref()
                        .is_some_and(|tid| node.test_id.as_deref() == Some(tid));
                if !is_root {
                    continue;
                }
                root_found = true;
                depth_of.insert(node.token, 0);
                0
            } else {
                let Some(parent_depth) = node.parent.and_then(|p| depth_of.get(&p).copied()) else {
                    continue;
                };
                let d = parent_depth + 1;
                depth_of.insert(node.token, d);
                d
            }
        } else {
            let d = node
                .parent
                .and_then(|p| depth_of.get(&p).copied())
                .map_or(0, |pd| pd + 1);
            depth_of.insert(node.token, d);
            d
        };

        if let Some(max_d) = query.max_depth
            && depth > max_d
        {
            continue;
        }
        if let Some(tid) = query.test_id.as_deref()
            && node.test_id.as_deref() != Some(tid)
        {
            continue;
        }
        if let Some(role) = query.role.as_deref()
            && !node
                .role
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(role))
        {
            continue;
        }
        if let Some(kind) = query.kind.as_deref()
            && !node.kind.eq_ignore_ascii_case(kind)
        {
            continue;
        }
        matched.push(node);
    }

    let matched_nodes = matched.len();
    let start = query.offset.min(matched_nodes);
    let end = match query.limit {
        Some(lim) => start.saturating_add(lim).min(matched_nodes),
        None => matched_nodes,
    };
    let page: Vec<SnapshotNodeEntry<L>> = matched
        .into_iter()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    let returned_nodes = page.len();
    let has_more = end < matched_nodes;
    let next_offset = has_more.then_some(end);
    let meta = TreePageMeta {
        total_nodes,
        matched_nodes,
        returned_nodes,
        offset: query.offset,
        limit: query.limit,
        has_more,
        next_offset,
        compact: query.compact,
        root_found: has_root_selector.then_some(root_found),
    };
    (page, meta)
}

fn snapshot_surface(
    name: &str,
    region: &SessionRegion,
    window: Option<&Window>,
    generation: u64,
    session_locked: bool,
    include_tree: bool,
    query: &TreeQuery,
) -> Value {
    let snap = native_snapshot::capture_surface(
        window,
        region,
        SnapshotRequest {
            exclude_lock_surfaces: true,
            session_locked,
            include_tree,
            include_style_and_box: !query.compact,
            redaction: RedactionMode::AllSecure,
            budgets: SnapshotBudgets::default(),
        },
    );
    match snap {
        SurfaceSnapshot::Excluded(reason) => json!({
            "surface": name,
            "generation": generation,
            "excluded": true,
            "reason": reason,
            "nodes": [],
        }),
        SurfaceSnapshot::NoWindow => json!({
            "surface": name,
            "generation": generation,
            "coherenceStatus": "no-window",
            "coherent": false,
            "nodes": [],
        }),
        SurfaceSnapshot::Coherent { frame, tree } => {
            let mut payload = json!({
                "surface": name,
                "surfaceId": format!("{:?}", region.surface),
                "generation": generation,
                "excluded": false,
                "coherent": true,
                "coherenceStatus": "coherent",
                "frame": frame_meta_json(frame),
            });
            if let Some(tree) = tree {
                let (nodes, page) = if query.is_default() {
                    (tree.nodes, None)
                } else {
                    let (filtered, meta) = filter_tree_nodes(tree.nodes, query);
                    (filtered, Some(meta))
                };
                payload["metadataRevision"] = json!(tree.metadata_revision);
                payload["truncation"] = json!({
                    "nodes": tree.nodes_truncated,
                    "text": tree.text_truncated,
                    "maxNodes": DEFAULT_MAX_NODES,
                    "maxTextBytes": DEFAULT_MAX_TEXT_BYTES,
                });
                if let Some(page) = page {
                    payload["page"] = page.to_json();
                }
                payload["nodes"] = Value::Array(
                    nodes
                        .into_iter()
                        .map(|n| {
                            inspector_node_json(
                                SnapshotNodeEntry {
                                    native: n.native,
                                    token: n.token,
                                    parent: n.parent,
                                    kind: n.kind,
                                    test_id: n.test_id,
                                    classes: n.classes,
                                    source: n.source,
                                    role: n.role,
                                    text: n.text,
                                    text_truncated: n.text_truncated,
                                    redacted: n.redacted,
                                    focused: n.focused,
                                    layout: Some(n.layout),
                                },
                                query.compact,
                            )
                        })
                        .collect(),
                );
            }
            payload
        }
        SurfaceSnapshot::Incoherent {
            status,
            frame,
            tree,
        } => {
            let mut payload = json!({
                "surface": name,
                "surfaceId": format!("{:?}", region.surface),
                "generation": generation,
                "excluded": false,
                "coherent": false,
                "coherenceStatus": status,
                "frame": frame_meta_json(frame),
            });
            if let Some(tree) = tree {
                let (nodes, page) = if query.is_default() {
                    (tree.nodes, None)
                } else {
                    let (filtered, meta) = filter_tree_nodes(tree.nodes, query);
                    (filtered, Some(meta))
                };
                payload["metadataRevision"] = json!(tree.metadata_revision);
                payload["truncation"] = json!({
                    "nodes": tree.nodes_truncated,
                    "text": tree.text_truncated,
                    "maxNodes": DEFAULT_MAX_NODES,
                    "maxTextBytes": DEFAULT_MAX_TEXT_BYTES,
                });
                if let Some(page) = page {
                    payload["page"] = page.to_json();
                }
                payload["nodes"] = Value::Array(
                    nodes
                        .into_iter()
                        .map(|n| {
                            inspector_node_json(
                                SnapshotNodeEntry {
                                    native: n.native,
                                    token: n.token,
                                    parent: n.parent,
                                    kind: n.kind,
                                    test_id: n.test_id,
                                    classes: n.classes,
                                    source: n.source,
                                    role: n.role,
                                    text: n.text,
                                    text_truncated: n.text_truncated,
                                    redacted: n.redacted,
                                    focused: n.focused,
                                    layout: None,
                                },
                                query.compact,
                            )
                        })
                        .collect(),
                );
            }
            payload
        }
    }
}

/// Optional subtree filter, depth cap, pagination, and compactness parameters for tree queries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TreeQuery {
    pub root: Option<String>,
    pub root_test_id: Option<String>,
    pub test_id: Option<String>,
    pub role: Option<String>,
    pub kind: Option<String>,
    pub max_depth: Option<usize>,
    pub offset: usize,
    pub limit: Option<usize>,
    pub compact: bool,
}

impl TreeQuery {
    fn is_default(&self) -> bool {
        self.root.is_none()
            && self.root_test_id.is_none()
            && self.test_id.is_none()
            && self.role.is_none()
            && self.kind.is_none()
            && self.max_depth.is_none()
            && self.offset == 0
            && self.limit.is_none()
            && !self.compact
    }

    fn from_json(req: &Value) -> Result<Self, String> {
        let root = parse_optional_nonempty_str(req, "root")?;
        let root_test_id = parse_optional_nonempty_str(req, "rootTestId")?;
        if root.is_some() && root_test_id.is_some() {
            return Err("specify at most one of root or rootTestId".into());
        }
        let test_id = parse_optional_nonempty_str(req, "testId")?;
        let role = parse_optional_nonempty_str(req, "role")?;
        let kind = parse_optional_nonempty_str(req, "kind")?;
        let max_depth = parse_optional_usize(req, "maxDepth")?;
        let offset = parse_optional_usize(req, "offset")?.unwrap_or(0);
        let limit = parse_optional_usize(req, "limit")?.map(|n| n.min(DEFAULT_MAX_NODES));
        let compact = parse_optional_bool(req, "compact")?;
        Ok(Self {
            root,
            root_test_id,
            test_id,
            role,
            kind,
            max_depth,
            offset,
            limit,
            compact,
        })
    }
}

fn parse_optional_nonempty_str(req: &Value, field: &str) -> Result<Option<String>, String> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.clone())),
        _ => Err(format!("invalid {field}: expected non-empty string")),
    }
}

fn parse_optional_usize(req: &Value, field: &str) -> Result<Option<usize>, String> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("invalid {field}: expected non-negative integer")),
    }
}

fn parse_optional_bool(req: &Value, field: &str) -> Result<bool, String> {
    match req.get(field) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("invalid {field}: expected boolean")),
    }
}

pub(crate) enum InspectAction {
    Snapshot {
        include_tree: bool,
        include_profile: bool,
        query: TreeQuery,
    },
    Pick { action: String, token: Option<String> },
    Memory,
}

/// Request queued from a dev inspector socket client to the UI thread.
pub(crate) struct InspectRequest {
    pub action: InspectAction,
    pub surface: Option<String>,
    reply: mpsc::SyncSender<String>,
}

impl InspectRequest {
    pub(crate) fn reply(self, payload: &Value) {
        let mut encoded = serde_json::to_string(payload)
            .unwrap_or_else(|_| "{\"error\":\"failed to serialize inspector snapshot\"}".into());
        if encoded.len() > MAX_RESPONSE_BYTES {
            let actual_bytes = encoded.len();
            encoded = json!({
                "error": "inspector snapshot exceeded response byte budget",
                "maxBytes": MAX_RESPONSE_BYTES,
                "actualBytes": actual_bytes,
                "hint": "filter or paginate with surface, root/rootTestId, testId, role, kind, maxDepth, offset, limit, or compact:true",
            })
            .to_string();
        }
        let _ = self.reply.send(encoded);
    }
}

/// Host-owned, strictly read-only Unix socket server for `--dev-inspect`.
pub(crate) struct DevInspectorServer {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    rx: mpsc::Receiver<InspectRequest>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DevInspectorServer {
    pub(crate) fn start(path: PathBuf, waker: Arc<dyn Waker>) -> std::io::Result<Self> {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (tx, rx) = mpsc::sync_channel::<InspectRequest>(8);

        let handle = thread::Builder::new()
            .name("zgui-dev-inspector".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            handle_client(stream, &tx, &waker);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            path,
            stop,
            rx,
            thread: Some(handle),
        })
    }

    pub(crate) fn try_recv(&self) -> Option<InspectRequest> {
        self.rx.try_recv().ok()
    }

    pub(crate) fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for DevInspectorServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(mut stream: UnixStream, tx: &mpsc::SyncSender<InspectRequest>, waker: &Arc<dyn Waker>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut line = String::new();
    let Ok(cloned) = stream.try_clone() else { return; };
    let mut reader = BufReader::new(cloned);
    let Ok(read_bytes) = reader.read_line(&mut line) else { return; };
    if read_bytes == 0 || read_bytes > MAX_REQUEST_LINE_BYTES {
        let _ = writeln!(stream, "{{\"error\":\"invalid or oversized inspector request\"}}");
        return;
    }
    let parsed: Result<Value, _> = serde_json::from_str(line.trim());
    let Ok(req) = parsed else {
        let _ = writeln!(stream, "{{\"error\":\"inspector request must be JSON\"}}");
        return;
    };
    let op = req.get("op").and_then(Value::as_str).unwrap_or("snapshot");
    let action = match op {
        "snapshot" | "tree" => {
            let query = match TreeQuery::from_json(&req) {
                Ok(q) => q,
                Err(msg) => {
                    let _ = writeln!(stream, "{}", json!({ "error": msg }));
                    return;
                }
            };
            InspectAction::Snapshot {
                include_tree: true,
                include_profile: op == "snapshot",
                query,
            }
        }
        "profile" => InspectAction::Snapshot {
            include_tree: false,
            include_profile: true,
            query: TreeQuery::default(),
        },
        "memory" => InspectAction::Memory,
        "pick" => {
            let pick_action = req
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("toggle")
                .to_owned();
            if !matches!(
                pick_action.as_str(),
                "enable" | "disable" | "toggle" | "status" | "select"
            ) {
                let _ = writeln!(stream, "{{\"error\":\"unsupported pick action\"}}");
                return;
            }
            let token = req.get("token").and_then(Value::as_str).map(str::to_owned);
            InspectAction::Pick { action: pick_action, token }
        }
        _ => {
            let _ = writeln!(
                stream,
                "{{\"error\":\"read-only dev inspector: unsupported operation\"}}"
            );
            return;
        }
    };
    let surface = req
        .get("surface")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if tx
        .try_send(InspectRequest {
            action,
            surface,
            reply: reply_tx,
        })
        .is_err()
    {
        let _ = writeln!(stream, "{{\"error\":\"inspector queue full\"}}");
        return;
    }
    waker.wake(WakeReason::AppWork);
    match reply_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(payload) => {
            let _ = writeln!(stream, "{payload}");
        }
        Err(_) => {
            let _ = writeln!(stream, "{{\"error\":\"inspector snapshot timed out\"}}");
        }
    }
}

/// CLI client helper for `zgui-host inspect --socket <path> [--op snapshot|tree|profile|memory|pick] [--surface <name>] ...`
/// and `zgui-host inspect pick --socket <path> [--off|--status|--select <node-N>]`.
pub(crate) fn run_cli_inspect(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (path, payload) = parse_cli_inspect_args(args)?;
    let response = send_socket_request(&path, &payload)?;
    println!("{response}");
    Ok(())
}

fn parse_cli_inspect_args(args: &[String]) -> Result<(PathBuf, Value), Box<dyn std::error::Error>> {
    let mut socket: Option<PathBuf> = None;
    let mut op = "snapshot".to_owned();
    let mut pick_action: Option<String> = None;
    let mut pick_token: Option<String> = None;
    let mut surface: Option<String> = None;
    let mut root: Option<String> = None;
    let mut root_test_id: Option<String> = None;
    let mut test_id: Option<String> = None;
    let mut role: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut max_depth: Option<usize> = None;
    let mut offset: Option<usize> = None;
    let mut limit: Option<usize> = None;
    let mut compact = false;
    let mut i = 0;
    if args.first().is_some_and(|arg| arg == "pick") {
        op = "pick".to_owned();
        pick_action = Some("toggle".to_owned());
        i = 1;
    }
    let parse_nonempty = |value: Option<&String>, flag: &str| -> Result<String, Box<dyn std::error::Error>> {
        let s = value.ok_or_else(|| format!("{flag} requires a value"))?;
        if s.trim().is_empty() {
            return Err(format!("{flag} requires a non-empty value").into());
        }
        Ok(s.clone())
    };
    let parse_uint = |value: Option<&String>, flag: &str| -> Result<usize, Box<dyn std::error::Error>> {
        let s = value.ok_or_else(|| format!("{flag} requires a non-negative integer"))?;
        s.parse::<usize>()
            .map_err(|_| format!("{flag} requires a non-negative integer").into())
    };
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                i += 1;
                socket = Some(PathBuf::from(
                    args.get(i).ok_or("--socket requires a path")?,
                ));
            }
            "--op" => {
                i += 1;
                op = args
                    .get(i)
                    .ok_or("--op requires snapshot, tree, profile, memory, or pick")?
                    .clone();
            }
            "--action" => {
                i += 1;
                pick_action = Some(
                    args.get(i)
                        .ok_or("--action requires enable, disable, toggle, status, or select")?
                        .clone(),
                );
            }
            "--token" | "--select" => {
                i += 1;
                pick_token = Some(
                    args.get(i)
                        .ok_or("--token requires a node token (e.g. node-1)")?
                        .clone(),
                );
                pick_action.get_or_insert_with(|| "select".to_owned());
            }
            "--on" => {
                pick_action = Some("enable".to_owned());
            }
            "--off" => {
                pick_action = Some("disable".to_owned());
            }
            "--status" => {
                pick_action = Some("status".to_owned());
            }
            "--surface" => {
                i += 1;
                surface = Some(args.get(i).ok_or("--surface requires a surface name")?.clone());
            }
            "--root" => {
                i += 1;
                root = Some(parse_nonempty(args.get(i), "--root")?);
            }
            "--root-test-id" => {
                i += 1;
                root_test_id = Some(parse_nonempty(args.get(i), "--root-test-id")?);
            }
            "--test-id" => {
                i += 1;
                test_id = Some(parse_nonempty(args.get(i), "--test-id")?);
            }
            "--role" => {
                i += 1;
                role = Some(parse_nonempty(args.get(i), "--role")?);
            }
            "--kind" => {
                i += 1;
                kind = Some(parse_nonempty(args.get(i), "--kind")?);
            }
            "--max-depth" => {
                i += 1;
                max_depth = Some(parse_uint(args.get(i), "--max-depth")?);
            }
            "--offset" => {
                i += 1;
                offset = Some(parse_uint(args.get(i), "--offset")?);
            }
            "--limit" => {
                i += 1;
                limit = Some(parse_uint(args.get(i), "--limit")?);
            }
            "--compact" => {
                compact = true;
            }
            other => return Err(format!("unknown inspect option: {other}").into()),
        }
        i += 1;
    }
    if root.is_some() && root_test_id.is_some() {
        return Err("specify at most one of --root or --root-test-id".into());
    }
    let path = socket.ok_or("inspect requires --socket <path>")?;
    let mut payload = json!({ "op": op });
    if let Some(surface) = surface {
        payload["surface"] = json!(surface);
    }
    if let Some(action) = pick_action {
        payload["action"] = json!(action);
    }
    if let Some(token) = pick_token {
        payload["token"] = json!(token);
    }
    if let Some(root) = root {
        payload["root"] = json!(root);
    }
    if let Some(root_test_id) = root_test_id {
        payload["rootTestId"] = json!(root_test_id);
    }
    if let Some(test_id) = test_id {
        payload["testId"] = json!(test_id);
    }
    if let Some(role) = role {
        payload["role"] = json!(role);
    }
    if let Some(kind) = kind {
        payload["kind"] = json!(kind);
    }
    if let Some(max_depth) = max_depth {
        payload["maxDepth"] = json!(max_depth);
    }
    if let Some(offset) = offset {
        payload["offset"] = json!(offset);
    }
    if let Some(limit) = limit {
        payload["limit"] = json!(limit);
    }
    if compact {
        payload["compact"] = json!(true);
    }
    Ok((path, payload))
}

pub(crate) fn send_socket_request(path: &Path, req: &Value) -> std::io::Result<String> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    writeln!(stream, "{req}")?;
    stream.flush()?;
    let mut response = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut response)?;
    Ok(response.trim_end().to_owned())
}

#[cfg(test)]
pub(crate) fn query_socket(
    path: &Path,
    op: &str,
    surface: Option<&str>,
) -> std::io::Result<String> {
    let mut req = json!({ "op": op });
    if let Some(surface) = surface {
        req["surface"] = json!(surface);
    }
    send_socket_request(path, &req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        session::{SessionModule, SessionPolicy},
        session_host::{ImageChoice, RecoveryPolicy, Root, RuntimeSurface, SessionHost, SurfaceOpacity},
    };
    use zgui::{
        platform::{AppHandler, PlatformCapabilities, PlatformCx, SurfaceEvent},
        view::AttrName,
    };
    use zgui_platform_headless::Headless;

    struct InspectorHarness {
        inspector: Rc<DevInspector>,
        runtime: Runtime,
        platform: Headless,
        host: SessionHost,
        win_surface: SurfaceId,
    }

    impl InspectorHarness {
        fn new(name: &'static str, source: &str) -> Self {
            let inspector = DevInspector::new();
            let pending = Rc::new(RefCell::new(Vec::new()));
            let roots = pending.clone();
            let mut runtime = zgui::app()
                .with_title(name)
                .with_size(320.0, 200.0)
                .with_renderer(Box::new(|_, target| {
                    let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
                    zgui::render::Renderer::configure(&mut renderer, target);
                    Ok(Box::new(renderer))
                }))
                .with_probe(inspector.probe())
                .into_handler(move || Root(roots.clone()))
                .unwrap()
                .into_runtime();
            let platform = Headless::new().with_capabilities(PlatformCapabilities::none());
            runtime.surfaces_available(&platform);
            let policy = SessionPolicy::live(host_services::Executor::new(1, 16).unwrap());
            let mut host = SessionHost::new(
                pending,
                SessionModule::inline(name, source, vec![]),
                policy,
                RecoveryPolicy::Propagate,
                SurfaceOpacity::Opaque,
            );
            {
                let mut surface = RuntimeSurface::new(&mut runtime, &platform, ImageChoice::Live);
                host.attach(&mut surface, platform.waker(), Rc::new(|_, _| {})).unwrap();
            }
            let win_surface = runtime.windows()[0].surface().id();
            runtime.surface_event(&platform, win_surface, SurfaceEvent::RedrawRequested);
            platform.virtual_clock().advance(Duration::from_millis(20));
            runtime.surface_event(&platform, win_surface, SurfaceEvent::RedrawRequested);
            Self { inspector, runtime, platform, host, win_surface }
        }

        fn session(&self) -> Rc<Session> {
            self.host.sessions().next().expect("active session").clone()
        }

        fn stop(mut self) {
            self.inspector.clear_overlay();
            let mut surface = RuntimeSurface::new(&mut self.runtime, &self.platform, ImageChoice::Live);
            self.host.stop(&mut surface);
        }
    }

    #[test]
    fn profiler_ring_buffer_is_strictly_bounded() {
        let inspector = DevInspector::new();
        for i in 0..400u64 {
            inspector.record_checkpoint(
                1,
                "live-wall-budget",
                i as usize,
                None,
                CheckpointTelemetry::default(),
            );
            inspector.ring.borrow_mut().push_frame(FrameSample {
                surface_id: 1, ordinal: i + 1, outcome: "Presented".into(), document_revision: i,
                style_revision: 1, layout_revision: Some(i), coherent: true,
                style_us: 10, layout_us: 20, paint_us: 30, total_us: 60,
                boxes_us: 5, measure_us: 7, fragments_us: 8, paint_emit_us: 12,
                upload_us: 3, draw_us: 15, a11y_us: 2,
                relaid_out_passes: 1, held_layout_passes: 0,
                repaint_only_served: 0, repaint_only_fallback: 1,
                damage_px: 1000, bytes_uploaded: 256, draw_calls: 4,
                image_demand_scans: 1, image_second_pass_scans: 0,
                image_demand_nodes_scanned: 4, image_decodes_kicked: 0, image_probes_kicked: 0,
            });
        }
        let snap = inspector.profiler_snapshot();
        assert_eq!((snap["frameCount"].as_u64(), snap["checkpointCount"].as_u64()), (Some(MAX_RING_SAMPLES as u64), Some(MAX_RING_SAMPLES as u64)));
        assert_eq!(snap["frames"][0]["ordinal"], 400 - MAX_RING_SAMPLES as u64 + 1);
    }

    #[test]
    fn inspector_redacts_secure_fields_labels_incoherent_frames_and_excludes_locked_sessions() {
        let source = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const pub = __zgui.createElement("label");
                __zgui.insertNode(pub, __zgui.createTextNode("Public Greeting"), null);
                __zgui.insertNode(root, pub, null);

                const secret = __zgui.createElement("field");
                __zgui.setProperty(secret, "secure", true);
                __zgui.setProperty(secret, "testId", "secret-input");
                __zgui.setProperty(secret, "value", "SuperSecretPassword123!");
                __zgui.insertNode(root, secret, null);

                const wrap = __zgui.createElement("box");
                __zgui.setProperty(wrap, "testId", "role-secret-wrapper");
                const pw = __zgui.createElement("box");
                __zgui.setProperty(pw, "role", "passwordInput");
                const inner = __zgui.createElement("text");
                __zgui.setProperty(inner, "testId", "role-secret-inner");
                __zgui.insertNode(inner, __zgui.createTextNode("RoleSecret456!"), null);
                __zgui.insertNode(pw, inner, null);
                __zgui.insertNode(wrap, pw, null);
                __zgui.insertNode(root, wrap, null);

                const pct = __zgui.createElement("box");
                __zgui.setProperty(pct, "testId", "pct-margin-box");
                __zgui.setProperty(pct, "style", "width: 100px; height: 20px; margin-left: 10%;");
                __zgui.insertNode(root, pct, null);
                return () => {};
            }
        "#;
        let h = InspectorHarness::new("inspector-test", source);
        let session = h.session();
        let snap = h.inspector.capture_snapshot(&h.runtime, &[&session], true, true, None, &TreeQuery::default());
        let serialized = serde_json::to_string(&snap).unwrap();

        assert!(serialized.contains("Public Greeting"));
        assert!(!serialized.contains("SuperSecretPassword123!") && !serialized.contains("RoleSecret456!"));
        let nodes = snap["surfaces"][0]["nodes"].as_array().unwrap();
        assert_eq!(nodes.iter().find(|n| n["testId"] == "secret-input").unwrap()["redacted"], true);
        assert_eq!(nodes.iter().find(|n| n["testId"] == "role-secret-inner").unwrap()["text"], "[REDACTED]");
        assert_eq!(nodes.iter().find(|n| n["testId"] == "role-secret-wrapper").unwrap()["redacted"], true);
        let pct_left = nodes.iter().find(|n| n["testId"] == "pct-margin-box").unwrap()["boxModel"]["margin"]["left"].as_f64().unwrap();
        assert!((pct_left - 32.0).abs() < 0.5, "got {pct_left}");

        // Preview redaction mode redacts unmasked non-field passwordInput roles.
        let SurfaceSnapshot::Coherent { tree: Some(preview_tree), .. } = native_snapshot::capture_surface(
            Some(&h.runtime.windows()[0]),
            session.primary().unwrap(),
            SnapshotRequest {
                exclude_lock_surfaces: false, session_locked: false, include_tree: true, include_style_and_box: false,
                redaction: RedactionMode::PreserveMaskedFieldBullets, budgets: SnapshotBudgets::default(),
            },
        ) else { panic!("expected coherent preview snapshot") };
        assert_eq!(preview_tree.nodes.iter().find(|n| n.test_id.as_deref() == Some("role-secret-inner")).unwrap().text, "[REDACTED]");
        assert!(snap["profiler"]["frameCount"].as_u64().unwrap_or(0) >= 1);

        // Mutating DOM after frame marks snapshot incoherent and drops stale layout/style joins.
        let doc_root = session.primary().unwrap().region.root;
        session.primary().unwrap().region.dom.set_attribute(doc_root, AttrName::new("data-mutated"), Some("1"));
        let incoherent = h.inspector.capture_snapshot(&h.runtime, &[&session], true, false, None, &TreeQuery::default());
        assert_eq!((incoherent["surfaces"][0]["coherent"].as_bool(), incoherent["surfaces"][0]["coherenceStatus"].as_str()),
            (Some(false), Some("historical-incoherent")));
        for node in incoherent["surfaces"][0]["nodes"].as_array().unwrap() {
            assert!(node["boundsLogical"].is_null() && node["boxModel"].is_null() && node["computedStyle"].is_null() && node["state"]["visible"].is_null());
        }

        // Locking session excludes all surfaces.
        let _ = session.update_lock_state(zgui::platform::SessionLockState::Locked);
        let locked = h.inspector.capture_snapshot(&h.runtime, &[&session], true, false, None, &TreeQuery::default());
        assert_eq!((locked["sessionLocked"].as_bool(), locked["surfaces"][0]["excluded"].as_bool(), locked["surfaces"][0]["reason"].as_str()),
            (Some(true), Some(true), Some("session-lock-surface-forbidden")));
        assert!(!serde_json::to_string(&locked).unwrap().contains("Public Greeting"));
        h.stop();
    }

    #[test]
    fn readonly_socket_server_serves_snapshots_and_rejects_write_ops() {
        let sock = std::env::temp_dir().join(format!("zgui-dev-inspect-test-{}.sock", std::process::id()));
        let platform = Headless::new();
        let mut server = DevInspectorServer::start(sock.clone(), platform.waker()).unwrap();
        let sock_client = sock.clone();
        let client = thread::spawn(move || (query_socket(&sock_client, "eval", None).unwrap(), query_socket(&sock_client, "profile", None).unwrap()));
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut answered = false;
        while std::time::Instant::now() < deadline {
            if let Some(req) = server.try_recv() {
                assert!(matches!(req.action, InspectAction::Snapshot { include_tree: false, include_profile: true, .. }));
                req.reply(&json!({ "readOnly": true, "profiler": { "frameCount": 0 } }));
                answered = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(answered);
        let (bad, ok) = client.join().unwrap();
        assert!(bad.contains("unsupported operation") && ok.contains("\"readOnly\":true"));
        server.stop();
        assert!(!sock.exists());
    }

    #[test]
    fn visual_picker_highlights_node_surfaces_source_and_refuses_lock_surface() {
        let source = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const card = __zgui.createElement("box");
                __zgui.setProperty(card, "testId", "inspect-card");
                __zgui.setProperty(card, "class", "demo-card");
                __zgui.setProperty(card, "data-zgui-source", "app/src/main.tsx:12:5");
                __zgui.setProperty(card, "style", { width: "180px", height: "60px", padding: "8px", margin: "4px" });
                __zgui.insertNode(card, __zgui.createTextNode("Card Content"), null);
                __zgui.insertNode(root, card, null);
                return () => {};
            }
        "#;
        let h = InspectorHarness::new("picker-test", source);
        let session = h.session();
        let snap = h.inspector.capture_snapshot(&h.runtime, &[&session], true, false, None, &TreeQuery::default());
        let card = snap["surfaces"][0]["nodes"].as_array().unwrap().iter().find(|n| n["testId"] == "inspect-card").unwrap();
        assert_eq!((card["source"].as_str(), &card["classes"]), (Some("app/src/main.tsx:12:5"), &json!(["demo-card"])));

        assert_eq!(h.inspector.handle_pick_command(&h.runtime, Some(&session), "enable", None, None)["picker"]["active"], true);
        let bb = &card["boundsLogical"];
        let ptr = PointerEvent::mouse(zgui::geom::Point::new(
            zgui::geom::CssPx((bb["x"].as_f64().unwrap() + bb["width"].as_f64().unwrap() / 2.0) as f32),
            zgui::geom::CssPx((bb["y"].as_f64().unwrap() + bb["height"].as_f64().unwrap() / 2.0) as f32),
        )).with_button(PointerButton::Primary);
        assert!(h.inspector.handle_pointer_event(&h.runtime, Some(&session), h.win_surface, PointerAction::Moved, &ptr));
        assert_eq!(h.inspector.handle_pick_command(&h.runtime, Some(&session), "status", None, None)["picker"]["hovered"]["testId"], "inspect-card");
        assert!(h.inspector.handle_pointer_event(&h.runtime, Some(&session), h.win_surface, PointerAction::Pressed, &ptr));
        let sel = h.inspector.handle_pick_command(&h.runtime, Some(&session), "status", None, None);
        assert_eq!((sel["picker"]["active"].as_bool(), sel["picker"]["selected"]["source"].as_str()), (Some(false), Some("app/src/main.tsx:12:5")));

        let _ = session.update_lock_state(zgui::platform::SessionLockState::Locked);
        let locked = h.inspector.handle_pick_command(&h.runtime, Some(&session), "enable", None, None);
        assert_eq!((locked["error"].as_str(), locked["picker"]["forbidden"].as_bool()), (Some("session-lock-surface-forbidden"), Some(true)));
        h.stop();
    }

    #[test]
    fn memory_op_and_snapshot_report_multi_surface_dedup_and_redact_lock_surfaces() {
        use crate::{package::Capabilities, shell::Monitor, test_package::Fixture};
        use zgui::{
            geom::{DevicePx, Point, Size},
            platform::{MonitorId, MonitorInfo},
        };

        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 255]).unwrap();
        }
        let png_len = png_bytes.len() as u64;

        let source = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const img = __zgui.createElement("image");
                __zgui.setProperty(img, "src", "shared.png");
                __zgui.insertNode(root, img, null);
                __zguiShell.openLayer("bar", { output: "DP-1", width: 200, height: 32 }, (layerRoot, bridge) => {
                    const layerImg = bridge.createElement("image");
                    bridge.setProperty(layerImg, "src", "shared.png");
                    bridge.insertNode(layerRoot, layerImg, null);
                    return () => bridge.clearRoot(layerRoot);
                });
                __zguiShell.openLock("secret-lock-dp1", "DP-1", (lockRoot, bridge) => {
                    const txt = bridge.createTextNode("Unlock");
                    bridge.insertNode(lockRoot, txt, null);
                    return () => bridge.clearRoot(lockRoot);
                });
                return () => __zgui.clearRoot(root);
            }
        "#;
        let fixture = Fixture::with_assets(source, &[("style.css", "")], &[("shared.png", &png_bytes)])
            .with_capabilities(Capabilities {
                shell_surfaces: true,
                session_lock: true,
                ..Default::default()
            });

        let inspector = DevInspector::new();
        let pending = Rc::new(RefCell::new(Vec::new()));
        let roots = pending.clone();
        let mut runtime = zgui::app()
            .with_title("memory-inspector-test")
            .with_size(320.0, 200.0)
            .with_renderer(Box::new(|_, target| {
                let mut renderer = zgui_testkit_scene::CaptureRenderer::new();
                zgui::render::Renderer::configure(&mut renderer, target);
                Ok(Box::new(renderer))
            }))
            .with_probe(inspector.probe())
            .into_handler(move || Root(roots.clone()))
            .unwrap()
            .into_runtime();

        let mut caps = PlatformCapabilities::none();
        caps.layer_surfaces = true;
        caps.session_lock = true;
        let mut mon = MonitorInfo::new(
            Point::new(DevicePx(0.0), DevicePx(0.0)),
            Size::new(DevicePx(1920.0), DevicePx(1080.0)),
            1.0,
        )
        .with_name("DP-1");
        mon.id = Some(MonitorId::new(1));
        let platform = Headless::new()
            .with_capabilities(caps)
            .with_monitors(vec![mon]);
        runtime.surfaces_available(&platform);

        let policy = SessionPolicy::live(host_services::Executor::new(1, 16).unwrap());
        let mut host = SessionHost::new(
            pending,
            SessionModule::package(fixture.package()),
            policy,
            RecoveryPolicy::Propagate,
            SurfaceOpacity::Opaque,
        );
        let monitors = Monitor::snapshot(&platform.monitors());
        host.set_monitor_snapshot(&monitors);
        let retry = crate::test_package::no_retry();
        {
            let mut surface = RuntimeSurface::new(&mut runtime, &platform, ImageChoice::PackageOnly);
            host.attach(&mut surface, platform.waker(), retry.clone()).unwrap();
        }
        assert!(
            host.turn(&mut runtime, &platform, ImageChoice::PackageOnly, &monitors, &retry)
                .is_ok()
        );
        let surface_ids: Vec<_> = runtime.windows().iter().map(|w| w.surface().id()).collect();
        for sid in surface_ids {
            runtime.surface_event(&platform, sid, SurfaceEvent::RedrawRequested);
        }

        let session = host.sessions().next().expect("active session").clone();
        let mem_resp = inspector.capture_memory(&runtime, &[&session]);
        assert_eq!(mem_resp["ok"], true);
        let ledger = &mem_resp["memory"];
        assert_eq!(ledger["schemaVersion"], 1);
        let surfaces = ledger["surfaces"].as_array().unwrap();
        assert_eq!(surfaces.len(), 2, "expected main + bar surfaces: {surfaces:?}");
        assert!(surfaces.iter().any(|s| s["surfaceName"] == "main" && s["redacted"] == false));
        assert!(surfaces.iter().any(|s| s["surfaceName"] == "bar" && s["redacted"] == false));
        assert_eq!(ledger["cpu"]["packageAssetsBytes"].as_u64(), Some(png_len));
        assert_eq!(ledger["cpu"]["encodedUniqueBytes"].as_u64(), Some(png_len));
        assert_eq!(
            ledger["cpu"]["encodedRawSurfaceSumBytes"].as_u64(),
            Some(png_len * 2)
        );
        assert_eq!(
            ledger["cpu"]["sharedDedupSavingsBytes"].as_u64(),
            Some(png_len)
        );
        assert!(ledger["js"]["usedHeapBytes"].as_u64().unwrap_or(0) > 0);

        let snap = inspector.capture_snapshot(&runtime, &[&session], false, true, None, &TreeQuery::default());
        assert_eq!(snap["memory"]["schemaVersion"], 1);
        assert_eq!(
            snap["memory"]["cpu"]["sharedDedupSavingsBytes"].as_u64(),
            Some(png_len)
        );

        // Verify socket server routes `"op": "memory"` cleanly to `InspectAction::Memory`.
        let sock = std::env::temp_dir().join(format!(
            "zgui-dev-inspect-memory-{}.sock",
            std::process::id()
        ));
        let mut server = DevInspectorServer::start(sock.clone(), platform.waker()).unwrap();
        let sock_client = sock.clone();
        let client = thread::spawn(move || query_socket(&sock_client, "memory", None).unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut answered = false;
        while std::time::Instant::now() < deadline {
            if let Some(req) = server.try_recv() {
                assert!(matches!(req.action, InspectAction::Memory));
                req.reply(&inspector.capture_memory(&runtime, &[&session]));
                answered = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(answered);
        let raw_reply = client.join().unwrap();
        let parsed_reply: Value = serde_json::from_str(&raw_reply).unwrap();
        assert_eq!(parsed_reply["ok"], true);
        assert_eq!(
            parsed_reply["memory"]["cpu"]["sharedDedupSavingsBytes"].as_u64(),
            Some(png_len)
        );
        server.stop();

        // Locking session mounts the lock surface and redacts all surface names in memory ledger.
        platform.request_session_lock().unwrap();
        assert!(
            host.turn(&mut runtime, &platform, ImageChoice::PackageOnly, &monitors, &retry)
                .is_ok()
        );
        let locked_mem = inspector.capture_memory(&runtime, &[&session]);
        let locked_snap = inspector.capture_snapshot(&runtime, &[&session], false, false, None, &TreeQuery::default());
        for payload in [&locked_mem["memory"], &locked_snap["memory"]] {
            let locked_surfaces = payload["surfaces"].as_array().unwrap();
            assert_eq!(locked_surfaces.len(), 3, "expected main + bar + lock surface");
            for surface in locked_surfaces {
                assert_eq!(surface["redacted"], true);
                assert_eq!(
                    surface["surfaceName"].as_str(),
                    Some(crate::memory_ledger::LOCK_SURFACE_REDACTED_NAME)
                );
            }
            let encoded = serde_json::to_string(payload).unwrap();
            assert!(
                !encoded.contains("secret-lock-dp1") && !encoded.contains("\"bar\""),
                "locked memory ledger leaked surface metadata: {encoded}"
            );
        }

        inspector.clear_overlay();
        let mut surface = RuntimeSurface::new(&mut runtime, &platform, ImageChoice::PackageOnly);
        host.stop(&mut surface);
        runtime.shutting_down(&platform);
        zgui::reactive::shutdown();
    }

    #[test]
    fn multi_session_snapshot_and_memory_aggregate_all_sessions_and_redact_when_any_locked() {
        let source_a = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const label = __zgui.createTextNode("Session A Secret Text");
                __zgui.insertNode(root, label, null);
                return () => {};
            }
        "#;
        let source_b = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const label = __zgui.createTextNode("Session B Text");
                __zgui.insertNode(root, label, null);
                return () => {};
            }
        "#;
        let h1 = InspectorHarness::new("multi-a", source_a);
        let h2 = InspectorHarness::new("multi-b", source_b);
        let s1 = h1.session();
        let s2 = h2.session();

        // Both sessions appear in memory ledger JS breakdown when unlocked.
        let unlocked = h1
            .inspector
            .capture_snapshot(&h1.runtime, &[&s1, &s2], true, false, None, &TreeQuery::default());
        assert_eq!(unlocked["sessionLocked"].as_bool(), Some(false));
        assert_eq!(unlocked["memory"]["js"]["sessions"].as_array().map(Vec::len), Some(2));
        assert!(serde_json::to_string(&unlocked).unwrap().contains("Session A Secret Text"));

        // Locking ONLY the second session must lock & redact the snapshot and memory ledger across
        // all sessions, even when `s1` is the primary live session.
        let _ = s2.update_lock_state(zgui::platform::SessionLockState::Locked);
        let locked_snap = h1
            .inspector
            .capture_snapshot(&h1.runtime, &[&s1, &s2], true, false, None, &TreeQuery::default());
        assert_eq!(locked_snap["sessionLocked"].as_bool(), Some(true));
        assert_eq!(locked_snap["surfaces"][0]["excluded"].as_bool(), Some(true));
        assert_eq!(
            locked_snap["surfaces"][0]["reason"].as_str(),
            Some("session-lock-surface-forbidden")
        );
        let snap_json = serde_json::to_string(&locked_snap).unwrap();
        assert!(!snap_json.contains("Session A Secret Text"));
        for surface in locked_snap["memory"]["surfaces"].as_array().unwrap() {
            assert_eq!(surface["redacted"].as_bool(), Some(true));
            assert_eq!(
                surface["surfaceName"].as_str(),
                Some(crate::memory_ledger::LOCK_SURFACE_REDACTED_NAME)
            );
        }

        let locked_mem = h1.inspector.capture_memory(&h1.runtime, &[&s1, &s2]);
        assert_eq!(locked_mem["ok"], true);
        assert_eq!(locked_mem["memory"]["js"]["sessions"].as_array().map(Vec::len), Some(2));
        for surface in locked_mem["memory"]["surfaces"].as_array().unwrap() {
            assert_eq!(surface["redacted"].as_bool(), Some(true));
            assert_eq!(
                surface["surfaceName"].as_str(),
                Some(crate::memory_ledger::LOCK_SURFACE_REDACTED_NAME)
            );
        }

        h1.stop();
        h2.stop();
    }

    #[test]
    fn tree_query_filters_subtrees_depths_attributes_paginates_and_fits_large_trees_in_budget() {
        // Build a large multi-artboard-like tree (600+ nodes) whose full unfiltered `--op tree`
        // exceeds MAX_RESPONSE_BYTES (512 KiB), plus nested subtrees, roles, kinds, and a secure field.
        let source = r#"
            export const hostApiVersion = 1;
            export function mount(root) {
                const stage = __zgui.createElement("box");
                __zgui.setProperty(stage, "testId", "stage");
                __zgui.insertNode(root, stage, null);

                for (let b = 0; b < 110; b++) {
                    const board = __zgui.createElement("box");
                    __zgui.setProperty(board, "testId", `board-${b}`);
                    __zgui.setProperty(board, "style", "width: 200px; height: 40px; padding: 4px; margin: 2px;");
                    const header = __zgui.createElement("row");
                    __zgui.setProperty(header, "testId", `board-header-${b}`);
                    const btn = __zgui.createElement("control");
                    __zgui.setProperty(btn, "role", "button");
                    __zgui.setProperty(btn, "testId", `board-btn-${b}`);
                    const lbl = __zgui.createElement("text");
                    __zgui.insertNode(lbl, __zgui.createTextNode(`Board ${b} Title Label`), null);
                    const sub = __zgui.createElement("box");
                    __zgui.setProperty(sub, "testId", `board-body-${b}`);
                    const deep = __zgui.createElement("text");
                    __zgui.setProperty(deep, "testId", `board-deep-${b}`);
                    __zgui.insertNode(deep, __zgui.createTextNode(`Deep body text for board ${b}`), null);

                    __zgui.insertNode(btn, lbl, null);
                    __zgui.insertNode(header, btn, null);
                    __zgui.insertNode(sub, deep, null);
                    __zgui.insertNode(board, header, null);
                    __zgui.insertNode(board, sub, null);
                    __zgui.insertNode(stage, board, null);
                }

                const sec = __zgui.createElement("field");
                __zgui.setProperty(sec, "secure", true);
                __zgui.setProperty(sec, "testId", "board-secret");
                __zgui.setProperty(sec, "value", "TOP_SECRET_QUERY_999");
                __zgui.insertNode(stage, sec, null);
                return () => {};
            }
        "#;

        let h = InspectorHarness::new("tree-query-test", source);
        let session = h.session();

        // 1. Unfiltered full `--op tree` on 660+ nodes exceeds MAX_RESPONSE_BYTES (512 KiB).
        let full = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &TreeQuery::default(),
        );
        let full_bytes = serde_json::to_string(&full).unwrap().len();
        assert!(
            full_bytes > MAX_RESPONSE_BYTES,
            "fixture must exceed 512 KiB unfiltered (got {full_bytes} bytes)"
        );
        assert!(
            full["surfaces"][0].get("page").is_none(),
            "default unfiltered query keeps legacy surface schema without extra page metadata"
        );

        // 2. Socket reply enforces 512 KiB cap with structured actualBytes & hint.
        let (tx, rx) = mpsc::sync_channel(1);
        let overflow_req = InspectRequest {
            action: InspectAction::Snapshot {
                include_tree: true,
                include_profile: false,
                query: TreeQuery::default(),
            },
            surface: Some("main".into()),
            reply: tx,
        };
        overflow_req.reply(&full);
        let overflow_json: Value = serde_json::from_str(&rx.recv().unwrap()).unwrap();
        assert_eq!(
            overflow_json["error"].as_str(),
            Some("inspector snapshot exceeded response byte budget")
        );
        assert_eq!(overflow_json["maxBytes"].as_u64(), Some(MAX_RESPONSE_BYTES as u64));
        assert_eq!(overflow_json["actualBytes"].as_u64(), Some(full_bytes as u64));
        assert!(overflow_json["hint"].as_str().unwrap().contains("rootTestId"));

        // 3. `maxDepth: 2` + `compact: true` returns a compact top-level overview well under 512 KiB.
        let overview_q = TreeQuery {
            max_depth: Some(2),
            compact: true,
            ..Default::default()
        };
        let overview = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &overview_q,
        );
        let overview_encoded = serde_json::to_string(&overview).unwrap();
        assert!(
            overview_encoded.len() < MAX_RESPONSE_BYTES,
            "compact depth-limited overview must fit easily under 512 KiB (got {})",
            overview_encoded.len()
        );
        let overview_nodes = overview["surfaces"][0]["nodes"].as_array().unwrap();
        assert!(overview_nodes.iter().any(|n| n["testId"] == "board-0"));
        assert!(
            overview_nodes.iter().all(|n| n["testId"] != "board-deep-0"),
            "maxDepth: 2 must exclude deep descendants"
        );
        assert!(
            overview_nodes.iter().all(|n| n.get("boxModel").is_none() && n.get("computedStyle").is_none() && n.get("scrollMetrics").is_none()),
            "compact mode must omit boxModel, computedStyle, and scrollMetrics"
        );

        // 4. Subtree filtering by `rootTestId` returns only that subtree with full style/boxModel,
        //    and `maxDepth: 1` relative to that root trims deeper grandchildren.
        let sub_q = TreeQuery {
            root_test_id: Some("board-42".into()),
            ..Default::default()
        };
        let sub = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &sub_q,
        );
        let sub_surface = &sub["surfaces"][0];
        assert_eq!(sub_surface["page"]["rootFound"], true);
        let sub_nodes = sub_surface["nodes"].as_array().unwrap();
        assert!(sub_nodes.iter().any(|n| n["testId"] == "board-42"));
        assert!(sub_nodes.iter().any(|n| n["testId"] == "board-deep-42"));
        assert!(sub_nodes.iter().all(|n| n["testId"] != "board-41" && n["testId"] != "board-43"));
        assert!(
            sub_nodes[0]["boxModel"].is_object(),
            "non-compact subtree query preserves full boxModel"
        );
        let board_42_token = sub_nodes[0]["token"].as_str().unwrap().to_owned();

        // Same subtree by `root` token + `maxDepth: 1`:
        let tok_q = TreeQuery {
            root: Some(board_42_token),
            max_depth: Some(1),
            ..Default::default()
        };
        let tok_sub = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &tok_q,
        );
        let tok_nodes = tok_sub["surfaces"][0]["nodes"].as_array().unwrap();
        assert_eq!(tok_sub["surfaces"][0]["page"]["rootFound"], true);
        assert!(tok_nodes.iter().any(|n| n["testId"] == "board-42"));
        assert!(tok_nodes.iter().any(|n| n["testId"] == "board-header-42"));
        assert!(tok_nodes.iter().any(|n| n["testId"] == "board-body-42"));
        assert!(
            tok_nodes.iter().all(|n| n["testId"] != "board-deep-42" && n["testId"] != "board-btn-42"),
            "maxDepth: 1 relative to subtree root excludes grandchildren"
        );

        // Missing root reports `rootFound: false` and empty nodes cleanly.
        let missing = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &TreeQuery {
                root_test_id: Some("does-not-exist".into()),
                ..Default::default()
            },
        );
        assert_eq!(missing["surfaces"][0]["page"]["rootFound"], false);
        assert_eq!(missing["surfaces"][0]["page"]["matchedNodes"], 0);
        assert!(missing["surfaces"][0]["nodes"].as_array().unwrap().is_empty());

        // 5. Role + kind filtering + pagination (`offset` / `limit` / `hasMore` / `nextOffset`)
        //    walks all 110 buttons deterministically with zero duplicates or gaps.
        let mut collected_buttons = Vec::new();
        let mut offset = 0usize;
        loop {
            let page_q = TreeQuery {
                role: Some("button".into()), // case-insensitive match against "Button"
                kind: Some("element".into()),
                offset,
                limit: Some(30),
                compact: true,
                ..Default::default()
            };
            let resp = h.inspector.capture_snapshot(
                &h.runtime,
                &[&session],
                true,
                false,
                Some("main"),
                &page_q,
            );
            assert!(serde_json::to_string(&resp).unwrap().len() < MAX_RESPONSE_BYTES);
            let page = &resp["surfaces"][0]["page"];
            assert_eq!(page["matchedNodes"].as_u64(), Some(110));
            for n in resp["surfaces"][0]["nodes"].as_array().unwrap() {
                collected_buttons.push(n["testId"].as_str().unwrap().to_owned());
            }
            if !page["hasMore"].as_bool().unwrap() {
                assert!(page["nextOffset"].is_null());
                break;
            }
            offset = page["nextOffset"].as_u64().unwrap() as usize;
        }
        assert_eq!(collected_buttons.len(), 110);
        assert_eq!(collected_buttons[0], "board-btn-0");
        assert_eq!(collected_buttons[109], "board-btn-109");

        // 6. Security: querying a secure field directly by testId STILL redacts value, and locking
        //    the session STILL excludes the surface even with explicit filters.
        let sec = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &TreeQuery {
                test_id: Some("board-secret".into()),
                ..Default::default()
            },
        );
        let sec_json = serde_json::to_string(&sec).unwrap();
        assert!(!sec_json.contains("TOP_SECRET_QUERY_999"));
        assert_eq!(sec["surfaces"][0]["nodes"][0]["redacted"], true);

        let _ = session.update_lock_state(zgui::platform::SessionLockState::Locked);
        let locked = h.inspector.capture_snapshot(
            &h.runtime,
            &[&session],
            true,
            false,
            Some("main"),
            &TreeQuery {
                root_test_id: Some("board-0".into()),
                compact: true,
                ..Default::default()
            },
        );
        assert_eq!(locked["surfaces"][0]["excluded"], true);
        assert!(locked["surfaces"][0]["nodes"].as_array().unwrap().is_empty());

        // 7. CLI parser & socket validation reject invalid / mutually exclusive parameters cleanly.
        let parsed = parse_cli_inspect_args(&[
            "--socket".into(),
            "/tmp/test.sock".into(),
            "--op".into(),
            "tree".into(),
            "--surface".into(),
            "main".into(),
            "--root-test-id".into(),
            "stage".into(),
            "--role".into(),
            "button".into(),
            "--kind".into(),
            "element".into(),
            "--max-depth".into(),
            "3".into(),
            "--offset".into(),
            "10".into(),
            "--limit".into(),
            "50".into(),
            "--compact".into(),
        ])
        .unwrap();
        assert_eq!(parsed.0, PathBuf::from("/tmp/test.sock"));
        assert_eq!(
            parsed.1,
            json!({
                "op": "tree",
                "surface": "main",
                "rootTestId": "stage",
                "role": "button",
                "kind": "element",
                "maxDepth": 3,
                "offset": 10,
                "limit": 50,
                "compact": true,
            })
        );
        assert!(parse_cli_inspect_args(&[
            "--socket".into(),
            "/tmp/test.sock".into(),
            "--op".into(),
            "tree".into(),
            "--root".into(),
            "node-1".into(),
            "--root-test-id".into(),
            "stage".into(),
        ])
        .is_err());
        assert!(TreeQuery::from_json(&json!({ "root": "node-1", "rootTestId": "stage" })).is_err());
        assert!(TreeQuery::from_json(&json!({ "limit": -5 })).is_err());
        assert!(TreeQuery::from_json(&json!({ "compact": "yes" })).is_err());

        // End-to-end socket routing of `--op tree` query fields and error rejection.
        let sock = std::env::temp_dir().join(format!(
            "zgui-dev-inspect-tree-query-{}.sock",
            std::process::id()
        ));
        let mut server = DevInspectorServer::start(sock.clone(), h.platform.waker()).unwrap();
        let sock_client = sock.clone();
        let client = thread::spawn(move || {
            let err_reply = send_socket_request(
                &sock_client,
                &json!({ "op": "tree", "root": "node-1", "rootTestId": "stage" }),
            )
            .unwrap();
            let ok_reply = send_socket_request(
                &sock_client,
                &json!({ "op": "tree", "surface": "main", "rootTestId": "board-0", "maxDepth": 1, "limit": 5, "compact": true }),
            )
            .unwrap();
            (err_reply, ok_reply)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut answered = false;
        while std::time::Instant::now() < deadline {
            if let Some(req) = server.try_recv() {
                match &req.action {
                    InspectAction::Snapshot {
                        include_tree: true,
                        include_profile: false,
                        query,
                    } => {
                        assert_eq!(query.root_test_id.as_deref(), Some("board-0"));
                        assert_eq!(query.max_depth, Some(1));
                        assert_eq!(query.limit, Some(5));
                        assert!(query.compact);
                        req.reply(&json!({ "ok": true }));
                        answered = true;
                        break;
                    }
                    _ => panic!("expected tree snapshot action"),
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(answered);
        let (err_reply, ok_reply) = client.join().unwrap();
        assert!(err_reply.contains("at most one of root or rootTestId"));
        assert!(ok_reply.contains("\"ok\":true"));
        server.stop();

        h.stop();
    }
}
