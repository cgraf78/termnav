#![cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Fixture {
    root: PathBuf,
    listener: UnixListener,
}

impl Fixture {
    fn new() -> Self {
        let root = common::socket_root();
        let address = root.join("herdr.sock");
        let listener = UnixListener::bind(&address).unwrap();
        fs::set_permissions(address, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self { root, listener }
    }

    fn command(&self, mode: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_termnav"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HERDR_SOCKET_PATH", self.root.join("herdr.sock"))
            .env("HERDR_ACTIVE_PANE_ID", "w1:p2")
            .env("HERDR_PANE_ID", "w1:p7")
            .args(["navigate", mode, "pane-select", "right"]);
        command
    }

    fn tab_client(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_termnav"));
        command
            .env_clear()
            .env("XDG_STATE_HOME", &self.root)
            .env("HERDR_SOCKET_PATH", self.root.join("herdr.sock"))
            .env("HERDR_ACTIVE_PANE_ID", "w1:p2")
            .args(["navigate", "--herdr-client", "tab-select", "next"]);
        command
    }

    fn run(&self, mut command: Command, results: &[Value]) -> (Output, Vec<Value>) {
        self.run_with(&mut command, results, || {})
    }

    fn run_with(
        &self,
        command: &mut Command,
        results: &[Value],
        mut before_reply: impl FnMut(),
    ) -> (Output, Vec<Value>) {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut requests = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let line = read_request(&stream);
                    if !line.is_empty() {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        if let Some(result) = results.get(requests.len()) {
                            before_reply();
                            writeln!(stream, "{}", json!({"id": request["id"], "result": result}))
                                .unwrap();
                        }
                        requests.push(request);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if child.try_wait().unwrap().is_some() {
                        break;
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        child.wait().unwrap();
                        panic!("timed out waiting for Herdr navigation command");
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fixture socket: {error}"),
            }
        }
        (child.wait_with_output().unwrap(), requests)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn read_request(stream: &UnixStream) -> String {
    // Darwin can inherit O_NONBLOCK from the listener, unlike Linux. Use
    // the same mode and deadline on both, even if the peer already closed.
    stream.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        match reader.read_line(&mut line) {
            Ok(_) => return line,
            Err(err)
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("reading fixture request: {err}"),
        }
    }
}

fn info(pane: &str, name: &str, pid: u32) -> Value {
    json!({
        "type": "pane_process_info",
        "process_info": {"pane_id": pane, "foreground_processes": [{"name": name, "pid": pid}]}
    })
}

fn focus_result(pane: &str, changed: bool) -> Value {
    json!({
        "type": "pane_focus_direction",
        "focus": {
            "source_pane_id": pane, "changed": changed,
            "reason": if changed { Value::Null } else { json!("no_neighbor") }
        }
    })
}

fn code(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn key_from_herdr_shell_focuses_only_the_captured_pane() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(
        fixture.command("--herdr-key"),
        &[info("w1:p2", "bash", 7), focus_result("w1:p2", true)],
    );
    code(&output, 0);
    assert_eq!(requests[0]["method"], "pane.process_info");
    assert_eq!(requests[1]["method"], "pane.focus_direction");
    assert_eq!(
        requests[1]["params"],
        json!({"pane_id":"w1:p2","direction":"right"})
    );
}

#[test]
fn herdr_can_allocate_non_decimal_pane_ids() {
    let fixture = Fixture::new();
    let mut command = fixture.command("--herdr-key");
    command.env("HERDR_ACTIVE_PANE_ID", "wA:pB");
    let (output, requests) = fixture.run(
        command,
        &[info("wA:pB", "bash", 7), focus_result("wA:pB", true)],
    );
    code(&output, 0);
    assert_eq!(requests[1]["params"]["pane_id"], "wA:pB");
}

#[test]
fn herdr_rejects_an_id_that_resolves_to_another_pane() {
    let fixture = Fixture::new();
    let (output, requests) =
        fixture.run(fixture.command("--herdr-key"), &[info("w1:p3", "bash", 7)]);
    code(&output, 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn herdr_flags_reject_continuation_emission() {
    let fixture = Fixture::new();
    let mut command = fixture.command("--herdr-key");
    command.arg("--emit-continuation");
    let (output, requests) = fixture.run(command, &[]);
    code(&output, 2);
    assert!(requests.is_empty());
}

#[test]
fn herdr_client_may_decline_an_exact_shell_without_mutating_the_server() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(fixture.tab_client(), &[info("w1:p2", "zsh", 7)]);
    code(&output, 3);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "pane.process_info");
}

#[test]
fn herdr_tab_client_does_not_decline_an_unregistered_editor() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(fixture.tab_client(), &[info("w1:p2", "nvim", 7)]);
    code(&output, 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn herdr_tab_client_rejects_a_stale_pane_without_fallback() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(fixture.tab_client(), &[info("w1:p3", "zsh", 7)]);
    code(&output, 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn key_from_herdr_forwards_to_neovim_first() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(
        fixture.command("--herdr-key"),
        &[info("w1:p2", "nvim", 7), json!({"type": "ok"})],
    );
    code(&output, 0);
    assert_eq!(requests[1]["method"], "pane.send_keys");
    assert_eq!(
        requests[1]["params"],
        json!({"pane_id":"w1:p2","keys":["ctrl+l"]})
    );
}

#[test]
fn editor_edge_uses_its_own_pane_and_declines_at_outer_edge() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(
        fixture.command("--herdr-pane"),
        &[
            info("w1:p7", "nvim", std::process::id()),
            focus_result("w1:p7", false),
        ],
    );
    code(&output, 3);
    assert_eq!(requests[1]["method"], "pane.focus_direction");
    assert_eq!(requests[1]["params"]["pane_id"], "w1:p7");
}

#[test]
fn key_missing_active_pane_does_not_use_inherited_pane() {
    let fixture = Fixture::new();
    let mut command = fixture.command("--herdr-key");
    command.env_remove("HERDR_ACTIVE_PANE_ID");
    let (output, requests) = fixture.run(command, &[]);
    code(&output, 1);
    assert!(requests.is_empty());
}

#[test]
fn editor_with_stale_socket_and_matching_pane_id_does_not_move_it() {
    let fixture = Fixture::new();
    let (output, requests) =
        fixture.run(fixture.command("--herdr-pane"), &[info("w1:p7", "nvim", 1)]);
    code(&output, 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn failed_foreground_probe_never_defaults_to_shell() {
    let fixture = Fixture::new();
    let (output, requests) = fixture.run(fixture.command("--herdr-key"), &[]);
    code(&output, 1);
    assert_eq!(requests.len(), 1);
}

#[test]
fn explicit_herdr_endpoint_must_be_a_private_owned_socket() {
    let fixture = Fixture::new();
    fs::set_permissions(
        Path::new(&fixture.root).join("herdr.sock"),
        fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let (output, requests) = fixture.run(fixture.command("--herdr-key"), &[]);
    code(&output, 1);
    assert!(requests.is_empty());
}

#[test]
fn socket_replaced_during_routing_does_not_receive_mutation() {
    let fixture = Fixture::new();
    let mut replacement = None;
    let (output, requests) = fixture.run_with(
        &mut fixture.command("--herdr-key"),
        &[info("w1:p2", "bash", 7)],
        || {
            let address = fixture.root.join("herdr.sock");
            fs::rename(&address, fixture.root.join("old.sock")).unwrap();
            let listener = UnixListener::bind(&address).unwrap();
            listener.set_nonblocking(true).unwrap();
            fs::set_permissions(address, fs::Permissions::from_mode(0o600)).unwrap();
            replacement = Some(listener);
        },
    );
    code(&output, 1);
    assert_eq!(requests.len(), 1);
    // An identity probe may connect, but the replacement must not receive
    // any request, even if it belongs to the same user and reuses the PID.
    match replacement.unwrap().accept() {
        Ok((stream, _)) => assert!(read_request(&stream).is_empty()),
        Err(err) if err.kind() == ErrorKind::WouldBlock => {}
        Err(err) => panic!("replacement fixture socket: {err}"),
    }
}

#[test]
fn a_registered_socket_of_another_process_is_not_asked() {
    let fixture = Fixture::new();
    let editor = UnixListener::bind(fixture.root.join("e")).unwrap();
    let socket = fixture.root.join("herdr.sock");
    let raw = [
        b"herdr".as_slice(),
        socket.as_os_str().as_encoded_bytes(),
        b"w1:p2",
    ]
    .join(&0);
    let hex = raw
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let parts = hex
        .as_bytes()
        .chunks(120)
        .map(|part| std::str::from_utf8(part).unwrap());
    let key = format!("v1-{}", parts.collect::<Vec<_>>().join("/"));
    let registry = fixture.root.join("nvim-tmux-open/registry");
    let owners = registry.join("panes").join(key).join("owners");
    fs::create_dir_all(&owners).unwrap();
    fs::create_dir_all(registry.join("owners")).unwrap();
    fs::write(registry.join("owners/me"), "v2\n").unwrap();
    let record = format!("v2\n{:020}\nme\n{}\n", 1, fixture.root.join("e").display());
    fs::write(owners.join("me"), record).unwrap();
    // The foreground editor is a child; this test process owns the socket.
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let (output, _) = fixture.run(fixture.tab_client(), &[info("w1:p2", "nvim", child.id())]);
    let _ = child.kill();
    let _ = child.wait();
    code(&output, 1);
    // Termnav has ended, so its connection waits here, or there was none.
    editor.set_nonblocking(true).unwrap();
    let (mut stream, _) = editor.accept().expect("termnav looked at the socket");
    stream.set_nonblocking(false).unwrap();
    let mut asked = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut asked).unwrap();
    assert!(asked.is_empty(), "the other process was asked");
}
