"""Verify the Firecrawl Local build and the adapter require the same image ID."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build_image


def test_docker_and_podman_must_report_the_pinned_full_image_id() -> None:
    """A tag alone or a nonzero exit code is insufficient provenance."""
    digest = build_image.IMAGE_DIGEST
    for raw in [digest, digest.removeprefix("sha256:") + "\n"]:
        assert build_image.require_pinned_image(raw, 0) == digest
    with pytest.raises(RuntimeError, match="inspect"):
        build_image.require_pinned_image(digest, 1)


@pytest.mark.parametrize(
    "raw", ["", "sha256:any", "sha256:" + "0" * 64, "f" * 64, "G" * 64]
)
def test_wrong_or_placeholder_image_id_stops_the_build(raw: str) -> None:
    """Never allow a cached but unverified tag to enter a trial."""
    with pytest.raises(RuntimeError, match="image"):
        build_image.require_pinned_image(raw, 0)
