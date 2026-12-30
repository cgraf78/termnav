//! Production adapters for tmux, process ancestry, relays, and terminals.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::{Action, Backend, Client, Direction, Outcome, Scope, choose_client, reselect_client};
use crate::process;
use crate::relay::client::{new_nonce, send};
use crate::shell::tmux_field;
use crate::terminal::{self, TmuxMode};

const FIELD_SEPARATOR: char = '|';
const DECLINED_MARKER: &str = "__TERMNAV_DECLINED__";
const ERROR_MARKER: &str = "__TERMNAV_ERROR__";
const TMUX_TIMEOUT: Duration = Duration::from_secs(2);

/// Concrete navigation backend for the invoking process.
///
/// The environment is captured once. A single gesture therefore cannot see a
/// half-updated mixture if a shell hook changes variables while routing, while
/// live client/process state is deliberately re-read at every safety boundary.
pub struct SystemBackend {
    environment: HashMap<String, String>,
    terminal: Option<String>,
    /// The client that inherited its environment from a pane that does not
    /// host it, so that its relay variable is not its own either.
    unhosted_client: Option<u32>,
}

#[derive(Debug, Eq, PartialEq)]
struct McpConfig {
    address: String,
    path: String,
    token_file: PathBuf,
    method: String,
    tool: String,
    previous_command: String,
    next_command: String,
}

impl McpConfig {
    fn from_environment(environment: &HashMap<String, String>) -> Option<Self> {
        // Termnav owns the generic VS Code/MCP semantics; the consumer supplies
        // only deployment secrets and overrides. Requiring an explicit token
        // path avoids reaching into a consumer-specific state tree, while
        // loopback validation preserves the original trust boundary.
        let value = |name: &str| {
            environment
                .get(name)
                .filter(|value| !value.is_empty() && !value.contains(['\r', '\n']))
                .cloned()
        };
        let address =
            value("TERMNAV_VSCODE_MCP_ADDRESS").unwrap_or_else(|| "127.0.0.1:9876".to_owned());
        let socket = address.parse::<std::net::SocketAddr>().ok()?;
        if !socket.ip().is_loopback() {
            return None;
        }
        let path = value("TERMNAV_VSCODE_MCP_PATH").unwrap_or_else(|| "/mcp".to_owned());
        if !path.starts_with('/') {
            return None;
        }
        let token_file = PathBuf::from(value("TERMNAV_VSCODE_MCP_TOKEN_FILE")?);
        if !token_file.is_absolute() {
            return None;
        }
        Some(Self {
            address,
            path,
            token_file,
            method: value("TERMNAV_VSCODE_MCP_METHOD").unwrap_or_else(|| "tools/call".to_owned()),
            tool: value("TERMNAV_VSCODE_MCP_TOOL").unwrap_or_else(|| "execute_command".to_owned()),
            previous_command: value("TERMNAV_VSCODE_MCP_PREVIOUS_COMMAND")
                .unwrap_or_else(|| "workbench.action.terminal.focusPrevious".to_owned()),
            next_command: value("TERMNAV_VSCODE_MCP_NEXT_COMMAND")
                .unwrap_or_else(|| "workbench.action.terminal.focusNext".to_owned()),
        })
    }
}

impl SystemBackend {
    fn native_core(&self) -> bool {
        self.environment
            .get("TERM_PROGRAM")
            .is_some_and(|program| program == "ghostty")
            && (self.environment.contains_key("HC_TERMINAL_ID")
                || self.environment.contains_key("HC_TERMINAL_SOCKET"))
    }
    /// Build a backend from the process environment.
    #[must_use]
    pub fn from_current_environment() -> Self {
        Self::new(env::vars().collect())
    }

    /// Build a backend around an explicit environment for deterministic tests.
    #[must_use]
    pub fn new(environment: HashMap<String, String>) -> Self {
        Self {
            environment,
            terminal: None,
            unhosted_client: None,
        }
    }

    /// Write terminal requests that have no tmux client to `terminal` instead
    /// of the controlling terminal.
    ///
    /// Neovim's TUI runs the editor in its own session, so a navigation job it
    /// starts cannot open `/dev/tty`; the editor passes its stderr terminal.
    #[must_use]
    pub fn with_terminal(mut self, terminal: Option<String>) -> Self {
        self.terminal = terminal;
        self
    }

    fn tmux(&self, scope: &Scope, arguments: &[String]) -> Option<Output> {
        let mut command = Command::new("tmux");
        command.args(["-S", &scope.socket]);
        command.args(arguments);
        // An inherited TMUX value can silently retarget nested calls despite an
        // explicit socket on older tmux releases. Removing it makes the socket
        // argument the single source of server identity.
        command.env_remove("TMUX");
        process::output_timeout(&mut command, TMUX_TIMEOUT).ok()
    }

