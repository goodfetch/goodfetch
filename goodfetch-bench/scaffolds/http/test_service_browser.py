"""Container browser process selection and sandbox evidence."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

import service_browser as browser


def test_firecrawl_selects_browser_parent_and_observes_no_sandbox() -> None:
    """Child processes sharing argv[0] must not prove browser reuse."""
    argv = [b"/path/to/chrome-headless-shell"]
    processes = {
        1: (0, [b"node"]),
        2: (1, [*argv, b"--no-sandbox"]),
        3: (2, argv),
        4: (3, argv),
    }
    pid, sandbox = browser.select_browser(processes, "playwright-service")
    assert pid == 2
    assert sandbox == {"state": "disabled"}
    processes[2] = (1, argv)
    assert browser.select_browser(processes, "playwright-service")[1] == {
        "state": "unknown"
    }


def test_lightpanda_tracks_the_engine_and_excludes_the_container_init() -> None:
    """Lightpanda is a different engine and has no Chromium renderer sandbox."""
    processes = {1: (0, [b"/usr/bin/tini"]), 2: (1, [b"lightpanda", b"serve"])}
    pid, sandbox = browser.select_browser(processes, "lightpanda")
    assert pid == 2
    assert sandbox["state"] == "incompatible"
    processes[3] = (1, [b"lightpanda", b"serve"])
    with pytest.raises(RuntimeError, match="browser"):
        browser.select_browser(processes, "lightpanda")
    with pytest.raises(RuntimeError, match="browser"):
        browser.select_browser({}, "lightpanda")
