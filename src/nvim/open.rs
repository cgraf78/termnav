//! Neovim target routing across sockets, multiplexer panes, and remote sessions.
//!
//! Registry parsing and transport selection live here so terminal links, tmux
//! clicks, and shell launchers share one routing policy. Every fallback narrows
//! scope: an exact socket first, then the current tmux window, then (only for a
//! remote-origin link) an existing ControlMaster or explicit transport helper.

use std::collections::HashSet;
use std::env;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::io::{BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const EDITOR_RPC_BUDGET: Duration = Duration::from_millis(120);
const HC_EDITOR_RPC_BUDGET: Duration = Duration::from_millis(250);

/// User-facing invocation mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Preserve command-line filename semantics exactly.
    Cli,
    /// Return a routing failure to the caller.
    Link,
    /// Translate routing failure into a concise tmux-visible message.
    TmuxLink,
    /// Open a literal filename supplied by a file URI, without location syntax.
    File,
    /// Open a literal file URI target and report routing failure through tmux.
    TmuxFile,
}

/// Whether a hyperlink carries a literal filename or diagnostic coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkKind {
    /// Parse the conventional trailing `:line[:column]` diagnostic syntax.
    Location,
    /// Preserve every filename byte, including numeric colon suffixes.
    File,
}

impl LinkKind {
    /// Select the corresponding opener mode for a tmux-originated click.
    #[must_use]
    pub fn tmux_mode(self) -> Mode {
        match self {
            Self::Location => Mode::TmuxLink,
            Self::File => Mode::TmuxFile,
        }
    }
}

/// Keep the producer's filename semantics attached until the routing boundary.
struct Link<'a> {
    text: &'a str,
    kind: LinkKind,
    explicit_tmux: bool,
}

/// Parsed editor target and cursor coordinates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    /// Path passed to Neovim.
    pub file: String,
    /// One-based line number.
    pub line: u64,
    /// One-based column, or zero when unspecified.
    pub column: u64,
}

/// The folder of the caller, or nothing if it is no full path.
///
/// Without one, a name is in the folder of the editor.
fn folder(argument: Option<&String>) -> &str {
    argument
        .map(String::as_str)
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or_default()
}

/// A name for the opener of another host: one without a folder is sent as
/// `./name`.
fn remote_name(input: &str) -> String {
    let in_home = ["~/", "$HOME/", "${HOME}/"]
        .iter()
        .any(|prefix| input.starts_with(prefix));
    // A line and a column can follow the name.
    let name = input.split(':').next().unwrap_or_default();
    let home = in_home || matches!(name, "~" | "$HOME" | "${HOME}");
    if home || input.starts_with(['/', '.']) {
        input.to_owned()
    } else {
        format!("./{input}")
    }
}

/// Open one target using the mode's routing and failure contract.
pub fn open(mode: Mode, arguments: &[String]) -> io::Result<i32> {
    match mode {
        Mode::Cli => {
            let Some(file) = arguments.first().filter(|value| !value.is_empty()) else {
                return Ok(1);
            };
            let cwd = folder(arguments.get(1));
            let target = Target::cli(file);
            let opened = if crate::navigation::hc::in_pane() {
                open_hc(&target, cwd, "cli")
            } else if crate::navigation::herdr::in_pane() {
                open_herdr(&target, cwd, "cli")
            } else {
                current_window(&target, cwd, "cli")
            };
            Ok(if opened { 0 } else { 1 })
        }
        Mode::Link | Mode::TmuxLink | Mode::File | Mode::TmuxFile => {
            let input = arguments.first().map(String::as_str).unwrap_or_default();
            let cwd = folder(arguments.get(1));
            let source = arguments.get(2).map(String::as_str).unwrap_or("terminal");
            let context = arguments.get(3).map(String::as_str).unwrap_or_default();
            let route_kind = arguments.get(4).map(String::as_str).unwrap_or_default();
            let route_scope = arguments.get(5).map(String::as_str).unwrap_or_default();
            let pane = arguments.get(6).map(String::as_str).unwrap_or_default();
            let kind = if matches!(mode, Mode::File | Mode::TmuxFile) {
                LinkKind::File
            } else {
                LinkKind::Location
            };
            let result = open_link(
                Link {
                    text: input,
                    kind,
                    explicit_tmux: matches!(mode, Mode::TmuxLink | Mode::TmuxFile),
                },
                cwd,
                source,
                context,
                route_kind,
                route_scope,
                pane,
            );
            if matches!(mode, Mode::Link | Mode::File) || result == 0 {
                return Ok(result);
            }
            let message = if input.is_empty() {
                "No file link target was provided".to_owned()
            } else if source == "remote" && !context.is_empty() {
                format!("No nvim session found for {context}: {input}")
            } else {
                format!("No nvim session found for file link: {input}")
            };
            show_message(&if result == 1 {
                message
            } else {
                format!("{message} (opener exit {result})")
            });
            Ok(0)
        }
    }
}

