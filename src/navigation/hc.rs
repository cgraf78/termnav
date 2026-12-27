//! Herdr Core routing for an exact terminal. Core owns process identity;
//! hc-tui owns directional focus. Client navigation consults only the
//! captured terminal, leaving fallback and input forwarding to that client.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::Direction;
use crate::process;

const TIMEOUT: Duration = Duration::from_millis(750);
const BUDGET: Duration = Duration::from_secs(2);
const RESPONSE_LIMIT: u64 = 2 << 20;

/// Core sets TERM_PROGRAM=ghostty even when the attached UI is hc-tui.
/// A nested multiplexer sets its own TERM_PROGRAM. Incomplete/stale Core
/// identity must still suppress the fallback to a host-wide editor registry.
pub(crate) fn in_pane() -> bool {
    env::var("TERM_PROGRAM").as_deref() == Ok("ghostty")
        && (env::var_os("HC_TERMINAL_ID").is_some() || env::var_os("HC_TERMINAL_SOCKET").is_some())
}

struct Endpoint {
    path: PathBuf,
    peer: Option<(u32, u64, u64)>,
    deadline: Instant,
    client: bool,
}

impl Endpoint {
    /// Core uses a private directory for its sockets, which may themselves
    /// have group/other mode bits. Require both the directory and the peer.
    fn stamp(&self) -> Option<(u64, u64)> {
        let uid = unsafe { libc::geteuid() };
        let parent = fs::symlink_metadata(self.path.parent()?).ok()?;
        let socket = fs::symlink_metadata(&self.path).ok()?;
        (parent.is_dir()
            && parent.uid() == uid
            && parent.mode() & 0o077 == 0
            && socket.file_type().is_socket()
            && socket.uid() == uid)
            .then_some((socket.dev(), socket.ino()))
    }

    fn timeout(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .map(|remaining| remaining.min(TIMEOUT))
    }

    fn request<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> Option<T> {
        let timeout = self.timeout()?;
        let before = self.stamp()?;
        let mut stream = UnixStream::connect(&self.path).ok()?;
        let pid = super::herdr::peer_pid(&stream)?;
        // machine.exec launches the helper directly, or through a single
        // shell for line commands. This must be that specific Core, even
        // when its own environment belongs to another multiplexer.
        if self.client && !exec_parent(pid) {
            return None;
        }
        let (dev, ino) = self.stamp()?;
        let peer = (pid, dev, ino);
        if before != (dev, ino) || self.peer.is_some_and(|previous| previous != peer) {
            return None;
        }
        self.peer = Some(peer);
        stream.set_write_timeout(Some(timeout)).ok()?;
        serde_json::to_writer(
            &mut stream,
            &json!({
                "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
            }),
        )
        .ok()?;
        stream.write_all(b"\n").ok()?;
        stream.set_read_timeout(Some(self.timeout()?)).ok()?;
        let mut line = String::new();
        BufReader::new(stream)
            .take(RESPONSE_LIMIT)
            .read_line(&mut line)
            .ok()?;
        self.timeout()?;
        let response: Value = serde_json::from_str(&line).ok()?;
        if !line.ends_with('\n') || response["id"] != 1 || response["jsonrpc"] != "2.0" {
            return None;
        }
        serde_json::from_value(response.get("result")?.clone()).ok()
    }

    fn terminal(&mut self, address: &str) -> Option<Terminal> {
        let terminal: Terminal = self.request("terminal.get", json!({"terminal": address}))?;
        (terminal.address == address && terminal.state == "live").then_some(terminal)
    }

    fn layout(&mut self) -> Option<Document> {
        self.request("doc.get", json!({"name": "hc-tui"}))
    }
}

#[derive(Deserialize)]
struct Terminal {
    address: String,
    state: String,
    pid: Option<u32>,
    created_ms: Option<u64>,
    foreground: Option<Foreground>,
    labels: BTreeMap<String, String>,
}

impl Terminal {
    fn editor(&self) -> Option<u32> {
        let foreground = self.foreground.as_ref()?;
        (foreground.pid > 1 && Path::new(&foreground.name).file_name()?.to_str()? == "nvim")
            .then_some(foreground.pid)
    }

