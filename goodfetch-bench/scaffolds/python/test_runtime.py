"""Unit tests for the shared Python adapter runtime (`scaffolds/python/runtime.py`)."""

from __future__ import annotations

import asyncio
import io
import json
import os
import stat
import struct
import sys
import tempfile
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest

if TYPE_CHECKING:
    from collections.abc import Awaitable

sys.path.insert(0, str(Path(__file__).resolve().parent))

import runtime as rt


def test_parse_disallow_rules_and_wildcard_matching() -> None:
    """Parse RFC 9309 wildcard rules for matching agents and skip comments."""
    robots = (
        "# Global rules\n"
        "User-agent: *\n"
        "Disallow: /private/\n"
        "Disallow: /sites/*/secret\n"
        "\n"
        "User-agent: OtherBot\n"
        "Disallow: /other-only\n"
        "\n"
        "User-agent: FirecrawlAgent\n"
        "Disallow: /firecrawl-block # inline comment\n"
    )
    default_rules = rt.parse_disallow_rules(robots)
    assert default_rules == ["/private/", "/sites/*/secret"]
    assert rt.is_disallowed("/private/page", default_rules)
    assert rt.is_disallowed("/sites/10/secret", default_rules)
    assert not rt.is_disallowed("/other-only", default_rules)
    assert not rt.is_disallowed("/firecrawl-block", default_rules)
    assert not rt.is_disallowed("/public/page", default_rules)

    fc_rules = rt.parse_disallow_rules(
        robots,
        user_agents=("*", "firecrawl", "firecrawlagent"),
    )
    assert fc_rules == ["/private/", "/sites/*/secret", "/firecrawl-block"]
    assert rt.is_disallowed("/firecrawl-block", fc_rules)


def test_resolve_canonical_chrome_enforces_existence_and_version_parity() -> None:
    """Verify full/numeric CHROME_BIN matching, fallback, and fail-closed errors."""
    with tempfile.TemporaryDirectory(prefix="gf-rt-chrome-") as tmp:
        if sys.platform == "win32":
            fake_bin = Path(tmp) / "chrome.cmd"
            fake_bin.write_text(
                "@echo Google Chrome for Testing 159.0.8154.6\n",
                encoding="utf-8",
                newline="\r\n",
            )
        else:
            fake_bin = Path(tmp) / "chrome"
            fake_bin.write_text(
                '#!/bin/sh\nprintf x >> "$0.probes"\n'
                "echo 'Google Chrome for Testing 159.0.8154.6'\n",
                encoding="utf-8",
            )
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

        info_full = rt.resolve_canonical_chrome(
            {},
            env={
                "CHROME_BIN": str(fake_bin),
                "GOODFETCH_EXPECTED_CHROME_VERSION": (
                    "Google Chrome for Testing 159.0.8154.6"
                ),
            },
        )
        assert info_full.executable_path == str(fake_bin)
        assert info_full.numeric_version == "159.0.8154.6"

        info_num = rt.resolve_canonical_chrome(
            {"extra": {"expected_chrome_version": "159.0.8154.6"}},
            env={"CHROME_BIN": str(fake_bin)},
        )
        assert info_num.version_string == "Google Chrome for Testing 159.0.8154.6"

        info_fallback = rt.resolve_canonical_chrome(
            {},
            env={},
            fallback_executable_path=str(fake_bin),
        )
        assert info_fallback.executable_path == str(fake_bin)

        rt.assert_launched_chrome_parity("159.0.8154.6", info_full, "TestArm")
        with pytest.raises(RuntimeError, match="does not match CHROME_BIN"):
            rt.assert_launched_chrome_parity("158.0.0.1", info_full, "TestArm")

        with pytest.raises(RuntimeError, match="CHROME_BIN version mismatch"):
            rt.resolve_canonical_chrome(
                {},
                env={
                    "CHROME_BIN": str(fake_bin),
                    "GOODFETCH_EXPECTED_CHROME_VERSION": "155.0.0.1",
                },
            )

        with pytest.raises(RuntimeError, match="CHROME_BIN version mismatch"):
            rt.resolve_canonical_chrome(
                {},
                env={
                    "CHROME_BIN": str(fake_bin),
                    "GOODFETCH_EXPECTED_CHROME_VERSION": "Chromium 159.0.8154.6",
                },
            )

        with pytest.raises(RuntimeError, match="injected CHROME_BIN does not exist"):
            rt.resolve_canonical_chrome(
                {},
                env={"CHROME_BIN": str(Path(tmp) / "missing-chrome")},
            )

        with pytest.raises(RuntimeError, match="CHROME_BIN must be set"):
            rt.resolve_canonical_chrome({}, env={})
        if sys.platform != "win32":
            assert fake_bin.with_suffix(".probes").read_text(encoding="utf-8") == "x"


