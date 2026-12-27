-- selene: allow(undefined_variable)
local vim = vim

local M = {}

local declined_marker = "__TERMNAV_DECLINED__"
local error_marker = "__TERMNAV_ERROR__"

local pane_directions = {
  left = { window = "h", tmux = "L", edge = "left", key = "<C-h>", move_key = "<M-H>" },
  down = { window = "j", tmux = "D", edge = "bottom", key = "<C-j>", move_key = "<M-J>" },
  up = { window = "k", tmux = "U", edge = "top", key = "<C-k>", move_key = "<M-K>" },
  right = { window = "l", tmux = "R", edge = "right", key = "<C-l>", move_key = "<M-L>" },
}

local function default_command(arguments)
  local output = vim.fn.system(arguments)
  return vim.v.shell_error, output
end

local function default_spawn(arguments, on_exit)
  local stdout = {}
  local job = vim.fn.jobstart(arguments, {
    stdout_buffered = true,
    on_stdout = function(_, data)
      stdout = data or {}
    end,
    on_exit = function(_, status)
      on_exit(status, table.concat(stdout, "\n"):gsub("\n+$", ""))
    end,
  })
  if job <= 0 then
    return nil
  end
  return {
    cancel = function()
      vim.fn.jobstop(job)
    end,
  }
end

local function default_application()
  local function view(window)
    return vim.api.nvim_win_call(window, function()
      return vim.fn.winsaveview()
    end)
  end

  return {
    tab_count = function()
      return #vim.api.nvim_list_tabpages()
    end,
    tab_select = function(direction)
      vim.cmd(direction == "previous" and "tabprevious" or "tabnext")
    end,
    tab_move = function(direction)
      vim.cmd(direction == "left" and "tabmove -1" or "tabmove +1")
    end,
    pane_move = function(source, target)
      local source_buffer = vim.api.nvim_win_get_buf(source)
      local target_buffer = vim.api.nvim_win_get_buf(target)
      local source_view = view(source)
      local target_view = view(target)
      if source_buffer ~= target_buffer then
        local first = pcall(vim.api.nvim_win_set_buf, source, target_buffer)
        local second = first and pcall(vim.api.nvim_win_set_buf, target, source_buffer)
        if not second then
          if first then
            pcall(vim.api.nvim_win_set_buf, source, source_buffer)
          end
          return false
        end
      end
      -- Cursor and viewport are window-local even when both windows display
      -- one buffer. Swap them unconditionally so the user's visible pane,
      -- rather than only its buffer identity, follows the movement.
      pcall(vim.api.nvim_win_call, source, function()
        vim.fn.winrestview(target_view)
      end)
      pcall(vim.api.nvim_win_call, target, function()
        vim.fn.winrestview(source_view)
      end)
      vim.api.nvim_set_current_win(target)
      return true
    end,
  }
end

local function application_with_defaults(overrides)
  local application = default_application()
  -- Application integrations usually override only the tab abstraction (for
  -- example, Bufferline instead of native tabpages). Merge that partial policy
  -- over provider defaults so adding a new independent primitive cannot make
  -- an older, otherwise valid consumer silently lose local behavior.
  for name, callback in pairs(overrides or {}) do
    application[name] = callback
  end
  return application
end

-- Absolute directory of this file, fixed at load time: a relative chunk name
-- resolved later, after `:cd`, could name a file in an untrusted directory.
-- fs_realpath is safe in libuv callbacks and fails closed on a missing path.
local module_dir = (function()
  local uv = type(vim) == "table" and (vim.uv or vim.loop) or nil
  local info = type(debug) == "table" and debug.getinfo(1, "S") or nil
  local source = info and info.source or ""
  local dir = source:sub(1, 1) == "@" and source:sub(2):gsub("\\", "/"):match("^(.*)/[^/]+$")
  if not uv or not dir then
    return nil
  end
  return uv.fs_realpath(dir == "" and "/" or dir)
end)()