fn current_tool_paths() -> Vec<PathBuf> {
    let paths = env::split_paths(&env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    // Termux has no conventional /usr/bin: its package prefix is the platform
    // system tree. Treat that bin directory like /usr/bin so a sparse SSH PATH
    // still prefers the user's managed Neovim, matching Linux and macOS.
    #[cfg(target_os = "android")]
    let platform_prefix = env::var_os("PREFIX")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    #[cfg(not(target_os = "android"))]
    let platform_prefix: Option<PathBuf> = None;
    env::var_os("HOME").map_or(paths.clone(), |home| {
        augmented_tool_paths(Path::new(&home), paths, platform_prefix.as_deref())
    })
}

fn augmented_tool_paths(
    home: &Path,
    mut paths: Vec<PathBuf>,
    platform_prefix: Option<&Path>,
) -> Vec<PathBuf> {
    // Local process discovery and remote command construction deliberately
    // have separate override surfaces. A path chosen for the remote account
    // may not exist locally, and letting that policy replace local fallbacks
    // would make an otherwise healthy local Neovim or tmux undiscoverable.
    let fallbacks = super::tool_path::defaults(home);
    let platform_bin = platform_prefix.map(|prefix| prefix.join("bin"));
    let mut insertion = paths
        .iter()
        .position(|path| {
            platform_bin.as_ref() == Some(path)
                || matches!(
                    path.to_str(),
                    Some(
                        "/bin"
                            | "/sbin"
                            | "/usr/bin"
                            | "/usr/sbin"
                            | "/usr/local/bin"
                            | "/usr/local/sbin"
                            | "/opt/homebrew/bin"
                            | "/opt/local/bin"
                    )
                )
        })
        .unwrap_or(paths.len());
    for fallback in fallbacks {
        // Preserve explicit caller prefixes such as test doubles and remote
        // administrator toolchains, while still preferring the user's managed
        // tools over generic system binaries in sparse SSH and GUI PATHs.
        if !paths.contains(&fallback) {
            paths.insert(insertion, fallback);
            insertion += 1;
        }
    }
    paths
}

fn tool_command(name: &str) -> Command {
    let paths = current_tool_paths();
    let current = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let executable = resolve_tool(name, &paths, &current).unwrap_or_else(|| PathBuf::from(name));
    let mut command = Command::new(executable);
    if let Ok(path) = env::join_paths(paths) {
        // Pass the same augmented PATH to script adapters they may use. Keeping
        // lookup and inheritance together avoids platform-specific spawn
        // behavior without mutating this process's global environment.
        command.env("PATH", path);
    }
    command
}

fn resolve_tool(name: &str, paths: &[PathBuf], current: &Path) -> Option<PathBuf> {
    paths.iter().find_map(|directory| {
        let candidate = directory.join(name);
        let candidate = if candidate.is_absolute() {
            candidate
        } else {
            // An empty or relative PATH component names a location below the
            // current directory. Spell it explicitly so Command cannot repeat
            // PATH lookup and select a different executable.
            current.join(candidate)
        };
        executable(&candidate).then_some(candidate)
    })
}

fn executable(path: &Path) -> bool {
    if !fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // access(X_OK) follows the current process identity and filesystem ACLs;
    // inspecting mode bits alone can select a file this user cannot execute.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

impl Target {
    fn cli(file: &str) -> Self {
        Self {
            file: file.to_owned(),
            line: 1,
            column: 0,
        }
    }

    /// Parse terminal link suffixes and expand only stable home spellings.
    #[must_use]
    pub fn link(input: &str) -> Self {
        Self::link_with_home(input, std::env::var_os("HOME").as_deref())
    }

    fn link_with_home(input: &str, home: Option<&OsStr>) -> Self {
        let (file, line, column) = split_location(input);
        Self {
            file: expand_home(file, home),
            line,
            column,
        }
    }
}

fn split_location(input: &str) -> (&str, u64, u64) {
    let Some((prefix, last)) = input.rsplit_once(':') else {
        return (input, 1, 0);
    };
    let Ok(number) = last.parse::<u64>() else {
        return (input, 1, 0);
    };
    // Only the suffix is syntax. Colons earlier in a Unix filename or a
    // Windows drive prefix must survive a one-coordinate location intact.
    if let Some((file, line)) = prefix.rsplit_once(':')
        && let Ok(line) = line.parse::<u64>()
    {
        return (file, line, number);
    }
    (prefix, number, 0)
}

fn expand_home(file: &str, home: Option<&OsStr>) -> String {
    let Some(home) = home else {
        return file.to_owned();
    };
    let home = home.to_string_lossy();
    for prefix in ["~/", "$HOME/", "${HOME}/"] {
        if let Some(relative) = file.strip_prefix(prefix) {
            return format!("{home}/{relative}");
        }
    }
    if matches!(file, "$HOME" | "${HOME}") {
        return home.into_owned();
    }
    file.to_owned()
}

fn open_link(
    link: Link<'_>,
    cwd: &str,
    source: &str,
    context: &str,
    route_kind: &str,
    route_scope: &str,
    pane: &str,
) -> i32 {
    let Link {
        text: input,
        kind,
        explicit_tmux,
    } = link;
    if input.is_empty() {
        return 0;
    }
    let target = match kind {
        LinkKind::Location => Target::link(input),
        LinkKind::File => Target::cli(input),
    };
    if source != "remote" {
        if !explicit_tmux && crate::navigation::hc::in_pane() {
            return if open_hc(&target, cwd, source) { 0 } else { 1 };
        }
        // The tmux click path carries explicit identity. Its caller can
        // inherit a TERM_PROGRAM from the shell that started that server.
        if !explicit_tmux && crate::navigation::herdr::in_pane() {
            return if open_herdr(&target, cwd, source) {
                0
            } else {
                1
            };
        }
        if source == "nvim" && open_socket(Path::new(context), &target, cwd, source) {
            return 0;
        }
        if std::env::var_os("TMUX").is_some() {
            return if current_window(&target, cwd, source) {
                0
            } else {
                1
            };
        }
        if open_registry(&target, cwd, source) {
            return 0;
        }
        return 1;
    }

    // Remote hosts and configured transport helpers may still run an older
    // Termnav. Their existing location API can carry a literal filename safely
    // when both coordinates are supplied explicitly; parsing those two fields
    // cannot consume a colon belonging to the filename. Expand home aliases
    // only on the destination, as the legacy remote path already does.
    let remote_target = match kind {
        LinkKind::File => format!("{}:1:0", remote_name(input)),
        LinkKind::Location => remote_name(input),
    };
    if !context.is_empty() {
        match crate::nvim::remote::ssh_open(context, &remote_target) {
            Ok(0) => return 0,
            Ok(10 | 12 | 13) => {}
            Ok(code) => return code,
            Err(_) => return 1,
        }
    }
    match crate::nvim::remote::configured_open(
        route_kind,
        route_scope,
        pane,
        context,
        &remote_target,
    ) {
        Ok(0) => 0,
        Ok(_) | Err(_) => 1,
    }
}

fn current_window(target: &Target, cwd: &str, source: &str) -> bool {
    let Some(output) = tmux_output(&["list-panes", "-F", "#{pane_id}\t#{pane_current_command}"])
    else {
        return false;
    };
    let mut first = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((pane, command)) = line.split_once('\t') else {
            continue;
        };
        if command != "nvim" {
            continue;
        }
        first.get_or_insert_with(|| pane.to_owned());
        if open_pane_registry(pane, target, cwd, source) {
            return true;
        }
    }
    first.is_some_and(|pane| tmux_send(&pane, target, cwd))
}

fn open_registry(target: &Target, cwd: &str, source: &str) -> bool {
    let Some(state) = state_directory() else {
        return false;
    };
    let registry = state.join("registry");
    let latest = registry.join("current/latest");
    let legacy = state.join("current");
    let owners = registry.join("current/owners");
    open_records(
        ordered_records(
            &registry,
            &latest,
            &owners,
            &legacy,
            Some(&state.join("panes")),
        ),
        target,
        cwd,
        source,
    )
}

fn open_pane_registry(pane: &str, target: &Target, cwd: &str, source: &str) -> bool {
    let Some(state) = state_directory() else {
        return false;
    };
    let registry = state.join("registry");
    let key = pane_key(pane);
    let latest = registry.join("panes").join(&key).join("latest");
    let owners = registry.join("panes").join(&key).join("owners");
    let legacy = state.join("panes").join(legacy_pane_key(pane));
    open_records(
        ordered_records(&registry, &latest, &owners, &legacy, None),
        target,
        cwd,
        source,
    )
}

fn state_directory() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| Path::new(value).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(base.join("nvim-tmux-open"))
}

