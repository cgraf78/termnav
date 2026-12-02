"""Drive the actual Herdr and Neovim bindings on isolated local terminals."""

import fcntl
import json
import os
import pty
import re
import select
import shlex
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from contextlib import contextmanager
from pathlib import Path


def verify(herdr: Path, nvim: Path, termnav: Path, root: Path, *, smoke: bool) -> None:
    """Check native keys and scoped navigation with two clients."""
    repo = Path(__file__).resolve().parents[2]
    fixture_bin = root / "bin"
    fixture_bin.mkdir(mode=0o700)
    # The missing-lazygit case must not depend on which packages are installed
    # on the test host. Only the tools the fixture uses belong on the server PATH.
    (fixture_bin / "termnav").symlink_to(termnav)
    (fixture_bin / "nvim").symlink_to(nvim)
    for tool in ("bash", "hostname", "ps", "sleep", "stty"):
        executable = shutil.which(tool)
        assert executable is not None, f"fixture requires {tool}"
        (fixture_bin / tool).symlink_to(executable)
    # Do not pick up a Git launcher that expects libraries from the live home.
    system_git = shutil.which("git", path=os.defpath)
    assert system_git is not None, "fixture requires system git"
    (fixture_bin / "git").symlink_to(system_git)
    host = subprocess.check_output([fixture_bin / "hostname", "-s"], timeout=2).strip()
    env = {
        "PATH": str(fixture_bin),
        "TERM": "xterm-256color",
        "SHELL": "/bin/bash",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
    }
    for key, leaf in (
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_DATA_HOME", "data"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_RUNTIME_DIR", "run"),
        ("TMPDIR", "tmp"),
    ):
        folder = root / leaf
        folder.mkdir(mode=0o700)
        env[key] = str(folder)
    config = root / "config/herdr/config.toml"
    config.parent.mkdir(mode=0o700)
    # The managed profile follows host-local settings in Dotfiles. An existing
    # [ui] table with unrelated options must still allow the status entry.
    config.write_text(
        "onboarding = false\n[update]\nmanifest_check = false\nversion_check = false\n"
        "[ui]\ncopy_on_select = false\nmobile_width_threshold = 32\n"
        + (repo / "examples/herdr.toml").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    trace = root / "editor.trace"
    tab_trace = root / "tabs.trace"
    file_trace = root / "files.trace"
    blocked = root / "blocked"
    resumed = root / "resumed"
    cancel_arm = root / "cancel-arm"
    cancel_entered = root / "cancel-entered"
    cancel_release = root / "cancel-release"
    cancel_status = root / "cancel-status"
    vimrc = root / "init.lua"
    vimrc.write_text(
        f"local nav = dofile({json.dumps(str(repo / 'lib/termnav/nvim/navigation.lua'))}).new()\n"
        'nav.setup()\nvim.cmd("rightbelow vsplit")\nvim.cmd("wincmd h")\n'
        f"dofile({json.dumps(str(repo / 'lib/termnav/nvim/nvim-tmux-open.lua'))}).setup()\n"
        f"local trace = {json.dumps(str(trace))}\n"
        'vim.api.nvim_create_autocmd({"WinEnter", "VimEnter"}, {callback=function() '
        'vim.fn.writefile({tostring(vim.fn.winnr())}, trace, "a") end})\n'
        f"local file_trace = {json.dumps(str(file_trace))}\n"
        "vim.api.nvim_create_autocmd('BufEnter', {callback=function() "
        "local path = vim.api.nvim_buf_get_name(0); "
        "if path ~= '' then vim.fn.writefile({vim.env.HERDR_PANE_ID .. '\\t' .. path}, "
        "file_trace, 'a') end end})\n"
        f"local tab_trace = {json.dumps(str(tab_trace))}\n"
        "vim.api.nvim_create_autocmd('TabEnter', {callback=function() "
        'vim.fn.writefile({tostring(vim.fn.tabpagenr())}, tab_trace, "a") end})\n'
        f"local arm, entered, release, status = {json.dumps(str(cancel_arm))}, "
        f"{json.dumps(str(cancel_entered))}, {json.dumps(str(cancel_release))}, "
        f"{json.dumps(str(cancel_status))}\n"
        "local tab = _G.termnav_herdr_tab\n"
        "_G.termnav_herdr_tab = function(...)\n"
        "  if vim.fn.filereadable(arm) ~= 1 then return tab(...) end\n"
        "  local expires = select(7, ...)\n"
        "  vim.fn.delete(arm)\n"
        "  vim.fn.writefile({'entered'}, entered)\n"
        "  local released = vim.wait(80, function()\n"
        "    return vim.fn.filereadable(release) == 1\n"
        "  end, 1)\n"
        "  local seconds, micros = (vim.uv or vim.loop).gettimeofday()\n"
        "  local in_lease = seconds * 1000000 + micros < expires\n"
        "  vim.fn.writefile({tostring(released and in_lease), tostring(tab(...))}, status)\n"
        "  return 1\n"
        "end\n",
        encoding="utf-8",
    )
    # pane.run accepts a shell command, so put the test editor argv in a
    # fixture entry point rather than relying on the API to quote the argv.
    launch = root / "editor"
    launch.write_text(
        f"#!/bin/bash\nexec {shlex.quote(str(nvim))} -n -i NONE -u {shlex.quote(str(vimrc))}\n",
        encoding="utf-8",
    )
    launch.chmod(0o700)
    launcher = root / "nvim-wrapper"
    launcher_path = repo / "lib/termnav/nvim-open/launcher.sh"
    launcher.write_text(
        f'#!/bin/bash\n. {shlex.quote(str(launcher_path))}\ntermnav_nvim_try_reuse "$@"\n',
        encoding="utf-8",
    )
    launcher.chmod(0o700)
    popup_cwd = root / "source with 'quotes' and $HOME"
    popup_cwd.mkdir(mode=0o700)
    shell_popup = root / "scratch-popup"
    lazygit_popup = root / "lazygit-popup"

    def record_popup(trace: Path) -> str:
        """Write the actual shell cwd and popup PTY geometry to a fixture file."""
        return f'{{ printf "%s\\n" "$PWD"; stty size; }} > {shlex.quote(str(trace))}\n'

    # Only the scratch popup starts a login shell with source pane metadata
    # but no pane ID. Record its geometry before sending any commands to it.
    (root / "home/.bash_profile").write_text(
        'if [ -n "$HERDR_ACTIVE_PANE_ID" ] && [ -z "$HERDR_PANE_ID" ]; then\n'
        + record_popup(shell_popup)
        + "fi\n",
        encoding="utf-8",
    )
    command = [str(herdr), "--session", "test"]
    clients: dict[int, tuple[int, bytearray]] = {}
    servers: dict[str, subprocess.Popen[bytes]] = {}

    def api(*args, raw=False):
        output = subprocess.check_output(
            command + list(args),
            env=env,
            timeout=2,
            cwd=root,
        )
        return output if raw else json.loads(output)["result"]

    def wait(label, test):
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            try:
                if test():
                    print("PASS", label, flush=True)
                    return
            except (FileNotFoundError, StopIteration):
                pass
            if clients:
                for descriptor in select.select(list(clients), [], [], 0.03)[0]:
                    clients[descriptor][1].extend(os.read(descriptor, 65536))
            else:
                time.sleep(0.03)
        rendered = [bytes(rendered[-1800:]) for _, rendered in clients.values()]
        message = f"{label}: latest terminal frames: {rendered!r}"
        if clients:
            try:
                message += f"; pane list: {api('pane', 'list')!r}; layout: {layout()!r}"
            except (OSError, subprocess.SubprocessError, ValueError, KeyError) as exc:
                message += f"; pane state unavailable: {exc}"
        raise AssertionError(message)

    def attach(session: str = "test", columns: int = 120) -> int:
        """Attach a real client at a specified terminal width."""
        pid, descriptor = pty.fork()
        if pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 32, columns, 0, 0))
            os.chdir(root)
            os.execve(herdr, [str(herdr), "session", "attach", session], env)
        clients[descriptor] = (pid, bytearray())
        return descriptor

    def detach(descriptor):
        pid, _ = clients.pop(descriptor)
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        finally:
            os.close(descriptor)
        deadline = time.monotonic() + 1
        while os.waitpid(pid, os.WNOHANG)[0] == 0:
            if time.monotonic() >= deadline:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                break
            time.sleep(0.01)

    def expect_detached(descriptor):
        """Check the client exits cleanly before the fixture tears it down."""
        pid, _ = clients[descriptor]
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            exited, status = os.waitpid(pid, os.WNOHANG)
            if exited:
                clients.pop(descriptor)
                os.close(descriptor)
                assert os.waitstatus_to_exitcode(status) == 0
                return
            time.sleep(0.01)
        raise AssertionError("prefix d did not detach the client")

    def layout():
        return api("pane", "layout", "--pane", "w1:p1")["layout"]

    def focused():
        return layout()["focused_pane_id"]

    def tab_labels():
        return [tab["label"] for tab in api("tab", "list", "--workspace", "w1")["tabs"]]

    def split_from(source, direction):
        snapshot = layout()
        target = snapshot["focused_pane_id"]
        if target == source or not any(s["direction"] == direction for s in snapshot["splits"]):
            return False
        rects = {pane["pane_id"]: pane["rect"] for pane in snapshot["panes"]}
        old, new = rects[source], rects[target]
        if direction == "right":
            return new["y"] == old["y"] and new["x"] >= old["x"] + old["width"]
        return new["x"] == old["x"] and new["y"] >= old["y"] + old["height"]

    def vim_win():
        return trace.read_text(encoding="utf-8").splitlines()[-1]

    def popup_measurement(trace: Path) -> list[str]:
        """Read the recorded cwd and row/column count."""
        return trace.read_text(encoding="utf-8").splitlines()

    def rendered_text(client: int) -> bytes:
        """Ignore CSI framing when a render positions successive words."""
        return re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", clients[client][1])

    def wait_for_pane_input(client: int, pane: str, marker: str) -> None:
        """Prove the client sends input to the expected pane's shell."""
        prefix, suffix = marker.rsplit("-", 1)
        # A probe can reach the previous pane or a closing popup before the
        # UI catches up. Split the marker so echo alone cannot pass the test.
        command = f"printf '{prefix}-%s\\n' {suffix}\r".encode()
        probe_after = 0.0

        def probe() -> bool:
            nonlocal probe_after
            if marker.encode() in api("pane", "read", pane, raw=True):
                return True
            if time.monotonic() >= probe_after:
                os.write(client, command)
                probe_after = time.monotonic() + 0.12
            return False

        wait(f"pane {pane} receives {marker} from its client", probe)

    def git(checkout: Path, *args: str) -> bytes:
        """Run Git with an isolated config and no network in the fixture repo."""
        return subprocess.check_output(["git", *args], env=env, cwd=checkout, timeout=3)

    @contextmanager
    def start_consult(pane, action, direction):
        helper = subprocess.Popen(
            [str(termnav), "navigate", "--herdr-client", action, direction],
            env={
                **env,
                "HERDR_ACTIVE_PANE_ID": pane,
                "HERDR_SOCKET_PATH": str(root / "config/herdr/sessions/test/herdr.sock"),
            },
            cwd=root,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            yield helper
        finally:
            if helper.poll() is None:
                helper.kill()
            helper.communicate(timeout=2)

    def consult(pane, action, direction, expected):
        with start_consult(pane, action, direction) as helper:
            output = helper.communicate(timeout=2)
            assert helper.returncode == expected, (
                helper.returncode,
                output,
                api("pane", "process-info", "--pane", pane),
                list((root / "state").rglob("*")),
            )

    def verify_file_opens(right: str, third: str) -> None:
        """Prove exact pane/tab routing while other Neovims are available."""
        # A newer registration on another tab would win a global fallback.
        api("pane", "run", "w1:p2", str(launch), raw=True)

        def editor_running(pane):
            processes = api("pane", "process-info", "--pane", pane)["process_info"].get(
                "foreground_processes", []
            )
            return any(process["name"] == "nvim" for process in processes)

        wait("second real Neovim is in a different tab", lambda: editor_running("w1:p2"))

        def check_open(pane, name, expected_editor=None, *, mode="file", pane_override=None):
            target = root / name
            target.touch()
            marker = root / "route-status"
            marker.unlink(missing_ok=True)
            if mode == "launcher":
                argv = shlex.join([str(launcher), str(target)])
            else:
                argv = shlex.join([str(termnav), "nvim", "open", mode, str(target)])
            if pane_override is not None:
                argv = f"HERDR_PANE_ID={shlex.quote(pane_override)} {argv}"
            api("pane", "run", pane, f'{argv}; printf "%s\\n" "$?" > {marker}', raw=True)
            wait(
                f"opener ran for {name}",
                lambda: bool(marker.read_text(encoding="utf-8")),
            )
            actual = marker.read_text(encoding="utf-8")
            expected_status = "0\n" if expected_editor else "1\n"
            assert actual == expected_status, (name, expected_status, actual)
            if expected_editor:
                wait(
                    "file reaches the editor on the caller's own Herdr tab",
                    lambda: (
                        f"{expected_editor}\t{target}" in file_trace.read_text(encoding="utf-8")
                    ),
                )
            if file_trace.is_file():
                matching = [
                    row
                    for row in file_trace.read_text(encoding="utf-8").splitlines()
                    if row.endswith(f"\t{target}")
                ]
                assert matching == ([f"{expected_editor}\t{target}"] if expected_editor else [])

        check_open(right, "right split:diagnostic", "w1:p1")
        check_open(right, "right split:cli", "w1:p1", mode="launcher")
        check_open(third, "tab without an editor")
        check_open(third, "wrong caller claim", pane_override=right)
        sibling = api("pane", "split", right, "--direction", "down", "--no-focus")["pane"]
        api("pane", "run", sibling["pane_id"], str(launch), raw=True)
        wait("second editor on the caller's tab", lambda: editor_running(sibling["pane_id"]))
        check_open(right, "ambiguous same-tab editors")

        target, result = root / "current editor", root / "direct-status"
        target.touch()
        argv = (str(termnav), "nvim", "open", "file", str(target))
        args = ", ".join(map(json.dumps, argv))
        command = (
            f"lua vim.fn.jobstart({{{args}}}, {{on_exit = function(_, code) "
            f"vim.fn.writefile({{tostring(code)}}, {json.dumps(str(result))}) end}})"
        )
        api("pane", "send-keys", "w1:p1", "escape", ":", raw=True)
        api("pane", "send-text", "w1:p1", command, raw=True)
        api("pane", "send-keys", "w1:p1", "enter", raw=True)
        wait(
            "current editor opener acknowledged",
            lambda: bool(result.read_text(encoding="utf-8")),
        )
        assert result.read_text(encoding="utf-8") == "0\n"
        wait(
            "current editor wins when its tab contains more than one editor",
            lambda: f"w1:p1\t{target}" in file_trace.read_text(encoding="utf-8"),
        )

    def start_server(session: str) -> None:
        """Own the server process so failure cannot leave a detached daemon."""
        servers[session] = subprocess.Popen(
            [str(herdr), "--session", session, "server"],
            env=env,
            cwd=root,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        wait(
            f"isolated server socket for {session}",
            (root / "config/herdr/sessions" / session / "herdr.sock").is_socket,
        )

    subprocess.run(command + ["config", "check"], env=env, cwd=root, timeout=2, check=True)
    try:
        start_server("test")
        api("workspace", "create", "--label", "Fixture", "--focus", "--cwd", str(root))
        api("tab", "rename", "w1:t1", "Pane-test")
        api("tab", "create", "--label", "Other-tab", "--no-focus", "--workspace", "w1")
        api("pane", "run", "w1:p2", "printf TN-OTHER-TAB", raw=True)
        first = attach()
        wait("first client rendered", lambda: b"Pane-test" in clients[first][1])
        status = b"[ " + host + b":test ]"
        wait(
            "Herdr tab bar shows the attached host and named session",
            lambda: status in rendered_text(first),
        )

        # Keep the desktop tab bar on this narrow client rather than switching
        # to the separate mobile header, so the label competes with real tabs.
        compact = attach(columns=48)
        try:
            wait(
                "narrow terminal still renders the selected tab",
                lambda: b"Pane-test" in rendered_text(compact),
            )
            assert status not in rendered_text(compact), "status should yield to tabs at 48 columns"
            print("PASS narrow Herdr client leaves room for tabs instead of status", flush=True)
        finally:
            detach(compact)

        start_server("status-other")
        other = attach("status-other")
        try:
            expected = b"[ " + host + b":status-other ]"
            wait(
                "another named session shows its own label",
                lambda: expected in rendered_text(other),
            )
            assert status not in rendered_text(other)
        finally:
            detach(other)
        os.write(first, b"\x02")
        wait("prefix mode entered", lambda: b" PREFIX " in clients[first][1])
        os.write(first, b"%")
        wait("prefix percent splits right", lambda: split_from("w1:p1", "right"))
        right = focused()
        # Reattach at the server's selected pane so the second assertion
        # does not depend on when the first response repaints the client.
        detach(first)
        first = attach()
        wait(
            "first client reattached to the split layout", lambda: b"Pane-test" in clients[first][1]
        )
        # Also exercise enhanced reporting of shifted punctuation, with the
        # unshifted apostrophe and the shifted quote in the same key event.
        os.write(first, b"\x02\x1b[39:34;2u")
        wait("prefix quote splits down", lambda: split_from(right, "down"))
        api("pane", "close", focused())
        assert focused() == right
        detach(first)
        first = attach()
        wait(
            "first client reattached to the navigation layout",
            lambda: b"Pane-test" in clients[first][1],
        )
        os.write(first, b"printf 'TN-BACK%s\\n' SPACEx\x7f\r")
        wait(
            "Backspace edits the shell instead of moving focus",
            lambda: b"TN-BACKSPACE" in api("pane", "read", right, raw=True) and focused() == right,
        )
        os.write(first, b"\x1b[104;5u")
        wait("shell Ctrl+H uses exact Herdr pane", lambda: focused() == "w1:p1")
        api("pane", "run", "w1:p1", str(launch), raw=True)
        wait("Neovim starts inside the left split", lambda: vim_win() == "1")
        second = attach()
        wait("second client rendered", lambda: b"Pane-test" in clients[second][1])
        os.write(second, b"\x022")
        wait(
            "second client independently views another tab",
            lambda: b"TN-OTHER-TAB" in clients[second][1],
        )
        os.write(first, b"\x1b[108;5u")
        wait("Ctrl+L moves inside Neovim first", lambda: vim_win() == "2")
        os.write(first, b"\x1b[108;5u")
        wait("Ctrl+L at editor edge focuses Herdr shell", lambda: focused() == right)
        os.write(second, b"printf TN-SECOND-CLIENT-STAYED\r")
        wait(
            "another client's input remains on its own tab",
            lambda: b"TN-SECOND-CLIENT-STAYED" in api("pane", "read", "w1:p2", raw=True),
        )
        if smoke:
            created = api(
                "tab", "create", "--label", "Third-tab", "--no-focus", "--workspace", "w1"
            )
            verify_file_opens(right, created["root_pane"]["pane_id"])
            return
        api("pane", "run", right, f"cd -- {shlex.quote(str(popup_cwd))}", raw=True)
        wait(
            "scratch source pane has a different CWD from the other client",
            lambda: api("pane", "get", right)["pane"]["foreground_cwd"] == str(popup_cwd),
        )
        before_popup = layout()
        width, height = before_popup["area"]["width"], before_popup["area"]["height"]
        os.write(first, b"\x02g")
        wait(
            "prefix g opens a scratch login shell", lambda: len(popup_measurement(shell_popup)) == 2
        )
        # Herdr sizes against the full pane area and reserves two rows for the
        # border and three columns for border and scrollbar around the popup PTY.
        assert popup_measurement(shell_popup) == [
            str(popup_cwd),
            f"{height * 75 // 100 - 2} {width * 80 // 100 - 3}",
        ]
        print("PASS scratch popup uses source CWD and 80% by 75% geometry", flush=True)
        assert layout() == before_popup
        os.write(second, b"printf 'TN-OTHER-%s\\n' DURING-POPUP\r")
        wait(
            "a popup on the first tab does not capture another tab's input",
            lambda: b"TN-OTHER-DURING-POPUP" in api("pane", "read", "w1:p2", raw=True),
        )
        os.write(first, b"exit\r")
        wait_for_pane_input(first, right, "TN-AFTER-SCRATCH")
        assert layout() == before_popup
        clients[first][1].clear()
        os.write(first, b"\x02\x1b[103:71;2u")
        wait(
            "prefix G shows actionable feedback when lazygit is missing",
            lambda: b"lazygit is not installed" in rendered_text(first),
        )
        os.write(first, b"\r")
        wait_for_pane_input(first, right, "TN-AFTER-MISSING")
        assert layout() == before_popup
        lazygit = fixture_bin / "lazygit"
        lazygit.write_text(
            "#!/bin/sh\n" + record_popup(lazygit_popup) + "IFS= read -r _\n",
            encoding="utf-8",
        )
        lazygit.chmod(0o700)
        os.write(first, b"\x02G")
        wait("prefix G launches lazygit", lambda: len(popup_measurement(lazygit_popup)) == 2)
        assert popup_measurement(lazygit_popup) == [
            str(popup_cwd),
            f"{height * 90 // 100 - 2} {width * 90 // 100 - 3}",
        ]
        print("PASS lazygit popup uses source CWD and 90% by 90% geometry", flush=True)
        os.write(first, b"\r")
        wait_for_pane_input(first, right, "TN-AFTER-LAZYGIT")
        assert layout() == before_popup
        clients[first][1].clear()
        os.write(first, b"\x02\x1b[103;3u")
        wait(
            "prefix Alt+g still reaches native New Worktree",
            lambda: b"Git work tree" in rendered_text(first),
        )
        os.write(first, b"\x1b[104;5u")
        wait("Ctrl+H returns from the Herdr shell into Neovim", lambda: focused() == "w1:p1")
        consult("w1:p1", "tab-select", "next", 3)
        consult("w1:p2", "tab-select", "next", 3)
        consult("w1:pe", "tab-select", "next", 1)
        print("PASS single-tab Neovim and shell decline; missing pane does not", flush=True)
        os.write(first, b":tabnew\r")
        wait(
            "Neovim opens a second application tab",
            lambda: tab_trace.read_text(encoding="utf-8").splitlines()[-1] == "2",
        )
        consult("w1:p1", "tab-select", "next", 0)
        wait(
            "exact editor wraps to its first tab without changing Herdr focus",
            lambda: tab_trace.read_text(encoding="utf-8").splitlines()[-1] == "1",
        )
        before_cancel = tab_trace.read_text(encoding="utf-8")
        cancel_arm.touch()
        with start_consult("w1:p1", "tab-select", "next") as helper:
            deadline = time.monotonic() + 0.08
            while not cancel_entered.is_file() and time.monotonic() < deadline:
                time.sleep(0.001)
            assert cancel_entered.is_file() and helper.poll() is None
            helper.kill()
            assert helper.wait(timeout=1) == -signal.SIGKILL
            cancel_release.touch()
        wait("editor completed the canceled callback", cancel_status.is_file)
        assert cancel_status.read_text(encoding="utf-8") == "true\n1\n"
        assert tab_trace.read_text(encoding="utf-8") == before_cancel
        print("PASS disconnected helper cannot commit an editor tab operation", flush=True)
        before = tab_trace.read_text(encoding="utf-8")
        os.write(
            first,
            (
                f":lua vim.fn.writefile({{'active'}}, {json.dumps(str(blocked))}); "
                "os.execute('sleep 0.6'); "
                f"vim.fn.writefile({{'ready'}}, {json.dumps(str(resumed))})\r"
            ).encode(),
        )
        wait("editor has entered a command that blocks its RPC loop", blocked.is_file)
        consult("w1:p1", "tab-select", "next", 1)
        wait("busy editor resumes", resumed.is_file)
        consult("w1:p1", "tab-select", "next", 0)
        assert tab_trace.read_text(encoding="utf-8") == before + "2\n"
        print("PASS expired editor requests cannot mutate tabs after a timeout", flush=True)
        consult("w1:p1", "tab-select", "next", 0)
        consult("w1:p1", "tab-select", "previous", 0)
        consult("w1:p1", "tab-move", "left", 0)
        consult("w1:p1", "tab-move", "right", 0)
        assert focused() == "w1:p1"
        created = api("tab", "create", "--label", "Third-tab", "--no-focus", "--workspace", "w1")
        third = created["root_pane"]["pane_id"]
        wait("third tab rendered", lambda: b"Third-tab" in clients[first][1])
        editor_tabs = tab_trace.read_text(encoding="utf-8")
        # With Neovim still open on two application tabs, stock Herdr takes
        # the forwarded chords itself. They must not change the editor tab.
        for key, pane, marker in (
            (b"\x1b[9;5u", "w1:p2", "TN-CTRL-TAB"),
            (b"\x1b[9;5u", third, "TN-CTRL-TAB-AGAIN"),
            (b"\x1b[9;6u", "w1:p2", "TN-CTRL-SHIFT-TAB"),
            (b"\x02n", third, "TN-PREFIX-NEXT"),
            (b"\x02p", "w1:p2", "TN-PREFIX-PREV"),
        ):
            os.write(first, key)
            wait_for_pane_input(first, pane, marker)
        os.write(first, b"\x02p")
        wait(
            "prefix p returns to the editor's Herdr tab",
            lambda: api("tab", "get", "w1:t1")["tab"]["focused"],
        )
        assert tab_trace.read_text(encoding="utf-8") == editor_tabs

        # Three tabs distinguish wrapping in either direction from a swap.
        # Each fresh attachment has the server's current tab and ordering,
        # independent of when a previous key repainted the old client.
        initial_order = ["Pane-test", "Other-tab", "Third-tab"]
        wrapped_order = ["Other-tab", "Third-tab", "Pane-test"]
        for key, label, expected in (
            (b"\x1b{", "Alt+Shift+[ wraps left", wrapped_order),
            (b"\x1b}", "Alt+Shift+] wraps right", initial_order),
            (b"\x02\x1b[91:123;2u", "prefix opening brace wraps left", wrapped_order),
            (b"\x02\x1b[93:125;2u", "prefix closing brace wraps right", initial_order),
        ):
            detach(first)
            first = attach()
            wait(
                "client reloads the layout before the next reorder",
                lambda client=first: b"Pane-test" in clients[client][1],
            )
            os.write(first, key)
            wait(label, lambda expected=expected: tab_labels() == expected)
        os.write(first, b"\x02,")
        wait("prefix comma opens tab rename", lambda: b"rename tab" in clients[first][1])
        os.write(first, b"\x15Renamed\r")
        wait(
            "tab rename affects the selected tab only",
            lambda: tab_labels() == ["Renamed", "Other-tab", "Third-tab"],
        )
        checkout = root / "checkout"
        checkout.mkdir()
        linked = root / "linked-checkout"
        git(checkout, "init", "-q", "-b", "main")
        git(
            checkout,
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        )
        git(checkout, "worktree", "add", "-qb", "fixture-branch", str(linked))
        worktrees = git(checkout, "worktree", "list", "--porcelain")
        branches = git(checkout, "show-ref", "--heads")
        project = api("workspace", "create", "--cwd", str(checkout), "--no-focus")
        project_pane = project["root_pane"]["pane_id"]
        # Only report state on fixture shells. Cycling should navigate to
        # already running panes, not launch an agent or make a model request.
        for pane, agent, state in (
            (right, "Codex", "working"),
            (third, "Claude", "idle"),
            (project_pane, "Gemini", "blocked"),
        ):
            api(
                "pane",
                "report-agent",
                pane,
                "--source",
                "fixture",
                "--agent",
                agent,
                "--state",
                state,
                raw=True,
            )
        clients[first][1].clear()
        os.write(first, b"\x02\x01")
        wait("prefix Ctrl+A opens Go To", lambda: b"Go to" in rendered_text(first))
        os.write(first, b"\x1b")
        clients[first][1].clear()
        os.write(first, b"\x023")
        wait_for_pane_input(first, third, "TN-AGENT-START")
        for key, pane, marker in (
            (b"\x1b[1;2C", project_pane, "TN-AGENT-WORKSPACE"),
            (b"\x1b[1;2C", right, "TN-AGENT-NEXTWRAP"),
            (b"\x1b[1;2C", third, "TN-AGENT-NEXTAB"),
            (b"\x1b[1;2D", right, "TN-AGENT-PREVIOUS"),
            (b"\x1b[1;2D", project_pane, "TN-AGENT-PREVWRAP"),
        ):
            os.write(first, b"\x02" + key)
            wait_for_pane_input(first, pane, marker)

        clients[first][1].clear()
        os.write(first, b"\x02\x1b[111;3u")
        wait(
            "prefix Alt+O offers the existing checkout",
            lambda: b"fixture-branch" in rendered_text(first),
        )
        os.write(first, b"\x1b")
        wait_for_pane_input(first, project_pane, "TN-WORKTREE-CANCEL")
        assert git(checkout, "worktree", "list", "--porcelain") == worktrees
        clients[first][1].clear()
        os.write(first, b"\x02\x1b[111;3u")
        wait("existing checkout chooser reopens", lambda: b"fixture-branch" in rendered_text(first))
        os.write(first, b"/fixture-branch\r")

        def worktree_pane() -> str:
            workspace = next(
                row
                for row in api("workspace", "list")["workspaces"]
                if row.get("worktree", {}).get("checkout_path") == str(linked)
            )
            [pane] = api("pane", "list", "--workspace", workspace["workspace_id"])["panes"]
            return pane["pane_id"] if pane.get("foreground_cwd") == str(linked) else ""

        wait("open worktree starts a pane in the exact linked checkout", worktree_pane)
        wait_for_pane_input(first, worktree_pane(), "TN-WORKTREE-OPEN")
        assert git(checkout, "worktree", "list", "--porcelain") == worktrees
        assert git(checkout, "show-ref", "--heads") == branches
        wait_for_pane_input(second, "w1:p2", "TN-SECOND-INDEPENDENT")
        os.write(second, b"\x02d")
        expect_detached(second)
        assert tab_labels() == ["Renamed", "Other-tab", "Third-tab"]
        print("PASS prefix d detaches a client and preserves all live tabs", flush=True)

        verify_file_opens(right, third)
    finally:
        for descriptor in list(clients):
            detach(descriptor)
        for session, server in reversed(servers.items()):
            try:
                subprocess.run(
                    [str(herdr), "--session", session, "server", "stop"],
                    env=env,
                    cwd=root,
                    timeout=2,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                )
                server.wait(timeout=3)
            except subprocess.TimeoutExpired:
                if server.poll() is None:
                    os.killpg(server.pid, signal.SIGKILL)
                server.wait(timeout=3)


if __name__ == "__main__":
    args = sys.argv[1:]
    smoke = args[:1] == ["--smoke"]
    if smoke:
        args = args[1:]
    with tempfile.TemporaryDirectory(prefix="tn-herdr-", dir="/tmp") as temporary:
        verify(*(Path(arg).resolve() for arg in args), Path(temporary), smoke=smoke)
