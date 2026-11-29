use std::{
    fs,
    process::{Command, Output},
};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zgui-host"))
        .args(args)
        .output()
        .expect("launch zgui-host CLI")
}

#[test]
fn accepts_repeated_path_binding_flags_without_opening_a_desktop() {
    let path = std::env::temp_dir().join(format!("zgui-socket-binding-{}.mjs", std::process::id()));
    fs::write(
        &path,
        "export function runSmoke() { return 'solid-smoke:ok'; }",
    )
    .expect("write CLI smoke module");
    let result = Command::new(env!("CARGO_BIN_EXE_zgui-host"))
        .args([
            "--bind-socket",
            "niri=/run/user/42/niri.sock",
            "--bind-socket",
            "status_2=/run/user/42/status=value.sock",
            "--bind-image-prefix",
            "artwork=/run/user/42/empty-artwork",
            "--bind-image-prefix",
            "cache_2=/run/user/42/cache=value",
            "--smoke-module",
        ])
        .arg(&path)
        .output();
    fs::remove_file(path).expect("remove CLI smoke module");
    let result = result.expect("launch zgui-host with explicit socket bindings");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn rejects_invalid_or_duplicate_bind_socket_flags() {
    for (args, expected) in [
        (&["--bind-socket"][..], "requires name=path"),
        (&["--bind-socket", "niri"][..], "requires name=path"),
        (
            &["--bind-socket", "2niri=/run/niri.sock"][..],
            "requires a valid name",
        ),
        (
            &["--bind-socket", "niri=$XDG_RUNTIME_DIR/niri.sock"][..],
            "canonical absolute path",
        ),
        (
            &["--bind-socket", "niri=/run/../niri.sock"][..],
            "canonical absolute path",
        ),
        (
            &[
                "--bind-socket",
                "niri=/run/a",
                "--bind-socket",
                "niri=/run/b",
            ][..],
            "duplicate --bind-socket name",
        ),
    ] {
        let result = run(args);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && stderr.contains(expected),
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn rejects_invalid_or_duplicate_bind_image_prefix_flags() {
    let flag = "--bind-image-prefix";
    for (args, expected) in [
        (&[flag][..], "requires name=dir"),
        (&[flag, "artwork"][..], "requires name=dir"),
        (&[flag, "2artwork=/media"][..], "requires a valid name"),
        (&[flag, "artwork=media"][..], "canonical absolute path"),
        (&[flag, "artwork=/media/../cache"][..], "canonical absolute path"),
        (&[flag, "artwork=/media/"][..], "canonical absolute path"),
        (
            &[flag, "artwork=/one", flag, "artwork=/two"][..],
            "duplicate --bind-image-prefix name",
        ),
    ] {
        let result = run(args);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && stderr.contains(expected),
            "{args:?}: {stderr}"
        );
    }
}
