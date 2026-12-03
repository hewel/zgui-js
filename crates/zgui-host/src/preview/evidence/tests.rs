use super::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!("zgui-evidence-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))))
    }
}
impl Drop for Directory { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }

fn tree(generation: u64, ordinal: u64) -> TreeEvidence {
    serde_json::from_value(json!({"schemaVersion":1,"buildId":"build-one","generation":generation,"surface":"main",
        "frameOrdinal":ordinal,"metadataRevision":2,"presentationSequence":3,
        "resourceRevision":4,"surfaceConfiguration":5,"styleRevision":6,
        "nodes":[{"token":"n0","parent":null,"surface":"main","generation":generation,"kind":"view","ownership":"app",
            "text":"","textTruncated":false,"source":null,"value":null,
            "state":{"enabled":null,"visible":null,"focused":false},
            "boundsLogical":null,"boundsDevice":null,"boundsKind":"none","pointerReachabilityVerified":false}],
        "truncation":{"nodes":0,"metadata":0},"semanticProjection":{"available":true}})).unwrap()
}

fn frame(generation: u64, ordinal: u64) -> FrameEvidence {
    serde_json::from_value(json!({"schemaVersion":1,"buildId":"build-one","generation":generation,"surface":"main",
        "metadataRevision":2,"resourceRevision":4,"surfaceConfiguration":5,"styleRevision":6,
        "validationFrame":{"ordinal":ordinal,"timeUs":10,"drawId":7,"outcome":"presented"},
        "pixelPresentation":{"frame":{"ordinal":ordinal,"timeUs":10,"drawId":7,"outcome":"presented"},
            "sequence":3,"configurationId":5,"drawId":7},
        "layoutDocumentCoherent":true,"captureId":"cap-one",
        "readiness":{"appReady":true,"currentWorkSettled":true,"frameCurrent":true,"nativeAssetReadinessAvailable":true,"timeUs":10},
        "resources":{"requiredAssetsReady":true,"pendingIds":[],"allowedPendingAssets":[],"resourceRevision":4},
        "requiredStateRevision":4,"validatedStateRevision":4,"timingDeterministic":true,"scale":1.0,
        "physicalWidth":640,"physicalHeight":480,"renderer":{"kind":"software"},"allowedPendingAssets":[]})).unwrap()
}

#[test]
fn identities_capture_paths_and_topology_enforce_integrity() {
    let t = tree(3, 9);
    assert!(t.validate_frame(&frame(3, 9)).is_ok());
    assert!(t.validate_frame(&frame(4, 9)).is_err());
    assert!(t.validate_frame(&frame(3, 8)).is_err());
    let mut bad = frame(3, 9);
    bad.build_id = "build-two".into();
    assert!(t.validate_frame(&bad).is_err());

    // Capture paths scope named surfaces and reject forged paths.
    let main = CapturePaths::new("cap-one", "main").unwrap();
    let named = CapturePaths::new("cap-one", "cap-one.png").unwrap();
    assert_eq!(main.png(), "captures/cap-one.png");
    assert_eq!(named.png(), "captures/surfaces/cap-one.png/cap-one.png");
    let decoded = CapturePaths::from_artifact(&named.frame(), ".frame.json").unwrap();
    assert_eq!((decoded.id(), decoded.surface()), ("cap-one", "cap-one.png"));
    for path in ["captures/surfaces/main/cap-one.png", "captures/surfaces/../cap-one.png", "captures/surfaces/a/b/c.png"] {
        assert!(CapturePaths::from_artifact(path, ".png").is_err(), "{path}");
    }

    // Capture validation checks digest, surface, terminal generation monotonicity, and layout coherence.
    let mut f = frame(3, 9);
    let digest = output::digest(&serde_json::to_vec(&t).unwrap());
    f.tree_digest = Some(digest.clone());
    f.png_digest = Some("sha256:aa".into());
    let terminal = json!({"schemaVersion":1,"command":"run","build":{"buildId":"build-one"},"generation":3});
    let later = json!({"schemaVersion":1,"command":"run","build":{"buildId":"build-one"},"generation":4});
    let earlier = json!({"schemaVersion":1,"command":"run","build":{"buildId":"build-one"},"generation":2});
    assert!(f.validate_capture(&t, &main, &digest, &terminal).is_ok());
    assert!(f.validate_capture(&t, &main, &digest, &later).is_ok());
    assert!(f.validate_capture(&t, &main, &digest, &earlier).is_err());
    assert!(f.validate_capture(&t, &main, "sha256:other", &terminal).is_err());
    assert!(f.validate_capture(&t, &named, &digest, &terminal).is_err());
    let mut incoherent = f.clone();
    incoherent.layout_document_coherent = false;
    assert!(incoherent.validate_capture(&t, &main, &digest, &terminal).is_err());

    // Topology rejects duplicates, dangling parents, child-before-parent order, and foreign generations.
    let mut topo = tree(1, 1);
    let mut child = topo.nodes[0].clone();
    child.token = "n1".into();
    child.parent = Some("n0".into());
    topo.nodes.push(child);
    assert_eq!(topo.validate_topology().unwrap(), vec![None, Some(0)]);
    let mut dup = topo.clone(); dup.nodes[1].token = "n0".into(); assert!(dup.validate_topology().is_err());
    let mut dangling = topo.clone(); dangling.nodes[1].parent = Some("absent".into()); assert!(dangling.validate_topology().is_err());
    let mut reversed = topo.clone(); reversed.nodes.swap(0, 1); assert!(reversed.validate_topology().is_err());
    let mut foreign = topo; foreign.nodes[1].generation = 2; assert!(foreign.validate_topology().is_err());
}

