-- Opt-in bridge for a Herdr TUI with client-scoped tab acknowledgements.
local M = {}
local READY, RESULT = "TERMNAV_HERDR_TAB_READY", "TERMNAV_HERDR_TAB"
-- The preview client can spend up to 750 ms consulting the editor helper
-- and another 750 ms waiting for its own native tab action to be reflected.
local REPLY_TIMEOUT_SECONDS = 1.6
local KEYS = {
  ["select:next"] = { "\27[9;5u", 1 },
  ["select:previous"] = { "\27[9;6u", -1 },
  ["move:left"] = { "\27{", -1 },
  ["move:right"] = { "\27}", 1 },
}

local function generation(pane)
  local value = pane:get_user_vars()[READY]
  if type(value) == "string" and #value <= 48 and value:match("^[0-9a-f]+%-[0-9a-f]+$") then
    return value
  end
end

local function is_current(window, pane_id, tab_id)
  local pane, tab = window:active_pane(), window:active_tab()
  return window:is_focused()
    and pane
    and tab
    and pane:pane_id() == pane_id
    and tab:tab_id() == tab_id
end

--- Create the preview key router. Each request belongs to one outer attachment.
function M.new(wezterm)
  local panes = {}
  local installed = false
  local bridge = {}

  --- Listen for replies from the same TUI that advertised readiness.
  function bridge.setup()
    if installed then
      return
    end
    installed = true
    wezterm.on("user-var-changed", function(window, pane, name, value)
      local pane_id = pane:pane_id()
      local state = panes[pane_id]
      if name == READY then
        local owner = generation(pane)
        if not owner then
          panes[pane_id] = nil
        elseif owner == value and (not state or state.generation ~= owner) then
          -- Require a fresh handshake after a WezTerm config reload. A
          -- cached Ready value cannot distinguish a reply still in flight.
          panes[pane_id] = { generation = owner, sequence = 0 }
        end
        return
      end
      local request = state and state.pending
      if name ~= RESULT or not request or generation(pane) ~= state.generation or #value > 96 then
        return
      end
      local action, result, producer, sequence =
        value:match("^([a-z]+:[a-z]+):([a-z]+):([0-9a-f]+%-[0-9a-f]+)%-(%d+)$")
      local number = tonumber(sequence)
      if
        action ~= request.action
        or (result ~= "done" and result ~= "outer")
        or producer ~= state.generation
        or not number
        or number > 4294967295
        or number <= state.sequence
        or window:window_id() ~= request.window
      then
        return
      end
      state.sequence, state.pending = number, nil
      if result ~= "outer" or not is_current(window, pane_id, request.tab) then
        return
      end
      local constructor = action:sub(1, 7) == "select:" and wezterm.action.ActivateTabRelative
        or wezterm.action.MoveTabRelative
      window:perform_action(constructor(KEYS[action][2]), pane)
    end)
  end

  --- Return false for ordinary terminal panes so the caller can keep its existing key behavior.
  function bridge.forward(window, pane, action)
    local key, owner = KEYS[action], generation(pane)
    if not installed or not key or not owner then
      return false
    end
    local pane_id = pane:pane_id()
    local tab = window:active_tab()
    if not tab or not is_current(window, pane_id, tab:tab_id()) then
      return true
    end
    local state = panes[pane_id]
    if not state or state.generation ~= owner or state.disabled or state.pending then
      return true
    end
    local request = { action = action, tab = tab:tab_id(), window = window:window_id() }
    state.pending = request
    wezterm.time.call_after(REPLY_TIMEOUT_SECONDS, function()
      if state.pending == request then
        -- After a timeout the next reply is ambiguous. A fresh attachment is
        -- required so it cannot accidentally acknowledge a later keystroke.
        state.pending, state.disabled = nil, true
      end
    end)
    window:perform_action(wezterm.action.SendString(key[1]), pane)
    return true
  end

  return bridge
end

return M
