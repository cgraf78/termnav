mod common;

use std::io::Write;
use std::process::{Command, Stdio};

fn termnav() -> Command {
    Command::new(env!("CARGO_BIN_EXE_termnav"))
}

#[test]
fn version_is_traceable() {
    let output = termnav().arg("version").output().expect("run termnav");

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("version is utf-8");
    let fields = stdout.trim().split('-').collect::<Vec<_>>();
    assert!(stdout.starts_with("termnav "));
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[2].len(), 8);
}

#[test]
fn top_level_help_lists_the_cohesive_surface() {
    let output = termnav().arg("--help").output().expect("run termnav");

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("help is utf-8");
    for command in [
        "navigate",
        "relay",
        "ssh",
        "link-host",
        "tmux",
        "nvim",
        "open-url",
        "vscode",
        "eza",
        "asset-path",
    ] {
        assert!(
            stdout.contains(command),
            "missing {command:?} in {stdout:?}"
        );
    }
}

#[test]
fn asset_path_resolves_only_existing_assets_below_the_provider_root() {
    let root = std::env::temp_dir().join(format!("termnav-assets-{}", std::process::id()));
    let asset = root.join("lib/termnav/wezterm/link-routes.lua");
    std::fs::create_dir_all(asset.parent().expect("asset parent")).expect("create asset root");
    std::fs::write(&asset, "return {}\n").expect("write asset");

    let output = termnav()
        .args(["asset-path", "lib/termnav/wezterm/link-routes.lua"])
        .env("TERMNAV_ASSET_ROOT", &root)
        .output()
        .expect("resolve installed asset");
    assert!(output.status.success());
    // The provider intentionally returns a canonical path so consumers cannot
    // escape the configured asset root through symlinks. macOS exposes its
    // temporary directory through `/var` while canonicalization resolves that
    // prefix to `/private/var`, so compare canonical paths on every platform.
    let expected_asset = asset.canonicalize().expect("canonicalize asset path");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        expected_asset.display().to_string()
    );

    for relative in ["../outside", "/tmp/outside", "missing"] {
        let output = termnav()
            .args(["asset-path", relative])
            .env("TERMNAV_ASSET_ROOT", &root)
            .output()
            .expect("reject unsafe or missing asset");
        assert_eq!(output.status.code(), Some(1), "relative={relative:?}");
    }

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn asset_path_follows_the_installed_executable_shim() {
    let root = common::temporary_root("asset-shim");
    let install = root.join("provider");
    let executable = install.join("bin/termnav");
    let shim = root.join("user/bin/termnav");
    let relative = "examples/herdr.toml";
    let asset = install.join(relative);
    for path in [&executable, &shim, &asset] {
        std::fs::create_dir_all(path.parent().unwrap()).expect("create fixture directory");
    }
    // As with common::write_executable, keep the writer out of the parallel
    // test process. Another test's fork can otherwise hold the writer open
    // until exec and make this launch fail with ETXTBSY.
    assert!(
        Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_termnav"))
            .arg(&executable)
            .status()
            .expect("copy fixture binary")
            .success()
    );
    std::fs::write(&asset, "# Fixture config\n").expect("install fixture asset");
    std::os::unix::fs::symlink("../../provider/bin/termnav", &shim).expect("link executable shim");

    for launcher in [&executable, &shim] {
        let output = Command::new(launcher)
            .args(["asset-path", relative])
            .env_remove("TERMNAV_ASSET_ROOT")
            .output()
            .expect("run installed Termnav");
        assert!(
            output.status.success(),
            "{}: {}",
            launcher.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            asset.canonicalize().unwrap().display().to_string()
        );
    }
    std::fs::remove_dir_all(root).expect("remove fixture install");
}