/// Connect once to the editor identified as foreground in the Herdr pane.
/// Its scoped registration is only a candidate until we verify the peer.
fn scoped_editor(backend: &[u8], pid: u32, pane: &str, socket: &Path) -> Option<(UnixStream, u32)> {
    scoped_editor_with(backend, pid, pane, socket, foreground_editor_owns)
}

fn scoped_editor_with(
    backend: &[u8],
    pid: u32,
    pane: &str,
    socket: &Path,
    owns: impl Fn(u32, u32) -> bool,
) -> Option<(UnixStream, u32)> {
    let registry = state_directory()?.join("registry");
    let scoped = registry.join("panes").join(registry_key([
        backend,
        socket.as_os_str().as_encoded_bytes(),
        pane.as_bytes(),
    ]));
    let mut seen = HashSet::new();
    let mut sockets = owner_records(&scoped.join("owners"), &registry)
        .into_iter()
        .map(|record| record.socket)
        .filter(|socket| socket.is_absolute() && is_own_socket(socket))
        .filter(|socket| seen.insert(socket.clone()))
        .filter_map(|socket| {
            let stream = UnixStream::connect(socket).ok()?;
            let peer = crate::navigation::herdr::peer_pid(&stream)?;
            owns(peer, pid).then_some((stream, peer))
        })
        .collect::<Vec<_>>();
    if sockets.len() != 1 {
        return None;
    }
    sockets.pop()
}

fn open_herdr(target: &Target, cwd: &str, source: &str) -> bool {
    let Some((pid, pane, path)) = crate::navigation::herdr::file_editor() else {
        return false;
    };
    open_scoped(b"herdr", pid, &pane, &path, target, cwd, source)
}

