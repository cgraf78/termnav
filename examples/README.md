# Termnav examples

These examples compose Termnav's public APIs without copying its routing
protocols or assuming which installer activated the repository. They use only
reserved `example.com` names and contain no deployment-specific host policy.

## WezTerm

[`wezterm.lua`](wezterm.lua) appends Termnav's public hyperlink rules and
registers its `open-uri` router while preserving an existing config table. A
typical `.wezterm.lua` can use it like this:

```lua
local wezterm = require("wezterm")
local config = wezterm.config_builder()
local example = dofile(wezterm.home_dir .. "/.config/wezterm/termnav.lua")
example.apply({ wezterm = wezterm, config = config })
return config
```

The caller continues to own fonts, colors, domains, and key assignments.

## Neovim

Copy [`nvim.lua`](nvim.lua) into your Neovim config and call:

```lua
require("termnav").setup()
```

The wrapper finds Termnav's provider-owned setup module through
`termnav asset-path`. Pass a
`termnav_options` table only when you need to change the provider's documented
events or collaborators. The provider installs `<M-H>`, `<M-J>`, `<M-K>`, and
`<M-L>` for directional pane movement in normal and terminal modes; consumers
should not duplicate its terminal job-mode transitions.

## tmux

Source [`tmux.conf`](tmux.conf) from a larger tmux config:

```tmux
source-file ~/.config/tmux/termnav.conf
```

It provides a deliberately small starting point: Ctrl-Tab ownership across
tmux layers, Ctrl-h/j/k/l pane selection that leaves those keys to Vim,
Neovim, fzf, and mouse-reporting remote or nested terminals, and safe
Ctrl-click forwarding. The ownership test is a pure format published as
`@termnav_pane_owns_chord`. More elaborate foreground-process policy still
belongs in the consuming tmux config. Once that policy assigns a
Meta-direction chord to tmux, invoke `termnav navigate pane-move DIRECTION` in
the foreground without `--parent`; Termnav owns current-scope probing and
same-host parent traversal.

## Herdr TUI

Merge [herdr.toml](herdr.toml) into your Herdr configuration for tmux-style
splits and Ctrl-h/j/k/l navigation across Herdr panes and Neovim splits. Only
the Ctrl-h/j/k/l handoff needs the matching Termnav executable and Neovim
adapter. With the default Ctrl+B prefix, `"` opens below and `%` opens
to the right. The same prefix accepts `,` to rename a tab, `d` to detach, and
`Ctrl+A` to open Go To. Use prefix then `p` or `n` to switch tabs and prefix
then `{` or `}` to reorder them. When the outer terminal forwards them, use
`Ctrl+Tab` / `Ctrl+Shift+Tab` for next / previous and `Alt+Shift+[` / `Alt+Shift+]`
to move the current Herdr tab left / right. These are native Herdr actions.
They don't fall through to Neovim, a nested multiplexer, or the outer terminal.

On Unix, prefix then `g` opens a scratch login shell and `G` opens lazygit
in the current pane's working directory. Both use native popups rather than
changing the pane layout. If lazygit isn't on the Herdr host's PATH, the
popup tells you and closes when you press Enter. Go To now uses only prefix
then `Ctrl+A`, and New Worktree moves to prefix then `Alt+g`.

Use prefix then `Shift+Left` or `Shift+Right` to cycle through running
agents across workspaces. From the workspace for a repository's main
checkout, prefix then `Shift+O` opens the chooser for existing Git
worktrees without creating a branch or checkout.

On Linux and macOS, the right side of the tab bar shows `[ host:session ]`,
where the host runs Herdr and the session is the one you attached to.
Herdr hides the label when it needs the space for tabs. The command assumes
a POSIX-style shell. If you already set `ui.tab_bar_right` as an inline
array, merge in the status entry instead of defining the array twice.

The profile does not change native close confirmations or import tmux copy
mode, shell-prompt marks, image paste, or nested-mux keys. Those actions use
different native behavior or depend on tmux-specific routing and state.

The optional tab handoff preview is documented in the source checkout under
`test/support/herdr-tab-preview`. It requires a compatible Herdr client
and is not enabled by this profile.

## Herdr Core and hc-tui

