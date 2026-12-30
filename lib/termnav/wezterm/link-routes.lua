local M = {}

-- Read side of termnav's private WezTerm user-var protocol. Consumers should
-- call route helpers such as is_nvim() instead of reading the raw pane vars.
-- The nvim writer in lib/termnav/nvim/setup.lua declares the same names; the two
-- run in different Lua hosts and cannot share a module reliably, so keep the two
-- tables in sync.
local user_vars = {
  is_nvim = "IS_NVIM",
  open_socket = "NVIM_OPEN_SOCKET",
  link_cwd = "NVIM_LINK_CWD",
  remote_link_host = "NVIM_REMOTE_LINK_HOST",
  remote_cwd = "NVIM_REMOTE_CWD",
  remote_tmux = "NVIM_REMOTE_TMUX",
}

-- Shell-only state is separate from the Neovim protocol table above: Neovim
-- does not own the surrounding shell's tmux membership and must never publish
-- it. Consumers still read this state only through route helpers.
local shell_user_vars = {
  tmux = "TERMNAV_TMUX",
  herdr_tabs = "TERMNAV_HERDR_TABS",
  hc_tabs = "TERMNAV_HC_TABS",
}

-- Schemes TERMNAV_OPEN_URL may hand to the desktop opener. This mirrors
-- `SCHEMES` in src/browser.rs, but it is the enforcing copy: any program whose
-- output reaches this terminal, including `cat` of a remote file, can set the
-- user var without going through `termnav open-url`. Desktop handlers for
-- other schemes reach local files (`file:`, `vscode://file/...`), mount shares
-- (`smb:`), or launch programs. The two hosts cannot share code, so the
-- WezTerm integration suite pins this table to the Rust constant.
local open_url_schemes = {
  "http",
  "https",
  "mailto",
}

local open_errors = {
  local_unavailable = "Could not open this file. Start a Neovim session in this context and try again.",
  remote_unavailable = "Could not open this remote file. Keep an approved SSH master and Neovim session running, or configure an exact-pane remote opener.",
  request_busy = "A file-open request is already in progress in this pane. Please try again when it finishes.",
}

-- A WezTerm launched from the macOS Dock or a desktop menu inherits a minimal
-- PATH such as /usr/bin:/bin:/usr/sbin:/sbin, so a bare helper name would not
-- resolve there: file opens would report an error and Ctrl-V image paste
-- would silently do nothing. The installer's default command directory is
-- ~/.local/bin, so look there before falling back to PATH. This module cannot locate its own install root
-- instead: WezTerm's embedded Lua has no `debug` library.
local function default_bin_dir()
  local home = os.getenv("HOME")
  if not home or home == "" then
    return nil
  end
  return (home:gsub("[/\\]$", "")) .. "/.local/bin"
end

local function readable(path)
  local file = io.open(path, "r")
  if file then
    file:close()
    return true
  end
  return false
end