fn open_hc(target: &Target, cwd: &str, source: &str) -> bool {
    let Some((pid, pane, path)) = crate::navigation::hc::file_editor() else {
        return false;
    };
    open_scoped(b"hc", pid, &pane, &path, target, cwd, source)
}

fn open_scoped(
    backend: &[u8],
    pid: u32,
    pane: &str,
    path: &Path,
    target: &Target,
    cwd: &str,
    source: &str,
) -> bool {
    let Some((mut stream, _)) = scoped_editor(backend, pid, pane, path) else {
        return false;
    };
    // Use this same attested connection instead of asking `nvim --server`
    // to reopen a pathname that could have changed in the meantime.
    let timeout = Some(Duration::from_secs(3));
    if stream.set_read_timeout(timeout).is_err() || stream.set_write_timeout(timeout).is_err() {
        return false;
    }
    let request = (
        0_u8,
        1_u32,
        "nvim_exec_lua",
        (
            "return _G.nvim_tmux_open(...)",
            (&target.file, target.line, target.column, cwd, source),
        ),
    );
    let Ok(message) = rmp_serde::to_vec(&request) else {
        return false;
    };
    if stream.write_all(&message).is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream).take(4096);
    matches!(
        rmp_serde::from_read::<_, (u8, u32, (), bool)>(&mut reader),
        Ok((1, 1, (), true))
    )
}

/// Consult only the editor identified by Herdr as this client's foreground.
/// Uncertain identity, a missing callback, and RPC errors are not declines.
pub(crate) fn consult_herdr_tab(
    pid: u32,
    pane: &str,
    herdr_socket: &Path,
    action: &str,
    direction: &str,
) -> Option<crate::navigation::Outcome> {
    let (stream, peer) = scoped_editor(b"herdr", pid, pane, herdr_socket)?;
    match consult_editor(
        stream,
        peer,
        EditorConsultation {
            pane,
            socket: herdr_socket,
            action,
            direction,
            callback: "return _G.termnav_herdr_tab(...)",
            commit: "termnav_herdr_tab_commit",
            budget: EDITOR_RPC_BUDGET,
        },
        |_| true,
    )? {
        0 => Some(crate::navigation::Outcome::Handled),
        3 => Some(crate::navigation::Outcome::Declined),
        _ => None,
    }
}

/// Consult a scoped Core foreground Neovim. An editor without a Termnav
/// callback retains its own key bindings via raw forwarding; a failed RPC
/// after trying the callback is uncertain and must not trigger any fallback.
pub(crate) fn consult_hc_pane(
    pid: u32,
    pane: &str,
    socket: &Path,
    direction: &str,
    mut validate: impl FnMut() -> bool,
) -> Option<crate::navigation::hc::ClientDecision> {
    use crate::navigation::hc::ClientDecision;

    let Some((stream, peer)) = scoped_editor_with(b"hc", pid, pane, socket, foreground_ui_owns)
    else {
        return Some(ClientDecision::Forward);
    };
    match consult_editor(
        stream,
        peer,
        EditorConsultation {
            pane,
            socket,
            action: "pane-select",
            direction,
            callback: "local callback = _G.termnav_hc_pane; return callback and callback(...) or 4",
            commit: "termnav_hc_pane_commit",
            // The source proof includes a fresh terminal and process-group
            // check before the commit. On macOS that can need a bounded ps.
            budget: HC_EDITOR_RPC_BUDGET,
        },
        |peer| foreground_ui_owns(peer, pid) && validate(),
    )? {
        0 => Some(ClientDecision::Handled),
        3 => Some(ClientDecision::Declined),
        4 => Some(ClientDecision::Forward),
        _ => None,
    }
}

fn foreground_ui_owns(peer: u32, foreground: u32) -> bool {
    // Neovim 0.10+ may put its RPC server into a new session as the direct
    // child of the foreground TUI. Requiring that server's process group
    // would reject ordinary editors. Do not accept arbitrary descendants:
    // a nested editor running in a Neovim terminal is another input layer.
    peer == foreground || crate::process::parent(peer) == Some(foreground)
}

struct EditorConsultation<'a> {
    pane: &'a str,
    socket: &'a Path,
    action: &'a str,
    direction: &'a str,
    callback: &'a str,
    commit: &'a str,
    budget: Duration,
}

