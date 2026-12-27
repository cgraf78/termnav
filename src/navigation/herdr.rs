//! Herdr's public socket can route an exact pane inside a tab. It cannot
//! return a gesture to an individual outer terminal attachment.

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Action, Direction, Outcome};
use crate::process;

const REQUEST_ID: &str = "termnav-navigation";
const TIMEOUT: Duration = Duration::from_millis(750);
const FILE_ROUTE_BUDGET: Duration = Duration::from_secs(2);
const RESPONSE_LIMIT: u64 = 1 << 20;

/// Distinguish a server-side key binding from an editor's edge handoff.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    Key,
    Editor,
    Client,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Peer {
    pid: u32,
    device: u64,
    inode: u64,
}

struct Endpoint {
    path: PathBuf,
    peer: Option<Peer>,
    deadline: Option<Instant>,
}

impl Endpoint {
    /// Check the actual socket file on either side of connect. A server
    /// restart can replace it with a new session reusing the same pane IDs.
    fn stamp(&self) -> Option<(u64, u64)> {
        let metadata = fs::symlink_metadata(&self.path).ok()?;
        let owner = unsafe { libc::geteuid() };
        (metadata.file_type().is_socket()
            && metadata.uid() == owner
            && metadata.mode() & 0o077 == 0)
            .then(|| (metadata.dev(), metadata.ino()))
    }

    fn request(&mut self, method: &str, params: Value, server_key: bool) -> Option<Reply> {
        let timeout = self.timeout()?;
        let before = self.stamp()?;
        let mut stream = UnixStream::connect(&self.path).ok()?;
        let pid = peer_pid(&stream)?;
        let (device, inode) = self.stamp()?;
        let peer = Peer { pid, device, inode };
        if before != (device, inode)
            || self.peer.is_some_and(|original| original != peer)
            || (self.peer.is_none() && server_key && !ancestor(&[pid]))
        {
            return None;
        }
        self.peer = Some(peer);
        stream.set_write_timeout(Some(timeout)).ok()?;
        serde_json::to_writer(
            &mut stream,
            &json!({"id": REQUEST_ID, "method": method, "params": params}),
        )
        .ok()?;
        stream.write_all(b"\n").ok()?;
        stream.set_read_timeout(Some(self.timeout()?)).ok()?;
        let mut line = String::new();
        BufReader::new(stream)
            .take(RESPONSE_LIMIT)
            .read_line(&mut line)
            .ok()?;
        if !line.ends_with('\n') {
            return None;
        }
        self.timeout()?;
        let response: Response = serde_json::from_str(&line).ok()?;
        (response.id == REQUEST_ID).then_some(response.result)
    }

    fn timeout(&self) -> Option<Duration> {
        match self.deadline {
            Some(deadline) => deadline
                .checked_duration_since(Instant::now())
                .map(|remaining| remaining.min(TIMEOUT)),
            None => Some(TIMEOUT),
        }
    }
}

#[derive(Deserialize)]
struct Response {
    id: String,
    result: Reply,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    PaneProcessInfo { process_info: ProcessInfo },
    PaneFocusDirection { focus: Focus },
    PaneLayout { layout: TabLayout },
    Ok,
}

#[derive(Deserialize)]
struct ProcessInfo {
    pane_id: String,
    shell_pid: Option<u32>,
    #[serde(default)]
    foreground_processes: Vec<Foreground>,
}

#[derive(Deserialize)]
struct TabLayout {
    tab_id: String,
    panes: Vec<LayoutPane>,
}

#[derive(Deserialize)]
struct LayoutPane {
    pane_id: String,
}

#[derive(Deserialize)]
struct Foreground {
    name: String,
    pid: u32,
}

#[derive(Deserialize)]
struct Focus {
    source_pane_id: String,
    changed: bool,
    reason: Option<String>,
}

/// Route a directional pane key without falling back to tmux or a TTY.
pub(crate) fn navigate(origin: Origin, action: Action, direction: Direction) -> Outcome {
    if matches!(origin, Origin::Client) {
        return consult(action, direction).unwrap_or(Outcome::Error);
    }
    if action != Action::PaneSelect {
        return Outcome::Declined;
    }
    route(origin, direction).unwrap_or(Outcome::Error)
}

