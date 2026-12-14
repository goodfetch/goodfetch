"""Idempotent container-only builder for unmodified `firecrawl-local` v0.1.1.

Standalone zero-DB Rust binary (`apps/local`, AGPL-3.0; spec #4667, ticket #4672).

Builds `localhost/goodfetch-firecrawl-local:0.1.1` strictly inside the container
runtime when not yet cached locally, keeping ZERO entries in workspace Cargo.lock.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

IMAGE_TAG = "localhost/goodfetch-firecrawl-local:0.1.1"


def main() -> int:
    """Ensure the isolated `firecrawl-local` OCI image is available locally."""
    runtime = shutil.which("podman") or shutil.which("docker")
    if runtime is None:
        sys.stderr.write("error: neither `podman` nor `docker` found on PATH\n")
        return 1

    exists = subprocess.run(
        [runtime, "image", "exists", IMAGE_TAG],
        capture_output=True,
        text=True,
        check=False,
    )
    if exists.returncode == 0:
        return 0

    comp_dir = Path(__file__).resolve().parent
    containerfile = comp_dir / "Containerfile"
    proc = subprocess.run(
        [runtime, "build", "-t", IMAGE_TAG, "-f", str(containerfile), str(comp_dir)],
        check=False,
    )
    return int(proc.returncode)


if __name__ == "__main__":
    raise SystemExit(main())