-- Outside tmux a native request may end at the terminal itself. Under Neovim
-- 0.10+ the editor runs in its own session, so the job cannot open /dev/tty
-- and needs the editor's terminal named. wezterm-vars.lua owns that lookup.
-- Consumers may construct this module without setup.lua, so load the sibling
-- file here; anything unavailable keeps Termnav's /dev/tty default.
local editor_tty_path

local function default_terminal()
  if editor_tty_path == nil then
    editor_tty_path = false
    if module_dir then
      local ok, vars = pcall(dofile, module_dir .. "/wezterm-vars.lua")
      if ok and type(vars) == "table" and type(vars.editor_tty_path) == "function" then
        editor_tty_path = vars.editor_tty_path
      end
    end
  end
  return editor_tty_path and editor_tty_path() or nil
end

local function in_hc()
  return vim.env.TERM_PROGRAM == "ghostty"
    and (vim.env.HC_TERMINAL_ID ~= nil or vim.env.HC_TERMINAL_SOCKET ~= nil)
end

local function tmux_context()
  -- Core can inherit the environment that started its server. A real inner
  -- tmux sets TERM_PROGRAM=tmux, whereas inherited TMUX alone is stale here.
  if in_hc() then
    return nil
  end
  local value = vim.env.TMUX or ""
  local socket = value:match("^(.*),%d+,%d+$")
  local pane = vim.env.TMUX_PANE or ""
  if not socket or socket == "" or not pane:match("^%%%d+$") then
    return nil
  end
  return { socket = socket, pane = pane }
end

local function in_herdr()
  -- Herdr clears outer tmux identity when spawning a pane. A complete tmux
  -- identity here belongs to an inner tmux and keeps its existing routing.
  return vim.env.HERDR_ENV == "1" and tmux_context() == nil and not in_hc()
end

