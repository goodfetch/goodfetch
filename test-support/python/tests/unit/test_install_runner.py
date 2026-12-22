"""Unit tests for the Python install harness output normalization."""

from __future__ import annotations

import os
import sys
from typing import TYPE_CHECKING

from goodfetch_test_support.install import CommandOutput, InstalledEnvironment

if TYPE_CHECKING:
    from pathlib import Path


def test_installed_environment_run_normalizes_crlf_output(tmp_path: Path) -> None:
    """`InstalledEnvironment.run` normalizes Windows CRLF line endings to LF."""
    venv = tmp_path / "venv"
    scripts = venv / ("Scripts" if sys.platform == "win32" else "bin")
    scripts.mkdir(parents=True)
    helper = tmp_path / "emit_crlf.py"
    helper.write_text(
        "import sys\n"
        "sys.stdout.buffer.write(b'1.0.0\\r\\nsecond\\r\\n')\n"
        "sys.stderr.buffer.write(b'warn\\r\\n')\n",
        encoding="utf-8",
    )
    if sys.platform == "win32":
        program_name = "emit.cmd"
        program = scripts / program_name
        program.write_text(
            f'@"{sys.executable}" "{helper}"\n',
            encoding="utf-8",
            newline="\r\n",
        )
    else:
        program_name = "emit"
        program = scripts / program_name
        program.write_text(
            f'#!/bin/sh\nexec "{sys.executable}" "{helper}"\n',
            encoding="utf-8",
        )
        program.chmod(0o755)

    environment = InstalledEnvironment(
        tmp_path,
        CommandOutput(0, "", ""),
        venv,
        dict(os.environ),
        None,
    )

    assert environment.run(program_name) == CommandOutput(
        0,
        "1.0.0\nsecond\n",
        "warn\n",
    )