    fn outcome(output: Option<Output>) -> Outcome {
        let Some(output) = output else {
            return Outcome::Error;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        match stdout.trim() {
            DECLINED_MARKER => Outcome::Declined,
            ERROR_MARKER => Outcome::Error,
            _ if output.status.success() => Outcome::Handled,
            _ => Outcome::Error,
        }
    }

    fn all_clients(&self, socket: &str) -> Vec<Client> {
        let scope = Scope {
            socket: socket.to_owned(),
            pane: String::new(),
            session: None,
        };
        let format = [
            tmux_format(&["client_activity", "client_pid", "client_tty"]),
            tmux_field("client_termtype"),
            tmux_format(&[
                "session_id",
                "pane_id",
                "client_flags",
                "client_control_mode",
                "client_created",
            ]),
        ]
        .join("|");
        let Some(output) = self.tmux(
            &scope,
            &["list-clients".to_owned(), "-F".to_owned(), format],
        ) else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        parse_clients(socket, &String::from_utf8_lossy(&output.stdout))
            .into_iter()
            .filter(|client| !client.control)
            .collect()
    }

    fn matching_clients(&self, expected: &Client) -> Vec<Client> {
        if expected.socket.is_empty() {
            return vec![expected.clone()];
        }
        self.all_clients(&expected.socket)
            .into_iter()
            .filter(|current| {
                current.pane == expected.pane
                    && (expected.session.is_empty() || current.session == expected.session)
            })
            .collect()
    }

    fn same_route(current: &Client, expected: &Client) -> bool {
        current.pid == expected.pid
            && current.tty == expected.tty
            && current.pane == expected.pane
            && current.socket == expected.socket
            && (expected.created == 0 || current.created == expected.created)
            && (expected.session.is_empty() || current.session == expected.session)
    }

    fn move_tab(&self, scope: &Scope, direction: Direction) -> Outcome {
        let Some(fields) = self.tmux(
            scope,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                scope.target(),
                tmux_format(&["session_windows", "window_id"]),
            ],
        ) else {
            return Outcome::Error;
        };
        let text = String::from_utf8_lossy(&fields.stdout);
        let parts = text.trim().split(FIELD_SEPARATOR).collect::<Vec<_>>();
        let Some(count) = parts.first().and_then(|value| value.parse::<usize>().ok()) else {
            return Outcome::Error;
        };
        if !fields.status.success() || parts.len() != 2 {
            return Outcome::Error;
        }
        if count <= 1 {
            return Outcome::Declined;
        }

        let Some(session) = scope.session.as_ref() else {
            return Outcome::Error;
        };
        let Some(listed) = self.tmux(
            scope,
            &[
                "list-windows".to_owned(),
                "-t".to_owned(),
                session.clone(),
                "-F".to_owned(),
                "#{window_id}".to_owned(),
            ],
        ) else {
            return Outcome::Error;
        };
        let windows = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let Some(source_index) = windows.iter().position(|window| window == parts[1]) else {
            return Outcome::Error;
        };
        if !listed.status.success() {
            return Outcome::Error;
        }
        let target_index = match direction {
            Direction::Left => source_index.checked_sub(1),
            Direction::Right => source_index
                .checked_add(1)
                .filter(|index| *index < windows.len()),
            _ => None,
        };
        let Some(target_index) = target_index else {
            // Reordering at the end is an owned no-op, unlike selecting beyond
            // an edge, which must bubble to the next navigation scope.
            return Outcome::Handled;
        };
        let swap = crate::shell::join(&[
            "swap-window".to_owned(),
            "-d".to_owned(),
            "-s".to_owned(),
            format!("{session}:{}", parts[1]),
            "-t".to_owned(),
            format!("{session}:{}", windows[target_index]),
        ]);
        Self::outcome(self.tmux(
            scope,
            &[
                "if-shell".to_owned(),
                "-F".to_owned(),
                "-t".to_owned(),
                scope.target(),
                "#{&&:#{window_active},#{pane_active}}".to_owned(),
                swap,
                crate::shell::join(&[
                    "display-message".to_owned(),
                    "-p".to_owned(),
                    ERROR_MARKER.to_owned(),
                ]),
            ],
        ))
    }

    fn move_pane(&self, scope: &Scope, direction: Direction) -> Outcome {
        let (edge, target) = match direction {
            Direction::Left => ("pane_at_left", "{left-of}"),
            Direction::Down => ("pane_at_bottom", "{down-of}"),
            Direction::Up => ("pane_at_top", "{up-of}"),
            Direction::Right => ("pane_at_right", "{right-of}"),
            _ => return Outcome::Error,
        };
        let Some(session) = scope.session.as_ref() else {
            return Outcome::Error;
        };
        let swap = crate::shell::join(&[
            "swap-pane".to_owned(),
            "-d".to_owned(),
            "-s".to_owned(),
            scope.pane.clone(),
            "-t".to_owned(),
            format!("{session}:.{target}"),
        ]);
        let declined = crate::shell::join(&[
            "display-message".to_owned(),
            "-p".to_owned(),
            DECLINED_MARKER.to_owned(),
        ]);
        let movable = crate::shell::join(&[
            "if-shell".to_owned(),
            "-F".to_owned(),
            "-t".to_owned(),
            scope.target(),
            format!("#{{&&:#{{==:#{{window_zoomed_flag}},0}},#{{!=:#{{{edge}}},1}}}}"),
            swap,
            declined,
        ]);
        let inactive = crate::shell::join(&[
            "display-message".to_owned(),
            "-p".to_owned(),
            DECLINED_MARKER.to_owned(),
        ]);

        // Resolve and mutate in one tmux command queue. The outer predicate
        // revalidates exact active ownership immediately before swap-pane;
        // `-d` keeps focus attached to the pane identity being moved.
        Self::outcome(self.tmux(
            scope,
            &[
                "if-shell".to_owned(),
                "-F".to_owned(),
                "-t".to_owned(),
                scope.target(),
                "#{&&:#{>:#{window_active_clients},0},#{pane_active}}".to_owned(),
                movable,
                inactive,
            ],
        ))
    }