def _build_synthetic_pe64(major: int, minor: int, build: int, patch: int) -> bytes:
    pe_off = 0x80
    coff_off = pe_off + 4
    opt_off = coff_off + 20
    opt_size = 240
    sec_off = opt_off + opt_size
    rsrc_off = 0x400
    rsrc_rva = 0x2000
    version_rel = 0xA0
    version_len = 92
    rsrc_size = version_rel + version_len
    buf = bytearray(rsrc_off + rsrc_size)

    buf[0:2] = b"MZ"
    struct.pack_into("<I", buf, 0x3C, pe_off)
    buf[pe_off : pe_off + 4] = b"PE\0\0"
    struct.pack_into("<HH", buf, coff_off, 0x8664, 1)
    struct.pack_into("<H", buf, coff_off + 16, opt_size)

    struct.pack_into("<H", buf, opt_off, 0x020B)
    struct.pack_into("<I", buf, opt_off + 108, 16)
    struct.pack_into("<II", buf, opt_off + 128, rsrc_rva, rsrc_size)

    buf[sec_off : sec_off + 5] = b".rsrc"
    struct.pack_into(
        "<IIII", buf, sec_off + 8, rsrc_size, rsrc_rva, rsrc_size, rsrc_off
    )

    struct.pack_into("<HII", buf, rsrc_off + 14, 1, 16, 0x8000_0040)
    struct.pack_into("<HII", buf, rsrc_off + 0x40 + 14, 1, 1, 0x8000_0060)
    struct.pack_into("<HII", buf, rsrc_off + 0x60 + 14, 1, 0x0409, 0x80)
    struct.pack_into("<II", buf, rsrc_off + 0x80, rsrc_rva + version_rel, version_len)

    vi = rsrc_off + version_rel
    struct.pack_into("<HH", buf, vi, version_len, 52)
    key = "VS_VERSION_INFO\0".encode("utf-16-le")
    buf[vi + 6 : vi + 38] = key
    ffi = vi + 40
    ms = ((major & 0xFFFF) << 16) | (minor & 0xFFFF)
    ls = ((build & 0xFFFF) << 16) | (patch & 0xFFFF)
    struct.pack_into("<IIIIII", buf, ffi, 0xFEEF_04BD, 0x0001_0000, ms, ls, ms, ls)
    return bytes(buf)


