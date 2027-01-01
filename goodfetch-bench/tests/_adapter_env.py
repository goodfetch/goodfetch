"""Use the shared test environment from the standalone crawler environments."""

from __future__ import annotations

import json
import os
import subprocess
from contextlib import contextmanager
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Generator, Mapping


@contextmanager
def adapter_env(
    name: str, environ: Mapping[str, str]
) -> Generator[tuple[Path, dict[str, str]], None, None]:
    """Keep goodfetch-test-env alive for one adapter process and all its jobs."""
    if not environ.get("GOODFETCH_TEST_TOOLS"):
        raise RuntimeError("Set GOODFETCH_TEST_TOOLS to a manifest with test_env")
    manifest = Path(environ["GOODFETCH_TEST_TOOLS"]).resolve(strict=True)
    tools = json.loads(manifest.read_bytes())
    executable = Path(tools["test_env"]).resolve(strict=True)
    bootstrap = {"GOODFETCH_TEST_TOOLS": str(manifest)}
    if os.name == "nt":
        # Windows needs the system DLLs and a writable root for the test folder.
        for key in ("SystemRoot", "ComSpec", "TEMP", "TMP"):
            if key in environ:
                bootstrap[key] = environ[key]
    with subprocess.Popen(
        [executable, "--test-name", name],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        env=bootstrap,
    ) as tool:
        assert tool.stdout is not None
        try:
            description = json.loads(tool.stdout.readline())
            yield Path(description["folder"]), dict(description["env"])
        finally:
            # Closing stdin asks the tool to check crash dumps and remove the folder.
            try:
                tool.communicate(timeout=10)
            except subprocess.TimeoutExpired:
                tool.kill()
                raise
            if tool.returncode:
                raise subprocess.CalledProcessError(tool.returncode, tool.args)
