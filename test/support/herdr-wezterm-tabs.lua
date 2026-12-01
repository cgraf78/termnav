-- selene: allow(undefined_variable)
local events, timers, actions = {}, {}, {}
local wezterm = {
  on = function(name, callback)
    events[name] = callback
  end,
  time = {
    call_after = function(_, callback)
      timers[#timers + 1] = callback
    end,
  },
  action = {
    SendString = function(value)
      return { "send", value }
    end,
    ActivateTabRelative = function(value)
      return { "select", value }
    end,
    MoveTabRelative = function(value)
      return { "move", value }
    end,
  },
}

local function pane(id, generation)
  return {
    pane_id = function()
      return id
    end,
    get_user_vars = function(self)
      return { TERMNAV_HERDR_TAB_READY = self.generation }
    end,
    generation = generation,
  }
end

local function window(id, active)
  return {
    window_id = function()
      return id
    end,
    active_pane = function(self)
      return self.active
    end,
    is_focused = function(self)
      return self.focused
    end,
    active_tab = function(self)
      return {
        tab_id = function()
          return self.tab
        end,
      }
    end,
    perform_action = function(_, action, target)
      actions[#actions + 1] = { action[1], action[2], target:pane_id() }
    end,
    active = active,
    focused = true,
    tab = id,
  }
end

local preview = dofile(arg[1]).new(wezterm)
preview.setup()
local a, b, plain = pane(11, "11-22"), pane(22, "33-44"), pane(33, nil)
local wa, wb = window(1, a), window(2, b)
local function receive(w, p, value)
  events["user-var-changed"](w, p, "TERMNAV_HERDR_TAB", value)
end
local function ready(w, p)
  events["user-var-changed"](w, p, "TERMNAV_HERDR_TAB_READY", p.generation)
end

assert(not preview.forward(wa, plain, "select:next"), "an ordinary pane is not intercepted")
assert(
  preview.forward(wa, a, "select:next") and #actions == 0,
  "cached readiness cannot arm a request"
)
ready(wa, a)
ready(wb, b)
assert(preview.forward(wa, a, "select:next"), "ready pane is intercepted")
assert(preview.forward(wa, a, "select:next") and #actions == 1, "only one request may be pending")
receive(wb, b, "select:next:outer:11-22-1")
assert(#actions == 1, "client B cannot consume A's armed key")
receive(wa, a, "select:previous:outer:11-22-1")
assert(#actions == 1, "a different action cannot consume a request")
receive(wa, a, "select:next:outer:11-22-1")
assert(
  #actions == 2 and actions[2][1] == "select" and actions[2][2] == 1 and actions[2][3] == 11,
  "the exact originating pane supplies the outer action"
)
assert(preview.forward(wa, a, "select:next"), "second request arms")
receive(wa, a, "select:next:outer:11-22-1")
assert(#actions == 3, "replayed acknowledgements cannot consume a new key")
receive(wa, a, "select:next:outer:33-44-2")
assert(#actions == 3, "another client process cannot acknowledge this attachment")
receive(wa, a, "select:next:done:11-22-2")
assert(preview.forward(wa, a, "move:left"), "an inner acknowledgement releases the next request")
wa.tab = 900
receive(wa, a, "move:left:outer:11-22-3")
assert(#actions == 4, "a source tab change invalidates an outer move")
assert(preview.forward(wa, a, "select:previous"), "a new request may arm on a new active tab")
timers[#timers]()
assert(
  preview.forward(wa, a, "select:previous") and #actions == 5,
  "a timed-out pane stays disarmed"
)
receive(wa, a, "select:previous:outer:11-22-4")
assert(#actions == 5, "a timed-out attachment cannot act on a late reply")
a.generation = "33-44"
ready(wa, a)
assert(preview.forward(wa, a, "move:right"), "a fresh attachment may opt in again")
receive(wa, a, "move:right:outer:33-44-1")
assert(
  #actions == 7 and actions[7][1] == "move" and actions[7][2] == 1,
  "outer move uses the signed offset"
)
assert(preview.forward(wa, a, "move:left"), "arm a request before outer window blur")
wa.focused = false
receive(wa, a, "move:left:outer:33-44-2")
assert(#actions == 8, "a reply cannot move a background window")
wa.focused = true
assert(preview.forward(wa, a, "move:right"), "arm a request before simulated reload")
preview = dofile(arg[1]).new(wezterm)
preview.setup()
assert(preview.forward(wa, a, "move:right") and #actions == 9, "reload consumes without sending")
receive(wa, a, "move:right:outer:33-44-3")
assert(#actions == 9, "an old reply after reload cannot move the tab")
print("PASS exact Herdr attachment, typed acknowledgements, and fail-closed replay/timeout")