def _build_synthetic_pe64_bomb(entries_per_level: int) -> bytes:
    pe_off = 0x80
    coff_off = pe_off + 4
    opt_off = coff_off + 20
    opt_size = 240
    sec_off = opt_off + opt_size
    rsrc_off = 0x400
    rsrc_rva = 0x2000
    l2_rel = 0x40
    dir_bytes = 16 + entries_per_level * 8
    l3_rel = l2_rel + dir_bytes
    de_rel = l3_rel + dir_bytes
    vi_rel = de_rel + 16
    rsrc_size = vi_rel + 92
    buf = bytearray(rsrc_off + rsrc_size)

    buf[0:2] = b"MZ"
    struct.pack_into("<I", buf, 0x3C, pe_off)
    buf[pe_off : pe_off + 4] = b"PE\0\0"
    struct.pack_into("<HH", buf, coff_off, 0x8664, 1)
    struct.pack_into("<H", buf, coff_off + 16, opt_size)

    struct.pack_into("<H", buf, opt_off, 0x020B)
    struct.pack_into("<I", buf, opt_off + 108, 16)
    struct.pack_into("<II", buf, opt_off + 128, rsrc_rva, rsrc_size)

    buf[sec_off : sec_off + 5] = b".rsrc"
    struct.pack_into(
        "<IIII", buf, sec_off + 8, rsrc_size, rsrc_rva, rsrc_size, rsrc_off
    )

    struct.pack_into("<HII", buf, rsrc_off + 14, 1, 16, 0x8000_0000 | l2_rel)

    l2 = rsrc_off + l2_rel
    l3_ptr = 0x8000_0000 | l3_rel
    struct.pack_into("<H", buf, l2 + 14, entries_per_level)
    for idx in range(entries_per_level):
        struct.pack_into("<II", buf, l2 + 16 + idx * 8, idx + 1, l3_ptr)

    l3 = rsrc_off + l3_rel
    struct.pack_into("<H", buf, l3 + 14, entries_per_level)
    for idx in range(entries_per_level):
        struct.pack_into("<II", buf, l3 + 16 + idx * 8, idx + 1, de_rel)

    struct.pack_into("<II", buf, rsrc_off + de_rel, rsrc_rva + vi_rel, 92)
    vi = rsrc_off + vi_rel
    struct.pack_into("<HH", buf, vi, 92, 52)
    buf[vi + 6 : vi + 38] = "VS_VERSION_INFO\0".encode("utf-16-le")
    struct.pack_into("<I", buf, vi + 40, 0xFEEF_04BD)
    return bytes(buf)


def test_warm_chrome_version_detects_replacement(tmp_path: Path) -> None:
    """Recheck the pin when a binary changes at the same path, size and mtime."""
    executable = tmp_path / "chrome.exe"
    replacement = tmp_path / "next.exe"
    env = {"CHROME_BIN": str(executable)}
    spec = {"extra": {"expected_chrome_version": "159.0.8154.6"}}
    executable.write_bytes(_build_synthetic_pe64(159, 0, 8154, 6))
    replacement.write_bytes(_build_synthetic_pe64(160, 0, 8154, 6))
    for file in (executable, replacement):
        os.utime(file, (1_700_000_000, 1_700_000_000))
    assert rt.resolve_canonical_chrome(spec, env=env).numeric_version == "159.0.8154.6"
    replacement.replace(executable)
    with pytest.raises(RuntimeError):
        rt.resolve_canonical_chrome(spec, env=env)
    assert rt.resolve_canonical_chrome({}, env=env).numeric_version == "160.0.8154.6"


def test_resolve_canonical_chrome_reads_pe_version_without_spawning() -> None:
    """Read PE VS_VERSIONINFO without executing chrome.exe or mutating its directory."""
    with tempfile.TemporaryDirectory(prefix="gf-rt-pe-") as tmp:
        bin_dir = Path(tmp) / "files" / "chrome-win64"
        bin_dir.mkdir(parents=True)
        fake_exe = bin_dir / "chrome.exe"
        fake_exe.write_bytes(_build_synthetic_pe64(159, 0, 8154, 6))

        info = rt.resolve_canonical_chrome(
            {"extra": {"expected_chrome_version": "159.0.8154.6"}},
            env={"CHROME_BIN": str(fake_exe)},
        )
        assert info.executable_path == str(fake_exe)
        assert info.version_string == "159.0.8154.6"
        assert info.numeric_version == "159.0.8154.6"

        prefixed = rt.resolve_canonical_chrome(
            {},
            env={
                "CHROME_BIN": str(fake_exe),
                "GOODFETCH_EXPECTED_CHROME_VERSION": (
                    "Google Chrome for Testing 159.0.8154.6"
                ),
            },
        )
        assert prefixed.numeric_version == "159.0.8154.6"

        with pytest.raises(RuntimeError, match="CHROME_BIN version mismatch"):
            rt.resolve_canonical_chrome(
                {},
                env={
                    "CHROME_BIN": str(fake_exe),
                    "GOODFETCH_EXPECTED_CHROME_VERSION": (
                        "Google Chrome for Testing 158.0.0.1"
                    ),
                },
            )

        assert [p.name for p in bin_dir.iterdir()] == ["chrome.exe"]