    /// Return whether a scope owns an action without mutating tmux state.
    ///
    /// Relay navigation must prepare its terminal commit path before the
    /// mutation occurs. This read-only probe uses the same ownership predicates
    /// as [`Backend::execute`] so preparation cannot arm an unrelated pane.
    #[must_use]
    pub fn can_execute(&self, scope: &Scope, action: Action, direction: Direction) -> bool {
        if action == Action::PaneMove {
            // Pane movement is never prepared for a relay commit. Only the
            // directly executing host may mutate its layout.
            return false;
        }
        if action == Action::PaneSelect {
            let edge = match direction {
                Direction::Left => "pane_at_left",
                Direction::Down => "pane_at_bottom",
                Direction::Up => "pane_at_top",
                Direction::Right => "pane_at_right",
                _ => return false,
            };
            let Some(output) = self.tmux(
                scope,
                &[
                    "display-message".to_owned(),
                    "-p".to_owned(),
                    "-t".to_owned(),
                    scope.target(),
                    tmux_format(&["window_active_clients", "pane_active", edge]),
                ],
            ) else {
                return false;
            };
            let text = String::from_utf8_lossy(&output.stdout);
            let fields = text.trim().split(FIELD_SEPARATOR).collect::<Vec<_>>();
            return output.status.success()
                && fields.len() == 3
                && fields[0].parse::<u64>().is_ok_and(|active| active > 0)
                && fields[1] == "1"
                && fields[2] == "0";
        }

        if scope.session.is_none() {
            return false;
        }
        let Some(output) = self.tmux(
            scope,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                scope.target(),
                tmux_format(&["window_active", "pane_active", "session_windows"]),
            ],
        ) else {
            return false;
        };
        let text = String::from_utf8_lossy(&output.stdout);
        let fields = text.trim().split(FIELD_SEPARATOR).collect::<Vec<_>>();
        output.status.success()
            && fields.len() == 3
            && fields[0] == "1"
            && fields[1] == "1"
            && fields[2].parse::<u64>().is_ok_and(|windows| windows > 1)
    }

    fn terminal_environment(&self, pid: u32, name: &str) -> Option<String> {
        process::environment(pid, name).or_else(|| self.environment.get(name).cloned())
    }

    /// Route a gesture through an already-established parent SSH transport.
    /// Callers own the process/client identity check; keeping the wire exchange
    /// shared gives direct remote editors the same result policy as tmux.
    fn relay_request(path: &str, action: Action, direction: Direction) -> Outcome {
        let scope = match action {
            Action::PaneSelect => "pane",
            Action::PaneMove => return Outcome::Declined,
            Action::TabSelect => "window",
            Action::TabMove => "move",
        };
        let request = json!({
            "v": crate::relay::protocol::VERSION,
            "op": crate::relay::protocol::operation::NAVIGATE,
            "scope": scope,
            "direction": direction.as_str(),
            "nonce": new_nonce(),
        });
        let Ok(reply) = send(Path::new(path), &request, Duration::from_secs(8)) else {
            return Outcome::Error;
        };
        match reply.get("result").and_then(Value::as_str) {
            Some(
                crate::relay::protocol::result::ARMED | crate::relay::protocol::result::EMITTED,
            ) => Outcome::Handled,
            Some(crate::relay::protocol::result::DECLINED) => Outcome::Declined,
            _ => Outcome::Error,
        }
    }

    fn vscode_socket(&self, socket: &str, token: &str, direction: Direction) -> bool {
        if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return false;
        }
        let payload = json!({ "direction": direction.as_str(), "token": token }).to_string();
        let request = http_request("/switch-tab", &payload, &[("Accept", "application/json")]);
        let Ok(mut stream) = UnixStream::connect(socket) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        http_success(&mut stream, request.as_bytes())
    }

    fn vscode_mcp(&self, direction: Direction) -> bool {
        let Some(config) = McpConfig::from_environment(&self.environment) else {
            return false;
        };
        let Ok(token) = fs::read_to_string(&config.token_file) else {
            return false;
        };
        let token = token.trim_end_matches('\n');
        if token.is_empty() {
            return false;
        }
        let command = if direction == Direction::Previous {
            &config.previous_command
        } else {
            &config.next_command
        };
        let call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": &config.method,
            "params": {
                "name": &config.tool,
                "arguments": { "command": command },
            },
        });
        let Some(response) = self.vscode_mcp_post(&config, &call, token) else {
            return false;
        };
        if response.get("error").is_none() {
            return true;
        }

        // The devserver MCP endpoint may outlive its initialization state.
        // Retry once after the protocol handshake, but never loop in response
        // to arbitrary server failures on a keypress path.
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {} },
        });
        let Some(initialized) = self.vscode_mcp_post(&config, &initialize, token) else {
            return false;
        };
        initialized.get("error").is_none()
            && self
                .vscode_mcp_post(&config, &call, token)
                .is_some_and(|reply| reply.get("error").is_none())
    }

    fn vscode_mcp_post(&self, config: &McpConfig, payload: &Value, token: &str) -> Option<Value> {
        let mut stream = TcpStream::connect(&config.address).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .ok()?;
        let body = payload.to_string();
        let request = http_request(
            &config.path,
            &body,
            &[("Authorization", &format!("Bearer {token}"))],
        );
        let response = http_response(&mut stream, request.as_bytes())?;
        let (_, body) = response.split_once("\r\n\r\n")?;
        serde_json::from_str(body).ok()
    }

    fn write_wezterm_var(tty: &str, name: &str, direction: Direction) -> bool {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let value = format!("{}:{nanos}.{}", direction.as_str(), std::process::id());
        let sequence = terminal::user_var(name, &value, TmuxMode::Raw);
        let Ok(mut descriptor) = terminal::open_writer(Path::new(tty)) else {
            return false;
        };
        descriptor.write_all(&sequence).is_ok()
    }
}

