#![cfg(any(target_os = "linux", target_os = "macos", target_os = "android"))]

mod common;

use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixListener;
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
        let root = common::socket_root();
        let socket = root.join("core.sock");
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
        terminal
            .env_clear()
            .env("HC_TERMINAL_ID", "t1")
            .env("HC_TERMINAL_SOCKET", &socket)
            .stdin(Stdio::from(slave));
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
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("XDG_STATE_HOME", &self.root)
            .env("HC_NAV_TERMINAL_ID", "t1")
            .env("HC_NAV_TERMINAL_PID", self.terminal.0.id().to_string())
            .env("HC_NAV_TERMINAL_CREATED_MS", "42")
            .args(["hc-client", "right"]);
        command
    }

    fn run(&self, mut command: Command, records: &[Value]) -> (i32, usize) {
        let mut child = OwnedChild(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut requests = 0;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut line = String::new();
                    BufReader::new(&stream).read_line(&mut line).unwrap();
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
    assert_eq!(fixture.run(command, &[]), (1, 0));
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