def test_resolve_canonical_chrome_fails_closed_fast_on_self_aliasing_pe_bomb() -> None:
    """Fail closed in milliseconds on a 4096x4096 self-aliasing RT_VERSION bomb."""
    with tempfile.TemporaryDirectory(prefix="gf-rt-pe-bomb-") as tmp:
        bomb_exe = Path(tmp) / "bomb.exe"
        bomb_exe.write_bytes(_build_synthetic_pe64_bomb(4096))

        started = time.monotonic()
        with pytest.raises(RuntimeError, match="failed to probe Chrome version"):
            rt.resolve_canonical_chrome({}, env={"CHROME_BIN": str(bomb_exe)})
        elapsed = time.monotonic() - started
        assert elapsed < 1.0, (
            "4096x4096 self-aliasing PE bomb must fail closed within 1s, "
            f"took {elapsed:.3f}s"
        )


def test_sync_adapter_cli_cold_and_warm_protocol() -> None:
    """Run cold `--spec`/`--out`, missing-arg exit 2, and warm NDJSON handshake."""
    seen_specs: list[dict[str, Any]] = []

    def fake_trial(spec: dict[str, Any]) -> dict[str, Any]:
        seen_specs.append(spec)
        if spec.get("boom"):
            raise ValueError("trial boom")
        return {
            "ok": True,
            "error": None,
            "pages_fetched": int(spec.get("expected_pages", 1)),
            "items": [],
            "browser_launched": False,
            "elapsed_ms": 1.0,
        }

    # Missing required flags -> exit 2 with usage on stderr.
    err_buf = io.StringIO()
    assert rt.run_sync_adapter_cli(fake_trial, argv=[], stderr=err_buf) == 2
    assert "usage:" in err_buf.getvalue()

    # Cold mode reads spec and writes formatted JSON output.
    with tempfile.TemporaryDirectory(prefix="gf-rt-cold-") as tmp:
        spec_path = Path(tmp) / "spec.json"
        out_path = Path(tmp) / "out.json"
        spec_path.write_text(json.dumps({"expected_pages": 3}), encoding="utf-8")
        rc = rt.run_sync_adapter_cli(
            fake_trial,
            argv=["--spec", str(spec_path), "--out", str(out_path)],
        )
        assert rc == 0
        payload = json.loads(out_path.read_text(encoding="utf-8"))
        assert payload["ok"] is True
        assert payload["pages_fetched"] == 3

    # Warm mode speaks ready -> run -> done / error -> quit.
    in_lines = "\n".join(
        [
            "",
            json.dumps({"type": "run", "id": "t1", "spec": {"expected_pages": 2}}),
            json.dumps({"type": "run", "id": "t2", "spec": {"boom": True}}),
            json.dumps({"type": "quit"}),
        ]
    )
    out_buf = io.StringIO()
    rc = rt.run_sync_adapter_cli(
        fake_trial,
        argv=["--warm"],
        stdin=io.StringIO(in_lines + "\n"),
        stdout=out_buf,
    )
    assert rc == 0
    messages = [json.loads(line) for line in out_buf.getvalue().splitlines() if line]
    assert messages[0] == {"type": "ready", "protocol": 1, "pid": os.getpid()}
    assert messages[1]["type"] == "done"
    assert messages[1]["id"] == "t1"
    assert messages[1]["result"]["pages_fetched"] == 2
    assert messages[2] == {"type": "error", "id": "t2", "message": "trial boom"}
    assert len(messages) == 3