impl Backend for SystemBackend {
    fn current_scope(&mut self) -> Option<Scope> {
        if self.native_core() {
            return None;
        }
        let tmux = self.environment.get("TMUX")?;
        let pane = self.environment.get("TMUX_PANE")?;
        if !valid_pane(pane) {
            return None;
        }
        let mut parts = tmux.rsplitn(3, ',');
        let _flags = parts.next()?;
        let _pid = parts.next()?;
        let socket = parts.next()?;
        if socket.is_empty() {
            return None;
        }
        Some(Scope {
            socket: socket.to_owned(),
            pane: pane.clone(),
            session: None,
        })
    }

    fn execute(&mut self, scope: &Scope, action: Action, direction: Direction) -> Outcome {
        if action == Action::PaneMove {
            return self.move_pane(scope, direction);
        }
        if action == Action::PaneSelect {
            let (edge, flag) = match direction {
                Direction::Left => ("pane_at_left", "L"),
                Direction::Down => ("pane_at_bottom", "D"),
                Direction::Up => ("pane_at_top", "U"),
                Direction::Right => ("pane_at_right", "R"),
                _ => return Outcome::Error,
            };
            let select = crate::shell::join(&[
                "select-pane".to_owned(),
                "-t".to_owned(),
                scope.pane.clone(),
                format!("-{flag}"),
            ]);
            let declined = crate::shell::join(&[
                "display-message".to_owned(),
                "-p".to_owned(),
                DECLINED_MARKER.to_owned(),
            ]);
            let error = crate::shell::join(&[
                "display-message".to_owned(),
                "-p".to_owned(),
                ERROR_MARKER.to_owned(),
            ]);
            let inner = crate::shell::join(&[
                "if-shell".to_owned(),
                "-F".to_owned(),
                "-t".to_owned(),
                scope.pane.clone(),
                format!("#{{!=:#{{{edge}}},1}}"),
                select,
                declined,
            ]);
            return Self::outcome(self.tmux(
                scope,
                &[
                    "if-shell".to_owned(),
                    "-F".to_owned(),
                    "-t".to_owned(),
                    scope.target(),
                    "#{&&:#{>:#{window_active_clients},0},#{pane_active}}".to_owned(),
                    inner,
                    error,
                ],
            ));
        }

        let Some(session) = scope.session.as_ref() else {
            // Tab operations are session-relative. A pane alone is ambiguous
            // when its window is linked into multiple sessions.
            return Outcome::Error;
        };
        if action == Action::TabMove {
            return self.move_tab(scope, direction);
        }
        let command = if direction == Direction::Previous {
            "previous-window"
        } else {
            "next-window"
        };
        let owned = crate::shell::join(&[
            "if-shell".to_owned(),
            "-F".to_owned(),
            "#{>:#{session_windows},1}".to_owned(),
            crate::shell::join(&[command.to_owned(), "-t".to_owned(), session.clone()]),
            crate::shell::join(&[
                "display-message".to_owned(),
                "-p".to_owned(),
                DECLINED_MARKER.to_owned(),
            ]),
        ]);
        Self::outcome(self.tmux(
            scope,
            &[
                "if-shell".to_owned(),
                "-F".to_owned(),
                "-t".to_owned(),
                scope.target(),
                "#{&&:#{window_active},#{pane_active}}".to_owned(),
                owned,
                crate::shell::join(&[
                    "display-message".to_owned(),
                    "-p".to_owned(),
                    ERROR_MARKER.to_owned(),
                ]),
            ],
        ))
    }

