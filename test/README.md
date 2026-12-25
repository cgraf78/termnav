# Test Harness

`test/termnav-test` is the shell-suite entrypoint; CI's main test command runs
it after the Rust tests, with `TERMNAV_REQUIRE_TMUX=1`. It loads only the
tmux version rule, `test/tmux-version.sh`, to settle tmux once, and runs the
focused suites from `test/suites/`; each suite loads the shared helpers from
`test/helpers.sh`, which give it its own temporary roots, and uses fixtures
under `test/fixtures/`.

Every suite and every cargo test binary starts through `test/clean-env.sh` with
the variables listed there and no others, so that no test sees a credential of
whoever runs it. A new switch for a test needs its exact name in that list.

Suite ownership follows the integration boundary:

- `ci-contract-test` keeps the repository's shared-workflow inputs and required
  aggregate aligned with the supported platform and performance matrix.
- `cli-contract-test` covers the unified command surface and usage failures.
- `examples-test` verifies that the documented tmux, Neovim, WezTerm, and token
  extension examples remain loadable and wired to the public API.
- `install-test` verifies the generated one-binary installer policy, unified
  manual page, retired checkout bootstrap, and absence of compatibility
  aliases. Shared release behavior is exercised by the package smoke jobs.
- `manpage-test` keeps the unified manual page aligned with explicit-command
  behavior.
- `navigation-cli-test` covers semantic navigation and exact-client tmux
  traversal through real tmux clients.
- `nvim-test` covers Neovim helper behavior.
- `nvim-launcher-test` covers the conservative sourceable policy for reusing an
  existing Neovim pane from simple interactive-shell file opens.
- `nvim-navigation-test` covers Neovim's fast-path mappings and boundary
  delegation.
- `paste-image-test` covers the WezTerm `paste-image.lua` decisions with a
  stubbed pane, then drives `termnav paste-image` through private tmux
  servers and a fake WezTerm on a pty (`test/paste-image.py`): delivery
  through the documented binding, acknowledgements, rejected transfers, an
  unsafe image directory, cancellation, a nested tmux layer, and a 16 MiB
  timing (`TERMNAV_PASTE_IMAGE_LARGE_BYTES=0` skips it).
- The Ubuntu 24.04 and Apple Silicon macOS image-paste jobs test packaged
  Termnav with the shared `tmux-pinned` and `wezterm-pinned` profiles. Both
  run the PTY and GUI fixtures over private tmux servers and check both
  previews. The GUI fixture uses an authenticated SSH hop and default tmux
  paste timing. Ubuntu sends Ctrl-V on a private Xvfb display. On the hosted
  macOS runner, the fixture writes a PNG to the native pasteboard and invokes
  the same bound WezTerm action from inside the GUI, so it needs no synthetic
  keyboard permissions. The macOS fixture is limited to hosted CI because its
  pasteboard is shared across apps in the running desktop session.
- `process-contract-test` ensures retired executable and Python implementation
  paths stay absent from production artifacts.
- `relay-test` covers nested SSH transport, directive storage, and in-band
  commit behavior.
- `relay-performance-test` keeps production `send`, `commit`, and tmux-boundary
  dispatch on the lightweight path. Set `TERMNAV_PERFORMANCE_BASELINE` to a Git
  revision to compare alternating subprocess samples and enforce calibrated
  median non-regression budgets plus absolute median and p95 responsiveness
  ceilings. The p95 ceiling of the two tmux routes rises up to 150 ms where the
  baseline itself is slow. Pull-request CI compares against the explicit PR base revision
  automatically. Set `TERMNAV_TEST_BINARY` to measure a prebuilt executable.
  The report records that executable's version and the benchmark checkout's
  commit separately.
- `relay-terminal-test` covers the terminal barrier, mixed-version relay paths,
  `open-url` delivery from a real tmux pane to its attached client,
  arbitrary nesting depth, burst preservation, and VS Code terminal handoff. Its
  harness also proves that tmux servers and relays are stopped on every exit
  path, including servers that ignore `kill-server` and a harness killed
  outright.
  Each test runs in a process of its own, up to four at once, because most of
  the time goes into sitting out Termnav's own time limits.
- `shell-test` covers direct and attached-client file-link classification plus
  shell-published tmux routing context.
- `test-isolation-test` verifies that the harness cannot consume live user
  session state.
- `tmux-focus-test` covers hierarchical focus ownership, leases, nested tmux,
  shared sessions, and pane-style restoration.
- `tmux-test` covers tmux command behavior and context publication.
- `vscode-adapter-test` drives the shipped VS Code controller and Unix-socket
  server through authentication, ordering, tab dispatch, focus transitions,
  lease expiry, idle-client timeout, activation, and cleanup.
- `wezterm-integration-test` covers WezTerm link routing, semantic eza links,
  shell integration, and Neovim opener edge cases.

Prefer fake terminal commands and fixture files over depending on an active
tmux, Neovim, SSH, or WezTerm session.

The VS Code socket-adapter runtime assertions use `node` when it is available;
local minimal environments may skip them, while the required dedicated Ubuntu
job guarantees they run in CI. The manifest, shell backend, and router coverage
still run without Node. The extension itself uses the runtime bundled with VS
Code.
