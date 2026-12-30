-- Open file paths clicked in tmux/WezTerm panes inside this nvim instance.
--
-- This module intentionally resolves paths against terminal state (the clicked
-- pane cwd, terminal job cwd, and literal $HOME references), not workspace repo
-- roots. A terminal link like `src/main.lua` should mean "relative to where
-- that command printed it", even when nvim's active buffer belongs to another
-- repo or the bare home workspace.

-- selene: allow(undefined_variable)
local vim = vim
-- selene: allow(global_usage)
local _G = _G

local M = {}

local function state_home()
  local path = vim.env.XDG_STATE_HOME
  if type(path) == "string" and path:match("^/") then
    return path
  end

  local home = vim.env.HOME
  if type(home) == "string" and home ~= "" then
    return home .. "/.local/state"
  end

  return nil
end

local state_root = state_home()
local state_dir = state_root and (state_root .. "/nvim-tmux-open") or nil
local server_address
local owned_socket
local uv = vim.uv or vim.loop
local publish_counter = 0

local function user_id()
  if type(uv.os_get_passwd) == "function" then
    local passwd = uv.os_get_passwd()
    if type(passwd) == "table" and passwd.uid ~= nil then
      return passwd.uid
    end
  end
  return vim.fn.getuid()
end

local function hex_encode(value)
  return (value:gsub(".", function(char)
    return string.format("%02x", string.byte(char))
  end))
end