    fn tab_labels(&self) -> Option<(&str, &str)> {
        Some((
            self.labels.get("herdr.space")?.as_str(),
            self.labels.get("herdr.tab")?.as_str(),
        ))
        .filter(|(space, tab)| !space.is_empty() && !tab.is_empty())
    }
}

#[derive(Deserialize)]
struct Foreground {
    pid: u32,
    name: String,
}

#[derive(Deserialize)]
struct Document {
    version: u64,
    value: Layout,
}

#[derive(Deserialize)]
struct Layout {
    schema: u32,
    #[serde(default)]
    tabs: BTreeMap<String, Tab>,
}

#[derive(Deserialize)]
struct Tab {
    root: Option<Tree>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Tree {
    Pane {
        terminal: String,
    },
    Split {
        #[serde(rename = "vertical")]
        _vertical: bool,
        ratio: f32,
        first: Box<Tree>,
        second: Box<Tree>,
    },
}

impl Tree {
    fn collect(&self, terminals: &mut BTreeSet<String>, depth: usize) -> bool {
        if depth > 64 {
            return false;
        }
        match self {
            Self::Pane { terminal } => !terminal.is_empty() && terminals.insert(terminal.clone()),
            Self::Split {
                _vertical: _,
                ratio,
                first,
                second,
            } => {
                *ratio > 0.0
                    && *ratio < 1.0
                    && first.collect(terminals, depth + 1)
                    && second.collect(terminals, depth + 1)
            }
        }
    }
}

impl Layout {
    /// The source must occur in exactly one well-formed tree. A saved
    /// layout is only an override, so confirm all tree leaves against live
    /// Core inventory and explicit tab/space labels before selecting an editor.
    fn members(&self, address: &str) -> Option<BTreeSet<String>> {
        if self.schema != 1 {
            return None;
        }
        let mut matches = None;
        let mut seen = BTreeSet::new();
        for tab in self.tabs.values() {
            if let Some(root) = &tab.root {
                let mut members = BTreeSet::new();
                if !root.collect(&mut members, 0) {
                    return None;
                }
                if members
                    .iter()
                    .any(|terminal| !seen.insert(terminal.clone()))
                {
                    return None;
                }
                if members.contains(address) && matches.replace(members).is_some() {
                    return None;
                }
            }
        }
        matches
    }
}

#[derive(Deserialize)]
struct Inventory {
    terminals: Vec<Terminal>,
}

fn valid_id(address: &str) -> bool {
    address.strip_prefix('t').is_some_and(|id| {
        id.len() <= 16
            && id
                .as_bytes()
                .first()
                .is_some_and(|b| matches!(b, b'1'..=b'9'))
            && id
                .bytes()
                .all(|b| b"0123456789bcdfghjkmnpqrstvwxyz".contains(&b))
    })
}

fn descendant_of(owner: u32) -> bool {
    let mut pid = std::process::id();
    for _ in 0..16 {
        if pid == owner && owner > 1 {
            return true;
        }
        match process::parent(pid) {
            Some(parent) if parent > 1 && parent != pid => pid = parent,
            _ => return false,
        }
    }
    false
}

fn exec_parent(owner: u32) -> bool {
    let parent = unsafe { libc::getppid() } as u32;
    // Core gives machine.exec a new process group. If the helper was
    // launched through sh, it shares that leader's group. An arbitrary
    // grandparent (for example an outer Core) is not the invoking Core.
    owner > 1
        && (owner == parent
            || (unsafe { libc::getpgrp() } as u32 == parent
                && process::parent(parent) == Some(owner)))
}

/// The only successful decisions recognized by the opt-in hc-tui binding.
/// Keep Forward separate from a confirmed split edge and from uncertainty.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub(crate) enum ClientDecision {
    Handled = 0,
    Declined = 3,
    Forward = 4,
}

#[derive(Debug, PartialEq, Eq)]
struct ForegroundGroup {
    id: u32,
    editors: Vec<(u32, String)>,
}

