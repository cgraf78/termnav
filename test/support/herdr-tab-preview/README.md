# Herdr tab handoff preview

This source-only experiment lets the same keys try Neovim first, then Herdr,
then the particular WezTerm tab that received the key. It covers Ctrl+Tab,
Ctrl+Shift+Tab, and Alt+Shift+[ or ]. The ordinary Termnav profile binds
these keys to stock Herdr tab actions only. In cgraf78 dotfiles,
`DOTFILES_MUX=herdr` does not enable this experiment. Use a dedicated
WezTerm configuration and a disposable session.

| Active layer | What happens |
| --- | --- |
| Foreground Neovim with at least two application tabs | Its configured tab adapter handles the key. |
| Otherwise, at least two tabs in this Herdr workspace | The originating Herdr client uses its native tab action. |
| Otherwise, one Herdr tab | Only the originating, still-focused WezTerm window can handle the reply. |
| Missing identity, busy editor, or uncertain result | No fallback or guessed target. |

In each layer, tab selection is client-local. A reorder changes the order of
the relevant shared tab list, but it does not activate an outer tab for
another attachment.

## Build the disposable TUI

Use a clean [Herdr v0.9.5 source checkout](https://github.com/herdrdev/herdr/releases/tag/v0.9.5)
at `2ecf19a92fc3a7fff75b6ce3655ef04f4625ec01` with the upstream Rust toolchain
and Zig 0.16.0 installed. The patch changes the client and adds a test.
It has no Herdr server protocol or service changes. The upstream parts of
the patch are Apache-2.0 as recorded in [HERDR-LICENSE](HERDR-LICENSE).

```sh
git apply --check --whitespace=error /absolute/path/to/herdr-v0.9.5-termnav-tab-handoff.patch
git apply /absolute/path/to/herdr-v0.9.5-termnav-tab-handoff.patch
ZIG=/absolute/path/to/zig-0.16.0/zig cargo build --locked
python3 scripts/test_termnav_tab_handoff.py target/debug/herdr
```

Give the fixture separate HOME and XDG directories and a unique session
name. Keep all attachments for this trial on the same test config and
session. The debug binary reads `$XDG_CONFIG_HOME/herdr-dev/config.toml`.
The release binary reads `$XDG_CONFIG_HOME/herdr/config.toml`. In the trial
config, use these entries in the existing `[keys]` table instead of any
corresponding entries from the normal profile.

```toml
next_tab = "ctrl+tab"
previous_tab = "ctrl+shift+tab"
move_tab_previous = "alt+{"
move_tab_next = "alt+}"
```

Build Termnav from this branch with `cargo build --locked` and load its
matching Neovim adapter, including the standard Termnav opener
registration. Make a private executable helper on the Herdr host.

```sh
#!/bin/sh
exec /absolute/path/to/termnav navigate --herdr-client "$@"
```

Launch the patched binary directly under WezTerm, or directly inside
an SSH PTY with no intervening multiplexer. Pass the helper to the client,
not the server. Don't use this environment variable in a global shell
profile.

```sh
TERMNAV_HERDR_TAB_HELPER=/absolute/path/to/helper /absolute/path/to/herdr --session termnav-trial
```

## WezTerm keys

In a separate test config, load the example with the local Termnav checkout
as the asset root. Replace the action for each test key with this wrapper,
keeping that key's original action as the second argument. Normal panes
without a preview attachment still run the original action.

```lua
local wezterm = require("wezterm")
local cfg = wezterm.config_builder()
local checkout = "/absolute/path/to/termnav"
local preview = dofile(checkout .. "/examples/herdr-tab-preview.lua").new(wezterm, checkout)
local act = wezterm.action
cfg.keys = {
  { key = "Tab", mods = "CTRL", action = preview.key("select:next", act.ActivateTabRelative(1)) },
  {
    key = "Tab",
    mods = "CTRL|SHIFT",
    action = preview.key("select:previous", act.ActivateTabRelative(-1)),
  },
  { key = "{", mods = "ALT|SHIFT", action = preview.key("move:left", act.MoveTabRelative(-1)) },
  { key = "}", mods = "ALT|SHIFT", action = preview.key("move:right", act.MoveTabRelative(1)) },
}
return cfg
```

Only use this config with trusted preview attachments. The OSC status is
in-band terminal output, not an authentication protocol. Close the preview
tab or detach and reattach after a config reload or a lost connection.
An abrupt termination can leave the Ready variable present until the tab
closes or a fresh client attaches. A timeout does not retry a key or act
on a different layer. For a native Herdr tab action, the client waits for
the server's result and its own matching tab view. If either is missing
within its deadline, it clears readiness and requires a fresh attach.

The experiment is for the local Herdr endpoint and the ordinary Neovim
normal and insert modes. It is not a change to Herdr's own remote endpoint
mode, ET, Moshi Chat View, Neovim terminals or fzf. Selecting a nonlocal
Herdr machine retires the bridge. Returning to Local does not rearm it
until a fresh attach. Switching the outer
window or Herdr projection while an action is already executing is not a
rollback. Neovim checks the deadline and asks the same helper connection to
confirm immediately before changing tabs. A helper that disconnects before
that confirmation cannot commit a change. WezTerm never applies a delayed
reply to another pane or an inactive window.
