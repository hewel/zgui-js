use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf, process::{Command, Output}, sync::atomic::{AtomicUsize, Ordering}};

const ENTRY: &str = "export const hostApiVersion = 1; export function mount() { throw Error('must not mount'); }";
const MAP: &str = r#"{"version":3,"sources":[],"names":[],"mappings":""}"#;

struct TempDirectory(PathBuf);

impl TempDirectory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("zgui-preflight-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

struct Bundle {
    directory: TempDirectory,
}

impl Bundle {
    fn new(entry: &str, extra: Value, artifacts: &[(&str, &str)]) -> Self {
        let directory = TempDirectory::new();
        let path = &directory.0;
        let style_system = json!({"name":"lightningcss", "profile":"lightningcss-v1", "configDigest":digest(b"test")});
        let build_info = json!({"styleSystem":style_system}).to_string();
        let mut digests = serde_json::Map::new();
        for (name, contents) in [("app.mjs", entry), ("app.mjs.map", MAP), ("build-info.json", &build_info)]
            .into_iter().chain(artifacts.iter().copied())
        {
            let file = path.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
            digests.insert(name.into(), json!(digest(contents.as_bytes())));
        }
        let mut manifest = json!({
            "schemaVersion":2, "hostApiVersion":1, "id":"preflight-tests", "entry":"app.mjs",
            "sourceMap":"app.mjs.map", "styles":[], "assets":[], "fonts":[],
            "artifactDigests":digests, "styleSystem":style_system
        });
        manifest.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        manifest["buildId"] = json!(digest(&serde_json::to_vec(&manifest).unwrap()));
        fs::write(path.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        Self { directory }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn command(&self) -> Command {
        let mut command = host();
        command.args(["preflight", "--bundle"]).arg(&self.directory.0);
        command
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn host() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zgui-host"));
    cmd.env_remove("WAYLAND_DISPLAY").env("ZGUI_BACKENDS", "none");
    cmd
}

fn passes(output: Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("session-disposed"), "{stderr}");
    assert!(!stderr.contains("dev-memory-leak-warning"), "{stderr}");
}

fn fails(output: Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "expected failure: {message}");
    assert!(stderr.contains(message), "expected {message:?}, got {stderr}");
}

#[test]
fn preflight_is_advertised_and_requires_a_bundle() {
    let version = host().args(["--version", "--json"]).output().unwrap();
    assert!(version.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&version.stdout).unwrap()["preflight"], true);
    let help = host().arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("preflight --bundle <DIR>"));
    let help = host().args(["preflight", "-h"]).output().unwrap();
    assert!(help.status.success());
    assert_eq!(String::from_utf8_lossy(&help.stdout).trim(), "Usage: zgui-host preflight --bundle <DIR>");
    fails(host().arg("preflight").output().unwrap(), "--bundle");
}

#[test]
fn preflight_validates_without_mounting_or_opening_a_display() {
    passes(Bundle::new(ENTRY, json!({}), &[]).run(&[]));
    passes(Bundle::new(ENTRY, json!({"capabilities":{"shellSurfaces":true}}), &[]).run(&[]));
    let entry = format!(
        "if (__zguiServices.getAuthorizedEndpoint('peer') !== null ||
             __zguiServices.getAuthorizedImagePrefix('artwork') !== null)
             throw Error('preflight has live authority'); {ENTRY}"
    );
    passes(Bundle::new(&entry, json!({
        "capabilities": {
            "namedSockets":["peer"],
            "namedImagePrefixes":["artwork"],
            "unixSockets":["$XDG_RUNTIME_DIR/example/$WAYLAND_DISPLAY"]
        }
    }), &[]).run(&[]));
}

#[test]
fn preflight_exposes_the_declared_startup_globals() {
    let primary = format!(
        "if (typeof mountRoot !== 'object' || typeof __zgui.getWindowState !== 'function') throw Error('missing window globals'); {ENTRY}"
    );
    let pure_shell = format!(
        "if (typeof __zgui !== 'undefined' || typeof mountRoot !== 'undefined') throw Error('unexpected primary window globals'); {ENTRY}"
    );
    for capability in ["shellSurfaces", "sessionLock"] {
        passes(Bundle::new(&pure_shell, json!({"capabilities":{(capability):true}}), &[]).run(&[]));
        passes(Bundle::new(&primary, json!({"capabilities":{(capability):true}, "window":{"title":"Main"}}), &[]).run(&[]));
    }
    passes(Bundle::new(&primary, json!({}), &[]).run(&[]));
}

#[test]
fn preflight_rejects_unregistered_font_families() {
    let bundle = Bundle::new(ENTRY, json!({"styles": ["app.css"]}), &[
        ("app.css", "text { font-family: DefinitelyUnregistered, sans-serif; }"),
    ]);
    fails(bundle.run(&[]), "FONT_FAMILY_UNREGISTERED");
}