struct ClientSource {
    endpoint: Endpoint,
    address: String,
    pid: u32,
    created_ms: u64,
}

impl ClientSource {
    fn captured() -> Option<Self> {
        let deadline = Instant::now() + BUDGET;
        let address = env::var("HC_NAV_TERMINAL_ID").ok()?;
        let pid: u32 = env::var("HC_NAV_TERMINAL_PID").ok()?.parse().ok()?;
        let created_ms = env::var("HC_NAV_TERMINAL_CREATED_MS").ok()?.parse().ok()?;
        if !valid_id(&address) || pid <= 1 || created_ms == 0 {
            return None;
        }
        let path = client_socket(pid, &address)?;
        let mut source = Self {
            endpoint: Endpoint {
                path,
                peer: None,
                deadline,
                client: true,
            },
            address,
            pid,
            created_ms,
        };
        source.identity().then_some(source)
    }

    fn identity(&mut self) -> bool {
        self.endpoint
            .terminal(&self.address)
            .is_some_and(|terminal| {
                terminal.pid == Some(self.pid) && terminal.created_ms == Some(self.created_ms)
            })
    }

    fn foreground(&self) -> Option<ForegroundGroup> {
        // Core's foreground field is sampled periodically. A key just after
        // Vim starts must not accidentally escape a stale shell snapshot.
        let id = process::foreground_group(self.pid)?;
        let editors = process::group_programs(id)?
            .into_iter()
            .filter(|(_, name)| super::herdr::vim(name))
            .collect();
        (process::foreground_group(self.pid) == Some(id) && self.endpoint.timeout().is_some())
            .then_some(ForegroundGroup { id, editors })
    }

    fn unchanged(&mut self, before: &ForegroundGroup) -> bool {
        self.identity() && self.foreground().as_ref() == Some(before)
    }
}

fn client_socket(pid: u32, address: &str) -> Option<PathBuf> {
    // The terminal's original launch environment identifies its actual
    // socket, including a nonstandard path from Core configuration.
    if let Some((_, values)) =
        process::parent_environment(pid, &["HC_TERMINAL_ID", "HC_TERMINAL_SOCKET"])
    {
        let [id, socket] = values.as_slice() else {
            return None;
        };
        if id.as_deref().is_some_and(|id| id != address) {
            return None;
        }
        if let Some(socket) = socket {
            let path = PathBuf::from(socket);
            return path.is_absolute().then_some(path);
        }
    }
    // On macOS a protected system shell may hide its environment. Resolve
    // exactly one candidate from machine.exec's own Core environment, then
    // still require the initiating Core's peer credentials and the exact
    // terminal's PID and creation timestamp before making any decision.
    // Never query a default server through the hc CLI or scan other sessions.
    exec_socket()
}

fn exec_socket() -> Option<PathBuf> {
    if let Some(socket) = env_path("HC_SOCKET") {
        return socket.is_absolute().then_some(socket);
    }
    // Mirror Core's Unix default endpoint naming. A custom config socket
    // cannot be inferred when launch metadata and explicit HC_SOCKET are
    // absent; the candidate's exact initiating peer check will fail closed.
    let session = env::var_os("HC_SESSION")
        .unwrap_or_default()
        .into_string()
        .ok()?;
    let runtime = env_path("XDG_RUNTIME_DIR").or_else(|| {
        let path = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
        path.is_dir().then_some(path)
    });
    let state = env_path("XDG_STATE_HOME").or_else(|| Some(env_path("HOME")?.join(".local/state")));
    standard_socket(&session, runtime, state)
}