fn source(origin: Origin) -> Option<(String, Endpoint)> {
    let pane_var = if matches!(origin, Origin::Editor) {
        "HERDR_PANE_ID"
    } else {
        "HERDR_ACTIVE_PANE_ID"
    };
    let pane = env::var(pane_var).ok()?;
    let path = PathBuf::from(env::var_os("HERDR_SOCKET_PATH")?);
    if !valid_pane(&pane) || !path.is_absolute() {
        return None;
    }
    Some((
        pane,
        Endpoint {
            path,
            peer: None,
            deadline: None,
        },
    ))
}

fn foreground(api: &mut Endpoint, pane: &str, server_key: bool) -> Option<Vec<Foreground>> {
    let info = pane_process_info(api, pane, server_key)?;
    (!info.foreground_processes.is_empty()).then_some(info.foreground_processes)
}

fn pane_process_info(
    api: &mut Endpoint,
    pane: &str,
    ancestor_required: bool,
) -> Option<ProcessInfo> {
    let Reply::PaneProcessInfo { process_info } = api.request(
        "pane.process_info",
        json!({"pane_id": pane}),
        ancestor_required,
    )?
    else {
        return None;
    };
    (process_info.pane_id == pane).then_some(process_info)
}

/// Recognize Herdr even if the route is stale, so no host-wide editor wins.
/// A new terminal, including a tmux started inside Herdr, sets its own
/// `TERM_PROGRAM` but can still inherit Herdr's pane variables.
pub(crate) fn in_pane() -> bool {
    env::var("TERM_PROGRAM").as_deref() == Ok("herdr")
}

/// Resolve a pane-originated file open to its own foreground editor, or to
/// the sole foreground editor in the caller's tab. This never uses the
/// server's global focused tab, which can belong to a different client.
pub(crate) fn file_editor() -> Option<(u32, String, PathBuf)> {
    let (pane, mut api) = source(Origin::Editor)?;
    // Scanning a busy tab must not cost one full API timeout per pane.
    api.deadline = Some(Instant::now() + FILE_ROUTE_BUDGET);
    let current = pane_process_info(&mut api, &pane, true)?;
    let shell = current.shell_pid.filter(|pid| *pid > 1)?;
    if shell != std::process::id() && !ancestor(&[shell]) {
        return None;
    }

    if let Some(editor) = single_nvim(&current)? {
        return Some((editor, pane, api.path));
    }

    let tab = tab_layout(&mut api, &pane)?;
    let mut editor = None;
    for neighbor in tab
        .panes
        .into_iter()
        .filter(|neighbor| neighbor.pane_id != pane)
    {
        let candidate = neighbor.pane_id;
        let info = pane_process_info(&mut api, &candidate, true)?;
        if let Some(pid) = single_nvim(&info)?
            && editor.replace((pid, candidate)).is_some()
        {
            return None;
        }
    }
    let (pid, candidate) = editor?;
    let rechecked = tab_layout(&mut api, &pane)?;
    (tab.tab_id == rechecked.tab_id && rechecked.panes.iter().any(|p| p.pane_id == candidate))
        .then_some((pid, candidate, api.path))
}

fn single_nvim(info: &ProcessInfo) -> Option<Option<u32>> {
    let mut editors = info.foreground_processes.iter().filter(|process| {
        process.pid > 1
            && Path::new(&process.name)
                .file_name()
                .is_some_and(|name| name == "nvim")
    });
    let first = editors.next().map(|process| process.pid);
    (editors.next().is_none()).then_some(first)
}

fn tab_layout(api: &mut Endpoint, pane: &str) -> Option<TabLayout> {
    let Reply::PaneLayout { layout } =
        api.request("pane.layout", json!({"pane_id": pane}), true)?
    else {
        return None;
    };
    layout
        .panes
        .iter()
        .any(|entry| entry.pane_id == pane)
        .then_some(layout)
}

