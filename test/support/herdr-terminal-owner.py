"""Verify the managed Herdr owner's scope and clean exit on real PTYs."""

from __future__ import annotations

import errno
import os
import pty
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def launch(
    command: list[str], env: dict[str, str], termination: signal.Signals | None = None
) -> bytes:
    """Capture a private child PTY with a bounded failure path."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execve(command[0], command, env)
    output = bytearray()
    deadline = time.monotonic() + 4
    signaled = False
    try:
        while time.monotonic() < deadline:
            if select.select([fd], [], [], 0.02)[0]:
                try:
                    output.extend(os.read(fd, 8192))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
            if termination and not signaled and b"ready" in output:
                os.kill(pid, termination)
                signaled = True
            child, status = os.waitpid(pid, os.WNOHANG)
            if child:
                pid = 0
                while select.select([fd], [], [], 0)[0]:
                    try:
                        chunk = os.read(fd, 8192)
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
                    if not chunk:
                        break
                    output.extend(chunk)
                assert os.waitstatus_to_exitcode(status) == 23, output
                return bytes(output)
        raise AssertionError(f"managed launcher did not exit: {output!r}")
    finally:
        os.close(fd)
        if pid:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)


def verify(launcher: str, home: Path, core: bool = False) -> None:
    """Preserve the underlying attach and mark only the managed configuration."""
    bash = shutil.which("bash")
    assert bash
    marker = b"TERMNAV_HC_TABS" if core else b"TERMNAV_HERDR_TABS"
    start = b"\x1b]1337;SetUserVar=" + marker + b"=dHJ1ZQ==\x07"
    end = b"\x1b]1337;SetUserVar=" + marker + b"=\x07"
    mode = ["--hc"] if core else []
    command = [
        bash,
        launcher,
        *mode,
        "/bin/sh",
        "-c",
        'printf "child=%s" "$1"; exit 23',
        "herdr",
        "two words",
    ]
    config = home / "xdg" / ("hc-tui" if core else "herdr") / "config.toml"
    config.parent.mkdir(parents=True)
    capability = "hc" if core else "herdr"
    config.write_text(f"# termnav-{capability}-native-tabs-v1\n[keys]\n", encoding="utf-8")
    env = {
        "PATH": f"{Path(bash).parent}:/usr/bin:/bin",
        "TERM": "xterm-256color",
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "xdg"),
    }
    output = launch(command, env)
    assert output == start + b"child=two words" + end, output
    if sys.platform == "linux":
        # Debian slim omits ps and BusyBox ps cannot query tty groups.
        tools = home / "no-procps"
        tools.mkdir()
        for name in ("base64", "grep", "tr"):
            program = shutil.which(name)
            assert program, name
            (tools / name).symlink_to(program)
        output = launch(command, env | {"PATH": str(tools)})
        assert output == start + b"child=two words" + end, output
    # Directed signals reach only the launcher PID. Model the real Herdr
    # client's terminal restoration and assert it finishes before the clear.
    for termination in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal_child = [
            bash,
            launcher,
            *mode,
            sys.executable,
            "-c",
            "import signal, sys; "
            "signal.signal(int(sys.argv[1]), "
            'lambda *_: (print("restored", end=""), sys.exit(23))); '
            'print("ready", end="", flush=True); signal.pause()',
            str(int(termination)),
        ]
        assert launch(signal_child, env, termination) == start + b"readyrestored" + end
    # Job control keeps the background process's stdin on the PTY, so
    # isatty alone cannot establish that its keys belong to this job.
    background = [bash, "-c", 'set -m; "$@" & wait "$!"', "background", *command]
    output = launch(background, env)
    # Some Bash releases also print a job-control exit notification.
    assert b"child=two words" in output and b"SetUserVar=" + marker not in output, output
    for override in (
        {"TMUX": "/ignored"},
        {"TERM": "tmux-256color"},
        {"HERDR_ENV": "1"},
        {"HC_TERMINAL_ID": "t1", "HC_TERMINAL_SOCKET": "/ignored"},
    ):
        assert launch(command, env | override) == b"child=two words", override
    assert (
        launch(command, env | {"HERDR_CONFIG_PATH": str(home / "unmanaged")}) == b"child=two words"
    )
    piped = subprocess.run(command, env=env, capture_output=True, timeout=4, check=False)
    assert piped.returncode == 23 and piped.stdout == b"child=two words", piped
    config.write_text("# unrelated configuration\n", encoding="utf-8")
    assert launch(command, env) == b"child=two words"


with tempfile.TemporaryDirectory(prefix="termnav-herdr-owner-") as temporary:
    verify(sys.argv[1], Path(temporary) / "herdr")
    verify(sys.argv[1], Path(temporary) / "hc", core=True)