fn standard_socket(
    session: &str,
    runtime: Option<PathBuf>,
    state: Option<PathBuf>,
) -> Option<PathBuf> {
    let session = session.trim();
    let session = if session.is_empty() {
        "default"
    } else {
        session
    };
    if session == "."
        || session == ".."
        || session
            .chars()
            .any(|ch| ch.is_control() || r#"/\:*?"<>|"#.contains(ch))
    {
        return None;
    }
    let filename = format!("{session}.sock");
    let path = if let Some(runtime) = runtime {
        runtime.join("herdr-core").join(filename)
    } else {
        state?.join("herdr-core").join(session).join(filename)
    };
    path.is_absolute().then_some(path)
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Consult a source captured by hc-tui. Uncertain identities or RPC results
/// fail closed; there is no shared focus operation or unscoped editor lookup.
pub(crate) fn consult_client(direction: Direction) -> i32 {
    match consult(direction) {
        Some(decision) => decision as i32,
        None => 1,
    }
}

fn consult(direction: Direction) -> Option<ClientDecision> {
    let mut source = ClientSource::captured()?;
    let foreground = source.foreground()?;
    let decision = match foreground.editors.as_slice() {
        [] => ClientDecision::Declined,
        [(pid, name)]
            if Path::new(name)
                .file_name()
                .is_some_and(|name| name == "nvim" || name == "nvimdiff") =>
        {
            let address = source.address.clone();
            let path = source.endpoint.path.clone();
            crate::nvim::open::consult_hc_pane(*pid, &address, &path, direction.as_str(), || {
                source.unchanged(&foreground)
            })?
        }
        // Other Vim variants own their original control key, as in Herdr.
        _ => ClientDecision::Forward,
    };
    source.unchanged(&foreground).then_some(decision)
}

/// Resolve the caller's own foreground editor or one unique foreground editor
/// in the exact same local hc-tui tab. No server autostart, global focus,
/// remote source guesses, or unscoped file-open fallback is permitted.
pub(crate) fn file_editor() -> Option<(u32, String, PathBuf)> {
    let address = env::var("HC_TERMINAL_ID").ok()?;
    let path = PathBuf::from(env::var_os("HC_TERMINAL_SOCKET")?);
    file_editor_at(address, path)
}

fn file_editor_at(address: String, path: PathBuf) -> Option<(u32, String, PathBuf)> {
    if !valid_id(&address) || !path.is_absolute() {
        return None;
    }
    let mut endpoint = Endpoint {
        path,
        peer: None,
        deadline: Instant::now() + BUDGET,
        client: false,
    };
    let source = endpoint.terminal(&address)?;
    if !descendant_of(source.pid?) {
        return None;
    }
    if let Some(pid) = source.editor() {
        return Some((pid, address, endpoint.path));
    }
    let (space, tab) = source.tab_labels()?;
    let document = endpoint.layout()?;
    let members = document.value.members(&address)?;
    if !members.iter().all(|id| valid_id(id)) {
        return None;
    }
    let inventory: Inventory = endpoint.request(
        "terminal.list",
        json!({
            "labels": {"herdr.space": space, "herdr.tab": tab},
        }),
    )?;
    let mut live = BTreeSet::new();
    let mut editor = None;
    for terminal in inventory.terminals {
        if !valid_id(&terminal.address) {
            continue;
        }
        if terminal.state != "live"
            || terminal.tab_labels() != Some((space, tab))
            || !live.insert(terminal.address.clone())
        {
            return None;
        }
        if let Some(pid) = terminal.editor()
            && editor.replace((pid, terminal.address)).is_some()
        {
            return None;
        }
    }
    if members != live {
        return None;
    }
    let (pid, target) = editor?;
    // Fence the lookup to the same source incarnation, live editor, and
    // topology; otherwise the caller should launch a new blocking editor.
    let current = endpoint.terminal(&address)?;
    let editor = endpoint.terminal(&target)?;
    let latest = endpoint.layout()?;
    (current.pid == source.pid
        && current.tab_labels() == Some((space, tab))
        && editor.editor() == Some(pid)
        && editor.tab_labels() == Some((space, tab))
        && document.version == latest.version)
        .then_some((pid, target, endpoint.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    fn terminal(id: &str, name: &str, foreground: u32) -> Value {
        json!({"address": id, "state": "live", "pid": std::process::id(),
            "foreground": {"pid": foreground, "name": name},
            "labels": {"herdr.space": "work", "herdr.tab": "tab"}})
    }

    fn document() -> Value {
        json!({"version": 3, "value": {"schema": 1, "tabs": {"tab": {"root": {
            "type": "split", "ratio": 0.5, "vertical": true,
            "first": {"type": "pane", "terminal": "t1"},
            "second": {"type": "pane", "terminal": "t1z"},
        }}}}})
    }

    fn fixture(responses: Vec<(&'static str, Value)>) -> Option<(u32, String)> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "tn-hc-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let socket = root.join("core.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            for (method, value) in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("waiting for {method}: {error}"),
                    }
                };
                // Darwin passes O_NONBLOCK on from the listener, unlike Linux.
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(TIMEOUT)).unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], method);
                writeln!(
                    stream,
                    "{}",
                    json!({"jsonrpc":"2.0", "id":1, "result":value})
                )
                .unwrap();
            }
        });
        let result = file_editor_at("t1".into(), socket).map(|(pid, address, _)| (pid, address));
        worker.join().unwrap();
        fs::remove_dir_all(root).unwrap();
        result
    }

    #[test]
    fn exact_foreground_editor_does_not_read_another_tab() {
        assert_eq!(
            fixture(vec![("terminal.get", terminal("t1", "nvim", 42))]),
            Some((42, "t1".into()))
        );
    }

    #[test]
    fn source_address_must_match() {
        assert_eq!(
            fixture(vec![("terminal.get", terminal("t2", "nvim", 42))]),
            None
        );
    }

    #[test]
    fn shell_source_requires_live_editor_and_stable_tab_membership() {
        let source = terminal("t1", "sh", 41);
        let editor = terminal("t1z", "nvim", 42);
        assert_eq!(
            fixture(vec![
                ("terminal.get", source.clone()),
                ("doc.get", document()),
                (
                    "terminal.list",
                    json!({"terminals": [source.clone(), editor.clone()]})
                ),
                ("terminal.get", source),
                ("terminal.get", editor),
                ("doc.get", document()),
            ]),
            Some((42, "t1z".into()))
        );
    }

    #[test]
    fn ambiguous_editors_and_missing_tree_members_are_rejected() {
        let source = terminal("t1", "sh", 41);
        let editor = terminal("t1z", "nvim", 42);
        for entries in [
            vec![source.clone()],
            vec![source.clone(), editor.clone(), terminal("t2", "nvim", 43)],
        ] {
            assert_eq!(
                fixture(vec![
                    ("terminal.get", source.clone()),
                    ("doc.get", document()),
                    ("terminal.list", json!({"terminals": entries})),
                ]),
                None
            );
        }
    }

    #[test]
    fn changed_layout_version_declines_even_if_names_match() {
        let source = terminal("t1", "sh", 41);
        let editor = terminal("t1z", "nvim", 42);
        let mut changed = document();
        changed["version"] = json!(4);
        assert_eq!(
            fixture(vec![
                ("terminal.get", source.clone()),
                ("doc.get", document()),
                (
                    "terminal.list",
                    json!({"terminals": [source.clone(), editor.clone()]})
                ),
                ("terminal.get", source),
                ("terminal.get", editor),
                ("doc.get", changed),
            ]),
            None
        );
    }

    #[test]
    fn qualified_and_malformed_terminal_ids_do_not_authorize_local_lookup() {
        for id in ["", "t0", "t", "tQ", "machine/t1", "t1\n", "t1a", "t1l"] {
            assert!(!valid_id(id));
        }
        assert!(valid_id("t1z"));
    }

    #[test]
    fn standard_socket_uses_named_runtime_or_default_state_path() {
        assert_eq!(
            standard_socket(" work ", Some("/runtime".into()), Some("/state".into())),
            Some("/runtime/herdr-core/work.sock".into())
        );
        assert_eq!(
            standard_socket("", None, Some("/state".into())),
            Some("/state/herdr-core/default/default.sock".into())
        );
        assert_eq!(
            standard_socket("work", None, Some("/state".into())),
            Some("/state/herdr-core/work/work.sock".into())
        );
        assert_eq!(
            standard_socket("../work", None, Some("/state".into())),
            None
        );
        assert_eq!(standard_socket("work", None, Some("relative".into())), None);
        assert_eq!(standard_socket("work", None, None), None);
    }
}
