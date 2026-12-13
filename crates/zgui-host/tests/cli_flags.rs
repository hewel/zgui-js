use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

const ENTRY: &str = "export const hostApiVersion = 1; export function mount() { throw Error('must not mount'); }";
const MAP: &str = r#"{"version":3,"sources":[],"names":[],"mappings":""}"#;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "zgui-{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Bundle {
    directory: TempDir,
}
impl Bundle {
    fn new(entry: &str, extra: Value, artifacts: &[(&str, &str)]) -> Self {
        let directory = TempDir::new("preflight");
        let path = &directory.0;
        let style_system = json!({"name":"lightningcss", "profile":"lightningcss-v1", "configDigest":digest(b"test")});
        let build_info = json!({"styleSystem":style_system}).to_string();
        let mut digests = serde_json::Map::new();
        for (name, contents) in [("app.mjs", entry), ("app.mjs.map", MAP), ("build-info.json", &build_info)]
            .into_iter()
            .chain(artifacts.iter().copied())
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
        let mut cmd = host();
        cmd.args(["preflight", "--bundle"]).arg(&self.directory.0);
        cmd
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
    assert!(!stderr.contains("session-disposed") && !stderr.contains("dev-memory-leak-warning"), "{stderr}");
}

fn fails(output: Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "expected failure: {message}");
    assert!(stderr.contains(message), "expected {message:?}, got {stderr}");
}

#[test]
fn help_version_and_cli_flag_validation() {
    for flag in ["--help", "-h"] {
        let output = host().arg(flag).output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        for needle in ["Usage: zgui-host", "--width", "--height", "--title", "--max-js-heap-bytes", "--max-js-stack-bytes", "--max-js-turn-ms", "--extensions-overlay", "--bytecode-cache-dir", "preflight --bundle <DIR>"] {
            assert!(stdout.contains(needle), "missing {needle} in help: {stdout}");
        }
    }
    let version = host().args(["--version", "--json"]).output().unwrap();
    assert!(version.status.success());
    let parsed: Value = serde_json::from_slice(&version.stdout).unwrap();
    assert_eq!((parsed["name"].as_str(), parsed["hostApiVersion"].as_u64(), parsed["schemaVersion"].as_u64(), parsed["preflight"].as_bool()),
        (Some("zgui-host"), Some(1), Some(2), Some(true)));
    assert_eq!(parsed["engine"], "Ibex");
    assert_eq!(parsed["engineVersion"], js_runtime::engine_version());
    assert_eq!(parsed["engineAbi"], js_runtime::engine_abi_tag());
    assert_eq!(parsed["bytecodeFormat"], "ibex-ibc-v1");

    let preflight_help = host().args(["preflight", "-h"]).output().unwrap();
    assert!(preflight_help.status.success());
    assert_eq!(String::from_utf8_lossy(&preflight_help.stdout).trim(), "Usage: zgui-host preflight --bundle <DIR>");
    fails(host().arg("preflight").output().unwrap(), "--bundle");

    for args in [
        &["--width", "0"][..], &["--height", "-10"][..], &["--title", "   "][..],
        &["--max-js-heap-bytes", "0"][..], &["--max-js-stack-bytes", "0"][..], &["--max-js-turn-ms", "0"][..],
        &["--extensions-overlay", "/tmp/nonexistent-overlay.json"][..],
    ] {
        assert!(!host().args(args).output().unwrap().status.success(), "expected failure for {args:?}");
    }
    for (args, expected) in [
        (&["--max-js-heap-bytes", "16777215"][..], "between 16777216 and 1073741824 bytes"),
        (&["--max-js-heap-bytes", "1073741825"][..], "between 16777216 and 1073741824 bytes"),
        (&["--max-js-stack-bytes", "32767"][..], "between 32768 and 16777216 bytes"),
        (&["--max-js-stack-bytes", "16777217"][..], "between 32768 and 16777216 bytes"),
        (&["--max-js-turn-ms", "49"][..], "between 50 and 60000 ms"),
        (&["--max-js-turn-ms", "60001"][..], "between 50 and 60000 ms"),
        (&["--bind-socket"][..], "requires name=path"),
        (&["--bind-socket", "niri"][..], "requires name=path"),
        (&["--bind-socket", "2niri=/run/niri.sock"][..], "requires a valid name"),
        (&["--bind-socket", "niri=$XDG_RUNTIME_DIR/niri.sock"][..], "canonical absolute path"),
        (&["--bind-socket", "niri=/run/../niri.sock"][..], "canonical absolute path"),
        (&["--bind-socket", "niri=/run/a", "--bind-socket", "niri=/run/b"][..], "duplicate --bind-socket name"),
        (&["--bind-image-prefix"][..], "requires name=dir"),
        (&["--bind-image-prefix", "2artwork=/media"][..], "requires a valid name"),
        (&["--bind-image-prefix", "artwork=media"][..], "canonical absolute path"),
        (&["--bind-image-prefix", "artwork=/media/../cache"][..], "canonical absolute path"),
        (&["--bind-image-prefix", "artwork=/media/"][..], "canonical absolute path"),
        (&["--bind-image-prefix", "artwork=/one", "--bind-image-prefix", "artwork=/two"][..], "duplicate --bind-image-prefix name"),
    ] {
        fails(host().args(args).output().unwrap(), expected);
    }
    for args in [
        ["--max-js-heap-bytes", "16777216"],
        ["--max-js-heap-bytes", "1073741824"],
        ["--max-js-stack-bytes", "32768"],
        ["--max-js-stack-bytes", "16777216"],
        ["--max-js-turn-ms", "50"],
        ["--max-js-turn-ms", "60000"],
    ] {
        let output = host().args(args).arg("--help").output().unwrap();
        assert!(output.status.success(), "rejected {args:?}: {output:?}");
    }
    for (args, expected) in [
        (&["--bogus"][..], "unknown"),
        (&["--bundle", "--max-js-heap-bytes"][..], "missing value for --bundle"),
        (&["--bundle", "unused", "--bundle", "unused"][..], "duplicate"),
        (&["--bundle", "unused", "--max-js-heap-bytes", "83886080"][..], "unknown"),
        (&["--bundle", "unused", "--max-js-stack-bytes", "2097152"][..], "unknown"),
        (&["--bundle", "unused", "--max-js-turn-ms", "2000"][..], "unknown"),
    ] {
        fails(host().arg("preflight").args(args).output().unwrap(), expected);
    }
}

