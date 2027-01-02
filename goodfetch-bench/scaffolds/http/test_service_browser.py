"""Container browser process selection and sandbox evidence."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

import service_browser as browser


@pytest.mark.parametrize(
    ("flags", "expected"),
    [
        pytest.param([b"--no-sandbox"], "disabled", id="explicitly-disabled"),
        pytest.param([], "unknown", id="no-flag"),
    ],
)
def test_firecrawl_reports_sandbox_evidence_from_the_browser_parent(
    flags: list[bytes], expected: str
) -> None:
    """Child processes sharing argv[0] must not prove browser reuse."""
    argv = [b"/path/to/chrome-headless-shell"]
    processes = {
        1: (0, [b"node"]),
        2: (1, [*argv, *flags]),
        3: (2, argv),
        4: (3, argv),
    }
    pid, sandbox = browser.select_browser(processes, "playwright-service")
    assert pid == 2
    assert sandbox == {"state": expected}


def test_lightpanda_tracks_the_engine_and_excludes_the_container_init() -> None:
    """Lightpanda is a different engine and has no Chromium renderer sandbox."""
    processes = {1: (0, [b"/usr/bin/tini"]), 2: (1, [b"lightpanda", b"serve"])}
    pid, sandbox = browser.select_browser(processes, "lightpanda")
    assert pid == 2
    assert sandbox["state"] == "incompatible"


@pytest.mark.parametrize(
    "processes",
    [
        pytest.param({}, id="missing"),
        pytest.param(
            {
                1: (0, [b"/usr/bin/tini"]),
                2: (1, [b"lightpanda", b"serve"]),
                3: (1, [b"lightpanda", b"serve"]),
            },
            id="multiple",
        ),
    ],
)
def test_lightpanda_rejects_ambiguous_browser_roots(
    processes: dict[int, tuple[int, list[bytes]]],
) -> None:
    """Without a unique root the service cannot attribute a browser lifetime."""
    with pytest.raises(RuntimeError):
        browser.select_browser(processes, "lightpanda")
