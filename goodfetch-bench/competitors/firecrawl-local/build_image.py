"""Idempotent container-only builder for unmodified `firecrawl-local` v0.1.1.

Standalone zero-DB Rust binary (`apps/local`, AGPL-3.0; spec #4667, ticket #4672).

Builds `localhost/goodfetch-firecrawl-local:0.1.1` strictly inside the container
runtime when not yet cached locally, keeping ZERO entries in workspace Cargo.lock.
"""

from __future__ import annotations

import re
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

_DIR = Path(__file__).resolve().parent
with (_DIR / "competitor.toml").open("rb") as _manifest:
    _CONTAINER = tomllib.load(_manifest)["container"]
IMAGE_TAG: str = _CONTAINER["image"]
IMAGE_DIGEST: str = _CONTAINER["image_digest"]


def require_pinned_image(raw: str, returncode: int) -> str:
    """Require the full image configuration ID in Docker or Podman notation."""
    if returncode:
        raise RuntimeError(f"could not inspect image {IMAGE_TAG}")
    hex_id = raw.strip().removeprefix("sha256:")
    if not re.fullmatch(r"[a-f0-9]{64}", hex_id) or hex_id == "0" * 64:
        raise RuntimeError(f"invalid image ID for {IMAGE_TAG}")
    if f"sha256:{hex_id}" != IMAGE_DIGEST:
        raise RuntimeError(f"image {IMAGE_TAG} does not match pinned {IMAGE_DIGEST}")
    return IMAGE_DIGEST


def verified_image_digest(runtime: str) -> str:
    """Verify cached and freshly built images before use."""
    proc = subprocess.run(
        [runtime, "image", "inspect", IMAGE_TAG, "--format", "{{.Id}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    return require_pinned_image(proc.stdout, proc.returncode)


def main() -> int:
    """Ensure the isolated `firecrawl-local` OCI image is available locally."""
    runtime = shutil.which("podman") or shutil.which("docker")
    if runtime is None:
        sys.stderr.write("error: neither `podman` nor `docker` found on PATH\n")
        return 1

    exists = subprocess.run(
        [runtime, "image", "inspect", IMAGE_TAG],
        capture_output=True,
        text=True,
        check=False,
    )
    if exists.returncode != 0:
        containerfile = _DIR / "Containerfile"
        proc = subprocess.run(
            [runtime, "build", "-t", IMAGE_TAG, "-f", str(containerfile), str(_DIR)],
            check=False,
        )
        if proc.returncode:
            return int(proc.returncode)
    try:
        verified_image_digest(runtime)
    except RuntimeError as err:
        sys.stderr.write(f"error: {err}\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
