"""Drive the actual Herdr and Neovim bindings on isolated local terminals."""

import fcntl
import json
import os
import pty
import select
import shlex
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path


def verify(herdr: Path, nvim: Path, termnav: Path, root: Path) -> None:
    """Check native split geometry and scoped navigation with two clients."""
    repo = Path(__file__).resolve().parents[2]
    env = {
        "PATH": f"{termnav.parent}:/usr/bin:/bin",
        "TERM": "xterm-256color",
        "SHELL": "/bin/bash",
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
    config.write_text(
        "onboarding = false\n[update]\nmanifest_check = false\n"
        + (repo / "examples/herdr.toml").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    trace = root / "editor.trace"
    vimrc = root / "init.lua"
    vimrc.write_text(
        f"local nav = dofile({json.dumps(str(repo / 'lib/termnav/nvim/navigation.lua'))}).new()\n"
        'nav.setup()\nvim.cmd("rightbelow vsplit")\nvim.cmd("wincmd h")\n'
        f"local trace = {json.dumps(str(trace))}\n"
        'vim.api.nvim_create_autocmd({"WinEnter", "VimEnter"}, {callback=function() '
        'vim.fn.writefile({tostring(vim.fn.winnr())}, trace, "a") end})\n',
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
    command = [str(herdr), "--session", "test"]
    clients: dict[int, tuple[int, bytearray]] = {}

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

    def attach():
        pid, descriptor = pty.fork()
        if pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 120, 0, 0))
            os.chdir(root)
            os.execve(herdr, command, env)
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
        return [tab["label"] for tab in api("tab", "list")["tabs"]]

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

    subprocess.run(command + ["config", "check"], env=env, cwd=root, timeout=2, check=True)
    server = subprocess.Popen(
        command + ["server"],
        env=env,
        cwd=root,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    try:
        wait(
            "isolated server socket",
            lambda: (root / "config/herdr/sessions/test/herdr.sock").is_socket(),
        )
        api("workspace", "create", "--label", "Fixture", "--focus", "--cwd", str(root))
        api("tab", "rename", "w1:t1", "Pane-test")
        api("tab", "create", "--label", "Other-tab", "--no-focus", "--workspace", "w1")
        api("pane", "run", "w1:p2", "printf TN-OTHER-TAB", raw=True)
        first = attach()
        wait("first client rendered", lambda: b"Pane-test" in clients[first][1])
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
        os.write(first, b"\x1b[104;5u")
        wait("Ctrl+H returns from the Herdr shell into Neovim", lambda: focused() == "w1:p1")
        # Reordering a tab is native when the user presses the Herdr prefix.
        # Three tabs distinguish wrapping in either direction from a swap.
        api("tab", "create", "--label", "Third-tab", "--no-focus", "--workspace", "w1")
        wait("third tab rendered", lambda: b"Third-tab" in clients[first][1])
        os.write(first, b"\x02\x1b[91:123;2u")
        wait(
            "Herdr prefix brace reorders and wraps the first tab",
            lambda: tab_labels() == ["Other-tab", "Third-tab", "Pane-test"],
        )
        # Start another key check from a newly loaded ordering, independent
        # of how quickly the first client's asynchronous response paints.
        detach(first)
        first = attach()
        wait("client reloads the reordered tabs", lambda: b"Pane-test" in clients[first][1])
        os.write(first, b"\x02\x1b[93:125;2u")
        wait(
            "opposite prefix brace wraps back to the front",
            lambda: tab_labels() == ["Pane-test", "Other-tab", "Third-tab"],
        )
        os.write(first, b"\x02,")
        wait("prefix comma opens tab rename", lambda: b"rename tab" in clients[first][1])
        os.write(first, b"\x15Renamed\r")
        wait(
            "tab rename affects the selected tab only",
            lambda: tab_labels() == ["Renamed", "Other-tab", "Third-tab"],
        )
        os.write(first, b"\x02\x01")
        wait("prefix Ctrl+A opens Go To", lambda: b" Go to " in clients[first][1])
        os.write(second, b"\x02d")
        expect_detached(second)
        assert tab_labels() == ["Renamed", "Other-tab", "Third-tab"]
        print("PASS prefix d detaches a client and preserves all live tabs", flush=True)
    finally:
        for descriptor in list(clients):
            detach(descriptor)
        try:
            subprocess.run(
                command + ["server", "stop"],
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
    with tempfile.TemporaryDirectory(prefix="tn-herdr-", dir="/tmp") as temporary:
        verify(*(Path(arg).resolve() for arg in sys.argv[1:]), Path(temporary))
