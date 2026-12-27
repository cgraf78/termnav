-- Headless behavior tests for Termnav's Neovim navigation adapter.
-- selene: allow(undefined_variable)
local vim = vim

local module_path = assert(vim.env.TERMNAV_NAVIGATION_MODULE, "missing navigation module")
local setup_path = assert(vim.env.TERMNAV_SETUP_MODULE, "missing setup module")
local navigation = dofile(module_path)
local passed = 0

local function keycode(keys)
  return vim.api.nvim_replace_termcodes(keys, true, false, true)
end

local function equal(actual, expected, message)
  if not vim.deep_equal(actual, expected) then
    error(message .. ": expected " .. vim.inspect(expected) .. ", got " .. vim.inspect(actual))
  end
end

local function truthy(value, message)
  if not value then
    error(message)
  end
end

local function test(name, callback)
  vim.cmd("silent! only")
  vim.api.nvim_set_current_buf(vim.api.nvim_create_buf(true, false))
  vim.env.TMUX = nil
  vim.env.TMUX_PANE = nil
  vim.env.HERDR_ENV = nil
  vim.env.HERDR_PANE_ID = nil
  vim.env.HERDR_SOCKET_PATH = nil
  vim.env.HC_TERMINAL_ID = nil
  vim.env.HC_TERMINAL_SOCKET = nil
  vim.env.TERM_PROGRAM = nil
  vim.env.TERMNAV_PARENT_RELAY = nil
  vim.bo.filetype = ""
  callback()
  passed = passed + 1
  print("PASS: " .. name)
end