    fn resolve_client(&mut self, scope: &Scope, started_at: u64) -> Option<Client> {
        let candidates = self
            .all_clients(&scope.socket)
            .into_iter()
            .filter(|client| {
                client.pane == scope.pane
                    && scope
                        .session
                        .as_ref()
                        .is_none_or(|session| &client.session == session)
            })
            .collect::<Vec<_>>();
        choose_client(&candidates, started_at, 2)
    }

    fn refresh_client(&mut self, client: &Client) -> Option<Client> {
        if client.socket.is_empty() {
            return Some(client.clone());
        }
        let matches = self
            .all_clients(&client.socket)
            .into_iter()
            .filter(|current| {
                current.pid == client.pid
                    && current.tty == client.tty
                    && (client.created == 0 || current.created == client.created)
            })
            .collect::<Vec<_>>();
        (matches.len() == 1).then(|| matches[0].clone())
    }

    fn inspect_scope(&mut self, scope: &Scope, started_at: u64) -> (Option<Scope>, Option<Client>) {
        let candidates = self
            .all_clients(&scope.socket)
            .into_iter()
            .filter(|client| {
                client.pane == scope.pane
                    && scope
                        .session
                        .as_ref()
                        .is_none_or(|session| &client.session == session)
            })
            .collect::<Vec<_>>();
        let selected = choose_client(&candidates, started_at, 2);
        let mut sessions = candidates
            .iter()
            .map(|client| client.session.as_str())
            .collect::<Vec<_>>();
        sessions.sort_unstable();
        sessions.dedup();
        let session = scope.session.clone().or_else(|| {
            if sessions.len() == 1 {
                Some(sessions[0].to_owned())
            } else {
                selected.as_ref().map(|client| client.session.clone())
            }
        });
        (
            session.map(|session| Scope {
                socket: scope.socket.clone(),
                pane: scope.pane.clone(),
                session: Some(session),
            }),
            selected,
        )
    }

    fn refresh_scope(&mut self, scope: &Scope) -> Option<Scope> {
        let target = if let Some(session) = &scope.session {
            session.clone()
        } else {
            let output = self.tmux(
                scope,
                &[
                    "display-message".to_owned(),
                    "-p".to_owned(),
                    "-t".to_owned(),
                    scope.pane.clone(),
                    "#{window_id}".to_owned(),
                ],
            )?;
            let window = String::from_utf8(output.stdout).ok()?.trim().to_owned();
            if !output.status.success() || !window.starts_with('@') {
                return None;
            }
            window
        };
        let output = self.tmux(
            scope,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                target,
                "#{pane_id}".to_owned(),
            ],
        )?;
        let pane = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        if !output.status.success() || !valid_pane(&pane) {
            return None;
        }
        Some(Scope {
            socket: scope.socket.clone(),
            pane,
            session: scope.session.clone(),
        })
    }

    fn validate_client(&mut self, client: &Client, started_at: u64) -> bool {
        let current = self.matching_clients(client);
        if client.exact {
            return current
                .iter()
                .any(|candidate| Self::same_route(candidate, client));
        }
        reselect_client(&current, started_at, 2)
            .is_some_and(|selected| Self::same_route(&selected, client))
    }

    fn parent_scope(&mut self, client: &Client) -> Option<Scope> {
        let (socket, pane) = process_tmux_parent(client.pid)?;
        let scope = Scope {
            socket,
            pane,
            session: None,
        };
        // A terminal window or editor started from a tmux pane keeps that pane
        // in the ancestry of everything it runs, but shows its clients in a
        // window of its own. Only the pane that owns the client's tty hosts it.
        let output = self.tmux(
            &scope,
            &[
                "display-message".to_owned(),
                "-p".to_owned(),
                "-t".to_owned(),
                scope.pane.clone(),
                "#{pane_tty}".to_owned(),
            ],
        );
        let Some(output) = output else {
            // A server too busy to answer may well host the client. Let the
            // next step fail on it, rather than route the key past it.
            return Some(scope);
        };
        if output.status.success()
            && String::from_utf8_lossy(&output.stdout).trim_end() == client.tty
        {
            return Some(scope);
        }
        self.unhosted_client = Some(client.pid);
        None
    }

    fn relay(&mut self, client: &Client, action: Action, direction: Direction) -> Outcome {
        if self.unhosted_client == Some(client.pid) {
            return Outcome::Declined;
        }
        let Some(path) = process::environment(client.pid, "TERMNAV_PARENT_RELAY") else {
            return Outcome::Declined;
        };
        if path.is_empty() {
            return Outcome::Declined;
        }
        if !process::tty_matches(client.pid, &client.tty) {
            return Outcome::Error;
        }
        Self::relay_request(&path, action, direction)
    }

    fn terminal(
        &mut self,
        client: Option<&Client>,
        action: Action,
        direction: Direction,
    ) -> Outcome {
        if self.native_core() && client.is_none() {
            return Outcome::Declined;
        }
        if action == Action::PaneMove {
            // Pane layout belongs to the current host. Keep this backend safe
            // even if a future router change accidentally offers the action
            // after local ancestry is exhausted.
            return Outcome::Declined;
        }
        if client.is_none()
            && let Some(path) = self
                .environment
                .get("TERMNAV_PARENT_RELAY")
                .filter(|path| !path.is_empty())
        {
            // A direct SSH editor has no remote tmux client to carry its
            // parent relay. Its own inherited environment is authoritative:
            // Neovim's job has no controlling tty, so it cannot be validated
            // as though it were a selected tmux client. The relay owns the
            // remote boundary, including decline/error; never reinterpret its
            // result as permission to act on a terminal on this host.
            return Self::relay_request(path, action, direction);
        }
        let (pid, tty, termtype) = client.map_or_else(
            || {
                (
                    std::process::id(),
                    self.terminal
                        .clone()
                        .unwrap_or_else(|| "/dev/tty".to_owned()),
                    self.environment.get("TERM").cloned().unwrap_or_default(),
                )
            },
            |client| (client.pid, client.tty.clone(), client.termtype.clone()),
        );
        let term_program = self
            .terminal_environment(pid, "TERM_PROGRAM")
            .unwrap_or_default();
        if termtype.starts_with("xterm.js") || term_program == "vscode" {
            if action != Action::TabSelect {
                return Outcome::Handled;
            }
            let socket = process::environment(pid, "TERMNAV_VSCODE_SOCKET").unwrap_or_default();
            let token = process::environment(pid, "TERMNAV_VSCODE_TOKEN").unwrap_or_default();
            let handled = if !socket.is_empty() {
                self.vscode_socket(&socket, &token, direction)
            } else {
                self.terminal_environment(pid, "TERMNAV_VSCODE_FALLBACK_BACKEND")
                    .is_some_and(|backend| backend == "mcp")
                    && self.vscode_mcp(direction)
            };
            return if handled {
                Outcome::Handled
            } else {
                Outcome::Error
            };
        }

        if termtype.starts_with("tmux") || termtype.starts_with("screen") {
            return Outcome::Handled;
        }
        if action == Action::PaneSelect {
            return Outcome::Handled;
        }
        let name = if action == Action::TabSelect {
            "TERMNAV_TAB_SELECT"
        } else {
            "TERMNAV_TAB_MOVE"
        };
        if Self::write_wezterm_var(&tty, name, direction) {
            Outcome::Handled
        } else {
            Outcome::Error
        }
    }
}