function M.new(options)
  options = options or {}

  -- Public embedding options: application, command, executable, mappings,
  -- notify, schedule, spawn, and terminal. The defaults own native Termnav
  -- behavior; consumers replace a collaborator only when their host API
  -- requires it.

  local ctx = {
    application = application_with_defaults(options.application),
    command = options.command or default_command,
    executable = options.executable or "termnav",
    mappings = options.mappings ~= false,
    notify = options.notify or vim.notify,
    schedule = options.schedule or vim.schedule,
    spawn = options.spawn or default_spawn,
    terminal = options.terminal or default_terminal,
  }
  local queue = {}
  local running
  local generation = 0
  local tmux_was_last = false
  local continuation
  local pane_mappings = { n = {}, t = {} }

  local function report(message)
    -- Navigation errors should be visible, but notifications are deliberately
    -- emitted only for launch/queue failures. A command returning "declined"
    -- is ordinary routing policy and stays silent.
    ctx.notify(message, vim.log.levels.WARN, { title = "Termnav" })
  end

  -- The `--tty` argument for a request outside tmux, or nil to keep Termnav's
  -- /dev/tty default. Resolved per request because UIs can attach and detach;
  -- the lookup is a few syscalls next to the process it accompanies. A broken
  -- collaborator must never wedge the queue, so failures degrade to nil.
  local function terminal_argument()
    if tmux_context() then
      return nil
    end
    local ok, path = pcall(ctx.terminal)
    if not ok or type(path) ~= "string" or path == "" or path == "/dev/tty" then
      return nil
    end
    return path
  end

  local drain
  drain = function()
    if running ~= nil or #queue == 0 then
      return
    end

    local request = table.remove(queue, 1)
    local tty = not request.herdr and terminal_argument() or nil
    generation = generation + 1
    local token = { generation = generation }
    running = token

    -- Keep exactly one native process in flight. Serial completion preserves
    -- key order without retaining a resident interpreter, and each successor
    -- observes the focus change completed by its predecessor.
    local arguments = {
      ctx.executable,
      "navigate",
      request.herdr and "--herdr-pane" or "--emit-continuation",
      request.action,
      request.direction,
    }
    if not request.herdr and continuation ~= nil and continuation ~= "" then
      arguments[#arguments + 1] = "--continuation"
      arguments[#arguments + 1] = continuation
    end
    if tty then
      arguments[#arguments + 1] = "--tty"
      arguments[#arguments + 1] = tty
    end
    local ok, handle = pcall(ctx.spawn, arguments, function(status, output)
      ctx.schedule(function()
        -- VimLeave or a replacement generation may invalidate this callback
        -- after the child exits. Never let a stale completion drain a queue it
        -- no longer owns.
        if running ~= token then
          return
        end
        running = nil
        continuation = status == 0 and output ~= nil and output ~= "" and output or nil
        if status ~= 0 and status ~= 3 then
          report("navigation request failed (status " .. tostring(status) .. ")")
        end
        drain()
      end)
    end)
    if not ok or handle == nil or handle == false then
      if running == token then
        running = nil
      end
      report("cannot start native navigation request")
      -- The failed request is consumed, but later queued keys remain useful.
      -- Schedule rather than recurse so a broken executable cannot overflow
      -- Lua's stack while draining a large burst of already queued requests.
      ctx.schedule(drain)
      return
    end
    token.handle = handle
  end

  function ctx.stop()
    queue = {}
    continuation = nil
    generation = generation + 1
    local current = running
    running = nil
    if current ~= nil and type(current.handle) == "table" and current.handle.cancel ~= nil then
      current.handle.cancel()
    end
  end

  function ctx.route(action, direction)
    if in_hc() then
      -- Any outer Core focus belongs to the frontend that captured the key;
      -- an editor-originated request has no such client identity.
      return false
    end
    local herdr = in_herdr()
    if herdr and action ~= "pane-select" then
      -- Herdr exposes pane focus, but an unscoped tab API can move another
      -- client and the pane's TTY cannot carry the WezTerm return request.
      return false
    end
    if #queue >= 100 then
      report("navigation queue is full; dropping the newest request")
      return false
    end
    queue[#queue + 1] = { action = action, direction = direction, herdr = herdr }
    drain()
    return true
  end

  local function tmux_pane(direction)
    local current = tmux_context()
    if current == nil then
      return "absent"
    end
    local spec = pane_directions[direction]
    local select = string.format("select-pane -t %s -%s", current.pane, spec.tmux)
    local owned = string.format(
      "if-shell -F -t %s '#{!=:#{pane_at_%s},1}' '%s' 'display-message -p %s'",
      current.pane,
      spec.edge,
      select,
      declined_marker
    )
    local status, output = ctx.command({
      "tmux",
      "-S",
      current.socket,
      "if-shell",
      "-F",
      "-t",
      current.pane,
      "#{&&:#{window_active},#{pane_active}}",
      owned,
      "display-message -p " .. error_marker,
    })
    if status ~= 0 or vim.trim(output or "") == error_marker then
      return "error"
    end
    if vim.trim(output or "") == declined_marker then
      return "declined"
    end
    return "handled"
  end

  local function tmux_previous(current)
    ctx.command({
      "tmux",
      "-S",
      current.socket,
      "if-shell",
      "-F",
      "-t",
      current.pane,
      "#{&&:#{window_active},#{pane_active}}",
      "select-pane -t " .. current.pane .. " -l",
      "display-message -p ''",
    })
  end

  function ctx.pane(direction)
    local spec = pane_directions[direction]
    if spec == nil then
      error("invalid pane direction: " .. tostring(direction))
    end

    local before = vim.api.nvim_get_current_win()
    local ok = pcall(vim.cmd, "wincmd " .. spec.window)
    if ok and vim.api.nvim_get_current_win() ~= before then
      tmux_was_last = false
      return true
    end

    if in_herdr() then
      return ctx.route("pane-select", direction)
    end
    if in_hc() then
      return false
    end
    if tmux_context() == nil then
      -- A direct SSH editor has no local tmux scope, but its inherited relay
      -- still leads to the containing host's tmux pane. Let the shared router
      -- cross that boundary; a real outermost editor remains a no-op rather
      -- than inventing directional navigation for terminal application panes.
      if (vim.env.TERMNAV_PARENT_RELAY or "") ~= "" then
        return ctx.route("pane-select", direction)
      end
      return true
    end

    tmux_was_last = true
    local result = tmux_pane(direction)
    if result == "declined" then
      -- The fast path owns only an adjacent pane in this window. Every
      -- ancestry, client, session, relay, and terminal decision remains in
      -- the shared router.
      return ctx.route("pane-select", direction)
    end
    return true
  end

  function ctx.pane_move(direction)
    local spec = pane_directions[direction]
    if spec == nil then
      error("invalid pane-move direction: " .. tostring(direction))
    end

    local source = vim.api.nvim_get_current_win()
    local ok = pcall(vim.cmd, "wincmd " .. spec.window)
    local neighbor = vim.api.nvim_get_current_win()
    vim.api.nvim_set_current_win(source)
    if ok and neighbor ~= source then
      -- Neovim cannot reparent arbitrary nodes in an asymmetric split tree.
      -- Exchange the two buffers and their views instead: this moves the
      -- user-visible pane one directional step without reshaping unrelated
      -- windows, then follows that content into its new slot.
      if type(ctx.application.pane_move) ~= "function" then
        -- Consumers may explicitly disable a primitive by replacing it with a
        -- non-function. Decline locally instead of crashing or unexpectedly
        -- moving an outer tmux pane.
        return false
      end
      return ctx.application.pane_move(source, neighbor)
    end

    if tmux_context() == nil then
      return true
    end
    return ctx.route("pane-move", direction)
  end

  function ctx.previous()
    local current = tmux_context()
    if tmux_was_last and current ~= nil then
      tmux_previous(current)
      return true
    end

    local before = vim.api.nvim_get_current_win()
    local ok = pcall(vim.cmd, "wincmd p")
    if ok and vim.api.nvim_get_current_win() ~= before then
      tmux_was_last = false
      return true
    end

    -- Previous-pane toggling is local state, not directional bubbling. Keep
    -- the single tmux operation fast and consume the request at the outermost
    -- scope rather than guessing which ancestor's history the user intended.
    if current ~= nil then
      tmux_previous(current)
      tmux_was_last = true
    end
    return true
  end

  function ctx.application_count()
    local count = ctx.application.tab_count and ctx.application.tab_count() or 1
    return tonumber(count) or 1
  end

  function ctx.tab_select(direction)
    if direction ~= "next" and direction ~= "previous" then
      error("invalid tab selection direction: " .. tostring(direction))
    end
    if ctx.application_count() > 1 then
      if ctx.application.tab_select then
        ctx.application.tab_select(direction)
      end
      return true
    end

    return ctx.route("tab-select", direction)
  end

  function ctx.tab_move(direction)
    if direction ~= "left" and direction ~= "right" then
      error("invalid tab movement direction: " .. tostring(direction))
    end
    if ctx.application_count() > 1 then
      if ctx.application.tab_move then
        ctx.application.tab_move(direction)
      end
      return true
    end

    return ctx.route("tab-move", direction)
  end

  -- This callback handles only the application layer. A decline leaves the
  -- native Herdr client that sent the gesture in charge of its own fallback.
  function ctx.herdr_tab(pid, pane, socket, action, direction, issued, expires, channel, commit)
    local function eligible()
      local mode = vim.fn.mode()
      local seconds, micros = (vim.uv or vim.loop).gettimeofday()
      local now = seconds * 1000000 + micros
      return in_herdr()
        and vim.fn.getpid() == pid
        and vim.env.HERDR_PANE_ID == pane
        and vim.env.HERDR_SOCKET_PATH == socket
        and vim.bo.filetype ~= "fzf"
        and (mode == "n" or mode == "i")
        and now >= issued
        and now < expires
    end
    if not eligible() or type(channel) ~= "number" or type(commit) ~= "string" then
      return 1
    end
    local navigate
    if action == "tab-select" and (direction == "previous" or direction == "next") then
      navigate = ctx.application.tab_select
    elseif action == "tab-move" and (direction == "left" or direction == "right") then
      navigate = ctx.application.tab_move
    end
    if type(navigate) ~= "function" then
      return 1
    end
    if ctx.application_count() <= 1 then
      return 3
    end
    local window, buffer = vim.api.nvim_get_current_win(), vim.api.nvim_get_current_buf()
    -- The original request may outlive its sender. Confirm on the very same
    -- RPC channel, then recheck editor state because Neovim can process other
    -- events while waiting for this reply.
    local ok, confirmed = pcall(vim.rpcrequest, channel, commit)
    if
      not ok
      or confirmed ~= true
      or not eligible()
      or window ~= vim.api.nvim_get_current_win()
      or buffer ~= vim.api.nvim_get_current_buf()
      or ctx.application_count() <= 1
    then
      return 1
    end
    return navigate(direction) == false and 1 or 0
  end

  -- Consult only the source editor for a gesture captured by hc-tui. The
  -- frontend alone may continue its own directional focus on a split edge.
  -- Unmanaged bindings and modes retain the original key.
  function ctx.hc_pane(pid, pane, socket, action, direction, issued, expires, channel, commit)
    local function eligible()
      local seconds, micros = (vim.uv or vim.loop).gettimeofday()
      local now = seconds * 1000000 + micros
      return in_hc()
        and vim.fn.getpid() == pid
        and vim.env.HC_TERMINAL_ID == pane
        and vim.env.HC_TERMINAL_SOCKET == socket
        and now >= issued
        and now < expires
    end
    local spec = pane_directions[direction]
    if
      not eligible()
      or action ~= "pane-select"
      or spec == nil
      or type(channel) ~= "number"
      or type(commit) ~= "string"
    then
      return 1
    end
    local mode = vim.fn.mode()
    local function owns_key()
      local callback = pane_mappings[mode] and pane_mappings[mode][direction]
      return callback ~= nil
        and vim.fn.maparg(spec.key, mode, false, true).callback == callback
        and not (mode == "t" and vim.bo.filetype == "fzf")
    end
    if not owns_key() then
      return 4
    end
    local window, buffer = vim.api.nvim_get_current_win(), vim.api.nvim_get_current_buf()
    local neighbor = vim.fn.win_getid(vim.fn.winnr(spec.window))
    if neighbor == window then
      return 3
    end
    -- Like the Herdr tab consultation, the editor may be processing queued
    -- input after the originating request expired. Commit only while that
    -- recipient is still alive and the original editor focus is intact.
    local ok, confirmed = pcall(vim.rpcrequest, channel, commit)
    if
      not ok
      or confirmed ~= true
      or not eligible()
      or mode ~= vim.fn.mode()
      or not owns_key()
      or window ~= vim.api.nvim_get_current_win()
      or buffer ~= vim.api.nvim_get_current_buf()
      or neighbor ~= vim.fn.win_getid(vim.fn.winnr(spec.window))
    then
      return 1
    end
    -- An RPC window command can select another window directly even in
    -- terminal-job mode. Resume job mode in another terminal destination,
    -- matching the actual Ctrl key mapping's leave/restore semantics.
    local moved = pcall(vim.cmd, "wincmd " .. spec.window)
    if moved and vim.api.nvim_get_current_win() == neighbor then
      tmux_was_last = false
      if mode == "t" and vim.bo.buftype == "terminal" then
        vim.cmd("startinsert")
      end
      return 0
    end
    return 1
  end

  local function keycode(keys)
    -- nvim_replace_termcodes is the stable API across every Neovim release
    -- Termnav supports. Using it directly also avoids a version branch in this
    -- latency-sensitive mapping path.
    return vim.api.nvim_replace_termcodes(keys, true, false, true)
  end

  local function terminal_action(key, callback)
    if vim.bo.filetype == "fzf" then
      return keycode(key)
    end

    -- Terminal expression mappings must leave job mode before executing an
    -- editor command. Restore it only when the selected destination is also a
    -- terminal buffer; normal buffers deliberately remain in normal mode.
    ctx.schedule(function()
      callback()
      if vim.bo.buftype == "terminal" then
        vim.cmd("startinsert")
      end
    end)
    return keycode([[<C-\><C-n>]])
  end

  function ctx.terminal_key(direction)
    local spec = pane_directions[direction]
    if spec == nil then
      error("invalid pane direction: " .. tostring(direction))
    end
    return terminal_action(spec.key, function()
      ctx.pane(direction)
    end)
  end

  function ctx.setup()
    if not ctx.mappings then
      return
    end
    if in_herdr() then
      -- selene: allow(global_usage)
      _G.termnav_herdr_tab = ctx.herdr_tab
    end
    if in_hc() then
      -- selene: allow(global_usage)
      _G.termnav_hc_pane = ctx.hc_pane
    end

    for direction, spec in pairs(pane_directions) do
      local selected_direction = direction
      local move_key = spec.move_key
      local plug = "<Plug>(TermnavPane" .. direction:gsub("^%l", string.upper) .. ")"
      vim.keymap.set("n", plug, function()
        ctx.pane(selected_direction)
      end, { silent = true })
      pane_mappings.n[direction] = function()
        ctx.pane(selected_direction)
      end
      vim.keymap.set(
        "n",
        spec.key,
        pane_mappings.n[direction],
        { desc = "Navigate " .. selected_direction, silent = true }
      )
      pane_mappings.t[direction] = function()
        return ctx.terminal_key(selected_direction)
      end
      vim.keymap.set("t", spec.key, pane_mappings.t[direction], {
        desc = "Navigate " .. selected_direction,
        expr = true,
        silent = true,
      })
      vim.keymap.set("n", move_key, function()
        ctx.pane_move(selected_direction)
      end, { desc = "Move pane " .. selected_direction, silent = true })
      vim.keymap.set("t", move_key, function()
        -- Keep terminal mode ownership here rather than making consumers
        -- duplicate the leave/schedule/re-enter sequence. In particular, fzf
        -- must receive the original Meta chord instead of an editor command.
        return terminal_action(move_key, function()
          ctx.pane_move(selected_direction)
        end)
      end, { desc = "Move pane " .. selected_direction, expr = true, silent = true })
    end

    vim.keymap.set("n", "<C-\\>", function()
      ctx.previous()
    end, { desc = "Navigate to previous pane", silent = true })
    local group = vim.api.nvim_create_augroup("TermnavNavigation", { clear = true })
    vim.api.nvim_create_autocmd("WinEnter", {
      group = group,
      callback = function()
        tmux_was_last = false
      end,
    })
    vim.api.nvim_create_autocmd("VimLeavePre", {
      group = group,
      callback = ctx.stop,
    })
    -- Tab navigation is application-level rather than cursor input. Keep it
    -- consistent in normal, insert, and terminal modes so a mode transition
    -- cannot strand the user inside one scope.
    vim.keymap.set({ "n", "i" }, "<C-Tab>", function()
      ctx.tab_select("next")
    end, { desc = "Next application or terminal tab", silent = true })
    vim.keymap.set({ "n", "i" }, "<C-S-Tab>", function()
      ctx.tab_select("previous")
    end, { desc = "Previous application or terminal tab", silent = true })
    vim.keymap.set({ "n", "i" }, "<M-{>", function()
      ctx.tab_move("left")
    end, { desc = "Move application or terminal tab left", silent = true })
    vim.keymap.set({ "n", "i" }, "<M-}>", function()
      ctx.tab_move("right")
    end, { desc = "Move application or terminal tab right", silent = true })
    for key, action in pairs({
      ["<C-Tab>"] = function()
        ctx.tab_select("next")
      end,
      ["<C-S-Tab>"] = function()
        ctx.tab_select("previous")
      end,
      ["<M-{>"] = function()
        ctx.tab_move("left")
      end,
      ["<M-}>"] = function()
        ctx.tab_move("right")
      end,
    }) do
      vim.keymap.set("t", key, function()
        return terminal_action(key, action)
      end, { desc = "Navigate application or terminal tab", expr = true, silent = true })
    end

    if vim.g.Netrw_UserMaps == nil then
      vim.g.Netrw_UserMaps = { { "<C-l>", "<Plug>(TermnavPaneRight)" } }
    end
  end

  return ctx
end

return M
