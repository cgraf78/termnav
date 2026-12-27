#![cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]

mod common;

use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Fixture {
    root: PathBuf,
    listener: UnixListener,
    terminal: OwnedChild,
    _master: File,
}

impl Fixture {
    fn new() -> Self {
        Self::with_launch_identity(true)
    }

    fn with_launch_identity(has_identity: bool) -> Self {
        let root = common::socket_root();
        let runtime = root.join("herdr-core");
        fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        let socket = runtime.join("x.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        // The unsigned fixture executable remains inspectable even where
        // macOS protects system binaries' environments. Give it a private
        // controlling terminal so the helper sees actual job-control state.
        static PTSNAME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        assert!(fd >= 0, "open private PTY");
        let master = unsafe { File::from_raw_fd(fd) };
        assert_eq!(unsafe { libc::grantpt(fd) }, 0);
        assert_eq!(unsafe { libc::unlockpt(fd) }, 0);
        let tty = {
            let _guard = PTSNAME.lock().unwrap();
            let name = unsafe { libc::ptsname(fd) };
            assert!(!name.is_null());
            unsafe { CStr::from_ptr(name) }.to_str().unwrap().to_owned()
        };
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open(tty)
            .unwrap();
        let mut terminal = common::environment_fixture();
        terminal.env_clear().stdin(Stdio::from(slave));
        if has_identity {
            terminal
                .env("HC_TERMINAL_ID", "t1")
                .env("HC_TERMINAL_SOCKET", &socket);
        }
        unsafe {
            terminal.pre_exec(|| {
                if libc::setsid() < 0
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) < 0
                    || libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid()) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let terminal = OwnedChild(terminal.spawn().unwrap());
        Self {
            root,
            listener,
            terminal,
            _master: master,
        }
    }

    fn record(&self) -> Value {
        // Deliberately stale foreground editor metadata. Only the fresh
        // kernel process-group snapshot may decide where this gesture goes.
        json!({
            "address": "t1",
            "state": "live",
            "pid": self.terminal.0.id(),
            "created_ms": 42,
            "foreground": {"pid": 123, "name": "nvim"},
            "labels": {},
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_termnav"));
        self.source_env(&mut command);
        command.args(["hc-client", "right"]);
        command
    }

    fn source_env(&self, command: &mut Command) {
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("XDG_STATE_HOME", &self.root)
            .env("HC_NAV_TERMINAL_ID", "t1")
            .env("HC_NAV_TERMINAL_PID", self.terminal.0.id().to_string())
            .env("HC_NAV_TERMINAL_CREATED_MS", "42");
    }

    fn socket_path(&self) -> PathBuf {
        self.root.join("herdr-core/x.sock")
    }

    fn run(&self, mut command: Command, records: &[Value]) -> (i32, usize) {
        let mut child = OwnedChild(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut requests = 0;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let line = read_request(&stream);
                    if line.is_empty() {
                        // An unattested peer is rejected before a request.
                        continue;
                    }
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "terminal.get");
                    assert_eq!(request["params"], json!({"terminal": "t1"}));
                    let result = records.get(requests).expect("unexpected Core lookup");
                    writeln!(
                        stream,
                        "{}",
                        json!({"jsonrpc":"2.0", "id":1, "result":result})
                    )
                    .unwrap();
                    requests += 1;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.0.try_wait().unwrap() {
                        return (status.code().unwrap(), requests);
                    }
                    if Instant::now() >= deadline {
                        panic!(
                            "timed out waiting for Core navigation helper after {requests} lookups"
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("fixture Core socket: {error}"),
            }
        }
    }
}

fn read_request(stream: &UnixStream) -> String {
    // Darwin may reject setting a socket timeout after the peer closed.
    // Poll a nonblocking read, as the Herdr fixture does, so even rejected
    // connections prove that no request bytes were sent.
    stream.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        match reader.read_line(&mut line) {
            Ok(_) => return line,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("reading Core fixture request: {error}"),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn actual_non_editor_foreground_declines_without_core_focus_even_if_cache_names_editor() {
    let fixture = Fixture::new();
    let record = fixture.record();
    assert_eq!(
        fixture.run(fixture.command(), &[record.clone(), record]),
        (3, 2)
    );
}

#[test]
fn terminal_id_must_match_its_launch_identity() {
    let fixture = Fixture::new();
    let mut command = fixture.command();
    command.env("HC_NAV_TERMINAL_ID", "t2");
    command.env("HC_SOCKET", fixture.socket_path());
    assert_eq!(fixture.run(command, &[]), (1, 0));
}

#[test]
fn protected_shell_fallback_uses_only_attested_exec_socket_and_terminal() {
    let fixture = Fixture::with_launch_identity(false);
    let mut command = fixture.command();
    command.env("HC_SOCKET", fixture.socket_path());
    let record = fixture.record();
    assert_eq!(
        fixture.run(command, &[record.clone(), record.clone()]),
        (3, 2)
    );
    let mut changed = record;
    changed["pid"] = json!(fixture.terminal.0.id() + 1);
    let mut command = fixture.command();
    command.env("HC_SOCKET", fixture.socket_path());
    assert_eq!(fixture.run(command, &[changed]), (1, 1));
}

#[test]
fn protected_shell_fallback_resolves_the_named_runtime_candidate() {
    let fixture = Fixture::with_launch_identity(false);
    let mut command = fixture.command();
    command
        .env("HC_SESSION", "x")
        .env("XDG_RUNTIME_DIR", &fixture.root);
    let record = fixture.record();
    assert_eq!(fixture.run(command, &[record.clone(), record]), (3, 2));
    let mut command = fixture.command();
    command
        .env("HC_SESSION", "../x")
        .env("XDG_RUNTIME_DIR", &fixture.root);
    assert_eq!(fixture.run(command, &[]), (1, 0));
}

#[test]
fn fallback_rejects_an_outer_grandparent_that_did_not_launch_the_exec_group() {
    let fixture = Fixture::with_launch_identity(false);
    let mut command = Command::new(common::fixture_shell());
    fixture.source_env(&mut command);
    // Prevent tail-call exec: an ordinary shell below the socket owner is
    // not machine.exec's dedicated process-group leader.
    command
        .env("HC_SOCKET", fixture.socket_path())
        .args(["-c", "\"$1\" hc-client right; exit $?", "sh"])
        .arg(env!("CARGO_BIN_EXE_termnav"));
    assert_eq!(fixture.run(command, &[]), (1, 0));

    // Core's actual machine.exec shell sets a dedicated group, so the same
    // socket owner is valid when it directly launched that exec group.
    let mut command = Command::new(common::fixture_shell());
    fixture.source_env(&mut command);
    command
        .process_group(0)
        .env("HC_SOCKET", fixture.socket_path())
        .args(["-c", "\"$1\" hc-client right; exit $?", "sh"])
        .arg(env!("CARGO_BIN_EXE_termnav"));
    let record = fixture.record();
    assert_eq!(fixture.run(command, &[record.clone(), record]), (3, 2));
}

#[test]
fn inherited_socket_owned_by_a_different_core_receives_no_request() {
    let fixture = Fixture::with_launch_identity(false);
    let foreign_socket = fixture.root.join("foreign.sock");
    let mut peer = OwnedChild(
        Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env("TERMNAV_FOREIGN_CORE_SOCKET", &foreign_socket)
            .args(["--ignored", "--exact", "foreign_core_peer"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fs::symlink_metadata(&foreign_socket).is_ok_and(|m| m.file_type().is_socket()) {
        assert!(Instant::now() < deadline, "foreign peer did not bind");
        thread::sleep(Duration::from_millis(5));
    }
    let mut command = fixture.command();
    command.env("HC_SOCKET", &foreign_socket);
    assert_eq!(fixture.run(command, &[]), (1, 0));
    let status = peer.0.wait().unwrap();
    let mut diagnostics = String::new();
    peer.0
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut diagnostics)
        .unwrap();
    peer.0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostics)
        .unwrap();
    assert!(status.success(), "foreign peer failed: {diagnostics}");
}

#[test]
#[ignore = "owned fixture that must reject all JSON requests"]
fn foreign_core_peer() {
    let socket = std::env::var_os("TERMNAV_FOREIGN_CORE_SOCKET").unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let (stream, _) = loop {
        match listener.accept() {
            Ok(stream) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no connection to foreign peer");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("foreign peer accept: {error}"),
        }
    };
    let line = read_request(&stream);
    assert!(line.is_empty(), "foreign Core received a JSON request");
}

#[test]
fn terminal_creation_must_match_and_remain_stable() {
    let fixture = Fixture::new();
    let record = fixture.record();
    let mut changed = record.clone();
    changed["created_ms"] = json!(43);
    assert_eq!(fixture.run(fixture.command(), &[changed.clone()]), (1, 1));
    assert_eq!(fixture.run(fixture.command(), &[record, changed]), (1, 2));
}