#[test]
fn smoke_module_accepts_reduced_motion_and_path_binding_flags() {
    let dir = TempDir::new("smoke-flags");
    let path = dir.0.join("smoke.mjs");
    fs::write(&path, "export function runSmoke() { return 'solid-smoke:ok'; }").unwrap();
    let result = host()
        .args([
            "--reduced-motion",
            "--bind-socket", "niri=/run/user/42/niri.sock",
            "--bind-socket", "status_2=/run/user/42/status=value.sock",
            "--bind-image-prefix", "artwork=/run/user/42/empty-artwork",
            "--bind-image-prefix", "cache_2=/run/user/42/cache=value",
            "--smoke-module",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "solid-smoke:ok");
}

#[test]
fn live_date_uses_system_rules_for_instants_and_civil_times() {
    let dir = TempDir::new("date");
    let path = dir.0.join("date.mjs");
    let check = |zone: &str, script: &str| {
        fs::write(&path, format!(r#"
            export function runSmoke() {{
                function eq(a, b) {{ if (a !== b) throw Error(`expected ${{b}}, got ${{a}}`); }}
                {script}
                return 'solid-smoke:ok';
            }}
        "#)).unwrap();
        passes(host().env("TZ", zone).arg("--smoke-module").arg(&path).output().unwrap());
    };
    for zone in ["Asia/Shanghai", "CST-8"] {
        check(zone, r#"
            const d = new Date("2026-01-31T17:02:03Z");
            eq(d.getTimezoneOffset(), -480);
            eq(d.getHours(), 1);
            eq(d.getDate(), 1);
            eq(d.getMonth(), 1);
            eq(d.getUTCHours(), 17);
            eq(d.toString().includes("01:02:03 GMT+0800"), true);
            eq(Date.parse(d.toString()), d.getTime());
            eq(Date.parse("2026-02-01T01:02:03"), d.getTime());
            eq(Date.parse("2026-02-01"), Date.UTC(2026, 1, 1));
            eq(Date.parse("2026-02-01T01:02:03+08:00"), d.getTime());
        "#);
    }
    check("Asia/Shanghai", r#"
        eq(new Date("1991-07-01T00:00Z").getTimezoneOffset(), -540);
        eq(new Date("1992-07-01T00:00Z").getTimezoneOffset(), -480);
        eq(new Date(8640000000000000).getHours(), 8);
        eq(new Date(275760, 8, 13, 8).getTime(), 8640000000000000);
        eq(new Date(-8640000000000000).getHours(), 8);
        eq(new Date(NaN).toString(), "Invalid Date");
    "#);
    check("America/New_York", r#"
        const d = new Date(2026, 2, 7, 12);
        eq(d.getTimezoneOffset(), 300);
        const before = d.getTime();
        d.setDate(8);
        eq(d.getHours(), 12);
        eq(d.getTimezoneOffset(), 240);
        eq(d.getTime() - before, 23 * 3600000);
        eq(new Date(2026, 2, 8, 2, 30).toISOString(), "2026-03-08T07:30:00.000Z");
        eq(Date.parse("2026-11-01T01:30"), Date.UTC(2026, 10, 1, 5, 30));
        eq(new Date("2026-11-01T06:30Z").getTimezoneOffset(), 300);
    "#);
}

#[test]
fn intl_uses_desktop_defaults_and_keeps_zone_rules_across_dates() {
    let dir = TempDir::new("intl");
    let path = dir.0.join("intl.mjs");
    fs::write(&path, r#"
        export function runSmoke() {
            function eq(a, b) { if (a !== b) throw Error(`expected ${b}, got ${a}`); }
            eq(Intl.getCanonicalLocales(["ZH-cn", "zh-CN"]).join(","), "zh-CN");
            eq(new Intl.NumberFormat().format(1234.5), "1.234,5");
            const opts = { timeStyle: "short" };
            const local = new Intl.DateTimeFormat(undefined, opts);
            eq(local.resolvedOptions().locale, "de-DE");
            eq(local.resolvedOptions().timeZone, "Asia/Shanghai");
            const winter = Date.UTC(2026, 0, 1, 17, 30);
            const summer = Date.UTC(2026, 6, 1, 17, 30);
            eq(local.format(winter), "01:30");
            eq(new Date(winter).toLocaleTimeString(undefined, opts), "01:30");
            const ny = new Intl.DateTimeFormat("en-GB", { ...opts, timeZone: "America/New_York" });
            eq(ny.format(winter), "12:30");
            eq(ny.format(summer), "13:30");
            for (let i = 0; i < 70; ++i) {
                new Intl.DateTimeFormat("en-GB", { timeZone: "+" + String(i % 24).padStart(2, "0") + ":0" + Math.floor(i / 24) });
            }
            eq(ny.format(summer), "13:30");
            eq(ny.resolvedOptions().timeZone, "America/New_York");
            let invalid = false;
            try { new Intl.DateTimeFormat("en", { timeZone: "Not/AZone" }); }
            catch (err) { invalid = err instanceof RangeError; }
            eq(invalid, true);
            return "solid-smoke:ok";
        }
    "#).unwrap();
    passes(host().env("TZ", "Asia/Shanghai").env("LC_ALL", "de_DE.UTF-8")
        .arg("--smoke-module").arg(path).output().unwrap());
}

#[test]
fn preflight_date_ignores_the_live_time_zone_in_ui_and_workers() {
    let check = r#"
        if (new Date(0).getTimezoneOffset() !== 0 || new Date(1970, 0, 1).getTime() !== 0)
            throw Error("ambient Date time zone leaked");
        const fmt = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
        if (fmt.resolvedOptions().timeZone !== "UTC" || fmt.resolvedOptions().locale !== "en-US")
            throw Error("ambient Intl defaults leaked");
        if (fmt.format() !== fmt.format(0) || new Date().getTime() !== 0)
            throw Error("ambient clock leaked");
    "#;
    let bundle = Bundle::new(
        &format!("{check}\n{ENTRY}"),
        json!({"workers":[{"name":"bg","path":"worker.mjs","sourceMap":"worker.mjs.map"}]}),
        &[("worker.mjs", check), ("worker.mjs.map", MAP)],
    );
    passes(bundle.command().env("TZ", "Asia/Shanghai").env("LC_ALL", "zh_CN.UTF-8").output().unwrap());
}

#[test]
fn preflight_validates_startup_globals_authority_and_font_hermeticity() {
    passes(Bundle::new(ENTRY, json!({}), &[]).run(&[]));
    passes(Bundle::new(ENTRY, json!({"capabilities":{"shellSurfaces":true}}), &[]).run(&[]));
    let no_live_auth = format!(
        "if (__zguiServices.getAuthorizedEndpoint('peer') !== null || __zguiServices.getAuthorizedImagePrefix('artwork') !== null) throw Error('live authority'); {ENTRY}"
    );
    passes(Bundle::new(&no_live_auth, json!({
        "capabilities": {"namedSockets":["peer"], "namedImagePrefixes":["artwork"], "unixSockets":["$XDG_RUNTIME_DIR/example/$WAYLAND_DISPLAY"]}
    }), &[]).run(&[]));

    let primary = format!("if (typeof mountRoot !== 'object' || typeof __zgui.getWindowState !== 'function') throw Error('missing window globals'); {ENTRY}");
    let pure_shell = format!("if (typeof __zgui !== 'undefined' || typeof mountRoot !== 'undefined') throw Error('unexpected primary globals'); {ENTRY}");
    for cap in ["shellSurfaces", "sessionLock"] {
        passes(Bundle::new(&pure_shell, json!({"capabilities":{(cap):true}}), &[]).run(&[]));
        passes(Bundle::new(&primary, json!({"capabilities":{(cap):true}, "window":{"title":"Main"}}), &[]).run(&[]));
    }
    passes(Bundle::new(&primary, json!({}), &[]).run(&[]));

    // Unregistered & undeclared system fonts rejected hermetically.
    fails(Bundle::new(ENTRY, json!({"styles":["app.css"]}), &[("app.css", "text { font-family: DefinitelyUnregistered, sans-serif; }")]).run(&[]), "FONT_FAMILY_UNREGISTERED");
    let sys_dir = TempDir::new("sys-fonts");
    let fonts = sys_dir.0.join("system-fonts");
    fs::create_dir(&fonts).unwrap();
    fs::write(fonts.join("NotoSans-Regular.ttf"), include_bytes!("../../../preview/fonts/NotoSans-Regular.ttf")).unwrap();
    let config = sys_dir.0.join("fonts.conf");
    fs::write(&config, format!(r#"<?xml version="1.0"?><!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd"><fontconfig><dir>{}</dir></fontconfig>"#, fonts.display())).unwrap();
    let sys_bundle = Bundle::new(ENTRY, json!({"styles":["app.css"]}), &[("app.css", "text { font-family: 'Noto Sans', sans-serif; }")]);
    fails(sys_bundle.command().env("FONTCONFIG_FILE", config).output().unwrap(), "FONT_FAMILY_UNREGISTERED: \"Noto Sans\"");
}

#[test]
fn preflight_enforces_ui_worker_chunk_budgets_and_source_mapped_bootstrap_errors() {
    // Standard rejects 144 MiB of backing stores; Extended admits it.
    let heavy_entry = format!("globalThis.retained = new Uint8Array(144 * 1024 * 1024); {ENTRY}");
    fails(Bundle::new(&heavy_entry, json!({}), &[]).run(&[]), "out of memory");
    passes(Bundle::new(&heavy_entry, json!({"resourceProfile":"extended"}), &[]).run(&[]));

    // Worker bootstrap uses the selected worker default, not the UI budget.
    let worker = |profile: Option<&str>, module| {
        let mut manifest = json!({"workers":[{"name":"bg","path":"worker.mjs","sourceMap":"worker.mjs.map"}]});
        if let Some(profile) = profile {
            manifest["resourceProfile"] = json!(profile);
        }
        Bundle::new(ENTRY, manifest, &[("worker.mjs", module), ("worker.mjs.map", MAP)]).run(&[])
    };
    let fits_extended = "globalThis.retained = new Uint8Array(48 * 1024 * 1024);";
    fails(worker(None, fits_extended), "E_WORKER_OOM");
    passes(worker(Some("extended"), fits_extended));
    fails(worker(Some("extended"), "globalThis.retained = new Uint8Array(72 * 1024 * 1024);"), "E_WORKER_OOM");

    let multi_workers = [("one", "one.mjs", "one.mjs.map"), ("two", "two.mjs", "two.mjs.map"), ("three", "three.mjs", "three.mjs.map")];
    let decls: Vec<_> = multi_workers.iter().map(|(n, p, m)| json!({"name":n,"path":p,"sourceMap":m})).collect();
    let files: Vec<_> = multi_workers.iter().flat_map(|(_, p, m)| [(*p, "export {};"), (*m, MAP)]).collect();
    passes(Bundle::new(ENTRY, json!({"workers": decls}), &files).run(&[]));

    // Lazy chunks compile without evaluating, respect remaining heap, and report source-mapped errors.
    let map = r#"{"version":3,"sources":["src/lazy.ts"],"names":[],"mappings":"AAAA"}"#;
    let chunks = json!({"chunks":[{"path":"chunks/lazy.mjs","sourceMap":"chunks/lazy.mjs.map"}]});
    let chunk_bundle = |src| Bundle::new(ENTRY, chunks.clone(), &[("chunks/lazy.mjs", src), ("chunks/lazy.mjs.map", map)]);
    passes(chunk_bundle("throw Error('too early'); export const lazy = 1;").run(&[]));
    fails(chunk_bundle("export const lazy = ;").run(&[]), "src/lazy.ts:1:1");
    fails(chunk_bundle("import './missing.mjs';").run(&[]), "not in the sealed chunk graph");

    let tight_entry = format!("globalThis.retained = new Uint8Array(127 * 1024 * 1024); {ENTRY}");
    let big_chunk = format!("export const content = '{}';", "x".repeat(2 * 1024 * 1024));
    fails(Bundle::new(&tight_entry, json!({"chunks":[{"path":"chunks/d.mjs","sourceMap":"chunks/d.mjs.map"}]}), &[("chunks/d.mjs", &big_chunk), ("chunks/d.mjs.map", MAP)]).run(&[]), "out of memory");
    passes(Bundle::new(&tight_entry, json!({"resourceProfile":"extended","chunks":[{"path":"chunks/d.mjs","sourceMap":"chunks/d.mjs.map"}]}), &[("chunks/d.mjs", &big_chunk), ("chunks/d.mjs.map", MAP)]).run(&[]));

    // Source-mapped top-level rejection and forbidden host calls during bootstrap.
    let src_map = r#"{"version":3,"sources":["src/start.ts"],"names":[],"mappings":"AAAA"}"#;
    for snippet in [
        "Promise.reject(Error('bootstrap rejected'));",
        "__zguiServices.readTextAsset('data.txt');",
        "Promise.resolve().then(() => __zguiServices.readTextAsset('data.txt'));",
    ] {
        let entry = format!("{snippet}\n{ENTRY}");
        fails(Bundle::new(&entry, json!({}), &[("app.mjs.map", src_map)]).run(&[]), "src/start.ts:1:1");
    }
}