local function registry_key(value)
  local encoded = hex_encode(value)
  local components = {}
  local offset = 1
  while offset <= #encoded do
    local prefix = offset == 1 and "v1-" or ""
    components[#components + 1] = prefix .. encoded:sub(offset, offset + 119)
    offset = offset + 120
  end
  return table.concat(components, "/")
end

local function tmux_identity()
  local tmux = vim.env.TMUX
  if type(tmux) ~= "string" then
    return "", ""
  end

  local socket, server_pid = tmux:match("^(.*),([^,]*),[^,]*$")
  if not socket then
    return tmux, ""
  end
  return socket, server_pid
end

local function pane_key()
  local pane = vim.env.TMUX_PANE
  local hc_socket, hc_pane = vim.env.HC_TERMINAL_SOCKET, vim.env.HC_TERMINAL_ID
  if vim.env.TERM_PROGRAM == "ghostty" and (hc_socket ~= nil or hc_pane ~= nil) then
    if
      hc_socket
      and hc_socket:match("^/")
      and hc_pane
      and hc_pane:match("^t[1-9][0-9bcdfghjkmnpqrstvwxyz]*$")
    then
      return registry_key("hc\0" .. hc_socket .. "\0" .. hc_pane)
    end
    -- Partial Core identity must not publish into a leaked outer tmux scope.
    return registry_key("\0\0" .. tostring(vim.fn.getpid()))
  end
  if pane and pane ~= "" then
    local socket, server_pid = tmux_identity()
    return registry_key(socket .. "\0" .. server_pid .. "\0" .. pane)
  end
  local herdr_socket, herdr_pane = vim.env.HERDR_SOCKET_PATH, vim.env.HERDR_PANE_ID
  if
    vim.env.HERDR_ENV == "1"
    and herdr_socket
    and herdr_socket:match("^/")
    and herdr_pane
    and herdr_pane ~= ""
  then
    return registry_key("herdr\0" .. herdr_socket .. "\0" .. herdr_pane)
  end
  return registry_key("\0\0" .. tostring(vim.fn.getpid()))
end

local process_pid = tostring(vim.fn.getpid())
local process_nonce = tostring(uv.hrtime()):gsub("[^%w_.-]", "_")
local owner_key = "p" .. process_pid .. "-" .. process_nonce
local socket_key = process_pid .. "-" .. process_nonce

local function ensure_private_dir(path)
  if vim.fn.mkdir(path, "p", 448) == -1 and vim.fn.isdirectory(path) ~= 1 then
    error("cannot create private registry directory: " .. path)
  end
  if vim.fn.setfperm(path, "rwx------") ~= 1 then
    error("cannot secure registry directory: " .. path)
  end
end

local function ensure_private_runtime_dir(path)
  if vim.fn.mkdir(path, "p", 448) == -1 then
    error("cannot create private socket directory: " .. path)
  end
  local stat, stat_error = uv.fs_lstat(path)
  if not stat or stat.type ~= "directory" then
    local detail = stat_error or (stat and stat.type) or "unknown file type"
    error("unsafe socket directory: " .. path .. ": " .. tostring(detail))
  end
  local uid = user_id()
  if stat.uid and uid >= 0 and stat.uid ~= uid then
    error("socket directory is owned by another user: " .. path)
  end
  if vim.fn.setfperm(path, "rwx------") ~= 1 then
    error("cannot secure socket directory: " .. path)
  end
end

local function socket_path()
  local basename = "nvim-" .. socket_key .. ".sock"
  local candidates = {}
  local runtime = vim.env.XDG_RUNTIME_DIR
  if
    type(runtime) == "string"
    and runtime:match("^/")
    and not runtime:find("\n", 1, true)
    and vim.fn.isdirectory(runtime) == 1
  then
    candidates[#candidates + 1] = runtime .. "/termnav"
  end
  local temporary = vim.env.TMPDIR
  if
    type(temporary) == "string"
    and temporary:match("^/")
    and not temporary:find("\n", 1, true)
    and vim.fn.isdirectory(temporary) == 1
  then
    candidates[#candidates + 1] = temporary .. "/termnav-" .. tostring(user_id())
  end
  candidates[#candidates + 1] = "/tmp/termnav-" .. tostring(user_id())

  -- macOS has the smaller common Unix-domain socket limit. Staying below 100
  -- bytes leaves room for the terminating NUL on every supported platform.
  for _, directory in ipairs(candidates) do
    local path = directory .. "/" .. basename
    if #path <= 100 then
      ensure_private_runtime_dir(directory)
      return path
    end
  end
  error("cannot create a Neovim socket within the platform path limit")
end

-- The rename alone keeps readers from seeing half a record. Do not flush the
-- file to disk as well: macOS flushes the whole drive, several milliseconds per
-- file, and a busy disk takes far longer. A record only names the socket of a
-- running editor, so after a power failure it is worthless, and readers skip a
-- file that came back empty.
local function temporary_path(path)
  publish_counter = publish_counter + 1
  return path .. ".tmp." .. owner_key .. "." .. tostring(publish_counter)
end

local function atomic_write(path, value)
  local temp = temporary_path(path)
  local fd, open_error = uv.fs_open(temp, "wx", 384)
  if not fd then
    error("cannot create registry record: " .. tostring(open_error))
  end

  local function abort(message)
    pcall(uv.fs_close, fd)
    pcall(uv.fs_unlink, temp)
    error(message)
  end

  local content = value .. "\n"
  local written, write_error = uv.fs_write(fd, content, -1)
  if written ~= #content then
    abort("cannot write registry record: " .. tostring(write_error or "short write"))
  end
  local closed, close_error = uv.fs_close(fd)
  fd = nil
  if not closed then
    pcall(uv.fs_unlink, temp)
    error("cannot close registry record: " .. tostring(close_error))
  end
  local renamed, rename_error = uv.fs_rename(temp, path)
  if not renamed then
    pcall(uv.fs_unlink, temp)
    error("cannot publish registry record: " .. tostring(rename_error))
  end
end

-- Opening a picker gives focus to three windows or buffers. The editor must not
-- wait for that many new files: on Btrfs, creating one waits while the
-- filesystem commits, sometimes for half a second. One set of records is written
-- at a time, so an older one never replaces a newer one. Focus changes in the
-- meantime need only one more set, with the last record. A second `setup` shares
-- this state, because it writes the same files.
local writer = { next = nil, writing = false, stopped = false }

-- The same without making the editor wait: Neovim's worker threads do each step,
-- and `done` gets an error message or nil. It runs in a fast context.
local function atomic_write_in_background(path, value, done)
  local temp = temporary_path(path)
  local content = value .. "\n"

  -- Without a request no callback comes.
  local function start(request, start_error)
    if not request then
      done("cannot write registry record: " .. tostring(start_error))
    end
  end

  local function discard(message)
    start(uv.fs_unlink(temp, function()
      done(message)
    end))
  end

  start(uv.fs_open(temp, "wx", 384, function(open_error, fd)
    if not fd then
      done("cannot create registry record: " .. tostring(open_error))
      return
    end
    start(uv.fs_write(fd, content, -1, function(write_error, written)
      start(uv.fs_close(fd, function(close_error)
        if written ~= #content then
          discard("cannot write registry record: " .. tostring(write_error or "short write"))
        elseif close_error then
          discard("cannot close registry record: " .. tostring(close_error))
        elseif writer.stopped then
          discard()
        else
          start(uv.fs_rename(temp, path, function(rename_error)
            if rename_error then
              discard("cannot publish registry record: " .. tostring(rename_error))
            else
              done()
            end
          end))
        end
      end))
    end))
  end))
end

local function write_next()
  local set = writer.next
  writer.next = nil
  writer.writing = set ~= nil and not writer.stopped
  if not writer.writing then
    return
  end

  local function write_target(index)
    if writer.stopped or not set.targets[index] then
      write_next()
      return
    end
    atomic_write_in_background(set.targets[index], set.record, function(message)
      if message then
        vim.schedule(function()
          vim.notify("nvim-tmux-open: " .. message, vim.log.levels.ERROR)
        end)
        write_next()
      else
        write_target(index + 1)
      end
    end)
  end
  write_target(1)
end

local function write_in_background(targets, record)
  writer.next = { targets = targets, record = record }
  if not writer.writing then
    write_next()
  end
end

-- Stop, and let the step end that a worker thread has begun: it would bring a
-- record back after its removal, or put an old one in the place of a new one.
local function stop_writing()
  writer.stopped = true
  if writer.writing then
    vim.wait(1000, function()
      return not writer.writing
    end, 1, true)
  end
end

local function publication_record(address)
  if type(address) ~= "string" or address == "" or address:find("\n", 1, true) then
    error("cannot publish an invalid Neovim socket address")
  end
  local sequence = string.format("%020.0f", uv.hrtime())
  return table.concat({ "v2", sequence, owner_key, address }, "\n")
end

function M.server()
  -- Keep one advertised address even if this instance had to start its own
  -- RPC socket; v:servername is not guaranteed to change after serverstart().
  if server_address and server_address ~= "" then
    return server_address
  end

  if vim.v.servername ~= "" and not vim.v.servername:find("\n", 1, true) then
    server_address = vim.v.servername
  else
    if not state_dir then
      return ""
    end
    ensure_private_dir(state_dir)
    local socket = socket_path()
    vim.fn.delete(socket)
    local started = vim.fn.serverstart(socket)
    if type(started) ~= "string" or started == "" then
      error("cannot start Neovim RPC server at " .. socket)
    end
    server_address = started
    owned_socket = socket
  end

  return server_address
end

local function stop_owned_server()
  if not owned_socket then
    return
  end

  if server_address and server_address ~= "" then
    pcall(vim.fn.serverstop, server_address)
  end
  pcall(vim.fn.delete, owned_socket)
  owned_socket = nil
  server_address = nil
end

local function normal_win()
  local alt = vim.fn.win_getid(vim.fn.winnr("#"))
  if alt ~= 0 and vim.api.nvim_win_is_valid(alt) then
    local buf = vim.api.nvim_win_get_buf(alt)
    if vim.bo[buf].buftype == "" then
      return alt
    end
  end

  local current = vim.api.nvim_get_current_win()
  local current_buf = vim.api.nvim_win_get_buf(current)
  if vim.bo[current_buf].buftype == "" then
    return current
  end

  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    local buf = vim.api.nvim_win_get_buf(win)
    if vim.bo[buf].buftype == "" then
      return win
    end
  end

  return current
end

local function absolute(path)
  return path:match("^/") or path:match("^%a:[/\\]")
end

local function join(dir, path)
  return (dir:gsub("/$", "")) .. "/" .. path
end

local function expand_home_ref(path)
  local home = vim.env.HOME
  if type(home) ~= "string" or home == "" then
    return path
  end

  -- Ctrl-click regex links keep source snippets literal. Expand only the
  -- conventional home aliases, not general shell syntax.
  if path == "$HOME" or path == "${HOME}" then
    return home
  end

  local suffix = path:match("^%$HOME/(.+)$")
  if suffix then
    return join(home, suffix)
  end

  suffix = path:match("^%${HOME}/(.+)$")
  if suffix then
    return join(home, suffix)
  end

  return path
end

local function exists(path)
  return vim.fn.filereadable(path) == 1 or vim.fn.isdirectory(path) == 1
end

local function realpath(path)
  if type(path) ~= "string" or path == "" then
    return path
  end

  if uv and uv.fs_realpath then
    local ok, resolved = pcall(uv.fs_realpath, path)
    if ok and resolved and resolved ~= "" then
      return resolved
    end
  end

  return path
end

local function proc_cwd(pid)
  -- Linux exposes process cwd as a /proc symlink. Prefer it when available so
  -- WSL/minimal hosts do not need lsof just to resolve terminal click paths.
  local cwd = realpath("/proc/" .. tostring(pid) .. "/cwd")
  if cwd ~= "/proc/" .. tostring(pid) .. "/cwd" then
    return cwd
  end

  return nil
end

function M.terminal_cwd(win)
  win = win or vim.api.nvim_get_current_win()
  if not vim.api.nvim_win_is_valid(win) then
    return nil
  end

  local buf = vim.api.nvim_win_get_buf(win)
  local job = vim.b[buf].terminal_job_id
  if not job then
    return nil
  end

  local pid = vim.fn.jobpid(job)
  if not pid or pid <= 0 then
    return nil
  end

  local process_cwd = proc_cwd(pid)
  if process_cwd then
    return process_cwd
  end

  if vim.fn.executable("lsof") ~= 1 then
    return nil
  end

  local lines = vim.fn.systemlist({ "lsof", "-a", "-p", tostring(pid), "-d", "cwd", "-Fn" })
  if vim.v.shell_error ~= 0 then
    return nil
  end

  for _, line in ipairs(lines) do
    local cwd = line:match("^n(.+)$")
    if cwd then
      return realpath(cwd)
    end
  end

  return nil
end

local function resolve(path, base_cwd, source)
  if source ~= "cli" then
    path = expand_home_ref(path)
  end

  if absolute(path) then
    return path
  end

  local current = vim.api.nvim_get_current_win()
  -- The folder counts only as a full path.
  local base = type(base_cwd) == "string" and absolute(base_cwd) and base_cwd or nil
  local term = M.terminal_cwd(current)
  local from_nvim = source == "nvim"

  if base then
    local base_path = join(base, path)
    if exists(base_path) and not from_nvim then
      return base_path
    end
  end
  if term and from_nvim then
    local term_path = join(term, path)
    if exists(term_path) then
      return term_path
    end
  end
  if base then
    return join(base, path)
  end

  -- A full path: a name without a folder is one in the folder of the editor.
  return join(vim.fn.getcwd(), path)
end

function M.open_now(path, line, col, base_cwd, source)
  if type(path) ~= "string" or path == "" then
    return false
  end

  path = resolve(path, base_cwd, source)
  line = tonumber(line) or 1
  col = tonumber(col) or 0
  if line < 1 then
    line = 1
  end

  local win = normal_win()
  if vim.api.nvim_win_is_valid(win) then
    vim.api.nvim_set_current_win(win)
  end

  -- Exactly this path: a name is no pattern.
  local before = vim.api.nvim_buf_get_name(0)
  local ok, err =
    pcall(vim.cmd, { cmd = "edit", args = { path }, magic = { file = false, bar = false } })
  -- After the question about a swap file, the file is open and there is an error as well.
  if ok or vim.api.nvim_buf_get_name(0) ~= before then
    vim.api.nvim_win_set_cursor(0, { math.min(line, vim.api.nvim_buf_line_count(0)), 0 })
    if col > 0 then
      pcall(vim.api.nvim_win_set_cursor, 0, { line, col - 1 })
    end
  end
  if not ok then
    error(err, 0)
  end

  return true
end

function M.open(path, line, col, base_cwd, source)
  -- Quitting can wait for a record. The caller must learn that this editor will
  -- not show the file any more.
  if vim.v.exiting ~= vim.NIL then
    error("Neovim is exiting")
  end
  vim.schedule(function()
    local ok, err = pcall(M.open_now, path, line, col, base_cwd, source)
    if not ok then
      vim.notify("nvim-tmux-open: " .. tostring(err), vim.log.levels.ERROR)
    end
  end)
  return true
end

function M.setup()
  _G.nvim_tmux_open = M.open
  if not state_dir then
    return false
  end

  local registry_dir = state_dir .. "/registry"
  local panes_dir = registry_dir .. "/panes"
  local current_dir = registry_dir .. "/current"
  local owners_dir = registry_dir .. "/owners"
  local pane_dir = panes_dir .. "/" .. pane_key()
  local pane_owners_dir = pane_dir .. "/owners"
  local current_owners_dir = current_dir .. "/owners"
  local pane_record = pane_owners_dir .. "/" .. owner_key
  local current_record = current_owners_dir .. "/" .. owner_key
  local pane_latest = pane_dir .. "/latest"
  local current_latest = current_dir .. "/latest"
  local owner_record = owners_dir .. "/" .. owner_key

  ensure_private_dir(state_dir)
  ensure_private_dir(registry_dir)
  ensure_private_dir(panes_dir)
  ensure_private_dir(current_dir)
  ensure_private_dir(owners_dir)
  ensure_private_dir(pane_dir)
  ensure_private_dir(pane_owners_dir)
  ensure_private_dir(current_owners_dir)

  -- Each complete latest record is its scope's data linearization point. It
  -- carries the full socket record; the separate owner marker below proves that
  -- the publisher committed its initial record set.
  local targets = { pane_record, current_record, pane_latest, current_latest }

  local function publish()
    local record = publication_record(M.server())
    for _, target in ipairs(targets) do
      atomic_write(target, record)
    end
  end

  local function publish_in_background()
    write_in_background(targets, publication_record(M.server()))
  end

  local function cleanup()
    -- Revoke the owner before removing its records or socket. Readers validate
    -- every record against this marker, so an exiting instance becomes
    -- ineligible immediately instead of remaining selectable during teardown.
    vim.fn.delete(owner_record)
    stop_writing()
    vim.fn.delete(pane_record)
    vim.fn.delete(current_record)
    stop_owned_server()
  end

  local group = vim.api.nvim_create_augroup("nvim_tmux_open", { clear = true })
  vim.api.nvim_create_autocmd({
    "BufEnter",
    "FocusGained",
    "TermEnter",
    "VimEnter",
    "WinEnter",
  }, {
    group = group,
    callback = publish_in_background,
  })

  vim.api.nvim_create_autocmd("VimLeavePre", {
    group = group,
    callback = cleanup,
  })

  stop_writing()
  writer.stopped = false
  local published, publish_error = pcall(publish)
  if published then
    -- The owner marker is the initial publication's commit point. Writing it
    -- last prevents a failed setup from authorizing a partial set of records.
    published, publish_error = pcall(atomic_write, owner_record, "v2")
  end
  if not published then
    pcall(vim.api.nvim_del_augroup_by_id, group)
    cleanup()
    error(publish_error)
  end

  return true
end

return M
