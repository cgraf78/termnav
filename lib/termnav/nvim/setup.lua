-- selene: allow(undefined_variable)
local vim = vim

local M = {}

-- Write side of termnav's private WezTerm user-var protocol. The wezterm reader
-- in lib/termnav/wezterm/link-routes.lua declares the same names; the two run in
-- different Lua hosts (nvim vs wezterm) and cannot share a module reliably
-- (wezterm has no dependable debug source path), so keep the two tables in sync.
local user_vars = {
  is_nvim = "IS_NVIM",
  open_socket = "NVIM_OPEN_SOCKET",
  link_cwd = "NVIM_LINK_CWD",
  remote_link_host = "NVIM_REMOTE_LINK_HOST",
  remote_cwd = "NVIM_REMOTE_CWD",
  remote_tmux = "NVIM_REMOTE_TMUX",
}

local env_vars = {
  remote_link_host = "TERMNAV_REMOTE_LINK_HOST",
}

-- Longest wait for tmux in one event. It answers in about 10 ms, unless it is stuck.
local answer_limit_ms = 100

local function source_dir()
  if type(debug) == "table" and type(debug.getinfo) == "function" then
    local info = debug.getinfo(1, "S")
    local source = (info and info.source or ""):gsub("^@", ""):gsub("\\", "/")
    return source:match("^(.*)/[^/]+$")
  end

  return "."
end

local function load_sibling(name)
  return dofile(source_dir() .. "/" .. name)
end

local function default_opener()
  local path = source_dir() .. "/nvim-tmux-open.lua"
  local canonical = vim.fn.resolve(vim.fn.fnamemodify(path, ":p"))
  -- Reuse one process-scoped owner across config reloads and source aliases.
  local cache_key = "termnav.nvim.default_opener:" .. canonical
  local opener = package.loaded[cache_key]
  if opener == nil then
    opener = dofile(path)
    package.loaded[cache_key] = opener
  end
  return opener
end

local function default_wezterm_vars()
  return load_sibling("wezterm-vars.lua")
end

local function default_vscode_focus()
  return load_sibling("vscode-focus.lua").new()
end

local function default_navigation()
  return load_sibling("navigation.lua").new()
end

local function option_list(options, name, default)
  local value = options[name]
  if value == nil then
    return default
  end
  return value
end

