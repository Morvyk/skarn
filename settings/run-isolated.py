#!/usr/bin/env python3
"""Run a check against disposable directories, without access to the desktop's sockets.

Usage: settings/run-isolated.py cargo test -p skarn-settings
For scenarios, set SKARN_E2E=1; the Quickshell fixture is always selected explicitly.
"""
import os
from pathlib import Path
import subprocess
import signal
import sys
import tempfile


def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    project = Path(__file__).resolve().parent.parent
    original_home = Path.home()
    with tempfile.TemporaryDirectory(prefix="skcheck-") as temporary:
        env = os.environ.copy()
        for key in (
            "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SKARN_SOCKET",
            "PIPEWIRE_REMOTE", "DBUS_STARTER_ADDRESS", "DBUS_STARTER_BUS_TYPE",
        ):
            env.pop(key, None)
        for key in (
            "HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
            "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "TMPDIR", "XDG_CONFIG_DIRS",
        ):
            path = Path(temporary, key)
            path.mkdir(mode=0o700)
            env[key] = str(path)
        env["CARGO_HOME"] = os.environ.get("CARGO_HOME", str(original_home / ".cargo"))
        env["RUSTUP_HOME"] = os.environ.get("RUSTUP_HOME", str(original_home / ".rustup"))
        env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={temporary}/no-session"
        env["DBUS_SYSTEM_BUS_ADDRESS"] = f"unix:path={temporary}/no-system"
        env["GSETTINGS_BACKEND"] = "memory"
        env["SKARN_E2E_QS_CONFIG"] = str(project / "e2e/fixtures/qs-fixture")
        def interrupted(signum, _frame):
            raise SystemExit(128 + signum)

        signal.signal(signal.SIGTERM, interrupted)
        signal.signal(signal.SIGINT, interrupted)
        process = subprocess.Popen(sys.argv[1:], cwd=project, env=env, start_new_session=True)
        try:
            return process.wait()
        finally:
            # A cancelled build/test must not outlive its private directories. The process
            # group is ours; never match arbitrary system processes by executable name.
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()


if __name__ == "__main__":
    raise SystemExit(main())