#[test]
fn preflight_rejects_undeclared_system_fonts() {
    let bundle = Bundle::new(ENTRY, json!({"styles": ["app.css"]}), &[
        ("app.css", "text { font-family: 'Noto Sans', sans-serif; }"),
    ]);
    let directory = TempDirectory::new();
    let fonts = directory.0.join("system-fonts");
    fs::create_dir(&fonts).unwrap();
    fs::write(fonts.join("NotoSans-Regular.ttf"), include_bytes!("../../../preview/fonts/NotoSans-Regular.ttf")).unwrap();
    let config = directory.0.join("fonts.conf");
    fs::write(&config, format!(r#"<?xml version="1.0"?><!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd"><fontconfig><dir>{}</dir></fontconfig>"#, fonts.display())).unwrap();
    let output = bundle.command().env("FONTCONFIG_FILE", config).output().unwrap();
    fails(output, "FONT_FAMILY_UNREGISTERED: \"Noto Sans\"");
}

#[test]
fn preflight_enforces_the_declared_ui_heap_profile() {
    let entry = format!("globalThis.retained = new Uint8Array(72 * 1024 * 1024); {ENTRY}");
    // The standard profile is the canonical default and is omitted from the seal.
    let standard = Bundle::new(&entry, json!({}), &[]);
    fails(standard.run(&[]), "out of memory");
    passes(Bundle::new(&entry, json!({"resourceProfile":"extended"}), &[]).run(&[]));
}

#[test]
fn preflight_enforces_worker_heap_even_when_ui_has_extended_budget() {
    let worker = "globalThis.retained = new Uint8Array(40 * 1024 * 1024);";
    let bundle = Bundle::new(ENTRY, json!({"resourceProfile":"extended", "workers":[
        {"name":"bg", "path":"worker.mjs", "sourceMap":"worker.mjs.map"}
    ]}), &[("worker.mjs", worker), ("worker.mjs.map", MAP)]);
    let output = bundle.run(&[]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("E_WORKER_OOM"));
    fails(output, "out of memory");
}

#[test]
fn preflight_checks_each_worker_without_consuming_the_session_pool() {
    let workers = [
        ("one", "one.mjs", "one.mjs.map"),
        ("two", "two.mjs", "two.mjs.map"),
        ("three", "three.mjs", "three.mjs.map"),
    ];
    let declarations: Vec<_> = workers.iter().map(|(name, path, map)| {
        json!({"name": name, "path": path, "sourceMap": map})
    }).collect();
    let artifacts: Vec<_> = workers.iter().flat_map(|(_, path, map)| [(*path, "export {};"), (*map, MAP)]).collect();
    passes(Bundle::new(ENTRY, json!({"workers": declarations}), &artifacts).run(&[]));
}

#[test]
fn preflight_compiles_lazy_chunks_without_evaluating_them() {
    let map = r#"{"version":3,"sources":["src/lazy.ts"],"names":[],"mappings":"AAAA"}"#;
    let chunks = json!({"chunks":[{"path":"chunks/lazy.mjs", "sourceMap":"chunks/lazy.mjs.map"}]});
    let bundle = |source| Bundle::new(ENTRY, chunks.clone(), &[
        ("chunks/lazy.mjs", source), ("chunks/lazy.mjs.map", map)
    ]);
    passes(bundle("throw Error('too early'); export const lazy = 1;").run(&[]));
    fails(bundle("export const lazy = ;").run(&[]), "src/lazy.ts:1:1");
    fails(bundle("import './missing.mjs';").run(&[]), "not in the sealed chunk graph");
}

#[test]
fn preflight_compiles_chunks_with_the_heap_left_by_the_entry() {
    let entry = format!("globalThis.retained = new Uint8Array(63 * 1024 * 1024); {ENTRY}");
    let chunk = format!("export const content = '{}';", "x".repeat(2 * 1024 * 1024));
    let bundle = |extended| {
        let mut manifest = json!({"chunks":[{"path":"chunks/data.mjs", "sourceMap":"chunks/data.mjs.map"}]});
        if extended {
            manifest["resourceProfile"] = json!("extended");
        }
        Bundle::new(&entry, manifest, &[("chunks/data.mjs", &chunk), ("chunks/data.mjs.map", MAP)])
    };
    fails(bundle(false).run(&[]), "out of memory");
    passes(bundle(true).run(&[]));
}

#[test]
fn preflight_reports_a_source_mapped_top_level_rejection() {
    let entry = format!("Promise.reject(Error('bootstrap rejected'));\n{ENTRY}");
    let map = r#"{"version":3,"sources":["src/start.ts"],"names":[],"mappings":"AAAA"}"#;
    fails(Bundle::new(&entry, json!({}), &[("app.mjs.map", map)]).run(&[]), "src/start.ts:1:1");
}

#[test]
fn preflight_maps_source_for_forbidden_host_calls_during_bootstrap() {
    let map = r#"{"version":3,"sources":["src/service.ts"],"names":[],"mappings":"AAAA"}"#;
    for call in [
        "__zguiServices.readTextAsset('data.txt');",
        "Promise.resolve().then(() => __zguiServices.readTextAsset('data.txt'));",
    ] {
        let entry = format!("{call}\n{ENTRY}");
        fails(Bundle::new(&entry, json!({}), &[("app.mjs.map", map)]).run(&[]), "src/service.ts:1:1");
    }
}

#[test]
fn preflight_rejects_bad_options_before_loading_the_bundle() {
    for (args, message) in [
        (&["--bogus"][..], "unknown"),
        (&["--bundle", "--max-js-heap-bytes"][..], "missing value for --bundle"),
        (&["--bundle", "unused", "--bundle", "unused"][..], "duplicate"),
        (&["--bundle", "unused", "--max-js-heap-bytes", "83886080"][..], "unknown"),
        (&["--bundle", "unused", "--max-js-stack-bytes", "2097152"][..], "unknown"),
    ] {
        fails(host().arg("preflight").args(args).output().unwrap(), message);
    }
}