def test_async_warm_loop_and_pod_cli_lifecycle() -> None:
    """Verify async warm NDJSON execution and pod reset/close lifecycle guarantees."""

    async def fake_async_trial(spec: dict[str, Any]) -> dict[str, Any]:
        return {"ok": True, "pages_fetched": int(spec.get("expected_pages", 1))}

    in_stream = io.StringIO(
        "\n".join(
            [
                "not-json",
                json.dumps({"type": "run", "id": "a1", "spec": {"expected_pages": 4}}),
                json.dumps({"type": "quit"}),
            ]
        )
        + "\n"
    )
    out_stream = io.StringIO()
    rc = asyncio.run(
        rt.run_async_warm_loop(
            fake_async_trial,
            stdin=in_stream,
            stdout=out_stream,
            read_stdin_in_executor=True,
            ignore_invalid_json=True,
        )
    )
    assert rc == 0
    msgs = [json.loads(line) for line in out_stream.getvalue().splitlines() if line]
    assert msgs[0]["type"] == "ready"
    assert msgs[1] == {
        "type": "done",
        "id": "a1",
        "result": {"ok": True, "pages_fetched": 4},
    }

    events: list[str] = []

    class FakeTracker:
        def reset_window(self) -> None:
            events.append("reset")

    class FakePod:
        def __init__(self, host: str, port: int) -> None:
            events.append(f"create:{host}:{port}")
            self.tracker = FakeTracker()

        def close(self) -> int:
            events.append("close")
            return 0

    def fake_exec(
        _pod: FakePod,
        spec: dict[str, Any],
        warm_id: str | None,
        teardown: bool,
    ) -> dict[str, Any]:
        events.append(f"exec:{warm_id is not None}:{teardown}")
        return {"ok": True, "pages_fetched": int(spec.get("expected_pages", 1))}

    pod_out = io.StringIO()
    pod_in = io.StringIO(
        json.dumps({"type": "run", "id": "p1", "spec": {"expected_pages": 1}})
        + "\n"
        + json.dumps({"type": "quit"})
        + "\n"
    )
    pod_rc = rt.run_pod_adapter_cli(
        FakePod,
        fake_exec,
        warm_prefix="demo-warm",
        argv=["--warm"],
        stdin=pod_in,
        stdout=pod_out,
    )
    assert pod_rc == 0
    assert events == ["create:127.0.0.1:80", "reset", "exec:True:False", "close"]


def test_timing_w8_and_url_helpers() -> None:
    """Verify steady rate, W8 grading, and URL scoping."""
    assert rt.compute_steady_rate(1, 10.0, 20.0) is None
    assert rt.compute_steady_rate(5, 100.0, 1100.0) == pytest.approx(4.0)
    timing = rt.build_delivery_timing(5, 100.0, 1100.0, 1200.0)
    assert timing["close_completed_ms"] == 1200.0
    assert timing["steady_rate_per_sec"] == pytest.approx(4.0)

    assert rt.requested_viewport({}) == {"width": 1280, "height": 720}
    assert rt.requested_viewport(
        {"extra": {"viewport": {"width": 800, "height": 600}}}
    ) == {
        "width": 800,
        "height": 600,
    }
    assert rt.parse_page_cache_mode("warm") == "warm"
    assert rt.parse_page_cache_mode("invalid") == "unchanged"

    assert rt.is_w8_scenario("w8-antibot")
    assert not rt.is_w8_scenario("rendered")
    assert rt.grade_chrome_build_age(159, "2026-12-08")["level"] == "current"
    assert rt.grade_chrome_build_age(158, "2026-12-08")["level"] == "info"
    assert rt.grade_firefox_build_age(160, "2026-12-08")["level"] == "notice"
    assert rt.grade_firefox_build_age(150, "2026-12-08")["level"] == "warning"

    records = rt.parse_w8_html_records(
        '<article class="item record" data-id="r1">'
        '<span class="code"> OK </span></article>'
    )
    assert records == [{"id": "r1", "code": "OK"}]
    assert rt.extract_chrome_major("Mozilla/5.0 Chrome/159.0.0.0", 140) == 159
    assert rt.extract_firefox_major("Mozilla/5.0 Firefox/162.0", 140) == 162
    assert rt.is_w8_report_page("/probe")
    assert rt.is_w8_report_page("/detectors/webdriver")
    assert not rt.is_w8_report_page("/version")

    assert (
        rt.normalize_in_scope_url(
            "http://site.localhost:8080/a",
            "/b#frag",
            seed_origin="http://site.localhost:8080",
            seed_port=8080,
        )
        == "http://site.localhost:8080/b"
    )
    assert (
        rt.normalize_in_scope_url(
            "http://site.localhost:8080/a",
            "http://sub.localhost:8080/c",
            seed_origin="http://site.localhost:8080",
            seed_port=8080,
            allow_localhost_subdomains=False,
        )
        is None
    )
    assert (
        rt.normalize_in_scope_url(
            "http://site.localhost:8080/a",
            "http://sub.localhost:8080/c",
            seed_origin="http://site.localhost:8080",
            seed_port=8080,
            allow_localhost_subdomains=True,
        )
        == "http://sub.localhost:8080/c"
    )