/// Parse tmux's constrained machine-readable client format.
#[must_use]
pub fn parse_clients(socket: &str, output: &str) -> Vec<Client> {
    output
        .lines()
        .filter_map(|line| {
            let fields = line.split(FIELD_SEPARATOR).collect::<Vec<_>>();
            if fields.len() != 9 || !valid_pane(fields[5]) {
                return None;
            }
            Some(Client {
                activity: fields[0].parse().ok()?,
                pid: fields[1].parse().ok()?,
                tty: (!fields[2].is_empty()).then(|| fields[2].to_owned())?,
                termtype: fields[3].to_owned(),
                session: (!fields[4].is_empty()).then(|| fields[4].to_owned())?,
                pane: fields[5].to_owned(),
                focused: fields[6].split(',').any(|flag| flag == "focused"),
                control: fields[7] == "1",
                socket: socket.to_owned(),
                exact: false,
                created: fields[8].parse().ok()?,
            })
        })
        .collect()
}

/// Find the nearest complete parent tmux identity without a depth limit.
#[must_use]
pub fn process_tmux_parent(mut pid: u32) -> Option<(String, String)> {
    let mut visited = std::collections::HashSet::new();
    while pid > 1 && visited.insert(pid) {
        let (parent, values) = process::parent_environment(pid, &["TMUX", "TMUX_PANE"])?;
        let tmux = values[0].as_deref().unwrap_or_default();
        let pane = values[1].as_deref().unwrap_or_default();
        let parts = tmux.rsplitn(3, ',').collect::<Vec<_>>();
        if parts.len() == 3 && !parts[2].is_empty() && valid_pane(pane) {
            return Some((parts[2].to_owned(), pane.to_owned()));
        }
        pid = parent;
    }
    None
}

fn valid_pane(value: &str) -> bool {
    value.strip_prefix('%').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn tmux_format(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|field| format!("#{{{field}}}"))
        .collect::<Vec<_>>()
        .join("|")
}

fn http_request(path: &str, body: &str, headers: &[(&str, &str)]) -> String {
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    request
}

fn http_success(stream: &mut impl ReadWrite, request: &[u8]) -> bool {
    http_response(stream, request).is_some_and(|response| {
        response
            .lines()
            .next()
            .is_some_and(|status| status.starts_with("HTTP/1.1 2"))
    })
}

fn http_response(stream: &mut impl ReadWrite, request: &[u8]) -> Option<String> {
    stream.write_all(request).ok()?;
    let _ = stream.shutdown_write();
    let mut response = Vec::new();
    stream.take(1_048_576).read_to_end(&mut response).ok()?;
    String::from_utf8(response).ok()
}

