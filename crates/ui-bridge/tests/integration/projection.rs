use zgui::vocab::projection::{Effect, Mode};

use super::common::BridgeFixture;

#[test]
fn registration_tracks_attachment_and_same_turn_reparenting() {
    let mut fx = BridgeFixture::new(117, 100);
    fx.script(
        "const branch = __zgui.createElement('box'), item = __zgui.createElement('box');
         const options = { mode: 'position', group: 94, shared: 'art', identity: 3 };
         __zgui.insertNode(branch, item, null);
         __zgui.setLayoutProjection(item, options); 'registered detached'",
    );
    assert!(fx.backend.projections().is_empty());
    let detached = fx.backend.projection_revision();
    fx.script("__zgui.insertNode(root, branch, null); 'attached'");
    let attached = fx.backend.projection_revision();
    assert_ne!(attached, detached);
    let settings = fx.backend.projections();
    let [(_, item)] = settings.as_slice() else {
        panic!("one registered node should attach with the branch");
    };
    assert_eq!(item.mode, Mode::Position);
    assert_eq!(item.shared.as_deref(), Some("art"));
    assert_eq!((item.group, item.identity), (94, 3));

    fx.script(
        "__zgui.removeNode(root, branch); __zgui.insertNode(root, branch, null);
         __zgui.setLayoutProjection(item, options); 'moved'",
    );
    assert_eq!(fx.backend.projections(), settings);
    fx.script("__zgui.removeNode(root, branch); 'detached'");
    assert!(fx.backend.projections().is_empty());
    assert_ne!(fx.backend.projection_revision(), attached);
    fx.backend.end_frame();
    fx.script("__zgui.setLayoutProjection(item, null); 'stale cleanup is harmless'");
    assert!(fx.backend.projections().is_empty());
}

#[test]
fn invalid_updates_do_not_replace_transition_or_leak_native_attributes() {
    let mut fx = BridgeFixture::strict(118, 100);
    fx.script(
        "const slot = __zgui.createElement('box'); __zgui.insertNode(root, slot, null);
         const valid = { mode: 'none', reducedMotion: true, spring: { precision: 0.05 },
                         transition: { revision: 4, effect: 'slide', dx: 28, dy: -16, durationMs: 220 } };
         __zgui.setLayoutProjection(slot, valid); 'set'",
    );
    let revision = fx.backend.projection_revision();
    let before = fx.backend.projections();
    let [(_, config)] = before.as_slice() else {
        panic!("the stable content slot should register even with geometry disabled");
    };
    assert_eq!(config.mode, Mode::None);
    assert!(config.reduced_motion);
    assert_eq!(config.spring.velocity_precision, 0.05);
    let transition = config.transition.expect("slot keeps the content transition");
    assert_eq!(transition.effect, Effect::Slide);
    assert_eq!(
        (transition.revision, transition.dx, transition.dy),
        (4, 28.0, -16.0)
    );
    assert_eq!(fx.attribute(fx.child(0), "layout"), None);
    fx.script(
        "for (const bad of [
            { ...valid, group: 1.5 },
            { ...valid, spring: { stiffness: 1e300, mass: 1e-300 } },
            { ...valid, transition: { ...valid.transition, dx: 1e100 } },
            { ...valid, transition: { ...valid.transition, durationMs: -1 } },
         ]) {
            try { __zgui.setLayoutProjection(slot, bad); throw Error('accepted invalid projection'); }
            catch (error) { if (!(error instanceof RangeError)) throw error; }
         } 'rejected'",
    );
    assert_eq!(fx.backend.projection_revision(), revision);
    assert_eq!(fx.backend.projections(), before);
    fx.script("__zgui.setLayoutProjection(slot, null); 'owner cleared'");
    assert_ne!(fx.backend.projection_revision(), revision);
    assert!(fx.backend.projections().is_empty());
}