#[test]
fn historical_publication_validates_atomically_and_handles_large_pixels() {
    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 16 * 1024 * 1024).unwrap();
    let live_status = || HistoricalStatus { satisfies_failure_revision: Some(true), readiness: Some(json!({"appReady":true})), tree_role: "failure-tree" };
    let hist_status = || HistoricalStatus { satisfies_failure_revision: None, readiness: None, tree_role: "historical-tree" };

    // Mismatched pair mutates nothing.
    assert!(publish_historical(&mut out, &tree(3, 9), &frame(3, 8), None, live_status()).is_err());
    assert!(!dir.0.join("failure").exists());

    // Live publication + large (>8 MiB JSON cap) pixels + idempotent recovery.
    let pixels = vec![0xAB_u8; 8 * 1024 * 1024 + 1];
    let live = publish_historical(&mut out, &tree(3, 9), &frame(3, 9), Some(&pixels), live_status()).unwrap();
    assert_eq!(live["pixels"], "failure/last-valid.png");
    publish_historical(&mut out, &tree(3, 9), &frame(3, 9), Some(&pixels), hist_status()).unwrap();
    assert!(publish_historical(&mut out, &tree(3, 9), &frame(3, 9), Some(b"different"), hist_status()).is_err());
    assert_eq!(recover(&mut out).unwrap()["available"], true);
    assert_eq!(std::fs::read(dir.0.join("failure/last-valid.png")).unwrap().len(), pixels.len());
}

#[test]
fn recovery_completes_half_published_skips_empty_and_rejects_corrupt_checkpoints() {
    let write_pair = |out: &mut Output, g: u64, o: u64, t: &TreeEvidence, f: &FrameEvidence| {
        out.json(&format!("evidence/generation-{g:010}-frame-{o:010}.tree.json"), "validation-tree", &serde_json::to_value(t).unwrap()).unwrap();
        out.json(&format!("evidence/generation-{g:010}-frame-{o:010}.frame.json"), "validation-frame", &serde_json::to_value(f).unwrap()).unwrap();
    };

    // Half-published failure tree pins its generation even when a newer generation exists.
    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 1024 * 1024).unwrap();
    write_pair(&mut out, 1, 1, &tree(1, 1), &frame(1, 1));
    out.json("failure/tree.json", "failure-tree", &serde_json::to_value(tree(1, 1)).unwrap()).unwrap();
    let before = std::fs::read(dir.0.join("failure/tree.json")).unwrap();
    write_pair(&mut out, 2, 1, &tree(2, 1), &frame(2, 1));
    assert_eq!(recover(&mut out).unwrap()["available"], true);
    assert_eq!(std::fs::read(dir.0.join("failure/tree.json")).unwrap(), before);
    let saved: Value = serde_json::from_slice(&read_evidence(&dir.0.join("failure/frame.json")).unwrap()).unwrap();
    assert_eq!((saved["generation"].as_u64(), saved["historical"].as_bool(), saved["satisfiesFailureRevision"].is_null()), (Some(1), Some(true), true));

    // Skips newest empty post-fault document to select last complete checkpoint.
    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 1024 * 1024).unwrap();
    write_pair(&mut out, 1, 2, &tree(1, 2), &frame(1, 2));
    let mut empty = tree(1, 3); empty.nodes.clear();
    write_pair(&mut out, 1, 3, &empty, &frame(1, 3));
    assert_eq!(recover(&mut out).unwrap()["available"], true);
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.0.join("failure/frame.json")).unwrap()).unwrap();
    assert_eq!(saved["validationFrame"]["ordinal"], 2);

    // Rejects corrupt pixel digest, corrupt nonempty checkpoint, and mismatched empty pair.
    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 1024 * 1024).unwrap();
    let mut bad_cap = frame(1, 1); bad_cap.capture_id = Some("cap-one".into()); bad_cap.png_digest = Some("sha256:bad".into());
    out.json("captures/cap-one.frame.json", "capture-frame", &serde_json::to_value(&bad_cap).unwrap()).unwrap();
    out.bytes("captures/cap-one.png", "capture-pixels", b"png").unwrap();
    write_pair(&mut out, 1, 1, &tree(1, 1), &frame(1, 1));
    assert!(recover(&mut out).is_err());

    let dir = Directory::new();
    let mut out = Output::create(&dir.0, 1024 * 1024).unwrap();
    let mut bad = tree(1, 2); bad.nodes.push(bad.nodes[0].clone());
    write_pair(&mut out, 1, 2, &bad, &frame(1, 2));
    assert_eq!(recover(&mut out).unwrap_err().code, "E_OUTPUT_IO");
    assert!(!dir.0.join("failure").exists());
}