Merge [hc-tui.toml](hc-tui.toml) into a dedicated hc-tui configuration.
Select it with `HERDR_CONFIG_PATH` when launching followcat/hc-tui. It uses
the same tab, split, worktree and popup gestures as the Herdr example, and
keeps the native `v` and `-` split aliases. Use the prefix then `h`, `j`, `k`
or `l` for directional terminal focus. Ctrl+h/j/k/l still switch between
Neovim splits. The native prefixed keys are available to cross between
Core terminals.

For a build of hc-tui that supports the `navigate` custom command type,
append [hc-tui-navigation.toml](hc-tui-navigation.toml) to this profile to
enable direct Ctrl+h/j/k/l with editor splits first and client-native pane
focus at the boundary. Install Termnav and its Neovim integration on the
machine hosting the terminal. The optional snippet relies on that client's
source-bound gesture protocol and should be selected only with a compatible
build.

hc-tui 0.1.59 or later displays native terminal IDs on visible pane borders
and single-pane tabs. On older versions, omit `ui.show_terminal_id` to avoid
an unknown-key notice. Prefix then Ctrl+A opens the native navigator, whose
selected terminal's detail line includes its ID. Prefix then `i` opens a
one-shot popup on the focused terminal's machine displaying its ID, actual
hostname, `HC_SESSION` when set, and the Core socket. The socket identifies
the actual Core even when a custom socket or inherited session variable is
used. The tab bar can show a hostname when the Core advertises `os_hostname`;
official Core 0.1.23 lacks that capability. hc-tui also does not render
configured tab bar commands or dynamically interpolate the session name.

An outer WezTerm tab binding can use `routes.is_hc(pane)` to give the
client its native tab keys. Launch the frontend with
`lib/termnav/shell/herdr-attach.sh --hc /path/to/hc-tui ...` to publish the
profile's capability for the lifetime of the foreground attachment. This
uses the same PTY ownership checks as the Herdr launcher.

From a Core shell the optional Neovim launcher can reuse one foreground
editor in the same unambiguous local hc-tui tab. If the source or layout is
uncertain, the launcher starts a new editor. For remote screenshot paste,
run `hc-tui --remote HOST` on the desktop machine. hc-tui reads that desktop's
clipboard, uploads the image to Core, and inserts its remote path. WezTerm's
macOS image-only paste adapter recognizes this native frontend. With the
frontend running on an SSH server, its clipboard reader is on the server.

Use native copy mode (prefix then `[`) for scrollback. OSC 8 links emitted
while attached are forwarded to the host terminal by hc-tui. Availability of
link metadata after reattaching depends on the Core's initial paint.

## Custom Ctrl-click tokens

Copy
[`tmux-follow/extensions.d/example-ticket.sh`](tmux-follow/extensions.d/example-ticket.sh)
to
`$XDG_CONFIG_HOME/termnav/tmux-follow/extensions.d/` (normally
`~/.config/termnav/tmux-follow/extensions.d/`) and replace the synthetic ticket
format and URL. The detector validates the complete numeric suffix before it
claims a token, so malformed values continue through Termnav's normal routing.

## Interactive shell

Load the provider-owned shell integration directly; no wrapper file is needed:

```sh
. "$(termnav asset-path share/termnav/shell.sh)"
```

Inside tmux, WezTerm, or SSH (and outside Neovim), the loader registers its own
prompt hooks: `preexec`, `precmd`, and `chpwd` through `add-zsh-hook` in zsh,
and `preexec` and `precmd` through the `preexec_functions` and
`precmd_functions` arrays in bash. Bash consumers therefore need bash-preexec
or an equivalent that runs those arrays. The same loader also
exposes `termnav_file_links_need_plain_output`; use its return status to choose
between a tool's plain-path output and its semantic OSC-8 mode without copying
terminal or tmux-client detection into shell aliases. A consumer that already
knows its terminal requires native linkification can export
`TERMNAV_FILE_LINKS_PLAIN=1`; Termnav applies the same marker to direct and
attached-tmux-client classification.

## Neovim command launcher

Consumers that wrap `nvim` can source
`lib/termnav/nvim-open/launcher.sh` through `termnav asset-path` and try the reusable route
before resolving their real editor:

```bash
. "$(termnav asset-path lib/termnav/nvim-open/launcher.sh)"
if termnav_nvim_try_reuse "$@"; then
  exit 0
fi
exec /path/to/real/nvim "$@"
```

The helper deliberately returns nonzero for editor-driven calls, shell scripts,
flags, multiple targets, non-tmux sessions, and failed routing. The wrapper
therefore retains ownership of real-editor discovery and blocking behavior.