fn consult_editor(
    stream: UnixStream,
    peer: u32,
    request: EditorConsultation<'_>,
    mut validate: impl FnMut(u32) -> bool,
) -> Option<u8> {
    if !validate(peer) {
        return None;
    }
    // Send and receive on the attested socket, rather than reopening a
    // pathname that could now refer to a different peer.
    let deadline = Instant::now() + request.budget;
    let issued = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_micros();
    let expires = issued.checked_add(request.budget.as_micros())?;
    let mut reader = BufReader::new(stream).take(4096);
    let set_budget = |stream: &UnixStream| {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(remaining)).ok()?;
        stream.set_write_timeout(Some(remaining)).ok()
    };
    set_budget(reader.get_ref().get_ref())?;
    const CHANNEL_ID: u32 = 1;
    const EXEC_ID: u32 = 2;
    let channel_request = (0_u8, CHANNEL_ID, "nvim_get_chan_info", (0_u8,));
    reader
        .get_mut()
        .get_mut()
        .write_all(&rmp_serde::to_vec(&channel_request).ok()?)
        .ok()?;
    #[derive(serde::Deserialize)]
    struct Channel {
        id: u64,
    }
    let (1, CHANNEL_ID, (), Channel { id: channel }): (u8, u32, (), Channel) =
        rmp_serde::from_read(&mut reader).ok()?
    else {
        return None;
    };
    if channel == 0 {
        return None;
    }
    set_budget(reader.get_ref().get_ref())?;
    let message = (
        0_u8,
        EXEC_ID,
        "nvim_exec_lua",
        (
            request.callback,
            (
                peer,
                request.pane,
                request.socket.to_str()?,
                request.action,
                request.direction,
                u64::try_from(issued).ok()?,
                u64::try_from(expires).ok()?,
                channel,
                request.commit,
            ),
        ),
    );
    reader
        .get_mut()
        .get_mut()
        .write_all(&rmp_serde::to_vec(&message).ok()?)
        .ok()?;

    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum EditorMessage {
        Commit(u8, u32, String, [(); 0]),
        Reply(u8, u32, (), u8),
    }
    let status = match rmp_serde::from_read::<_, EditorMessage>(&mut reader).ok()? {
        EditorMessage::Commit(0, id, method, []) if method == request.commit => {
            // Before changing focus, Neovim asks this same live channel to
            // confirm. A callback already queued inside Neovim cannot
            // commit after our helper exited without that confirmation.
            if !validate(peer) {
                return None;
            }
            set_budget(reader.get_ref().get_ref())?;
            let ack = (1_u8, id, (), true);
            reader
                .get_mut()
                .get_mut()
                .write_all(&rmp_serde::to_vec(&ack).ok()?)
                .ok()?;
            set_budget(reader.get_ref().get_ref())?;
            let reply: (u8, u32, (), u8) = rmp_serde::from_read(&mut reader).ok()?;
            if !matches!(reply, (1, EXEC_ID, (), 0)) {
                return None;
            }
            0
        }
        EditorMessage::Reply(1, EXEC_ID, (), status @ (3 | 4)) => status,
        _ => return None,
    };
    (Instant::now() < deadline).then_some(status)
}

fn foreground_editor_owns(mut peer: u32, foreground: u32) -> bool {
    for _ in 0..16 {
        if peer == foreground {
            return true;
        }
        match crate::process::parent(peer) {
            Some(parent) if parent > 1 && parent != peer => peer = parent,
            _ => return false,
        }
    }
    false
}

#[derive(Debug)]
struct Record {
    path: PathBuf,
    sequence: String,
    owner: String,
    socket: PathBuf,
}

fn read_record(path: &Path, expected_owner: Option<&str>, registry: &Path) -> Option<Record> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let lines = fs::read_to_string(path)
        .ok()?
        .lines()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if lines.len() != 4
        || lines[0] != "v2"
        || lines[1].len() != 20
        || !lines[1].bytes().all(|byte| byte.is_ascii_digit())
        || !valid_owner(&lines[2])
        || expected_owner.is_some_and(|owner| owner != lines[2])
        || lines[3].is_empty()
    {
        return None;
    }
    let marker = registry.join("owners").join(&lines[2]);
    let marker_metadata = fs::symlink_metadata(&marker).ok()?;
    if !marker_metadata.file_type().is_file()
        || fs::read_to_string(marker).ok()?.lines().collect::<Vec<_>>() != ["v2"]
    {
        return None;
    }
    Some(Record {
        path: path.to_owned(),
        sequence: lines[1].clone(),
        owner: lines[2].clone(),
        socket: PathBuf::from(&lines[3]),
    })
}

fn valid_owner(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

fn owner_records(directory: &Path, registry: &Path) -> Vec<Record> {
    let mut records = fs::read_dir(directory)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let owner = entry.file_name();
            read_record(&entry.path(), owner.to_str(), registry)
        })
        .collect::<Vec<_>>();
    records.sort_by(|left, right| {
        right
            .sequence
            .cmp(&left.sequence)
            .then_with(|| right.owner.cmp(&left.owner))
    });
    records
}

fn ordered_records(
    registry: &Path,
    latest: &Path,
    owners: &Path,
    legacy: &Path,
    legacy_glob: Option<&Path>,
) -> Vec<PathBuf> {
    let latest_record = read_record(latest, None, registry);
    let owner_records = owner_records(owners, registry);
    let newest = latest_record
        .as_ref()
        .map(|record| record.path.as_path())
        .or_else(|| owner_records.first().map(|record| record.path.as_path()));
    let legacy_first = legacy.exists() && newest.is_none_or(|path| !newer_than(path, legacy));
    let mut paths = Vec::new();
    if legacy_first {
        paths.push(legacy.to_owned());
    }
    if let Some(record) = latest_record {
        paths.push(record.path);
    }
    paths.extend(owner_records.into_iter().map(|record| record.path));
    if !legacy_first {
        paths.push(legacy.to_owned());
    }
    if let Some(directory) = legacy_glob
        && let Ok(entries) = fs::read_dir(directory)
    {
        paths.extend(entries.filter_map(Result::ok).map(|entry| entry.path()));
    }
    paths
}

