"""Exercise a crawler's Chrome resolver inside its private test environment."""

from __future__ import annotations

import json
import os
import stat
import sys
import time
from dataclasses import asdict
from pathlib import Path
from runpy import run_path


def _chrome_command(folder: Path) -> Path:
    # GOODFETCH_TEST_TOOLS is always set on the test runner. Only the TestEnv
    # child can see the markers in its home, working directory and temp folder.
    if os.name == "nt":
        binary = folder / "chrome.cmd"
        binary.write_text(
            "@echo off\n"
            'if not "%~1"=="--version" exit /b 30\n'
            "if defined GOODFETCH_TEST_TOOLS exit /b 31\n"
            'if not exist "%HOME%\\probe-home" exit /b 32\n'
            'if not exist "%USERPROFILE%\\probe-home" exit /b 32\n'
            'if not exist "%TEMP%\\probe-folder" exit /b 33\n'
            "if not exist probe-folder exit /b 34\n"
            "echo probe>>probes\n"
            "echo Google Chrome for Testing 159.0.8154.6\n",
            encoding="ascii",
            newline="\r\n",
        )
    else:
        binary = folder / "chrome"
        binary.write_text(
            "#!/bin/sh\n"
            '[ "$1" = --version ] || exit 30\n'
            '[ -z "${GOODFETCH_TEST_TOOLS+x}" ] || exit 31\n'
            '[ -f "$HOME/probe-home" ] || exit 32\n'
            '[ -f "$TMPDIR/probe-folder" ] || exit 33\n'
            "[ -f probe-folder ] || exit 34\n"
            "echo probe >>probes\n"
            "echo 'Google Chrome for Testing 159.0.8154.6'\n",
            encoding="ascii",
        )
        binary.chmod(binary.stat().st_mode | stat.S_IXUSR)
    return binary


def _check_resolver(module: Path, reject: str) -> None:
    resolve = run_path(str(module))["resolve_canonical_chrome"]
    if invalid_pe := sys.stdin.buffer.read():
        binary = Path.cwd() / "invalid.exe"
        binary.write_bytes(invalid_pe)
        env = {"CHROME_BIN": str(binary)}
        started = time.monotonic()
        try:
            resolve({}, env=env)
        except RuntimeError as error:
            assert isinstance(error.__cause__, OSError), error
        else:
            raise AssertionError("Invalid PE supplied a version")
        elapsed = time.monotonic() - started
        assert elapsed < 1.0, elapsed
        sys.stdout.write(json.dumps(None))
        return

    binary = _chrome_command(Path.cwd())
    env = {"CHROME_BIN": str(binary)}
    full = "Google Chrome for Testing 159.0.8154.6"
    info = resolve({}, env={**env, "GOODFETCH_EXPECTED_CHROME_VERSION": full})
    assert info.executable_path == str(binary)
    assert info.version_string == full
    assert info.numeric_version == "159.0.8154.6"
    if module.name == "runtime.py":
        spec = {"extra": {"expected_chrome_version": "159.0.8154.6"}}
        numeric = resolve(spec, env=env)
        fallback = resolve({}, env={}, fallback_executable_path=str(binary))
        assert fallback == info
    else:
        numeric = resolve(
            {}, env={**env, "GOODFETCH_EXPECTED_CHROME_VERSION": "159.0.8154.6"}
        )
    assert numeric == info
    if reject:
        try:
            resolve({}, env={**env, "GOODFETCH_EXPECTED_CHROME_VERSION": reject})
        except RuntimeError as error:
            # A subprocess failure raises the same type with a chained cause.
            assert error.__cause__ is None, error
        else:
            raise AssertionError(f"Accepted mismatched pin {reject!r}")
    probes = Path("probes").read_text(encoding="ascii").splitlines()
    assert set(probes) == {"probe"}, probes
    if os.name != "nt":
        assert probes == ["probe"], probes
    sys.stdout.write(json.dumps(asdict(info)))


if __name__ == "__main__":
    _check_resolver(Path(sys.argv[1]), sys.argv[2])