local function fake_context(options)
  options = options or {}
  local commands = {}
  local jobs = {}
  options.command = options.command
    or function(arguments)
      commands[#commands + 1] = arguments
      return 0, ""
    end
  options.stream = options.stream
    or function()
      error("resident navigation stream must not be used")
    end
  options.spawn = options.spawn
    or function(arguments, on_exit)
      local job = {
        arguments = arguments,
        on_exit = on_exit,
      }
      function job.finish(status, output)
        job.status = status
        on_exit(status, output)
      end
      jobs[#jobs + 1] = job
      return job
    end
  options.schedule = options.schedule or function(callback)
    callback()
  end
  return navigation.new(options), commands, jobs
end

test("local split navigation starts no process", function()
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local before = vim.api.nvim_get_current_win()
  local ctx, commands, streams = fake_context()

  equal(ctx.pane("right"), true, "right split should handle navigation")

  truthy(vim.api.nvim_get_current_win() ~= before, "current window should change")
  equal(#commands, 0, "local split should not invoke tmux")
  equal(#streams, 0, "local split should not start the router")
end)

test("adjacent tmux pane stays on the one-process fast path", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, streams = fake_context()

  equal(ctx.pane("down"), true, "tmux should accept the adjacent pane")

  equal(#commands, 1, "adjacent tmux navigation should use one command")
  truthy(
    table.concat(commands[1], " "):find("pane_active") ~= nil,
    "fast path should guard the source pane"
  )
  truthy(
    table.concat(commands[1], " "):find("window_active") ~= nil,
    "fast path should guard the source window"
  )
  equal(#streams, 0, "adjacent tmux navigation should not start Python")
end)

test("tmux pane edge delegates arbitrary ancestry to the shared router", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local commands = {}
  local ctx, _, jobs = fake_context({
    command = function(arguments)
      commands[#commands + 1] = arguments
      return 0, "__TERMNAV_DECLINED__\n"
    end,
  })

  equal(ctx.pane("up"), true, "router should accept the tmux edge")
  equal(#commands, 1, "edge detection should remain one tmux command")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "pane-select", "up" },
    "the router should start one native request"
  )
end)

test("outermost pane edge does not invent terminal pane navigation", function()
  local ctx, commands, streams = fake_context()

  equal(ctx.pane("left"), true, "outermost edge should be consumed")
  equal(#commands, 0, "no tmux means no local probe")
  equal(#streams, 0, "pane navigation should not target terminal panes implicitly")
end)

test("Herdr editor edge selects a local Herdr route, not an inherited relay", function()
  vim.env.HERDR_ENV = "1"
  vim.env.HERDR_PANE_ID = "w1:p2"
  vim.env.HERDR_SOCKET_PATH = "/tmp/termnav-herdr.sock"
  vim.env.TERMNAV_PARENT_RELAY = "/tmp/termnav-stale-relay.sock"
  local ctx, commands, jobs = fake_context({
    terminal = function()
      return "/dev/pts/77"
    end,
  })

  equal(ctx.pane("right"), true, "pane edge should queue the Herdr action")
  equal(#commands, 0, "must not probe terminal identity")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--herdr-pane", "pane-select", "right" },
    "Herdr needs only the pane-scoped operation"
  )
end)

test("an inner tmux context takes precedence over inherited Herdr markers", function()
  vim.env.HERDR_ENV = "1"
  vim.env.HERDR_PANE_ID = "w1:p2"
  vim.env.HERDR_SOCKET_PATH = "/tmp/termnav-herdr.sock"
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, jobs = fake_context()

  equal(ctx.pane("right"), true, "inner tmux should own the editor edge")
  equal(commands[1][3], "/tmp/termnav-test.sock", "the inner tmux socket should be used")
  equal(#jobs, 0, "an adjacent inner tmux pane needs no Herdr request")
end)

test("an unsupported Herdr tab handoff does not target the outer terminal", function()
  vim.env.HERDR_ENV = "1"
  vim.env.HERDR_PANE_ID = "w1:p2"
  vim.env.HERDR_SOCKET_PATH = "/tmp/termnav-herdr.sock"
  local ctx, commands, jobs = fake_context()

  equal(ctx.tab_select("next"), false, "Herdr tab handoff should decline")
  equal(#commands, 0, "must not use other multiplexer primitives")
  equal(#jobs, 0, "must not emit an outer tab request")
end)

test("Core editor edges remain in their frontend even with Herdr and relay markers", function()
  vim.env.HERDR_ENV = "1"
  vim.env.TERM_PROGRAM = "ghostty"
  vim.env.HC_TERMINAL_ID = "t1z"
  vim.env.HC_TERMINAL_SOCKET = "/tmp/termnav-hc.sock"
  vim.env.TERMNAV_PARENT_RELAY = "/tmp/termnav-stale-relay.sock"
  vim.env.TMUX = "/tmp/stale-outer-tmux.sock,10,0"
  vim.env.TMUX_PANE = "%99"
  local ctx, commands, jobs = fake_context()

  equal(ctx.pane("right"), false, "Core edge should stay in the frontend")
  equal(ctx.tab_select("next"), false, "Core tab handoff should stay in the frontend")
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  equal(ctx.pane("right"), true, "Core still supports local Neovim splits")
  equal(#commands, 0, "Core must not probe another terminal")
  equal(#jobs, 0, "Core must not emit an external focus request")
end)

test("inner tmux stays in charge inside a Core terminal", function()
  vim.env.HERDR_ENV = "1"
  vim.env.TERM_PROGRAM = "tmux"
  vim.env.HC_TERMINAL_ID = "t1"
  vim.env.HC_TERMINAL_SOCKET = "/tmp/termnav-hc.sock"
  vim.env.TMUX = "/tmp/inner-tmux.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, jobs = fake_context()
  equal(ctx.pane("right"), true, "inner tmux handles the editor edge")
  equal(commands[1][3], "/tmp/inner-tmux.sock", "inner tmux socket is retained")
  equal(#jobs, 0, "no Core request is made")
end)

local function hc_context()
  vim.env.TERM_PROGRAM = "ghostty"
  vim.env.HC_TERMINAL_ID = "t1"
  vim.env.HC_TERMINAL_SOCKET = "/tmp/termnav-hc.sock"
  local ctx = fake_context()
  ctx.setup()
  local function consult(direction, overrides)
    overrides = overrides or {}
    local seconds, micros = (vim.uv or vim.loop).gettimeofday()
    local now = seconds * 1000000 + micros
    return ctx.hc_pane(
      overrides.pid or vim.fn.getpid(),
      overrides.pane or "t1",
      overrides.socket or "/tmp/termnav-hc.sock",
      "pane-select",
      direction,
      now - 1000,
      overrides.expires or now + 1000000,
      1,
      "commit"
    )
  end
  return consult
end

test("Core consultation selects the adjacent Neovim window after commit", function()
  local consult = hc_context()
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local before, commits = vim.api.nvim_get_current_win(), 0
  local saved = vim.rpcrequest
  vim.rpcrequest = function(channel, method)
    equal(channel, 1, "reply on the initiating channel")
    equal(method, "commit", "commit method")
    commits = commits + 1
    return true
  end
  equal(consult("right"), 0, "local split owns key")
  truthy(vim.api.nvim_get_current_win() ~= before, "split should change")
  equal(commits, 1, "exactly one editor commit")
  vim.rpcrequest = saved
end)

test("Core consultation declines an actual split edge without a commit", function()
  local consult = hc_context()
  local before = vim.api.nvim_get_current_win()
  local saved = vim.rpcrequest
  vim.rpcrequest = function()
    error("edge must not commit")
  end
  equal(consult("left"), 3, "outer client owns split edge")
  equal(vim.api.nvim_get_current_win(), before, "edge should not change editor")
  vim.rpcrequest = saved
end)

test("Core consultation rejects expired and wrong-terminal requests", function()
  local consult = hc_context()
  equal(consult("left", { pid = vim.fn.getpid() + 1 }), 1, "wrong editor")
  equal(consult("left", { pane = "t2" }), 1, "wrong source")
  equal(consult("left", { socket = "/tmp/other.sock" }), 1, "wrong Core socket")
  equal(consult("left", { expires = 1 }), 1, "expired request")
end)

test("Core consultation forwards a user mapping and an insert-mode key", function()
  local consult = hc_context()
  vim.keymap.set("n", "<C-h>", function() end, { buffer = true })
  equal(consult("left"), 4, "buffer key owns control chord")
  vim.keymap.del("n", "<C-h>", { buffer = true })
  local saved = vim.fn.mode
  vim.fn.mode = function()
    return "i"
  end
  equal(consult("right"), 4, "insert mode receives original key")
  vim.fn.mode = saved
end)

test("Core consultation forwards keys in the embedded fzf terminal", function()
  local consult = hc_context()
  local saved = vim.fn.mode
  vim.fn.mode = function()
    return "t"
  end
  vim.bo.filetype = "fzf"
  equal(consult("left"), 4, "fzf must receive original key")
  vim.fn.mode = saved
end)

test("Core consultation rejects a changed source window while committing", function()
  local consult = hc_context()
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local saved = vim.rpcrequest
  vim.rpcrequest = function()
    vim.cmd("wincmd l")
    return true
  end
  equal(consult("right"), 1, "stale source must not move again")
  vim.rpcrequest = saved
end)

for _, direction in ipairs({ "left", "down", "up", "right" }) do
  test("SSH editor edge routes " .. direction .. " through its parent relay", function()
    vim.env.TERMNAV_PARENT_RELAY = "/tmp/termnav-test-relay.sock"
    local ctx, commands, jobs = fake_context({
      terminal = function()
        return "/dev/pts/77"
      end,
    })

    equal(ctx.pane(direction), true, "the SSH boundary should accept navigation")
    equal(#commands, 0, "no remote tmux means no local tmux probe")
    equal(#jobs, 1, "the editor edge must start the shared router")
    equal(jobs[1].arguments, {
      "termnav",
      "navigate",
      "--emit-continuation",
      "pane-select",
      direction,
      "--tty",
      "/dev/pts/77",
    }, "the router should receive the direction and editor terminal")
  end)
end

test("SSH editor keeps local splits ahead of the parent relay", function()
  vim.env.TERMNAV_PARENT_RELAY = "/tmp/termnav-test-relay.sock"
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local before = vim.api.nvim_get_current_win()
  local ctx, commands, jobs = fake_context()

  equal(ctx.pane("right"), true, "the local split should own navigation")
  truthy(vim.api.nvim_get_current_win() ~= before, "focus should enter the local split")
  equal(#commands, 0, "a local split needs no tmux probe")
  equal(#jobs, 0, "a local split must not route to the SSH parent")
end)

test("empty parent relay preserves the outermost no-op", function()
  vim.env.TERMNAV_PARENT_RELAY = ""
  local ctx, commands, jobs = fake_context()
  equal(ctx.pane("right"), true, "the outermost edge should be consumed")
  equal(#commands, 0, "no local tmux probe is needed")
  equal(#jobs, 0, "an empty relay must not start the router")
end)

for _, case in ipairs({
  { name = "right", split = "vsplit", source = "h", target = "l", direction = "right" },
  { name = "left", split = "vsplit", source = "l", target = "h", direction = "left" },
  { name = "down", split = "split", source = "k", target = "j", direction = "down" },
  { name = "up", split = "split", source = "j", target = "k", direction = "up" },
}) do
  test("local split movement swaps one neighbor " .. case.name, function()
    vim.cmd(case.split)
    vim.cmd("wincmd " .. case.source)
    local source = vim.api.nvim_get_current_win()
    local source_buffer = vim.api.nvim_create_buf(true, false)
    vim.api.nvim_win_set_buf(source, source_buffer)
    vim.cmd("wincmd " .. case.target)
    local neighbor = vim.api.nvim_get_current_win()
    local neighbor_buffer = vim.api.nvim_create_buf(true, false)
    vim.api.nvim_win_set_buf(neighbor, neighbor_buffer)
    vim.api.nvim_set_current_win(source)
    local ctx, commands, jobs = fake_context()

    equal(ctx.pane_move(case.direction), true, "pane move should be handled")

    equal(vim.api.nvim_get_current_win(), neighbor, "focus should follow the moved content")
    equal(vim.api.nvim_win_get_buf(neighbor), source_buffer, "source content should move")
    equal(vim.api.nvim_win_get_buf(source), neighbor_buffer, "neighbor content should swap")
    equal(#commands, 0, "local pane move should not invoke tmux")
    equal(#jobs, 0, "local pane move should not start the router")
  end)
end

test("asymmetric local movement swaps only the directional neighbor", function()
  vim.cmd("vsplit")
  vim.cmd("wincmd l")
  vim.cmd("split")
  vim.cmd("wincmd j")
  local source = vim.api.nvim_get_current_win()
  local source_buffer = vim.api.nvim_create_buf(true, false)
  vim.api.nvim_win_set_buf(source, source_buffer)
  vim.cmd("wincmd h")
  local neighbor = vim.api.nvim_get_current_win()
  local neighbor_buffer = vim.api.nvim_create_buf(true, false)
  vim.api.nvim_win_set_buf(neighbor, neighbor_buffer)
  vim.api.nvim_set_current_win(source)
  local ctx = fake_context()

  equal(ctx.pane_move("left"), true, "asymmetric move should be handled")

  equal(vim.api.nvim_get_current_win(), neighbor, "focus should follow asymmetric movement")
  equal(vim.api.nvim_win_get_buf(neighbor), source_buffer, "source content should move left")
  equal(vim.api.nvim_win_get_buf(source), neighbor_buffer, "neighbor content should move right")
end)

test("same-buffer movement carries the source view to its neighbor", function()
  local buffer = vim.api.nvim_get_current_buf()
  local lines = {}
  for line = 1, 200 do
    lines[line] = "line " .. line
  end
  vim.api.nvim_buf_set_lines(buffer, 0, -1, false, lines)
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local source = vim.api.nvim_get_current_win()
  vim.api.nvim_win_set_cursor(source, { 10, 0 })
  vim.api.nvim_win_call(source, function()
    vim.cmd("normal! zt")
  end)
  vim.cmd("wincmd l")
  local neighbor = vim.api.nvim_get_current_win()
  vim.api.nvim_win_set_cursor(neighbor, { 100, 0 })
  vim.api.nvim_win_call(neighbor, function()
    vim.cmd("normal! zt")
  end)
  vim.api.nvim_set_current_win(source)
  local ctx = fake_context()

  equal(ctx.pane_move("right"), true, "same-buffer move should be handled")

  equal(vim.api.nvim_get_current_win(), neighbor, "focus should follow the source view")
  equal(vim.api.nvim_win_get_cursor(neighbor)[1], 10, "source cursor should move right")
  equal(vim.api.nvim_win_get_cursor(source)[1], 100, "neighbor cursor should move left")
end)

test("partial application collaborators retain default local movement", function()
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local source = vim.api.nvim_get_current_win()
  local source_buffer = vim.api.nvim_create_buf(true, false)
  vim.api.nvim_win_set_buf(source, source_buffer)
  vim.cmd("wincmd l")
  local neighbor = vim.api.nvim_get_current_win()
  local neighbor_buffer = vim.api.nvim_create_buf(true, false)
  vim.api.nvim_win_set_buf(neighbor, neighbor_buffer)
  vim.api.nvim_set_current_win(source)
  local ctx = fake_context({
    application = {
      tab_count = function()
        return 7
      end,
    },
  })

  local ok, handled = pcall(ctx.pane_move, "right")

  truthy(ok, "partial application override must not remove provider defaults")
  equal(handled, true, "default pane movement should remain available")
  equal(ctx.application_count(), 7, "the consumer tab-count override should remain active")
  equal(vim.api.nvim_get_current_win(), neighbor, "focus should follow the moved content")
  equal(vim.api.nvim_win_get_buf(neighbor), source_buffer, "source content should move")
  equal(vim.api.nvim_win_get_buf(source), neighbor_buffer, "neighbor content should swap")
end)

test("pane movement at a nvim edge delegates only to the native router", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, jobs = fake_context()

  equal(ctx.pane_move("up"), true, "tmux boundary should accept pane move")

  equal(#commands, 0, "nvim should not implement tmux pane movement")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "pane-move", "up" },
    "pane movement should reuse the typed router"
  )
end)

test("outermost pane movement boundary is a process-free no-op", function()
  local ctx, commands, jobs = fake_context()

  equal(ctx.pane_move("left"), true, "outermost move should be consumed")

  equal(#commands, 0, "outermost move should not invoke tmux")
  equal(#jobs, 0, "outermost move must not reach a terminal boundary")
end)

test("application tab selection stays process free", function()
  local selected = {}
  local ctx, commands, jobs = fake_context({
    application = {
      tab_count = function()
        return 2
      end,
      tab_select = function(direction)
        selected[#selected + 1] = direction
      end,
    },
  })

  equal(ctx.tab_select("next"), true, "application should own multiple tabs")

  equal(selected, { "next" }, "application callback should receive direction")
  equal(#commands, 0, "application tab should not invoke tmux")
  equal(#jobs, 0, "application tab should not start the router")
end)

test("application tab movement owns its boundary no-op", function()
  local moved = {}
  local ctx, commands, jobs = fake_context({
    application = {
      tab_count = function()
        return 2
      end,
      tab_move = function(direction)
        moved[#moved + 1] = direction
      end,
    },
  })

  equal(ctx.tab_move("left"), true, "application should own movement with multiple tabs")

  equal(moved, { "left" }, "application should receive the movement request")
  equal(#commands, 0, "application movement should not invoke tmux")
  equal(#jobs, 0, "application boundary should not bubble")
end)

test("single application tab delegates linked-session policy to the router", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, jobs = fake_context({
    application = {
      tab_count = function()
        return 1
      end,
    },
  })

  equal(ctx.tab_select("previous"), true, "router should own the tmux boundary")

  equal(#commands, 0, "nvim should not choose a tmux session itself")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "tab-select", "previous" },
    "tab selection should start one native request"
  )
end)

local function single_tab(terminal)
  return fake_context({
    application = {
      tab_count = function()
        return 1
      end,
    },
    terminal = terminal,
  })
end

test("requests outside tmux name the editor terminal per request", function()
  local lookups = 0
  local ctx, _, jobs = single_tab(function()
    lookups = lookups + 1
    return "/dev/pts/77"
  end)

  equal(ctx.tab_select("next"), true, "router should own the terminal boundary")
  jobs[1].finish(0, "")
  equal(ctx.tab_select("next"), true, "a second gesture should also route")

  local expected =
    { "termnav", "navigate", "--emit-continuation", "tab-select", "next", "--tty", "/dev/pts/77" }
  equal(jobs[1].arguments, expected, "the job should receive the editor terminal")
  equal(jobs[2].arguments, expected, "later jobs should receive it too")
  -- UIs can attach and detach, so each request asks again.
  equal(lookups, 2, "the terminal should be resolved per request")
end)

test("requests outside tmux keep the default without a usable answer", function()
  local plain = { "termnav", "navigate", "--emit-continuation", "tab-select", "previous" }
  for _, terminal in ipairs({
    function()
      return nil
    end,
    function()
      return ""
    end,
    -- A controlling terminal is already Termnav's default.
    function()
      return "/dev/tty"
    end,
    function()
      error("broken collaborator")
    end,
  }) do
    local ctx, _, jobs = single_tab(terminal)
    equal(ctx.tab_select("previous"), true, "router should own the terminal boundary")
    equal(jobs[1].arguments, plain, "no terminal option should be invented")
    -- A failing lookup must not wedge the queue.
    jobs[1].finish(0, "")
    equal(ctx.tab_select("previous"), true, "the next gesture should still route")
    equal(#jobs, 2, "the next gesture should start its own request")
  end
end)

test("requests inside tmux leave the terminal to the attached client", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, _, jobs = single_tab(function()
    error("the editor terminal must not be looked up inside tmux")
  end)

  equal(ctx.tab_select("next"), true, "router should own the tmux boundary")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "tab-select", "next" },
    "tmux requests should not carry a terminal"
  )
end)

test("the default terminal lookup reuses wezterm-vars", function()
  local uv = vim.uv or vim.loop
  local saved = {
    guess = uv.guess_handle,
    readlink = uv.fs_readlink,
    open = io.open,
    uis = vim.api.nvim_list_uis,
    chan = vim.api.nvim_get_chan_info,
  }
  -- rawset: selene rejects direct writes to standard library fields.
  rawset(io, "open", function(path, mode)
    if path == "/dev/tty" then
      return nil
    end
    return saved.open(path, mode)
  end)
  uv.guess_handle = function()
    return "tty"
  end
  uv.fs_readlink = function()
    return "/dev/pts/88"
  end
  vim.api.nvim_list_uis = function()
    return { { chan = 1, stdout_tty = true } }
  end
  vim.api.nvim_get_chan_info = function()
    return { stream = "stdio" }
  end
  local ok, ctx, _, jobs = pcall(single_tab, nil)
  local routed = ok and ctx.tab_select("next")
  uv.guess_handle, uv.fs_readlink = saved.guess, saved.readlink
  rawset(io, "open", saved.open)
  vim.api.nvim_list_uis, vim.api.nvim_get_chan_info = saved.uis, saved.chan
  truthy(ok and routed, "router should own the terminal boundary")
  equal(jobs[1].arguments[#jobs[1].arguments], "/dev/pts/88", "default lookup should name the tty")
end)

test("boundary bursts use one bounded FIFO of native requests", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, _, jobs = fake_context({
    command = function()
      return 0, "__TERMNAV_DECLINED__"
    end,
  })

  ctx.pane("left")
  ctx.pane("right")
  equal(#jobs, 1, "only one native process should be in flight")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "pane-select", "left" },
    "the first process should preserve input order"
  )
  jobs[1].finish(0, '{"version":1}')
  equal(#jobs, 2, "completion should launch the next queued request")
  equal(jobs[2].arguments, {
    "termnav",
    "navigate",
    "--emit-continuation",
    "pane-select",
    "right",
    "--continuation",
    '{"version":1}',
  }, "the second process should preserve input order")
end)

test("boundary queue is bounded and reports overflow", function()
  local notices = {}
  local ctx, _, jobs = fake_context({
    notify = function(message)
      notices[#notices + 1] = message
    end,
  })

  for _ = 1, 102 do
    ctx.tab_select("next")
  end

  equal(#jobs, 1, "only one native process should be in flight")
  equal(#notices, 1, "the first request beyond the queue bound should be visible")
  truthy(notices[1]:find("queue is full", 1, true) ~= nil, "overflow diagnostic")
end)

test("setup starts no navigation process", function()
  local ctx, _, jobs = fake_context({ mappings = true })

  ctx.setup()

  equal(#jobs, 0, "editor setup must not leave a resident navigation worker")
end)

test("a failed one-shot does not block the next boundary", function()
  local attempts = 0
  local requests = {}
  local ctx = navigation.new({
    mappings = true,
    spawn = function(arguments, on_exit)
      attempts = attempts + 1
      requests[#requests + 1] = arguments
      if attempts == 1 then
        return false
      end
      on_exit(0)
      return true
    end,
  })

  local ok = pcall(ctx.setup)
  truthy(ok, "setup without prewarming should succeed")
  equal(attempts, 0, "setup should not launch the router")
  ctx.tab_select("next")
  equal(attempts, 1, "the first boundary should make one attempt")
  ctx.tab_select("previous")
  equal(attempts, 2, "the next boundary should retry after launch failure")
  equal(
    requests[2],
    { "termnav", "navigate", "--emit-continuation", "tab-select", "previous" },
    "retry request"
  )
end)

test("previous split navigation remains local and process free", function()
  vim.cmd("vsplit")
  vim.cmd("wincmd l")
  local before = vim.api.nvim_get_current_win()
  vim.cmd("wincmd h")
  local expected = vim.api.nvim_get_current_win()
  vim.api.nvim_set_current_win(before)
  local ctx, commands, streams = fake_context()

  equal(ctx.previous(), true, "previous split should handle navigation")

  equal(vim.api.nvim_get_current_win(), expected, "previous split should be restored")
  equal(#commands, 0, "previous split should not invoke tmux")
  equal(#streams, 0, "previous split should not start the router")
end)

test("single nvim split delegates previous-pane history only to its immediate tmux", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local ctx, commands, streams = fake_context()

  equal(ctx.previous(), true, "tmux should own previous-pane history")

  equal(#commands, 1, "previous pane should use one guarded tmux command")
  truthy(
    table.concat(commands[1], " "):find("select%-pane %-t %%7 %-l") ~= nil,
    "previous pane should target the immediate tmux pane"
  )
  equal(#streams, 0, "previous pane should not enter the boundary router")
end)

test("previous pane without a tmux scope is a local no-op", function()
  local ctx, commands, streams = fake_context()

  equal(ctx.previous(), true, "outermost previous pane should be consumed")

  equal(#commands, 0, "outermost previous pane should not invoke tmux")
  equal(#streams, 0, "outermost previous pane should not invent a terminal route")
end)

test("previous pane returns to tmux after crossing the nvim boundary", function()
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  vim.cmd("vsplit")
  vim.cmd("wincmd h")
  local source = vim.api.nvim_get_current_win()
  local commands = {}
  local ctx, _, jobs = fake_context({
    command = function(arguments)
      commands[#commands + 1] = arguments
      return 0, "__TERMNAV_DECLINED__"
    end,
  })

  ctx.pane("left")
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "pane-select", "left" },
    "boundary route"
  )
  ctx.previous()

  equal(vim.api.nvim_get_current_win(), source, "previous should not enter another nvim split")
  equal(#commands, 2, "edge detection and previous should each use one tmux command")
  truthy(
    table.concat(commands[2], " "):find("select%-pane") ~= nil,
    "previous should select the last tmux pane"
  )
  truthy(
    table.concat(commands[2], " "):find("window_active") ~= nil,
    "previous should guard the source window"
  )
end)

test("fzf terminal navigation returns the original control key", function()
  local ctx, commands, streams = fake_context()
  vim.bo.filetype = "fzf"

  equal(ctx.terminal_key("left"), keycode("<C-h>"), "fzf should receive raw C-h")

  equal(#commands, 0, "fzf passthrough should not invoke tmux")
  equal(#streams, 0, "fzf passthrough should not start the router")
end)

test("terminal navigation restores terminal-job mode", function()
  if vim.fn.executable("sh") ~= 1 then
    return
  end
  local restored = 0
  local ctx = fake_context()
  vim.api.nvim_set_current_buf(vim.api.nvim_create_buf(true, false))
  vim.fn.termopen({ "sh", "-c", "exit 0" })
  equal(vim.bo.buftype, "terminal", "test should use a real terminal buffer")
  local command = vim.cmd
  vim.cmd = function(value)
    if value == "startinsert" then
      restored = restored + 1
      return
    end
    return command(value)
  end

  equal(ctx.terminal_key("left"), keycode([[<C-\><C-n>]]), "terminal escape")
  vim.cmd = command
  equal(restored, 1, "navigation should restore terminal-job mode")
end)

test("setup installs direct mappings and netrw routing", function()
  vim.g.Netrw_UserMaps = nil
  local ctx, _, jobs = fake_context({ mappings = true })

  ctx.setup()

  -- Keep the complete vim-tmux-navigator migration surface explicit. A future
  -- refactor must not preserve only the four directional mappings while
  -- silently dropping the fifth previous-pane operation again.
  for _, expected in ipairs({
    { key = "<C-h>", desc = "Navigate left" },
    { key = "<C-j>", desc = "Navigate down" },
    { key = "<C-k>", desc = "Navigate up" },
    { key = "<C-l>", desc = "Navigate right" },
    { key = "<C-\\>", desc = "Navigate to previous pane" },
  }) do
    local mapping = vim.fn.maparg(expected.key, "n", false, true)
    truthy(mapping.callback ~= nil, expected.key .. " should map a navigation callback")
    equal(mapping.desc, expected.desc, expected.key .. " mapping description")
  end
  for _, expected in ipairs({
    { key = "<M-H>", desc = "Move pane left" },
    { key = "<M-J>", desc = "Move pane down" },
    { key = "<M-K>", desc = "Move pane up" },
    { key = "<M-L>", desc = "Move pane right" },
  }) do
    local normal = vim.fn.maparg(expected.key, "n", false, true)
    truthy(normal.callback ~= nil, expected.key .. " should map pane movement")
    equal(normal.desc, expected.desc, expected.key .. " mapping description")
    equal(
      vim.fn.maparg(expected.key, "t", false, true).expr,
      1,
      expected.key .. " terminal pane-move map should be expr"
    )
  end
  equal(vim.fn.maparg("<C-j>", "t", false, true).expr, 1, "terminal pane map should be expr")
  equal(
    vim.fn.maparg("<C-\\>", "t"),
    "",
    "terminal Ctrl-backslash must remain available for the terminal-mode escape prefix"
  )
  for _, mode in ipairs({ "n", "i", "t" }) do
    truthy(
      vim.fn.maparg("<C-Tab>", mode, false, true).callback ~= nil,
      "Ctrl-Tab should route in mode " .. mode
    )
    truthy(
      vim.fn.maparg("<M-{>", mode, false, true).callback ~= nil,
      "tab movement should route in mode " .. mode
    )
  end
  vim.bo.filetype = "fzf"
  for _, key in ipairs({
    "<C-Tab>",
    "<C-S-Tab>",
    "<M-{>",
    "<M-}>",
    "<M-H>",
    "<M-J>",
    "<M-K>",
    "<M-L>",
  }) do
    local mapping = vim.fn.maparg(key, "t", false, true)
    equal(mapping.callback(), keycode(key), "fzf should receive raw " .. key)
  end
  vim.bo.filetype = ""
  vim.env.TMUX = "/tmp/termnav-test.sock,10,0"
  vim.env.TMUX_PANE = "%7"
  local terminal_move = vim.fn.maparg("<M-H>", "t", false, true)
  equal(
    terminal_move.callback(),
    keycode([[<C-\><C-n>]]),
    "terminal pane movement should leave job mode"
  )
  equal(
    jobs[1].arguments,
    { "termnav", "navigate", "--emit-continuation", "pane-move", "left" },
    "terminal pane movement should queue the typed action"
  )
  equal(vim.g.Netrw_UserMaps[1][1], "<C-l>", "netrw should preserve right navigation")
  equal(
    vim.g.Netrw_UserMaps[1][2],
    "<Plug>(TermnavPaneRight)",
    "netrw should reuse Termnav's direct mapping"
  )
end)

test("Termnav setup installs the navigation adapter once", function()
  local setup = dofile(setup_path)
  local calls = 0
  local adapter = {
    setup = function()
      calls = calls + 1
    end,
  }
  local ctx = setup.new({
    navigation = adapter,
    opener = { setup = function() end },
    wezterm_vars = {
      set = function()
        return true
      end,
    },
    vscode_focus = {
      focus = function() end,
      blur = function() end,
      dispose = function() end,
    },
    publish_delay_ms = -1,
  })

  ctx.setup()

  equal(calls, 1, "shared setup should install navigation")
  equal(ctx.navigation, adapter, "context should expose the installed adapter")
end)

print(string.format("nvim-navigation: %d passed", passed))
