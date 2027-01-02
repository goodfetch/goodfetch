"""Use the shared test environment from the standalone crawler environments."""

from __future__ import annotations

import json
import os
import subprocess
import sys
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


def check_chrome(
    name: str,
    environ: Mapping[str, str],
    module: Path,
    *,
    reject: str = "",
    invalid_pe: bytes | None = None,
) -> dict[str, str] | None:
    """Run all cache lookups in one interpreter whose subprocesses inherit TestEnv."""
    worker = Path(__file__).with_name("_chrome_probe.py")
    with adapter_env(name, environ) as (folder, env):
        env.update(TEMP=str(folder), TMP=str(folder), TMPDIR=str(folder))
        (Path(env["HOME"]) / "probe-home").touch()
        (folder / "probe-folder").touch()
        child = subprocess.run(
            [sys.executable, worker, module, reject],
            input=invalid_pe or b"",
            cwd=folder,
            env=env,
            stdout=subprocess.PIPE,
            timeout=30,
            check=True,
        )
        result: dict[str, str] | None = json.loads(child.stdout)
        assert (result is None) == (invalid_pe is not None)
        return result
