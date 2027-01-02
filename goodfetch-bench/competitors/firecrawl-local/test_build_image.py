"""Verify the Firecrawl Local build and the adapter require the same image ID."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import build_image

_IMAGE_ID = "1274b7cacb4dcafb6cf934e4016fbd3b030dfffc09e091e31492872ef2e0c761"
_PIN = f"sha256:{_IMAGE_ID}"


@pytest.mark.parametrize(
    "raw",
    [pytest.param(_PIN, id="docker"), pytest.param(f"{_IMAGE_ID}\n", id="podman")],
)
def test_docker_and_podman_must_report_the_pinned_full_image_id(raw: str) -> None:
    """Both inspect formats identify the same Firecrawl Local build."""
    assert build_image.require_pinned_image(raw, 0) == _PIN


def test_failed_inspection_rejects_even_the_pinned_image() -> None:
    """An apparent match on stdout cannot override an unsuccessful inspection."""
    with pytest.raises(RuntimeError):
        build_image.require_pinned_image(_PIN, 1)


@pytest.mark.parametrize(
    "raw",
    [
        pytest.param("", id="empty"),
        pytest.param("sha256:any", id="truncated"),
        pytest.param("sha256:" + "0" * 64, id="placeholder"),
        pytest.param("f" * 64, id="other-image"),
        pytest.param("G" * 64, id="not-hex"),
    ],
)
def test_wrong_or_placeholder_image_id_stops_the_build(raw: str) -> None:
    """Never allow a cached but unverified tag to enter a trial."""
    with pytest.raises(RuntimeError):
        build_image.require_pinned_image(raw, 0)