fn consult(action: Action, direction: Direction) -> Option<Outcome> {
    if !matches!(action, Action::TabSelect | Action::TabMove) {
        return None;
    }
    let (pane, mut api) = source(Origin::Client)?;
    let editors = foreground(&mut api, &pane, false)?
        .into_iter()
        .filter(|process| vim(&process.name))
        .collect::<Vec<_>>();
    match editors.as_slice() {
        [] => Some(Outcome::Declined),
        [editor] if editor.pid > 1 => crate::nvim::open::consult_herdr_tab(
            editor.pid,
            &pane,
            &api.path,
            action.as_str(),
            direction.as_str(),
        ),
        _ => None,
    }
}

fn route(origin: Origin, direction: Direction) -> Option<Outcome> {
    let (pane, mut api) = source(origin)?;
    let server_key = matches!(origin, Origin::Key);
    let editor_pids = foreground(&mut api, &pane, server_key)?
        .iter()
        .filter(|process| vim(&process.name))
        .map(|process| process.pid)
        .collect::<Vec<_>>();
    if server_key && !editor_pids.is_empty() {
        let key = match direction {
            Direction::Left => "ctrl+h",
            Direction::Down => "ctrl+j",
            Direction::Up => "ctrl+k",
            Direction::Right => "ctrl+l",
            _ => return None,
        };
        return matches!(
            api.request(
                "pane.send_keys",
                json!({"pane_id": &pane, "keys": [key]}),
                true
            )?,
            Reply::Ok
        )
        .then_some(Outcome::Handled);
    }
    if !server_key && !ancestor(&editor_pids) {
        return None;
    }
    let Reply::PaneFocusDirection { focus } = api.request(
        "pane.focus_direction",
        json!({"pane_id": &pane, "direction": direction.as_str()}),
        server_key,
    )?
    else {
        return None;
    };
    if focus.source_pane_id != pane {
        return None;
    }
    match (focus.changed, focus.reason.as_deref()) {
        (true, None) => Some(Outcome::Handled),
        (false, Some("no_neighbor")) => Some(Outcome::Declined),
        _ => None,
    }
}

fn valid_pane(id: &str) -> bool {
    // Herdr owns the identifier encoding. The process-info reply must echo
    // the exact canonical ID before Termnav will send any input or focus.
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(crate) fn vim(name: &str) -> bool {
    matches!(
        Path::new(name).file_name().and_then(|name| name.to_str()),
        Some("nvim" | "vim" | "vi" | "gvim" | "view" | "vimdiff" | "nvimdiff")
    )
}

fn ancestor(owners: &[u32]) -> bool {
    if owners.is_empty() {
        return false;
    }
    let mut pid = std::process::id();
    // This is a short path (Termnav <- editor or Herdr <- shell), not an
    // arbitrary host process search. Stop on missing or cyclic ancestry.
    for _ in 0..16 {
        let Some(parent) = process::parent(pid) else {
            return false;
        };
        if parent <= 1 || parent == pid {
            return false;
        }
        if owners.contains(&parent) {
            return true;
        }
        pid = parent;
    }
    false
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of_val(&credentials) as libc::socklen_t;
    // The kernel fills a correctly sized ucred for this connected descriptor.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut credentials).cast(),
            &mut size,
        )
    };
    (result == 0
        && size as usize == std::mem::size_of_val(&credentials)
        && credentials.uid == unsafe { libc::geteuid() }
        && credentials.pid > 1)
        .then_some(credentials.pid as u32)
}

#[cfg(target_os = "macos")]
pub(crate) fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // Check the UID of the connected peer, not just the filesystem entry.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
        || uid != unsafe { libc::geteuid() }
    {
        return None;
    }
    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of_val(&pid) as libc::socklen_t;
    // Darwin returns the PID of the peer of this connected local socket.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            std::ptr::from_mut(&mut pid).cast(),
            &mut size,
        )
    };
    (result == 0 && size as usize == std::mem::size_of_val(&pid) && pid > 1).then_some(pid as u32)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub(crate) fn peer_pid(_: &UnixStream) -> Option<u32> {
    None
}