@pytest.mark.parametrize(
    ("args", "expected"),
    [
        pytest.param(["--no-sandbox"], "disabled", id="disabled"),
        pytest.param([], "full", id="full"),
        pytest.param(None, "unknown", id="unknown"),
        pytest.param(["--disable-seccomp-filter-sandbox"], "reduced", id="reduced"),
    ],
)
def test_launch_sandbox_state(args: list[str] | None, expected: str) -> None:
    """Distinguish unavailable arguments from an observed empty list."""
    assert rt.sandbox_from_launch_args(args) == {"state": expected}


def test_rendered_lifetime_has_no_implicit_engine_process() -> None:
    """Preserve driver and browser observations without inventing an engine PID."""
    lifetime = rt.build_rendered_lifetime(
        spec={"extra": {"page_cache": "cold", "applied_page_cache": "cold"}},
        engine_instance_id="eng-1",
        browser_instance_id="br-1",
        sandbox={"state": "full"},
        open_elapsed_ms=42.5,
        chrome_version="Chrome 159.0.0.0",
    )
    assert lifetime["driver_process"]["pid"] == os.getpid()
    assert "engine_process" not in lifetime
    assert lifetime["engine_instance_id"] == "eng-1"
    assert lifetime["browser_instance_ids"] == ["br-1"]
    assert lifetime["requested_page_cache"] == "cold"
    assert lifetime["opening_metrics"]["elapsed_opening_ms"] == {
        "status": "measured",
        "data": 42.5,
    }
    assert lifetime["chrome_version"] == "Chrome 159.0.0.0"


def _loaded_page(**changes: object) -> dict[str, object]:
    return {
        "url": "http://site.test/plain",
        "readyState": "complete",
        "status": 0,
        "width": 817,
        "height": 578,
        "scriptMarker": "page-load-ready-plain",
        "mainText": "Café\n\npage-load-ready-plain",
        "bytes": 171,
        "hrefs": [],
        **changes,
    }


def test_loaded_browser_result_requires_an_observed_document() -> None:
    """Preserve visible text and an unknown status from a complete document."""
    item = rt.build_inspected_item(
        _loaded_page(), scenario="browser", sandbox={"state": "unknown"}
    )
    assert item == {
        "url": "http://site.test/plain",
        "status": 0,
        "script_marker": "page-load-ready-plain",
        "main_text": "Café\n\npage-load-ready-plain",
        "format": "text",
        "bytes": 171,
        "rendered_page": {
            "account": "public",
            "viewport": {"width": 817, "height": 578},
            "sandbox": {"state": "unknown"},
        },
    }


@pytest.mark.parametrize(
    "page",
    [
        pytest.param({}, id="missing-document"),
        pytest.param(_loaded_page(url=""), id="empty-url"),
        pytest.param(_loaded_page(url="file://local/plain"), id="local-file"),
        pytest.param(_loaded_page(status=False), id="boolean-status"),
        pytest.param(_loaded_page(status=404), id="not-found"),
        pytest.param(_loaded_page(readyState="interactive"), id="still-loading"),
        pytest.param(_loaded_page(width=None), id="missing-width"),
        pytest.param(_loaded_page(bytes=-1), id="negative-bytes"),
        pytest.param(_loaded_page(scriptMarker=None), id="missing-marker"),
        pytest.param(_loaded_page(mainText=""), id="empty-text"),
    ],
)
def test_loaded_browser_rejects_invalid_page_evidence(page: dict[str, object]) -> None:
    """A missing or invalid document cannot produce a delivered browser item."""
    with pytest.raises(ValueError):
        rt.build_inspected_item(page, scenario="browser", sandbox={"state": "unknown"})