function M.new(wezterm, options)
  options = options or {}
  local routes = {}
  -- Pane metadata belongs to the child process and can be shared by several
  -- terminal clients attached to one tmux session. Instance identity must
  -- instead come from the WezTerm process handling this callback. An explicit
  -- setup value is easiest for named GUI classes; the environment fallbacks
  -- support mux sockets injected into that GUI's launch environment.
  local remote_open_scope = options.remote_open_scope
    or os.getenv("TERMNAV_WEZTERM_SCOPE")
    or os.getenv("WEZTERM_UNIX_SOCKET")
    or ""
  local opening = {}

  function routes.open_error_message(reason)
    return open_errors[reason] or "Could not open this file."
  end

  local function report_open_error(window, pane, reason)
    if type(options.on_open_error) == "function" then
      options.on_open_error(window, pane, reason)
    else
      window:toast_notification("Open file", routes.open_error_message(reason), nil, 6000)
    end
  end

  -- Return the URL when TERMNAV_OPEN_URL may open it, or nil and a fixed
  -- reason. The rules match `Url::parse` in src/browser.rs: a non-empty target
  -- after the first colon, a case-insensitive scheme from open_url_schemes,
  -- and no control characters (Rust's `char::is_control`: C0, DEL, and the
  -- UTF-8 encoded C1 range). Nothing is decoded first, so a percent-encoded or
  -- padded scheme simply fails the comparison.
  function routes.open_url(value)
    if type(value) ~= "string" or value == "" then
      return nil, "empty"
    end
    for index = 1, #value do
      local byte = value:byte(index)
      if byte < 0x20 or byte == 0x7f then
        return nil, "control character"
      end
      if byte == 0xc2 then
        local continuation = value:byte(index + 1)
        if continuation and continuation >= 0x80 and continuation <= 0x9f then
          return nil, "control character"
        end
      end
    end
    local scheme, target = value:match("^([^:]*):(.*)$")
    if not scheme or target == "" then
      return nil, "missing scheme or target"
    end
    -- ASCII-only lowering, like Rust's `to_ascii_lowercase`: string.lower
    -- follows the C locale and must not decide a security comparison.
    scheme = scheme:gsub("[A-Z]", function(letter)
      return string.char(letter:byte() + 32)
    end)
    for _, allowed in ipairs(open_url_schemes) do
      if scheme == allowed then
        return value
      end
    end
    return nil, "disallowed scheme"
  end

  function routes.uri_decode(s)
    return (s:gsub("%%(%x%x)", function(hex)
      return string.char(tonumber(hex, 16))
    end))
  end

  -- Regex replacement captures are filenames, not serialized URIs. A separate
  -- scheme preserves literal percent escapes without breaking encoded callers.
  function routes.raw_link_uri(capture)
    return "nvim-open-raw://" .. capture
  end

  function routes.local_file_host(host)
    host = host:lower()
    if host == "" or host == "localhost" or host == "127.0.0.1" or host == "::1" then
      return true
    end

    local hostname = wezterm.hostname():lower()
    -- As in the native router, the name without its domain is this machine, too.
    return host == hostname
      or host == hostname:match("^[^.]*")
      or host == hostname .. ".local"
      or host == hostname .. ".lan"
  end

  function routes.is_nvim(pane)
    return pane:get_user_vars()[user_vars.is_nvim] == "true"
  end

  local function tmux_owner(pane, pane_user_vars)
    local shell_tmux = pane_user_vars[shell_user_vars.tmux]
    if shell_tmux == "true" then
      -- Positive metadata is authoritative and keeps managed tmux panes off
      -- WezTerm's foreground-process query on every navigation gesture.
      return true
    end
    if shell_tmux ~= nil then
      -- An empty shell value clears stale remote metadata after a child exits,
      -- but it cannot describe an unmanaged tmux process launched afterward.
      -- Retain the compatibility probe so that child still owns its chords.
      return routes.foreground_basename(pane) == "tmux"
    end

    if pane_user_vars[user_vars.remote_tmux] == "true" then
      return true
    end

    -- Metadata-free panes retain the compatibility fallback for unmanaged
    -- tmux clients. This is intentionally the only path that asks WezTerm to
    -- inspect the foreground process.
    return routes.foreground_basename(pane) == "tmux"
  end

  function routes.is_tmux(pane)
    if not pane or type(pane.get_user_vars) ~= "function" then
      return false
    end

    return tmux_owner(pane, pane:get_user_vars() or {})
  end

  local function native_tabs(pane, marker)
    if
      not pane
      or type(pane.get_user_vars) ~= "function"
      or type(pane.is_alt_screen_active) ~= "function"
    then
      return false
    end
    local vars = pane:get_user_vars() or {}
    -- The marker is advisory. Never consume these keys at a prompt after
    -- an interrupted attachment or on behalf of a surrounding tmux client.
    return vars[marker] == "true" and pane:is_alt_screen_active() and not tmux_owner(pane, vars)
  end

  --- Return true only in the outer PTY of a managed Herdr client.
  function routes.is_herdr(pane)
    return native_tabs(pane, shell_user_vars.herdr_tabs)
  end

  --- Return true only in the outer PTY of a managed hc-tui client.
  function routes.is_hc(pane)
    return native_tabs(pane, shell_user_vars.hc_tabs)
  end

  function routes.terminal_owner(pane)
    if not pane or type(pane.get_user_vars) ~= "function" then
      return "terminal"
    end

    -- Navigation callbacks need one mutually exclusive answer. Snapshot the
    -- protocol once so a single UI gesture cannot perform duplicate RPC-like
    -- user-var reads or observe two different publication generations.
    local pane_user_vars = pane:get_user_vars() or {}
    if pane_user_vars[user_vars.is_nvim] == "true" then
      return "nvim"
    end
    if tmux_owner(pane, pane_user_vars) then
      return "tmux"
    end
    return "terminal"
  end

  function routes.file_uri_path(uri)
    local host, path = uri:match("^file://([^/]*)(/.*)$")
    if not path then
      return nil
    end

    if not routes.local_file_host(host) then
      return nil
    end

    return routes.uri_decode(path)
  end

  function routes.remote_file_uri(uri)
    local host, path = uri:match("^file://([^/]+)(/.*)$")
    if not path or routes.local_file_host(host) then
      return nil, nil
    end

    return host, routes.uri_decode(path)
  end

  function routes.remote_uri(uri)
    local host, path = uri:match("^nvim%-remote://([^/]+)(/.*)$")
    if not path or host == "" then
      return nil, nil
    end

    return host, routes.uri_decode(path)
  end

  function routes.pane_cwd_is_local(pane)
    local cwd_uri = pane:get_current_working_dir()
    if not cwd_uri then
      return true
    end

    local host = cwd_uri.host or ""
    return routes.local_file_host(host)
  end

  function routes.pane_link_cwd(pane)
    local user_var_cwd = pane:get_user_vars()[user_vars.link_cwd]
    if user_var_cwd and user_var_cwd ~= "" then
      return user_var_cwd
    end

    local cwd_uri = pane:get_current_working_dir()
    return cwd_uri and cwd_uri.file_path or ""
  end

  function routes.remote_pane_info(pane)
    local pane_user_vars = pane:get_user_vars()
    local user_var_host = pane_user_vars[user_vars.remote_link_host]
    local user_var_cwd = pane_user_vars[user_vars.remote_cwd]
    local cwd_uri = pane:get_current_working_dir()
    if user_var_host and user_var_host ~= "" and not routes.local_file_host(user_var_host) then
      -- The shell/nvim-published cwd is authoritative. WezTerm's cwd metadata
      -- can point at the local ssh process or be stale inside tmux, so only use
      -- it when the host explicitly matches the remote pane.
      if user_var_cwd and user_var_cwd ~= "" then
        return user_var_host, user_var_cwd
      end
      if cwd_uri and cwd_uri.host == user_var_host then
        return user_var_host, cwd_uri.file_path
      end
      return user_var_host, nil
    end

    if not cwd_uri then
      return nil, nil
    end

    local host = cwd_uri.host or ""
    if host == "" or routes.local_file_host(host) then
      return nil, nil
    end

    return host, cwd_uri.file_path
  end

  function routes.relative_path_info(path_info)
    local home = path_info == "~"
      or path_info:sub(1, 2) == "~/"
      or path_info == "$HOME"
      or path_info:sub(1, 6) == "$HOME/"
      or path_info == "${HOME}"
      or path_info:sub(1, 8) == "${HOME}/"

    return not path_info:match("^/") and not path_info:match("^%a:[/\\]") and not home
  end

  function routes.resolve_remote_path_info(path_info, cwd)
    if cwd and cwd ~= "" and routes.relative_path_info(path_info) then
      return cwd:gsub("/$", "") .. "/" .. path_info
    end

    return path_info
  end

  local function basename(path)
    return tostring(path or ""):gsub("\\", "/"):match("([^/]+)$") or ""
  end

  function routes.foreground_basename(pane)
    if not pane or type(pane.get_foreground_process_name) ~= "function" then
      return nil
    end

    local ok, name = pcall(function()
      return pane:get_foreground_process_name()
    end)
    if not ok then
      return nil
    end
    return basename(name)
  end

  local function remote_client_pid(process, executable)
    if
      type(process) ~= "table"
      or basename(process.executable) ~= executable
      or type(process.argv) ~= "table"
      or type(process.pid) ~= "number"
    then
      return nil
    end
    for index = 2, #process.argv do
      local argument = process.argv[index]
      if argument == "--" then
        break
      end
      if
        argument == "--remote" and process.argv[index + 1]
        or type(argument) == "string" and argument:match("^%-%-remote=.+$")
      then
        return process.pid
      end
    end
    return nil
  end

  local function supervised_pid(process, executable, hc_mode)
    local argv = process.argv
    local script = type(argv) == "table" and argv[2]
    if
      basename(process.executable) == "bash"
      and type(script) == "string"
      and script:match("/lib/termnav/shell/herdr%-attach%.sh$")
      and (argv[3] == "--hc") == hc_mode
    then
      for _, child in pairs(process.children or {}) do
        local pid = remote_client_pid(child, executable)
        if pid then
          return pid
        end
      end
    end
    return nil
  end

  --- Return the local native client that can read this desktop's clipboard.
  --- Unlike tab ownership, a remote-set OSC user variable is not sufficient.
  function routes.native_herdr_pid(pane)
    if
      not pane
      or type(pane.get_foreground_process_info) ~= "function"
      or type(pane.is_alt_screen_active) ~= "function"
      or not pane:is_alt_screen_active()
    then
      return nil
    end
    local ok, foreground = pcall(pane.get_foreground_process_info, pane)
    if not ok or type(foreground) ~= "table" then
      return nil
    end
    local pid = remote_client_pid(foreground, "herdr")
    if pid then
      return pid
    end
    -- DS's optional provider holds the foreground process group so it can
    -- clear the tab marker on exit. Identify its live child, not just its argv.
    return supervised_pid(foreground, "herdr", false)
  end

  --- A locally running hc-tui --remote can read the desktop clipboard.
  --- A raw SSH client running hc-tui on its server cannot do that.
  function routes.native_hc_pid(pane)
    if
      not pane
      or type(pane.get_foreground_process_info) ~= "function"
      or type(pane.is_alt_screen_active) ~= "function"
      or not pane:is_alt_screen_active()
    then
      return nil
    end
    local ok, foreground = pcall(pane.get_foreground_process_info, pane)
    if not ok or type(foreground) ~= "table" then
      return nil
    end
    return remote_client_pid(foreground, "hc-tui") or supervised_pid(foreground, "hc-tui", true)
  end

  -- An explicit TERMNAV_BIN_DIR wins, then the installer's ~/.local/bin, then
  -- PATH lookup of the bare name.
  function routes.helper_command(name)
    local override = os.getenv("TERMNAV_BIN_DIR")
    if override and override ~= "" then
      return override:gsub("/$", "") .. "/" .. name
    end
    local bin_dir = default_bin_dir()
    if bin_dir and readable(bin_dir .. "/" .. name) then
      return bin_dir .. "/" .. name
    end
    return name
  end

  function routes.run_nvim_helper(window, argv, reason, pane)
    if not window or not wezterm.time or not wezterm.time.call_after then
      -- Older consumers without an event scheduler retain the nonblocking
      -- launcher. Supported stable WezTerm always uses the acknowledged path.
      wezterm.background_child_process(argv)
      return true
    end

    local key = routes.pane_id(pane)
    if opening[key] then
      report_open_error(window, pane, "request_busy")
      return false
    end
    opening[key] = true
    local function alive()
      -- Deferred callbacks outlive panes/windows. Validate both before the
      -- request and again after awaiting a child, never a cached focus guess.
      return pcall(function()
        window:get_dimensions()
        pane:get_dimensions()
      end)
    end
    wezterm.time.call_after(0, function()
      if not alive() then
        opening[key] = nil
        return
      end
      -- In the exact 20240203 stable source this API is create_async_function
      -- backed by smol::process::Command.output().await. Running it in the
      -- scheduled event coroutine yields the GUI while native RPC/SSH applies
      -- its deadlines; background_child_process cannot report failure.
      local ok, succeeded = pcall(wezterm.run_child_process, argv)
      opening[key] = nil
      if (not ok or not succeeded) and alive() then
        report_open_error(window, pane, reason)
      end
    end)
    return true
  end

  function routes.pane_id(pane)
    if pane and type(pane.pane_id) == "function" then
      return tostring(pane:pane_id())
    end
    return ""
  end

  function routes.pane_scope(_)
    return remote_open_scope
  end

  function routes.open_in_nvim(window, pane, path_info, mode)
    routes.run_nvim_helper(window, {
      routes.helper_command("termnav"),
      "nvim",
      "open",
      mode or "link",
      path_info,
      routes.pane_link_cwd(pane),
      routes.is_nvim(pane) and "nvim" or "terminal",
      pane:get_user_vars()[user_vars.open_socket] or "",
    }, "local_unavailable", pane)
  end

  function routes.open_remote_in_nvim(window, pane, remote_host, path_info, mode)
    -- The native opener first reuses an authenticated ControlMaster and then,
    -- if configured, asks one explicit transport helper to act on this exact
    -- pane. A raw terminal byte stream cannot acknowledge tmux command mode, so
    -- this module deliberately never synthesizes prefix keys or timed typing.
    routes.run_nvim_helper(window, {
      routes.helper_command("termnav"),
      "nvim",
      "open",
      mode or "link",
      path_info,
      "",
      "remote",
      remote_host,
      "wezterm",
      routes.pane_scope(pane),
      routes.pane_id(pane),
    }, "remote_unavailable", pane)
  end

  function routes.open_uri(window, pane, uri)
    local path_info = uri:match("^nvim%-open%-raw://(.+)$")
    local encoded_path = uri:match("^nvim%-open://(.+)$")
    if encoded_path then
      path_info = routes.uri_decode(encoded_path)
    end
    local lazygit_path_info = uri:match("^lazygit%-edit://(.+)$")
    if lazygit_path_info then
      path_info = routes.uri_decode(lazygit_path_info)
    end
    if path_info then
      local remote_host, remote_cwd = routes.remote_pane_info(pane)
      if remote_host then
        routes.open_remote_in_nvim(
          window,
          pane,
          remote_host,
          routes.resolve_remote_path_info(path_info, remote_cwd)
        )
        return false
      end

      routes.open_in_nvim(window, pane, path_info)
      return false
    end

    local remote_host
    remote_host, path_info = routes.remote_uri(uri)
    if path_info then
      -- Ripgrep diagnostic links carry the same host vocabulary locally and
      -- over SSH. A localhost diagnostic must not enter the remote opener.
      if routes.local_file_host(remote_host) then
        routes.open_in_nvim(window, pane, path_info)
      else
        routes.open_remote_in_nvim(window, pane, remote_host, path_info)
      end
      return false
    end

    remote_host, path_info = routes.remote_file_uri(uri)
    if path_info then
      routes.open_remote_in_nvim(window, pane, remote_host, path_info, "file")
      return false
    end

    path_info = routes.file_uri_path(uri)
    if path_info then
      if routes.pane_cwd_is_local(pane) then
        -- file: identifies a filename, never diagnostic :line:column syntax.
        -- Keep that provenance after decoding so a literal report:2026 cannot
        -- silently open its neighbor report, even when both files exist.
        routes.open_in_nvim(window, pane, path_info, "file")
        return false
      end
      return true
    end

    return true
  end

  function routes.setup()
    wezterm.on("open-uri", function(window, pane, uri)
      return routes.open_uri(window, pane, uri)
    end)
    wezterm.on("user-var-changed", function(window, pane, name, value)
      if value == "" then
        return
      end

      -- Rust appends a nonce to navigation values so repeated gestures still
      -- produce distinct user-var updates. The direction before the colon is
      -- the stable public vocabulary consumed here.
      local direction = value:match("^([^:]+):") or value
      if name == "TERMNAV_TAB_SELECT" and (direction == "next" or direction == "previous") then
        local relative = direction == "previous" and -1 or 1
        window:perform_action(wezterm.action.ActivateTabRelative(relative), pane)
      elseif name == "TERMNAV_TAB_MOVE" and (direction == "left" or direction == "right") then
        local relative = direction == "left" and -1 or 1
        window:perform_action(wezterm.action.MoveTabRelative(relative), pane)
      elseif name == "TERMNAV_OPEN_URL" then
        local url, reason = routes.open_url(value)
        if url then
          wezterm.open_with(url)
        elseif type(wezterm.log_warn) == "function" then
          -- The value is untrusted terminal output; never echo it into the log.
          wezterm.log_warn("termnav: ignored TERMNAV_OPEN_URL request: " .. reason)
        end
      end
    end)
  end

  return routes
end

return M