fn newer_than(left: &Path, right: &Path) -> bool {
    let modified = |path: &Path| {
        fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    modified(left) > modified(right)
}

fn open_records(paths: Vec<PathBuf>, target: &Target, cwd: &str, source: &str) -> bool {
    let Some(state) = state_directory() else {
        return false;
    };
    let registry = state.join("registry");
    let mut seen = HashSet::new();
    for path in paths {
        let socket = if path.starts_with(&registry) {
            read_record(
                &path,
                path.parent().and_then(|parent| {
                    (parent.file_name() == Some(OsStr::new("owners")))
                        .then(|| path.file_name()?.to_str())
                        .flatten()
                }),
                &registry,
            )
            .map(|record| record.socket)
        } else {
            read_legacy_socket(&path)
        };
        let Some(socket) = socket.filter(|socket| seen.insert(socket.clone())) else {
            continue;
        };
        if open_socket(&socket, target, cwd, source) {
            return true;
        }
    }
    false
}

fn read_legacy_socket(path: &Path) -> Option<PathBuf> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let value = fs::read_to_string(path).ok()?;
    let mut lines = value.lines();
    let socket = lines.next()?.to_owned();
    (lines.next().is_none() && !socket.is_empty()).then(|| PathBuf::from(socket))
}

fn open_socket(socket: &Path, target: &Target, cwd: &str, source: &str) -> bool {
    if socket.as_os_str().is_empty() || !is_own_socket(socket) {
        return false;
    }
    let expression = format!(
        "luaeval('_G.nvim_tmux_open(_A[1], _A[2], _A[3], _A[4], _A[5])', [{}, {}, {}, {}, {}])",
        vim_quote(&target.file),
        target.line,
        target.column,
        vim_quote(cwd),
        vim_quote(source)
    );
    let mut command = tool_command("nvim");
    command
        .args([
            "--server",
            &socket.to_string_lossy(),
            "--remote-expr",
            &expression,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::process::status_timeout(&mut command, Duration::from_secs(3))
        .is_ok_and(|status| status.success())
}

/// Whether the path is a socket of this user.
#[cfg(unix)]
fn is_own_socket(path: &Path) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    fs::metadata(path).is_ok_and(|metadata| {
        metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::getuid() }
    })
}

fn pane_key(pane: &str) -> String {
    let tmux = std::env::var("TMUX").unwrap_or_default();
    pane_key_for(&tmux, pane)
}

fn pane_key_for(tmux: &str, pane: &str) -> String {
    let mut fields = tmux.rsplitn(3, ',').collect::<Vec<_>>();
    fields.reverse();
    let (socket, pid) = if fields.len() == 3 {
        (fields[0], fields[1])
    } else {
        (tmux, "")
    };
    registry_key([socket.as_bytes(), pid.as_bytes(), pane.as_bytes()])
}

fn registry_key(fields: [&[u8]; 3]) -> String {
    let encoded = fields
        .into_iter()
        .enumerate()
        .flat_map(|(index, bytes)| {
            let prefix = (index > 0).then_some(0_u8);
            prefix.into_iter().chain(bytes.iter().copied())
        })
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    encoded
        .as_bytes()
        .chunks(120)
        .enumerate()
        .map(|(index, chunk)| {
            let text = String::from_utf8_lossy(chunk);
            if index == 0 {
                format!("v1-{text}")
            } else {
                format!("/{text}")
            }
        })
        .collect()
}