function M.new(options)
  options = options or {}

  -- Public embedding options: group_name and event lists name editor policy;
  -- publish_delay_ms is the time after which start-up and a new focus publish
  -- again, and a negative one turns that off; opener, navigation,
  -- wezterm_vars, and vscode_focus replace whole collaborators. Keeping
  -- collaborator injection at this boundary avoids exposing protocol internals
  -- as dozens of partially-overridable callbacks.

  local ctx = {
    group_name = options.group_name or "termnav_nvim",
    opener = options.opener or default_opener(),
    navigation = options.navigation or default_navigation(),
    wezterm_vars = options.wezterm_vars or default_wezterm_vars(),
    vscode_focus = options.vscode_focus or default_vscode_focus(),
    publish_delay_ms = options.publish_delay_ms or 100,
    published_vars = {},
    remote_link_host = nil,
    focused = false,
    focus_generation = 0,
    -- Whether to publish more than the mark of the editor.
    described = false,
    -- The last answer of `wezterm_vars.observe()`, the question that is still open, and
    -- whether there is anybody to ask.
    observed = nil,
    asking = nil,
    asks = false,
    publish_events = option_list(
      options,
      "publish_events",
      { "BufEnter", "DirChanged", "WinEnter" }
    ),
    refresh_events = option_list(options, "refresh_events", { "FocusGained", "VimResume" }),
    clear_events = option_list(options, "clear_events", { "VimLeave", "FocusLost", "VimSuspend" }),
  }

  function ctx.set_user_var(name, value, batch)
    value = tostring(value or "")
    -- WezTerm user vars are terminal OSC writes. Hot editor events should refresh
    -- link context freely, but unchanged values must not keep writing to the tty.
    if ctx.published_vars[name] == value then
      return
    end

    -- Publishing pane metadata is best-effort: startup/focus events will retry if
    -- tmux tty discovery or WezTerm passthrough is briefly unavailable.
    if ctx.wezterm_vars.set(name, value, batch) then
      ctx.published_vars[name] = value
    end
  end

  function ctx.tmux_remote_link_host()
    if not vim.env.TMUX then
      return ""
    end
    if ctx.asks then
      return ctx.observed and ctx.observed.environment or ""
    end

    -- Managed or persistent remote transports can seed tmux's global env before
    -- nvim starts. That gives already-running shells and editors the same host
    -- identity used by terminal hyperlink generators.
    -- Without a time limit, so only where observe() cannot ask.
    local output = vim.fn.system({ "tmux", "show-environment", "-g", env_vars.remote_link_host })
    if vim.v.shell_error ~= 0 then
      return ""
    end

    return output:match("^" .. env_vars.remote_link_host .. "=(.-)%s*$") or ""
  end

  function ctx.nvim_remote_link_host()
    if ctx.remote_link_host ~= nil then
      return ctx.remote_link_host
    end

    ctx.remote_link_host = vim.env[env_vars.remote_link_host] or ""
    if ctx.remote_link_host == "" then
      ctx.remote_link_host = ctx.tmux_remote_link_host()
    end
    if ctx.remote_link_host == "" and vim.env.SSH_CONNECTION and vim.env.TMUX then
      -- As `hostname -s` prints it.
      ctx.remote_link_host = (vim.uv or vim.loop).os_gethostname():match("^[^.]+") or ""
    end

    return ctx.remote_link_host
  end

  -- The variables of a focused editor, in the order of publication.
  function ctx.wanted()
    local wanted = { { user_vars.is_nvim, "true" } }
    if ctx.described then
      local remote_host = ctx.nvim_remote_link_host()
      local cwd = vim.fn.getcwd()
      vim.list_extend(wanted, {
        { user_vars.open_socket, ctx.opener.server() },
        -- Terminal text links are produced relative to the process cwd that printed
        -- them, not necessarily the active workspace root or WezTerm's stale pane cwd.
        { user_vars.link_cwd, cwd },
        { user_vars.remote_link_host, remote_host },
        { user_vars.remote_cwd, remote_host ~= "" and cwd or "" },
        -- Direct remote-pane routing sends a tmux command through the visible
        -- terminal; advertise it only when the remote nvim is actually inside tmux.
        { user_vars.remote_tmux, remote_host ~= "" and vim.env.TMUX and "true" or "" },
      })
    end
    return wanted
  end

  function ctx.write_wanted(batch)
    for _, variable in ipairs(ctx.wanted()) do
      ctx.set_user_var(variable[1], variable[2], batch)
    end
  end

  function ctx.is_published()
    -- The host name is asked for again after each change of the focus.
    if ctx.described and ctx.remote_link_host == nil then
      return false
    end
    for _, variable in ipairs(ctx.wanted()) do
      if ctx.published_vars[variable[1]] ~= tostring(variable[2] or "") then
        return false
      end
    end
    return true
  end

  -- Ask tmux how to publish. `callback` gets the answer before this returns, unless tmux is
  -- slow. Returns nil if there is nobody to ask.
  --
  -- Why wait at all: tmux drops what a pane sends to the terminal while it has to redraw
  -- that pane, as after a split, after a change of the focus, and when the editor starts.
  -- It redraws before it answers, and an editor that waits draws nothing new meanwhile.
  local function ask(callback)
    local observe = ctx.wezterm_vars.observe
    -- Another `observe()` than ours may answer before it returns.
    local answered = false
    local asking = observe
      and observe(env_vars.remote_link_host, function(observed)
        answered = true
        ctx.asking, ctx.asks = nil, true
        ctx.observed = observed
        callback(observed)
      end)
    ctx.asks = asking ~= nil
    if asking and not answered then
      ctx.asking = asking
    end
    return asking
  end

  -- Publish what has changed.
  function ctx.write_changes(again)
    -- An open question to a slow tmux publishes the values of the moment it is answered.
    if ctx.asking or ctx.asks and ctx.is_published() then
      return
    end
    local late = false
    local asking = ask(function(observed)
      if late and not again then
        -- The editor has gone on drawing since. Now that tmux answers, ask it once more.
        ctx.write_changes(true)
      elseif observed then
        ctx.write_wanted({ observed = observed })
      end
    end)
    if asking then
      late = not asking.wait(answer_limit_ms)
    else
      ctx.write_wanted({})
    end
  end

  function ctx.publish_metadata()
    if ctx.focused then
      ctx.described = true
      ctx.write_changes()
    end
  end

  -- Take the focus, without publishing yet.
  local function take_focus()
    if not ctx.focused then
      ctx.focused = true
      ctx.focus_generation = ctx.focus_generation + 1
      ctx.vscode_focus.focus()
    end
  end

  function ctx.claim_focus()
    take_focus()
    ctx.write_changes()
  end

  function ctx.publish()
    take_focus()
    ctx.publish_metadata()
  end

  -- Publish everything once more when a change of the focus is over.
  --
  -- Two editors in one tmux window share the terminal's variables. tmux tells both of a
  -- change at the same time, and nothing orders what they write, so the one that lost the
  -- focus can clear the values that the other has just published.
  local function publish_again()
    if not vim.env.TMUX or ctx.publish_delay_ms < 0 then
      return
    end
    local generation = ctx.focus_generation
    vim.defer_fn(function()
      -- Without `observe()`, this would hold up the editor once more.
      if not ctx.asks or ctx.focus_generation ~= generation then
        return
      end
      ctx.published_vars = {}
      if ctx.asking then
        -- The answer publishes everything then.
        return
      end
      -- Nobody waits for this one, because tmux has nothing to redraw now.
      ask(function(observed)
        if observed then
          ctx.write_wanted({ observed = observed })
        end
      end)
    end, ctx.publish_delay_ms)
  end

  function ctx.refresh()
    ctx.remote_link_host = nil
    ctx.publish()
    publish_again()
  end

  function ctx.clear()
    -- Whoever leaves does not wait twice for a tmux that is slow already, and goes by its
    -- last answer. No question may stay open: it would publish for an editor without the
    -- focus, and the program would outlive one that quits.
    if not ctx.asking then
      local asking = ask(function() end)
      if asking then
        asking.wait(answer_limit_ms)
      end
    end
    if ctx.asking then
      ctx.asking.cancel()
      ctx.asking = nil
    end
    local batch = {}
    if ctx.asks then
      batch.observed = ctx.observed or false
    end
    ctx.focused = false
    ctx.focus_generation = ctx.focus_generation + 1
    ctx.vscode_focus.blur()
    ctx.set_user_var(user_vars.is_nvim, "false", batch)
    ctx.set_user_var(user_vars.open_socket, "", batch)
    ctx.set_user_var(user_vars.link_cwd, "", batch)
    ctx.set_user_var(user_vars.remote_link_host, "", batch)
    ctx.set_user_var(user_vars.remote_cwd, "", batch)
    ctx.set_user_var(user_vars.remote_tmux, "", batch)
    -- The next focus may belong to a newly attached terminal. Republish every
    -- value even when this clear could not determine the passthrough depth.
    ctx.published_vars = {}
  end

  function ctx.setup()
    local group = vim.api.nvim_create_augroup(ctx.group_name, { clear = true })

    ctx.navigation.setup()
    ctx.opener.setup()
    ctx.claim_focus()
    publish_again()

    -- Lazy-loading configs may call setup after VimEnter. Shell preexec normally
    -- marks the pane before nvim starts; this deferred publish covers non-shell
    -- launches and refreshes socket/cwd metadata once nvim has settled.
    if ctx.publish_delay_ms >= 0 then
      local generation = ctx.focus_generation
      vim.defer_fn(function()
        if ctx.focused and ctx.focus_generation == generation then
          ctx.publish_metadata()
        end
      end, ctx.publish_delay_ms)
    end

    vim.api.nvim_create_autocmd(ctx.refresh_events, {
      group = group,
      callback = ctx.refresh,
    })

    vim.api.nvim_create_autocmd(ctx.publish_events, {
      group = group,
      callback = ctx.publish_metadata,
    })

    -- Multiple tmux panes share one WezTerm pane. Clear ownership on focus loss
    -- so WezTerm key policy does not keep treating the pane as active nvim.
    vim.api.nvim_create_autocmd(ctx.clear_events, {
      group = group,
      callback = ctx.clear,
    })

    vim.api.nvim_create_autocmd("VimLeavePre", {
      group = group,
      callback = function()
        ctx.vscode_focus.dispose()
      end,
    })
  end

  return ctx
end

function M.setup(options)
  local ctx = M.new(options)
  ctx.setup()
  return ctx
end

return M
