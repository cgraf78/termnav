-- Preview only. Call this wrapper for the four existing WezTerm tab actions.
local M = {}

function M.new(wezterm, asset_path)
  local bridge = dofile(asset_path .. "/lib/termnav/wezterm/herdr-tabs.lua").new(wezterm)
  bridge.setup()
  return {
    key = function(operation, fallback)
      return wezterm.action_callback(function(window, pane)
        if not bridge.forward(window, pane, operation) then
          window:perform_action(fallback, pane)
        end
      end)
    end,
  }
end

return M