fn legacy_pane_key(pane: &str) -> String {
    let tmux = std::env::var("TMUX").unwrap_or_default();
    let socket = tmux.split(',').next().unwrap_or_default();
    let raw = if socket.is_empty() || socket == tmux {
        pane.to_owned()
    } else {
        format!("{socket}:{pane}")
    };
    raw.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || "_.-".contains(character) {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn tmux_send(pane: &str, target: &Target, cwd: &str) -> bool {
    let command = tmux_edit_command(target, cwd);
    tmux_status(&["send-keys", "-t", pane, "-H", "1c", "0e"])
        && tmux_status(&["send-keys", "-t", pane, "Escape"])
        && tmux_status(&["send-keys", "-t", pane, "-l", &command])
        && tmux_status(&["send-keys", "-t", pane, "Enter"])
}

fn tmux_edit_command(target: &Target, cwd: &str) -> String {
    let file = if Path::new(&target.file).is_absolute() {
        target.file.clone()
    } else if cwd.is_empty() {
        // A name without a folder is one in the folder of the editor.
        format!("./{}", target.file)
    } else {
        format!("{}/{file}", cwd.trim_end_matches('/'), file = target.file)
    };
    // This compatibility path types into an editor rather than sending RPC.
    // Encode control bytes as Vim string escapes so a filename cannot submit
    // an extra command or change modes while the edit expression is typed.
    let escaped = file
        .chars()
        .map(|character| match character {
            '\\' => "\\\\".to_owned(),
            '"' => "\\\"".to_owned(),
            character if character.is_control() => format!("\\u{:04x}", u32::from(character)),
            character => character.to_string(),
        })
        .collect::<String>();
    format!(
        ":exe 'e '.fnameescape(\"{escaped}\")|call cursor({},{})",
        target.line.max(1),
        target.column.max(1)
    )
}

fn show_message(message: &str) {
    if std::env::var_os("TMUX").is_some() {
        let shown = crate::shell::printable(message);
        // The message is an argument of its own.
        if tmux_status(&[
            "display-popup",
            "-E",
            "-w",
            "72",
            "-h",
            "7",
            "-T",
            "nvim open",
            "sh",
            "-c",
            r#"printf '%s\n\nPress Enter to close.\n' "$1"; IFS= read -r _"#,
            "sh",
            &crate::shell::tmux_argument(&shown),
        ]) {
            return;
        }
        if tmux_status(&[
            "display-message",
            &crate::shell::escape_tmux_message(&shown),
        ]) {
            return;
        }
    }
    eprintln!("{message}");
}

fn tmux_output(arguments: &[&str]) -> Option<Output> {
    let mut command = tool_command("tmux");
    command.args(arguments);
    // A stalled server must release the asynchronous GUI request's per-pane
    // latch. Bound both time and bytes, and reap the exact helper on failure.
    let output =
        crate::process::output_timeout_limited(&mut command, Duration::from_secs(2), 128 * 1024)
            .ok()?;
    output.status.success().then_some(output)
}

fn tmux_status(arguments: &[&str]) -> bool {
    let mut command = tool_command("tmux");
    command.args(arguments);
    crate::process::status_timeout(&mut command, Duration::from_secs(2))
        .is_ok_and(|status| status.success())
}

fn vim_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::{
        Target, augmented_tool_paths, executable, folder, is_own_socket, pane_key_for, remote_name,
        resolve_tool, tmux_edit_command,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tool_test_root() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("termnav-tool-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn a_folder_is_a_full_path() {
        for (text, want) in [("/a b", "/a b"), ("a/b", ""), ("x:/a", ""), ("", "")] {
            assert_eq!(folder(Some(&text.to_owned())), want, "{text:?}");
        }
        assert_eq!(folder(None), "");
    }

    #[test]
    fn another_host_gets_a_name_that_is_only_a_name() {
        for (text, want) in [
            ("a.rs:4", "./a.rs:4"),
            ("+a", "./+a"),
            ("x://a", "./x://a"),
            ("./a", "./a"),
            ("../a", "../a"),
            ("/a", "/a"),
            ("~/a", "~/a"),
            ("$HOME/a", "$HOME/a"),
            ("${HOME}/a", "${HOME}/a"),
            ("$HOME", "$HOME"),
            ("${HOME}:1", "${HOME}:1"),
            ("~:1:2", "~:1:2"),
            ("$HOMES", "./$HOMES"),
        ] {
            assert_eq!(remote_name(text), want, "{text:?}");
        }
    }

    #[test]
    fn an_editor_listens_on_a_socket_of_the_user() {
        let path = std::env::temp_dir().join(format!("tn-own-{}", std::process::id()));
        std::fs::write(&path, "").expect("write a file");
        assert!(!is_own_socket(&path), "a file is no socket");
        std::fs::remove_file(&path).expect("remove the file");
        let _listener = std::os::unix::net::UnixListener::bind(&path).expect("listen");
        assert!(is_own_socket(&path));
        std::fs::remove_file(&path).expect("remove the socket");
    }

    #[test]
    fn sparse_path_keeps_caller_tools_ahead_of_user_and_system_fallbacks() {
        let home = std::path::Path::new("/home/test");
        let paths = vec![
            std::path::PathBuf::from("/tmp/caller-tools"),
            std::path::PathBuf::from("/usr/bin"),
            std::path::PathBuf::from("/bin"),
        ];

        assert_eq!(
            augmented_tool_paths(home, paths, None),
            vec![
                std::path::PathBuf::from("/tmp/caller-tools"),
                std::path::PathBuf::from("/home/test/.local/bin"),
                std::path::PathBuf::from("/home/test/.local/share/mise/shims"),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
                std::path::PathBuf::from("/usr/bin"),
                std::path::PathBuf::from("/bin"),
            ]
        );
    }

    #[test]
    fn termux_system_bin_stays_after_user_tool_fallbacks() {
        let home = std::path::Path::new("/data/data/com.termux/files/home/test");
        let paths = vec![
            std::path::PathBuf::from("/tmp/caller-tools"),
            std::path::PathBuf::from("/data/data/com.termux/files/usr/bin"),
        ];

        assert_eq!(
            augmented_tool_paths(
                home,
                paths,
                Some(std::path::Path::new("/data/data/com.termux/files/usr")),
            ),
            vec![
                std::path::PathBuf::from("/tmp/caller-tools"),
                std::path::PathBuf::from("/data/data/com.termux/files/home/test/.local/bin"),
                std::path::PathBuf::from(
                    "/data/data/com.termux/files/home/test/.local/share/mise/shims"
                ),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
                std::path::PathBuf::from("/data/data/com.termux/files/usr/bin"),
            ]
        );
    }

    #[test]
    fn local_tool_paths_always_use_local_fallbacks() {
        assert_eq!(
            augmented_tool_paths(
                std::path::Path::new("/home/test"),
                vec![std::path::PathBuf::from("/usr/bin")],
                None,
            ),
            vec![
                std::path::PathBuf::from("/home/test/.local/bin"),
                std::path::PathBuf::from("/home/test/.local/share/mise/shims"),
                std::path::PathBuf::from("/opt/homebrew/bin"),
                std::path::PathBuf::from("/usr/local/bin"),
                std::path::PathBuf::from("/usr/bin"),
            ]
        );
    }

    #[test]
    fn tool_resolution_skips_an_inaccessible_shadow() {
        let root = tool_test_root();
        let shadow = root.join("shadow");
        let valid = root.join("valid");
        fs::create_dir_all(&shadow).expect("create shadow directory");
        fs::create_dir_all(&valid).expect("create valid directory");
        fs::write(shadow.join("tmux"), "shadow").expect("write shadow tool");
        fs::write(valid.join("tmux"), "valid").expect("write valid tool");
        fs::set_permissions(shadow.join("tmux"), fs::Permissions::from_mode(0o001))
            .expect("make shadow inaccessible to its owner");
        fs::set_permissions(valid.join("tmux"), fs::Permissions::from_mode(0o700))
            .expect("make valid tool executable");

        // Root can execute any regular file carrying an execute bit, so that
        // identity cannot construct this ordinary-user permission boundary.
        if !executable(&shadow.join("tmux")) {
            assert_eq!(
                resolve_tool("tmux", &[shadow, valid.clone()], &root),
                Some(valid.join("tmux"))
            );
        }
        fs::remove_dir_all(root).expect("remove tool fixture");
    }

    #[test]
    fn empty_path_component_resolves_to_an_explicit_current_directory() {
        let root = tool_test_root();
        fs::create_dir_all(&root).expect("create tool fixture");
        let tool = root.join("tmux");
        fs::write(&tool, "tool").expect("write tool");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))
            .expect("make tool executable");

        assert_eq!(resolve_tool("tmux", &[PathBuf::new()], &root), Some(tool));
        fs::remove_dir_all(root).expect("remove tool fixture");
    }

    #[test]
    fn link_locations_and_home_references_are_structured() {
        assert_eq!(
            Target::link_with_home(
                "~/src/main.rs:12:4",
                Some(std::ffi::OsStr::new("/home/test")),
            ),
            Target {
                file: "/home/test/src/main.rs".to_owned(),
                line: 12,
                column: 4
            }
        );
        assert_eq!(Target::link("name:words").line, 1);
    }

    #[test]
    fn link_suffix_retains_colons_in_the_filename() {
        assert_eq!(Target::link("/tmp/foo:bar:12").file, "/tmp/foo:bar");
    }

    #[test]
    fn link_suffix_retains_a_windows_drive() {
        assert_eq!(Target::link("C:/repo/main.rs:12").file, "C:/repo/main.rs");
    }

    #[test]
    fn generic_links_preserve_real_a_and_b_directories() {
        assert_eq!(Target::link("a/real.rs:2").file, "a/real.rs");
        assert_eq!(Target::link("b/real.rs:2").file, "b/real.rs");
    }

    #[test]
    fn pane_registry_keys_keep_server_and_socket_identity() {
        let comma = pane_key_for("/tmp/tmux,comma.sock,101,0", "%1");
        assert_ne!(comma, pane_key_for("/tmp/tmux,comma.sock,202,0", "%1"));
        assert_ne!(comma, pane_key_for("/tmp/tmux,comma.sock,101,0", "%2"));
        assert_ne!(
            pane_key_for("/tmp/a:b,101,0", "%1"),
            pane_key_for("/tmp/a/b,101,0", "%1")
        );
        assert!(comma.split('/').all(|component| component.len() <= 123));
    }

    #[test]
    fn socketless_tmux_fallback_builds_one_literal_edit_command() {
        let command = tmux_edit_command(
            &Target {
                file: "weird [name]*.md".to_owned(),
                line: 12,
                column: 34,
            },
            "/tmp/project",
        );

        assert_eq!(
            command,
            r#":exe 'e '.fnameescape("/tmp/project/weird [name]*.md")|call cursor(12,34)"#
        );
    }

    #[test]
    fn socketless_tmux_fallback_without_a_folder_keeps_the_name() {
        let command = tmux_edit_command(
            &Target {
                file: "+plus".to_owned(),
                line: 1,
                column: 1,
            },
            "",
        );

        assert_eq!(
            command,
            r#":exe 'e '.fnameescape("./+plus")|call cursor(1,1)"#
        );
    }

    #[test]
    fn socketless_tmux_fallback_never_types_control_bytes() {
        let command = tmux_edit_command(
            &Target {
                file: "a\n|quit\r\u{1b}file".to_owned(),
                line: 1,
                column: 0,
            },
            "/tmp",
        );
        assert!(!command.chars().any(char::is_control));
    }
}