def test_rendered_result_rejects_an_unknown_status() -> None:
    """A rendered crawl needs a confirmed successful response."""
    with pytest.raises(ValueError):
        rt.build_inspected_item(
            _loaded_page(), scenario="rendered", sandbox={"state": "unknown"}
        )


def test_loaded_browser_rejects_a_failed_navigation() -> None:
    """An observed HTTP failure takes precedence over an unknown page status."""
    with pytest.raises(ValueError):
        rt.build_inspected_item(
            _loaded_page(), scenario="browser", sandbox={"state": "unknown"}, status=404
        )


def test_extract_handled_fields_from_xpath() -> None:
    """Extract normalized text and links from the supplied XPath document."""

    class FakeEl:
        def __init__(self, text: str, attrs: dict[str, str] | None = None) -> None:
            self._text = text
            self._attrs = attrs or {}

        def get(self, key: str) -> str | None:
            return self._attrs.get(key)

        def text_content(self) -> str:
            return self._text

    class FakeDoc:
        def __init__(self, mapping: dict[str, list[FakeEl]]) -> None:
            self._mapping = mapping

        def xpath(self, path: str) -> list[FakeEl]:
            return self._mapping.get(path, [])

    doc = FakeDoc(
        {
            "//title": [FakeEl("  Oak   Bench  ")],
            "//nav/a": [FakeEl(" Home ", {"href": "/sites/5/1"})],
        }
    )
    fields = rt.extract_handled_fields_from_lxml(doc)
    assert len(fields) == 20
    assert fields["title"] == "Oak Bench"
    assert fields["home"] == "/sites/5/1"
    assert fields["home_label"] == "Home"
    assert fields["paragraph_1"] is None


def test_rendered_page_pool_returns_observed_pages() -> None:
    """Deliver each in-scope page once with the observed rendering context."""
    graph: dict[str, list[str]] = {
        "http://site.test/1": [
            "http://site.test/2",
            "http://site.test/3#frag",
            "http://other.test/skip",
        ],
        "http://site.test/2": ["http://site.test/1"],
        "http://site.test/3": [],
    }

    class FakeResp:
        status = 200

    class FakePage:
        def __init__(self) -> None:
            self.url = ""
            self.closed = False

        def goto(
            self,
            url: str,
            *,
            wait_until: str,
            timeout: int,
        ) -> Awaitable[FakeResp]:
            assert wait_until == "load"
            assert timeout == 5000

            async def _visit() -> FakeResp:
                self.url = url
                await asyncio.sleep(0)
                return FakeResp()

            return _visit()

        async def evaluate(self, expression: str) -> dict[str, Any]:
            del expression
            return {
                "url": self.url,
                "readyState": "complete",
                "status": 0,
                "bytes": 78,
                "scriptMarker": "m1",
                "publicContextMarker": "fixture-origin",
                "width": 1280,
                "height": 720,
                "hrefs": graph.get(self.url, []),
            }

        async def close(self) -> None:
            self.closed = True

    class FakeContext:
        def __init__(self) -> None:
            self.pages: list[FakePage] = []

        async def new_page(self) -> FakePage:
            page = FakePage()
            self.pages.append(page)
            return page

    ctx = FakeContext()
    items, first_ms, last_ms = asyncio.run(
        rt.crawl_rendered_page_pool(
            context=ctx,
            seed_url="http://site.test/1",
            target_pages=3,
            concurrency=2,
            timeout_ms=5000,
            started=0.0,
            scenario="rendered",
            sandbox={"state": "full"},
        )
    )
    assert len(items) == 3
    assert all(item["status"] == 200 and item["bytes"] == 78 for item in items)
    assert all(item["rendered_page"]["account"] == "public" for item in items)
    assert all(
        item["rendered_page"]["public_context_marker"] == "fixture-origin"
        for item in items
    )
    assert all("title" not in item and "main_text" not in item for item in items)
    assert sorted(item["url"] for item in items) == [
        "http://site.test/1",
        "http://site.test/2",
        "http://site.test/3",
    ]
    assert first_ms is not None
    assert last_ms is not None
    assert all(page.closed for page in ctx.pages)