trait ReadWrite: Read + Write {
    fn shutdown_write(&self) -> std::io::Result<()>;
}

impl ReadWrite for UnixStream {
    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Write)
    }
}

impl ReadWrite for TcpStream {
    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Write)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{McpConfig, SystemBackend, parse_clients};
    use crate::navigation::{Action, Backend, Direction, Outcome};
    use crate::relay::{client::new_nonce, protocol};

    /// Reserve enough pathname space for a socket on macOS even when Cargo
    /// inherits a deeply nested temporary directory from the test runner.
    fn relay_socket_path() -> PathBuf {
        let temporary = std::env::temp_dir();
        let root = if temporary.as_os_str().len() > 60 && Path::new("/tmp").is_dir() {
            Path::new("/tmp")
        } else {
            &temporary
        };
        root.join(format!("tn-nav-{}.sock", new_nonce()))
    }

    /// Exercise the production socket exchange without touching process-global
    /// environment or an installed relay. Bound accept as well as I/O so a
    /// missing request reports a failure rather than hanging the test process.
    fn terminal_relay(action: Action, direction: Direction, result: &str) -> (Outcome, Value) {
        assert_eq!(
            Direction::parse(action, direction.as_str()),
            Ok(direction),
            "test requests must use a direction accepted by the real protocol"
        );
        let path = relay_socket_path();
        let listener = UnixListener::bind(&path).expect("bind isolated relay socket");
        listener.set_nonblocking(true).expect("nonblocking accept");
        let reply = json!({ "v": protocol::VERSION, "result": result }).to_string() + "\n";
        let peer = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "navigation never reached relay");
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept relay request: {error}"),
                }
            };
            // Darwin passes O_NONBLOCK on from the listener, unlike Linux.
            stream.set_nonblocking(false).expect("blocking reads");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .expect("write timeout");
            let mut line = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut line)
                .expect("read request");
            let request = serde_json::from_str(&line).expect("JSON request");
            stream
                .write_all(reply.as_bytes())
                .expect("reply to navigation");
            request
        });
        let mut backend = SystemBackend::new(HashMap::from([
            (
                "TERMNAV_PARENT_RELAY".to_owned(),
                path.to_string_lossy().into_owned(),
            ),
            // A local-terminal fallback would return a different outcome for
            // tab actions. The inherited relay owns this remote boundary.
            ("TERM".to_owned(), "xterm.js".to_owned()),
        ]));
        let outcome = backend.terminal(None, action, direction);
        let request = peer.join();
        std::fs::remove_file(path).expect("remove isolated relay socket");
        let request = request.expect("relay exchange completes");
        (outcome, request)
    }

    #[test]
    fn native_core_ignores_leaked_tmux_and_relay_context() {
        let mut backend = SystemBackend::new(HashMap::from([
            ("TERM_PROGRAM".to_owned(), "ghostty".to_owned()),
            ("HC_TERMINAL_ID".to_owned(), "t1z".to_owned()),
            ("TMUX".to_owned(), "/stale,1,0".to_owned()),
            ("TMUX_PANE".to_owned(), "%7".to_owned()),
            ("TERMNAV_PARENT_RELAY".to_owned(), "/stale-relay".to_owned()),
        ]));
        assert!(backend.current_scope().is_none());
        assert_eq!(
            backend.terminal(None, Action::PaneSelect, Direction::Left),
            Outcome::Declined
        );
        backend
            .environment
            .insert("TERM_PROGRAM".to_owned(), "tmux".to_owned());
        assert_eq!(backend.current_scope().unwrap().pane, "%7");
    }

    #[test]
    fn terminal_without_tmux_reports_an_unreachable_inherited_relay() {
        let mut backend = SystemBackend::new(HashMap::from([(
            "TERMNAV_PARENT_RELAY".to_owned(),
            relay_socket_path().to_string_lossy().into_owned(),
        )]));

        assert_eq!(
            backend.terminal(None, Action::PaneSelect, Direction::Left),
            Outcome::Error
        );
    }

    #[test]
    fn terminal_without_tmux_relays_pane_selection() {
        let (outcome, request) =
            terminal_relay(Action::PaneSelect, Direction::Left, protocol::result::ARMED);

        assert_eq!(outcome, Outcome::Handled);
        assert_eq!(request["v"], protocol::VERSION);
        assert_eq!(request["op"], protocol::operation::NAVIGATE);
        assert_eq!(request["scope"], "pane");
        assert_eq!(request["direction"], "left");
        assert_eq!(request["nonce"].as_str().expect("nonce").len(), 12);
    }

    #[test]
    fn terminal_without_tmux_relays_tab_selection() {
        let (outcome, request) = terminal_relay(
            Action::TabSelect,
            Direction::Next,
            protocol::result::EMITTED,
        );

        assert_eq!(outcome, Outcome::Handled);
        assert_eq!(request["scope"], "window");
        assert_eq!(request["direction"], "next");
    }

    #[test]
    fn terminal_without_tmux_relays_previous_tab_selection() {
        let (outcome, request) = terminal_relay(
            Action::TabSelect,
            Direction::Previous,
            protocol::result::ARMED,
        );

        assert_eq!(outcome, Outcome::Handled);
        assert_eq!(request["scope"], "window");
        assert_eq!(request["direction"], "previous");
    }

    #[test]
    fn terminal_without_tmux_relays_tab_movement() {
        let (outcome, request) =
            terminal_relay(Action::TabMove, Direction::Right, protocol::result::ARMED);

        assert_eq!(outcome, Outcome::Handled);
        assert_eq!(request["scope"], "move");
        assert_eq!(request["direction"], "right");
    }

    #[test]
    fn terminal_without_tmux_preserves_relay_decline_without_terminal_fallback() {
        let (outcome, _) = terminal_relay(
            Action::TabSelect,
            Direction::Previous,
            protocol::result::DECLINED,
        );

        assert_eq!(outcome, Outcome::Declined);
    }

    #[test]
    fn terminal_without_tmux_rejects_unknown_relay_result() {
        let (outcome, _) = terminal_relay(Action::PaneSelect, Direction::Right, "unknown-result");

        assert_eq!(outcome, Outcome::Error);
    }

    #[test]
    fn terminal_without_tmux_never_relays_pane_movement() {
        let path = relay_socket_path();
        let listener = UnixListener::bind(&path).expect("bind isolated relay socket");
        listener.set_nonblocking(true).expect("nonblocking accept");
        let mut backend = SystemBackend::new(HashMap::from([(
            "TERMNAV_PARENT_RELAY".to_owned(),
            path.to_string_lossy().into_owned(),
        )]));

        assert_eq!(
            backend.terminal(None, Action::PaneMove, Direction::Left),
            Outcome::Declined
        );
        assert_eq!(
            listener
                .accept()
                .expect_err("pane movement must not connect")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(listener);
        std::fs::remove_file(path).expect("remove isolated relay socket");
    }

    #[test]
    fn terminal_without_tmux_keeps_outermost_pane_selection_harmless() {
        let mut backend = SystemBackend::new(HashMap::new());

        assert_eq!(
            backend.terminal(None, Action::PaneSelect, Direction::Left),
            Outcome::Handled
        );
    }

    #[test]
    fn client_parser_preserves_route_identity() {
        let clients = parse_clients(
            "/tmp/tmux.sock",
            "100|10|/dev/pts/10|xterm.js(6.1)|$1|%2|attached,focused,UTF-8|0|80\n",
        );

        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].pid, 10);
        assert!(clients[0].focused);
        assert!(!clients[0].control);
        assert_eq!(clients[0].created, 80);
    }

    #[test]
    fn mcp_configuration_requires_only_the_deployment_token_path() {
        assert!(McpConfig::from_environment(&HashMap::new()).is_none());

        let defaults = McpConfig::from_environment(&HashMap::from([(
            "TERMNAV_VSCODE_MCP_TOKEN_FILE".to_owned(),
            "/tmp/token".to_owned(),
        )]))
        .expect("token path enables generic MCP defaults");
        assert_eq!(defaults.address, "127.0.0.1:9876");
        assert_eq!(defaults.path, "/mcp");
        assert_eq!(defaults.method, "tools/call");
        assert_eq!(defaults.tool, "execute_command");
        assert_eq!(
            defaults.previous_command,
            "workbench.action.terminal.focusPrevious"
        );
        assert_eq!(defaults.next_command, "workbench.action.terminal.focusNext");

        let environment = HashMap::from([
            (
                "TERMNAV_VSCODE_MCP_ADDRESS".to_owned(),
                "127.0.0.1:1234".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_PATH".to_owned(),
                "/custom-mcp".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_TOKEN_FILE".to_owned(),
                "/tmp/token".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_METHOD".to_owned(),
                "custom/call".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_TOOL".to_owned(),
                "run_command".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_PREVIOUS_COMMAND".to_owned(),
                "editor.previous".to_owned(),
            ),
            (
                "TERMNAV_VSCODE_MCP_NEXT_COMMAND".to_owned(),
                "editor.next".to_owned(),
            ),
        ]);
        let config = McpConfig::from_environment(&environment).expect("complete MCP config");
        assert_eq!(config.address, "127.0.0.1:1234");
        assert_eq!(config.path, "/custom-mcp");
        assert_eq!(config.token_file, Path::new("/tmp/token"));
        assert_eq!(config.method, "custom/call");
        assert_eq!(config.tool, "run_command");
        assert_eq!(config.previous_command, "editor.previous");
        assert_eq!(config.next_command, "editor.next");

        for (name, value) in [
            ("TERMNAV_VSCODE_MCP_ADDRESS", "192.0.2.1:9876"),
            ("TERMNAV_VSCODE_MCP_TOKEN_FILE", "relative/token"),
        ] {
            let mut invalid = HashMap::from([(
                "TERMNAV_VSCODE_MCP_TOKEN_FILE".to_owned(),
                "/tmp/token".to_owned(),
            )]);
            invalid.insert(name.to_owned(), value.to_owned());
            assert!(McpConfig::from_environment(&invalid).is_none(), "{name}");
        }
    }
}