#[test]
fn nvim_open_cli_rejects_arguments_beyond_its_wire_arity() {
    let arguments = ["nvim", "open", "cli", "file", "cwd", "extra"];
    let output = termnav()
        .args(arguments)
        .output()
        .expect("validate open arity");
    assert_eq!(output.status.code(), Some(2), "arguments={arguments:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("accepts"));
}

#[test]
fn follow_click_stdin_is_bounded_by_lines_and_bytes() {
    for input in ["x\n".repeat(12), "x".repeat(65 * 1024)] {
        let mut child = termnav()
            .args(["tmux", "follow-click", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start follow-click");
        child
            .stdin
            .take()
            .expect("follow-click stdin")
            .write_all(input.as_bytes())
            .expect("write follow-click input");
        let output = child.wait_with_output().expect("wait for follow-click");
        assert_eq!(output.status.code(), Some(2));
    }
}

#[test]
fn follow_click_stdin_mode_rejects_mixed_arguments() {
    let output = termnav()
        .args(["tmux", "follow-click", "--stdin", "extra"])
        .output()
        .expect("validate stdin mode");
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn unknown_command_is_a_usage_error() {
    let output = termnav()
        .arg("definitely-not-a-command")
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn leaf_commands_expose_help_and_reject_extra_arguments() {
    for arguments in [&["asset-path", "--help"][..], &["link-host", "--help"][..]] {
        let output = termnav().args(arguments).output().expect("run leaf help");
        assert!(output.status.success(), "arguments={arguments:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("usage:"));
    }

    let output = termnav()
        .args(["version", "extra"])
        .output()
        .expect("reject version argument");
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn pane_navigation_without_tmux_is_an_owned_terminal_noop() {
    let output = termnav()
        .args(["navigate", "pane-select", "left"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn parent_navigation_requires_exact_client_identity() {
    let output = termnav()
        .args(["navigate", "pane-select", "left", "--parent"])
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--client-pid"));
}

#[test]
fn relay_send_declines_without_an_advertised_parent() {
    let output = termnav()
        .args(["relay", "send", "pane-select", "left"])
        .env_remove("TERMNAV_PARENT_RELAY")
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn relay_send_does_not_borrow_a_stale_parent_for_an_exact_client() {
    let output = termnav()
        .args([
            "relay",
            "send",
            "pane-select",
            "left",
            "--client-pid",
            "2147483647",
            "--client-tty",
            "/dev/null",
        ])
        .env("TERMNAV_PARENT_RELAY", "/tmp/termnav-stale-parent.sock")
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
}

#[test]
fn malformed_relay_arguments_are_usage_errors() {
    for arguments in [
        &[
            "relay",
            "send",
            "--client-pid",
            "nope",
            "pane-select",
            "left",
        ][..],
        &["relay", "commit", "--tmux-socket"][..],
    ] {
        let output = termnav().args(arguments).output().expect("run termnav");

        assert_eq!(output.status.code(), Some(2), "arguments: {arguments:?}");
        assert!(output.stdout.is_empty(), "arguments: {arguments:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("usage: termnav relay"),
            "arguments: {arguments:?}"
        );
    }
}

#[test]
fn legacy_navigation_action_names_are_not_public_commands() {
    for arguments in [
        &["navigate", "pane", "left"][..],
        &["navigate", "window", "next"][..],
        &["navigate", "move-window", "right"][..],
        &["relay", "send", "pane", "left"][..],
        &["relay", "send", "window", "next"][..],
        &["relay", "send", "move", "right"][..],
    ] {
        let output = termnav()
            .args(arguments)
            .output()
            .expect("reject legacy navigation action");

        assert_eq!(output.status.code(), Some(2), "arguments: {arguments:?}");
        assert!(output.stdout.is_empty(), "arguments: {arguments:?}");
    }
}

#[test]
fn pane_move_is_a_cardinal_only_public_action() {
    let valid = termnav()
        .args(["navigate", "pane-move", "left"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("run pane move");
    assert_eq!(valid.status.code(), Some(3));

    for direction in ["next", "previous", "diagonal"] {
        let output = termnav()
            .args(["navigate", "pane-move", direction])
            .output()
            .expect("reject invalid pane-move direction");
        assert_eq!(output.status.code(), Some(2), "direction={direction}");
    }
}

#[test]
fn navigation_continuations_round_trip_and_fail_closed() {
    let initial = termnav()
        .args(["navigate", "--emit-continuation", "pane-select", "left"])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("run initial navigation");
    assert!(initial.status.success());
    let continuation = String::from_utf8(initial.stdout)
        .expect("continuation is utf-8")
        .trim()
        .to_owned();
    let parsed: serde_json::Value =
        serde_json::from_str(&continuation).expect("continuation is JSON");
    assert_eq!(parsed["version"], 1);

    let resumed = termnav()
        .args([
            "navigate",
            "--emit-continuation",
            "pane-select",
            "right",
            "--continuation",
            &continuation,
        ])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("resume navigation");
    assert!(resumed.status.success());
    serde_json::from_slice::<serde_json::Value>(&resumed.stdout)
        .expect("resumed continuation is JSON");

    let expired = r#"{"version":1,"expires_at_monotonic_ms":0,"client":null,"scope":null}"#;
    let refreshed = termnav()
        .args([
            "navigate",
            "--emit-continuation",
            "pane-select",
            "left",
            "--continuation",
            expired,
        ])
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .expect("refresh expired continuation");
    assert!(refreshed.status.success());

    for arguments in [
        vec![
            "navigate",
            "pane-select",
            "left",
            "--continuation",
            "not-json",
        ],
        vec![
            "navigate",
            "pane-select",
            "left",
            "--parent",
            "--continuation",
            expired,
        ],
        vec![
            "navigate",
            "pane-select",
            "left",
            "--client-pid",
            "123",
            "--client-tty",
            "/dev/pts/1",
            "--client-created",
            "456",
            "--client-termtype",
            "tmux-256color",
            "--source-socket",
            "/tmp/tmux.sock",
            "--source-pane",
            "%1",
            "--continuation",
            expired,
        ],
    ] {
        let output = termnav().args(arguments).output().expect("reject state");
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("termnav navigate"));
    }
}

#[test]
fn link_host_uses_the_explicit_remote_context() {
    let output = termnav()
        .arg("link-host")
        .env("TERMNAV_REMOTE_LINK_HOST", "remote.example.invalid")
        .output()
        .expect("run link host");

    assert!(output.status.success());
    assert_eq!(output.stdout, b"remote.example.invalid\n");
}

#[test]
fn link_host_is_not_part_of_the_neovim_namespace() {
    let output = termnav()
        .args(["nvim", "link-host"])
        .output()
        .expect("reject legacy link host namespace");

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("termnav nvim"));
}

#[test]
fn focus_client_name_excludes_the_exact_identity_form() {
    for extra in [
        &["--client-pid", "123"][..],
        &["--client-tty", "/dev/pts/1"][..],
    ] {
        let mut arguments = vec![
            "tmux",
            "focus",
            "watch",
            "--tmux-socket",
            "/tmp/termnav-no-such-server.sock",
            "--client-name",
            "/dev/pts/1",
        ];
        arguments.extend_from_slice(extra);
        let output = termnav().args(&arguments).output().expect("run termnav");

        assert_eq!(output.status.code(), Some(2), "arguments: {arguments:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cannot be combined"),
            "arguments: {arguments:?}"
        );
    }
}

#[test]
fn focus_client_name_must_not_be_empty() {
    let output = termnav()
        .args([
            "tmux",
            "focus",
            "stop",
            "--tmux-socket",
            "/tmp/termnav-no-such-server.sock",
            "--client-name",
            "",
        ])
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("client name must not be empty"));
}

#[test]
fn focus_watch_rejects_bad_timing_before_resolving_the_client() {
    let output = termnav()
        .args([
            "tmux",
            "focus",
            "watch",
            "--tmux-socket",
            "/tmp/termnav-no-such-server.sock",
            "--client-name",
            "/dev/pts/1",
            "--lease-ms",
            "100",
            "--interval-ms",
            "100",
        ])
        .env_remove("TMUX")
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("lease must cover two intervals"));
}

#[test]
fn focus_for_an_unresolvable_named_client_is_a_quiet_no_op() {
    // No server answers here, so the name cannot resolve, as when a detach
    // hook runs after tmux has dropped its client. That is not an error; a
    // departed client's watcher exits on its own next heartbeat. The live
    // missing-name case is covered by the `parse_named_client` unit tests.
    let socket = std::env::temp_dir().join(format!("termnav-absent-{}.sock", std::process::id()));
    let socket = socket.to_str().expect("UTF-8 temp path");
    for command in ["watch", "stop", "sync"] {
        let output = termnav()
            .args([
                "tmux",
                "focus",
                command,
                "--tmux-socket",
                socket,
                "--client-name",
                "/dev/pts/1",
            ])
            .env_remove("TMUX")
            .output()
            .expect("run termnav");

        assert_eq!(output.status.code(), Some(0), "command: {command}");
        assert!(output.stdout.is_empty(), "command: {command}");
        assert!(output.stderr.is_empty(), "command: {command}");
    }
}

#[test]
fn focus_watch_requires_a_client() {
    let output = termnav()
        .args([
            "tmux",
            "focus",
            "watch",
            "--tmux-socket",
            "/tmp/termnav-no-such-server.sock",
        ])
        .output()
        .expect("run termnav");

    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires exact client options"));
}
