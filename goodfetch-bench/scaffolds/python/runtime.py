"""Shared stdlib runtime for Goodfetch Layer 3 Python competitor adapters.

Centralizes symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm`
NDJSON `ready` -> `run` -> `done` -> `quit`) protocol framing, canonical
`CHROME_BIN` version-parity probing, RFC 9309 `robots.txt` parsing, process
identity & rendered lifetime evidence builders, W8 anti-bot build-age grading,
handled 20-field XPath extraction, and concurrent Playwright-API page-pool
crawling.

Zero third-party dependencies: uses Python's standard library exclusively so
`lockfile = "stdlib"` adapters never pull external packages into workspace
lockfiles.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import time
import urllib.parse
from collections import deque
from collections.abc import Awaitable, Callable, Coroutine, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, BinaryIO, Literal, Protocol, TextIO, TypedDict, TypeVar


class _XPathElement(Protocol):
    def get(self, key: str) -> str | None: ...
    def text_content(self) -> str: ...


class _XPathDocument(Protocol):
    def xpath(self, path: str) -> Sequence[_XPathElement]: ...


class _BrowserResponse(Protocol):
    @property
    def status(self) -> int: ...


class _BrowserPage(Protocol):
    def goto(
        self,
        url: str,
        *,
        wait_until: Literal["load"],
        timeout: int,
    ) -> Awaitable[_BrowserResponse | None]: ...

    async def evaluate(self, expression: str) -> dict[str, Any]: ...
    async def close(self) -> None: ...


class _BrowserContext(Protocol):
    async def new_page(self) -> _BrowserPage: ...


class _PodTracker(Protocol):
    def reset_window(self) -> None: ...


class _PodSession(Protocol):
    @property
    def tracker(self) -> _PodTracker: ...

    def close(self) -> int: ...


_PodT = TypeVar("_PodT", bound="_PodSession")

__all__ = [
    "HANDLED_FIELD_XPATHS",
    "HREF_RE",
    "RENDERED_MARKER_RE",
    "RENDERED_PAGE_EVAL_FN",
    "TITLE_RE",
    "W8_CHROME_STABLE",
    "W8_DEFAULT_AS_OF",
    "W8_DEFAULT_PLAN",
    "W8_FIREFOX_STABLE",
    "WARM_PROTOCOL_VERSION",
    "BrowserObservation",
    "ChromeBinaryInfo",
    "ViewportSize",
    "assert_chrome_version_matches",
    "assert_launched_chrome_parity",
    "build_browser_trial_output",
    "build_delivery_timing",
    "build_inspected_item",
    "build_rendered_lifetime",
    "collapse_ws",
    "compute_steady_rate",
    "crawl_rendered_page_pool",
    "emit_ndjson",
    "empty_handled_fields",
    "extract_chrome_major",
    "extract_chrome_numeric_version",
    "extract_firefox_major",
    "extract_handled_fields_from_lxml",
    "extract_w8_as_of",
    "grade_browser_build_age",
    "grade_chrome_build_age",
    "grade_firefox_build_age",
    "is_disallowed",
    "is_w8_report_page",
    "is_w8_scenario",
    "next_instance_id",
    "normalize_in_scope_url",
    "observe_browser",
    "parse_adapter_cli_args",
    "parse_disallow_rules",
    "parse_host_port",
    "parse_page_cache_mode",
    "parse_w8_html_records",
    "probe_chrome_version",
    "read_process_identity",
    "requested_viewport",
    "resolve_canonical_chrome",
    "run_async_adapter_cli",
    "run_async_warm_loop",
    "run_pod_adapter_cli",
    "run_sync_adapter_cli",
    "run_sync_warm_loop",
    "sandbox_from_launch_args",
    "sandbox_from_require",
    "w8_url_pathname",
]

WARM_PROTOCOL_VERSION = 1

HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)
TITLE_RE = re.compile(r"<title[^>]*>(.*?)</title>", re.IGNORECASE | re.DOTALL)
RENDERED_MARKER_RE = re.compile(
    r'data-rendered-marker=["\']([^"\']+)["\']',
    re.IGNORECASE,
)

_CHROME_VERSION_RE = re.compile(r"\b(\d+\.\d+\.\d+\.\d+)\b")
_CHROME_MAJOR_RE = re.compile(r"Chrome/(\d+)|Chromium\s+(\d+)|Chrome\s+(\d+)")
_FIREFOX_MAJOR_RE = re.compile(r"Firefox/(\d+)|Firefox\s+(\d+)")
_ARTICLE_RECORD_RE = re.compile(
    r'<article\b[^>]*class="[^"]*\brecord\b[^"]*"[^>]*data-id="([^"]+)"[^>]*>(.*?)</article>',
    re.DOTALL,
)
_CODE_SPAN_RE = re.compile(
    r'<span\b[^>]*class="[^"]*\bcode\b[^"]*"[^>]*>(.*?)</span>',
    re.DOTALL,
)
_TIME_DATETIME_RE = re.compile(r'<time\b[^>]*datetime="([^"]+)"')

W8_DEFAULT_AS_OF = "2026-12-08"

W8_CHROME_STABLE: tuple[tuple[int, str], ...] = (
    (136, "2025-04-29"),
    (137, "2025-05-27"),
    (138, "2025-06-24"),
    (139, "2025-08-05"),
    (140, "2025-09-02"),
    (141, "2025-09-30"),
    (142, "2025-10-28"),
    (143, "2025-12-02"),
    (144, "2026-01-13"),
    (145, "2026-02-10"),
    (146, "2026-03-10"),
    (147, "2026-04-07"),
    (148, "2026-05-05"),
    (149, "2026-06-02"),
    (150, "2026-06-30"),
    (151, "2026-07-28"),
    (152, "2026-08-25"),
    (153, "2026-09-08"),
    (154, "2026-09-22"),
    (155, "2026-10-06"),
    (156, "2026-10-20"),
    (157, "2026-11-03"),
    (158, "2026-11-17"),
    (159, "2026-12-08"),
    (160, "2027-01-05"),
    (161, "2027-01-19"),
    (162, "2027-02-02"),
)

W8_FIREFOX_STABLE: tuple[tuple[int, str], ...] = (
    (138, "2025-04-29"),
    (139, "2025-05-27"),
    (140, "2025-06-24"),
    (141, "2025-07-22"),
    (142, "2025-08-19"),
    (143, "2025-09-16"),
    (144, "2025-10-14"),
    (145, "2025-11-11"),
    (146, "2025-12-09"),
    (147, "2026-01-13"),
    (148, "2026-02-24"),
    (149, "2026-03-24"),
    (150, "2026-04-21"),
    (151, "2026-05-19"),
    (152, "2026-06-16"),
    (153, "2026-07-21"),
    (154, "2026-08-18"),
    (155, "2026-09-01"),
    (156, "2026-09-15"),
    (157, "2026-09-29"),
    (158, "2026-10-13"),
    (159, "2026-10-27"),
    (160, "2026-11-10"),
    (161, "2026-11-24"),
    (162, "2026-12-08"),
    (163, "2027-01-12"),
    (164, "2027-01-26"),
)

W8_DEFAULT_PLAN: tuple[dict[str, str], ...] = (
    {"task_id": "access/2", "host": "2.access.test", "path": "/probe"},
    {"task_id": "access/3", "host": "3.access.test", "path": "/cdp-probe"},
    {"task_id": "access/4", "host": "4.access.test", "path": "/version"},
)

_ARTICLE_ITEM_XPATH = (
    "//article[contains(concat(' ', normalize-space(@class), ' '), ' item ')]"
)
_PAGES_LIST_XPATH = (
    "//ul[contains(concat(' ', normalize-space(@class), ' '), ' pages ')]"
)
_NAME_HEADING_XPATH = (
    f"{_ARTICLE_ITEM_XPATH}"
    "/h1[contains(concat(' ', normalize-space(@class), ' '), ' name ')]"
)

HANDLED_FIELD_XPATHS: tuple[tuple[str, str, str | None], ...] = (
    ("title", "//title", None),
    ("name", _NAME_HEADING_XPATH, None),
    ("id", _ARTICLE_ITEM_XPATH, "data-id"),
    ("home", "//nav/a", "href"),
    ("home_label", "//nav/a", None),
    ("header", "//header/p", None),
    ("nav", "//nav/p", None),
    ("footer", "//footer/p", None),
    ("first_child", f"{_PAGES_LIST_XPATH}/li[1]/a", "href"),
    ("first_child_name", f"{_PAGES_LIST_XPATH}/li[1]/a", None),
    ("second_child", f"{_PAGES_LIST_XPATH}/li[2]/a", "href"),
    ("second_child_name", f"{_PAGES_LIST_XPATH}/li[2]/a", None),
    ("paragraph_1", f"{_ARTICLE_ITEM_XPATH}/p[1]", None),
    ("paragraph_2", f"{_ARTICLE_ITEM_XPATH}/p[2]", None),
    ("paragraph_3", f"{_ARTICLE_ITEM_XPATH}/p[3]", None),
    ("paragraph_4", f"{_ARTICLE_ITEM_XPATH}/p[4]", None),
    ("paragraph_5", f"{_ARTICLE_ITEM_XPATH}/p[5]", None),
    ("paragraph_6", f"{_ARTICLE_ITEM_XPATH}/p[6]", None),
    ("paragraph_7", f"{_ARTICLE_ITEM_XPATH}/p[7]", None),
    ("paragraph_8", f"{_ARTICLE_ITEM_XPATH}/p[8]", None),
)

RENDERED_PAGE_EVAL_FN = """async () => {
  if (document.readyState !== "complete") {
    // The driver can register before page scripts. Read after all load listeners.
    await new Promise((resolve) =>
      window.addEventListener("load", () => setTimeout(resolve, 0), { once: true }));
  }
  const navigation = performance.getEntriesByType("navigation")[0];
  const proof = document.querySelector("main#content #load-proof");
  const rendered = proof ? null : document.querySelector("ul.pages")?.dataset;
  return {
    url: document.URL,
    readyState: document.readyState,
    status: navigation?.responseStatus ?? 0,
    bytes: navigation?.decodedBodySize ?? 0,
    scriptMarker: proof?.textContent ?? rendered?.renderedMarker ?? null,
    publicContextMarker: rendered?.renderedContext ?? null,
    mainText: proof ? document.querySelector("main#content").innerText : null,
    width: window.innerWidth,
    height: window.innerHeight,
    hrefs: proof ? [] : Array.from(document.querySelectorAll("a[href]"), (a) => a.href),
  };
}"""

_INSTANCE_SEQ = 0
_CHROME_VERSION_CACHE: dict[str, tuple[tuple[int, ...], ChromeBinaryInfo]] = {}


@dataclass(frozen=True)
class ChromeBinaryInfo:
    """Verified canonical Chromium executable and probed `--version` metadata."""

    executable_path: str
    version_string: str
    numeric_version: str | None


def next_instance_id(prefix: str) -> str:
    """Return a process-unique monotonic instance identifier."""
    global _INSTANCE_SEQ
    _INSTANCE_SEQ += 1
    return f"{prefix}-{os.getpid()}-{_INSTANCE_SEQ}"


def extract_chrome_numeric_version(version_text: str) -> str | None:
    """Extract the `major.minor.build.patch` Chrome numeric version token."""
    match = _CHROME_VERSION_RE.search(version_text or "")
    return match.group(1) if match else None


_VS_VERSION_INFO_KEY_UTF16LE = "VS_VERSION_INFO\0".encode("utf-16-le")
_PE_RT_VERSION = 16
_PE_RESOURCE_SUBDIR_BIT = 0x8000_0000
_PE_MAX_SECTIONS = 1024
_PE_MAX_RESOURCE_ENTRIES = 4096
_PE_MAX_VERSION_DATA_PROBES = 64
_PE_MAX_VERSION_BYTES = 1_048_576


def _read_exact_at(fh: BinaryIO, offset: int, length: int) -> bytes | None:
    if offset < 0 or length < 0:
        return None
    fh.seek(offset)
    data = fh.read(length)
    return data if len(data) == length else None


def _parse_vs_version_info(data: bytes) -> str | None:
    if len(data) < 92:
        return None
    (_w_length, w_value_length, _w_type) = struct.unpack_from("<HHH", data, 0)
    if w_value_length < 52 or data[6:38] != _VS_VERSION_INFO_KEY_UTF16LE:
        return None
    (sig, _struct_ver, file_ms, file_ls, prod_ms, prod_ls) = struct.unpack_from(
        "<IIIIII", data, 40
    )
    if sig != 0xFEEF_04BD:
        return None
    if (file_ms | file_ls) != 0:
        ms, ls = file_ms, file_ls
    elif (prod_ms | prod_ls) != 0:
        ms, ls = prod_ms, prod_ls
    else:
        return None
    return f"{ms >> 16}.{ms & 0xFFFF}.{ls >> 16}.{ls & 0xFFFF}"


def _read_pe_resource_entries(
    fh: BinaryIO,
    rsrc_base: int,
    rel_offset: int,
) -> list[tuple[bool, int, int]] | None:
    hdr = _read_exact_at(fh, rsrc_base + rel_offset, 16)
    if hdr is None:
        return None
    (named_count, id_count) = struct.unpack_from("<HH", hdr, 12)
    total = named_count + id_count
    if total > _PE_MAX_RESOURCE_ENTRIES:
        return None
    raw = _read_exact_at(fh, rsrc_base + rel_offset + 16, total * 8)
    if raw is None:
        return None
    entries: list[tuple[bool, int, int]] = []
    for idx in range(total):
        (name_or_id, offset_to_data) = struct.unpack_from("<II", raw, idx * 8)
        entries.append((idx < named_count, name_or_id, offset_to_data))
    return entries


def _rva_to_file_offset(
    sections: Sequence[tuple[int, int, int, int]],
    rva: int,
    length: int,
) -> int | None:
    for virtual_size, virtual_addr, raw_size, raw_ptr in sections:
        span = max(virtual_size, raw_size)
        if rva < virtual_addr or (rva - virtual_addr) >= span:
            continue
        rel = rva - virtual_addr
        if rel + length > raw_size:
            return None
        return raw_ptr + rel
    return None


def _read_pe_file_version(executable_path: str) -> str | None:
    """Read `A.B.C.D` from a PE binary's `VS_VERSIONINFO` without executing it."""
    try:
        with Path(executable_path).open("rb") as fh:
            file_size = os.fstat(fh.fileno()).st_size
            dos = _read_exact_at(fh, 0, 64)
            if dos is None or dos[:2] != b"MZ":
                return None
            (pe_off,) = struct.unpack_from("<I", dos, 0x3C)
            pe_coff = _read_exact_at(fh, pe_off, 24)
            if pe_coff is None or pe_coff[:4] != b"PE\0\0":
                return None
            (num_sections,) = struct.unpack_from("<H", pe_coff, 6)
            (opt_size,) = struct.unpack_from("<H", pe_coff, 20)
            if (
                num_sections == 0
                or num_sections > _PE_MAX_SECTIONS
                or opt_size < 120
                or opt_size > 4096
            ):
                return None
            opt_off = pe_off + 24
            opt = _read_exact_at(fh, opt_off, opt_size)
            if opt is None:
                return None
            (magic,) = struct.unpack_from("<H", opt, 0)
            if magic == 0x020B:
                num_rva_off, dd_off = 108, 112
            elif magic == 0x010B:
                num_rva_off, dd_off = 92, 96
            else:
                return None
            if len(opt) < dd_off + 24:
                return None
            (num_rva,) = struct.unpack_from("<I", opt, num_rva_off)
            if num_rva <= 2:
                return None
            (rsrc_rva, rsrc_size) = struct.unpack_from("<II", opt, dd_off + 16)
            if rsrc_rva == 0 or rsrc_size == 0:
                return None
            sec_raw = _read_exact_at(fh, opt_off + opt_size, num_sections * 40)
            if sec_raw is None:
                return None
            sections: list[tuple[int, int, int, int]] = [
                struct.unpack_from("<IIII", sec_raw, idx * 40 + 8)
                for idx in range(num_sections)
            ]
            rsrc_base = _rva_to_file_offset(sections, rsrc_rva, 16)
            if rsrc_base is None:
                return None
            level1 = _read_pe_resource_entries(fh, rsrc_base, 0)
            if level1 is None:
                return None
            ver_offset = next(
                (
                    offset_to_data & 0x7FFF_FFFF
                    for is_named, name_or_id, offset_to_data in level1
                    if not is_named
                    and name_or_id == _PE_RT_VERSION
                    and (offset_to_data & _PE_RESOURCE_SUBDIR_BIT) != 0
                ),
                None,
            )
            if ver_offset is None:
                return None
            level2 = _read_pe_resource_entries(fh, rsrc_base, ver_offset)
            if level2 is None:
                return None
            level2_dirs_visited = 0
            level3_entries_visited = 0
            for _l2_named, _l2_id, l2_off in level2:
                if (l2_off & _PE_RESOURCE_SUBDIR_BIT) == 0:
                    continue
                level2_dirs_visited += 1
                if level2_dirs_visited > _PE_MAX_VERSION_DATA_PROBES:
                    return None
                level3 = _read_pe_resource_entries(fh, rsrc_base, l2_off & 0x7FFF_FFFF)
                if level3 is None:
                    continue
                for _l3_named, _l3_lang, l3_off in level3:
                    level3_entries_visited += 1
                    if level3_entries_visited > _PE_MAX_VERSION_DATA_PROBES:
                        return None
                    if (l3_off & _PE_RESOURCE_SUBDIR_BIT) != 0:
                        continue
                    data_entry = _read_exact_at(fh, rsrc_base + l3_off, 16)
                    if data_entry is None:
                        continue
                    (data_rva, data_size) = struct.unpack_from("<II", data_entry, 0)
                    if data_size < 92 or data_size > _PE_MAX_VERSION_BYTES:
                        continue
                    data_off = _rva_to_file_offset(sections, data_rva, data_size)
                    if data_off is None or data_off + data_size > file_size:
                        continue
                    raw_vi = _read_exact_at(fh, data_off, 92)
                    if raw_vi is None:
                        continue
                    parsed = _parse_vs_version_info(raw_vi)
                    if parsed is not None:
                        return parsed
            return None
    except (OSError, struct.error):
        return None


def _chrome_file_identity(executable_path: str) -> tuple[int, ...]:
    stat = Path(executable_path).stat()
    return stat.st_dev, stat.st_ino, stat.st_size, stat.st_ctime_ns, stat.st_mtime_ns


def probe_chrome_version(executable_path: str) -> ChromeBinaryInfo:
    """Cache Unix subprocess probes by executable identity. Read Windows PE directly."""
    if sys.platform == "win32":
        return _read_chrome_version(executable_path)
    identity = _chrome_file_identity(executable_path)
    cached = _CHROME_VERSION_CACHE.get(executable_path)
    if cached is not None and cached[0] == identity:
        return cached[1]
    info = _read_chrome_version(executable_path)
    if _chrome_file_identity(executable_path) != identity:
        msg = f"Chrome executable changed during version probe: {executable_path}"
        raise RuntimeError(msg)
    _CHROME_VERSION_CACHE[executable_path] = identity, info
    return info


def _read_chrome_version(executable_path: str) -> ChromeBinaryInfo:
    pe_version = _read_pe_file_version(executable_path)
    if pe_version is not None:
        return ChromeBinaryInfo(
            executable_path=executable_path,
            version_string=pe_version,
            numeric_version=pe_version,
        )
    try:
        if sys.platform == "win32":
            with tempfile.TemporaryDirectory(prefix="gf-chrome-ver-") as tmp_dir:
                env = dict(os.environ)
                env["CHROME_LOG_FILE"] = str(Path(tmp_dir) / "chrome.log")
                proc = subprocess.run(
                    [executable_path, "--version"],
                    check=True,
                    capture_output=True,
                    text=True,
                    timeout=10,
                    env=env,
                )
        else:
            proc = subprocess.run(
                [executable_path, "--version"],
                check=True,
                capture_output=True,
                text=True,
                timeout=10,
            )
    except (OSError, subprocess.SubprocessError) as exc:
        msg = f"failed to probe Chrome version via `{executable_path} --version`: {exc}"
        raise RuntimeError(msg) from exc

    version_string = proc.stdout.strip()
    if not version_string:
        msg = f"`{executable_path} --version` returned an empty version string"
        raise RuntimeError(msg)

    return ChromeBinaryInfo(
        executable_path=executable_path,
        version_string=version_string,
        numeric_version=extract_chrome_numeric_version(version_string),
    )


def assert_chrome_version_matches(
    actual: ChromeBinaryInfo,
    expected_raw: str | None,
) -> None:
    """Fail closed when `actual` does not match `expected_raw` (full or numeric)."""
    expected = (expected_raw or "").strip()
    if not expected:
        return
    expected_numeric = extract_chrome_numeric_version(expected)
    matches_full = actual.version_string == expected
    matches_numeric = (
        expected_numeric is not None
        and actual.numeric_version is not None
        and (
            expected == expected_numeric
            or actual.version_string == actual.numeric_version
        )
        and actual.numeric_version == expected_numeric
    )
    if not matches_full and not matches_numeric:
        msg = (
            f"CHROME_BIN version mismatch for `{actual.executable_path}`: "
            f"expected `{expected}`, got `{actual.version_string}`"
        )
        raise RuntimeError(msg)


def resolve_canonical_chrome(
    spec: Mapping[str, Any] | None,
    *,
    env: Mapping[str, str] | None = None,
    fallback_executable_path: str | None = None,
    missing_bin_message: str | None = None,
) -> ChromeBinaryInfo:
    """Resolve and verify the canonical Chromium executable and its `--version`."""
    source_env = os.environ if env is None else env
    env_bin = source_env.get("CHROME_BIN", "").strip()
    if env_bin:
        if not Path(env_bin).is_file():
            msg = f"injected CHROME_BIN does not exist: {env_bin}"
            raise RuntimeError(msg)
        executable_path = env_bin
    elif fallback_executable_path and Path(fallback_executable_path).is_file():
        executable_path = fallback_executable_path
    else:
        msg = (
            missing_bin_message
            or "CHROME_BIN must be set for canonical Chromium parity"
        )
        raise RuntimeError(msg)

    info = probe_chrome_version(executable_path)
    extra = spec.get("extra") if isinstance(spec, Mapping) else None
    spec_expected = (
        str(extra.get("expected_chrome_version", ""))
        if isinstance(extra, Mapping) and extra.get("expected_chrome_version")
        else ""
    )
    expected_version = (
        spec_expected
        or source_env.get("GOODFETCH_EXPECTED_CHROME_VERSION", "")
        or source_env.get("EXPECTED_CHROME_VERSION", "")
    )
    assert_chrome_version_matches(info, expected_version)
    return info


def assert_launched_chrome_parity(
    launched_version: str,
    chrome_info: ChromeBinaryInfo,
    arm_label: str,
) -> None:
    """Verify the launched browser version matches the probed canonical `CHROME_BIN`."""
    launched_num = extract_chrome_numeric_version(launched_version)
    if (
        chrome_info.numeric_version
        and launched_num
        and launched_num != chrome_info.numeric_version
    ):
        msg = (
            f"launched {arm_label} browser version `{launched_version}` does not "
            f"match CHROME_BIN `{chrome_info.version_string}`"
        )
        raise RuntimeError(msg)


def collapse_ws(text: str) -> str:
    """Normalize internal whitespace runs to single spaces and strip ends."""
    return " ".join(text.split())


def parse_host_port(
    addr: str,
    *,
    default_host: str = "127.0.0.1",
    default_port: int = 80,
) -> tuple[str, int]:
    """Split a `host:port` string into `(host, port)` with safe defaults."""
    raw = (addr or "").strip()
    if ":" not in raw:
        return (raw or default_host, default_port)
    host, port_raw = raw.rsplit(":", 1)
    return (host or default_host, int(port_raw))


def parse_disallow_rules(
    robots_txt: str,
    *,
    user_agents: tuple[str, ...] = ("*",),
) -> list[str]:
    """Parse RFC 9309 `Disallow:` rules matching any of `user_agents`."""
    accepted = {agent.lower() for agent in user_agents}
    rules: list[str] = []
    applies = False
    for raw in robots_txt.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        low = line.lower()
        if low.startswith("user-agent:"):
            agent = line.split(":", 1)[1].strip().lower()
            applies = agent in accepted
        elif applies and low.startswith("disallow:"):
            pattern = line.split(":", 1)[1].strip()
            if pattern:
                rules.append(pattern)
    return rules


def is_disallowed(pathname: str, rules: Sequence[str]) -> bool:
    """Return True when `pathname` matches any wildcard-aware `Disallow:` rule."""
    for rule in rules:
        if "*" in rule:
            regex = "^" + re.escape(rule).replace(r"\*", ".*")
            if re.match(regex, pathname):
                return True
        elif pathname.startswith(rule):
            return True
    return False


def normalize_in_scope_url(
    base_url: str,
    raw_href: str,
    *,
    seed_origin: str,
    seed_port: int | None = None,
    allow_localhost_subdomains: bool = False,
) -> str | None:
    """Resolve `raw_href`, strip fragment, and return URL when within crawl scope."""
    resolved = urllib.parse.urljoin(base_url, raw_href)
    parsed = urllib.parse.urlparse(resolved)
    if parsed.scheme not in ("http", "https"):
        return None
    origin = f"{parsed.scheme}://{parsed.netloc}"
    same_scope = origin == seed_origin or (
        allow_localhost_subdomains
        and parsed.port == seed_port
        and (parsed.hostname or "").endswith(".localhost")
    )
    if not same_scope:
        return None
    return parsed._replace(fragment="").geturl()


class ViewportSize(TypedDict):
    """Viewport dimensions in CSS pixels accepted by Playwright contexts."""

    width: int
    height: int


def requested_viewport(spec: Mapping[str, Any]) -> ViewportSize:
    """Extract requested `{width, height}` viewport from `spec.extra.viewport`."""
    extra = spec.get("extra")
    if isinstance(extra, Mapping):
        vp = extra.get("viewport")
        if isinstance(vp, Mapping):
            width = vp.get("width")
            height = vp.get("height")
            if type(width) is int and width > 0 and type(height) is int and height > 0:
                return {"width": width, "height": height}
    return {"width": 1280, "height": 720}


def parse_page_cache_mode(raw: object) -> str:
    """Validate and normalize a page-cache mode wire value."""
    if isinstance(raw, str) and raw in ("cold", "warm", "unchanged"):
        return raw
    return "unchanged"


def sandbox_from_require(require_sandbox: bool) -> dict[str, str]:
    """Build a `SandboxCondition` wire dict from `require_sandbox`."""
    return {"state": "full" if require_sandbox else "disabled"}


def sandbox_from_launch_args(args: Sequence[str] | None) -> dict[str, str]:
    """Build a `SandboxCondition` wire dict from browser launch flags."""
    if args is None:
        return {"state": "unknown"}
    if "--no-sandbox" in args:
        return {"state": "disabled"}
    if any(
        flag in args
        for flag in (
            "--disable-seccomp-filter-sandbox",
            "--disable-setuid-sandbox",
            "--disable-namespace-sandbox",
        )
    ):
        return {"state": "reduced"}
    return {"state": "full"}


@dataclass(frozen=True)
class BrowserObservation:
    """Browser and driver identities read before the owner tears them down."""

    browser_processes: list[dict[str, Any]]
    engine_process: dict[str, Any] | None
    sandbox: dict[str, str]


def observe_browser(
    executable_path: str, *, chromium: bool = True
) -> BrowserObservation:
    """Inspect this driver's descendants for the launched browser."""
    pending: list[tuple[int, int | None]] = [(os.getpid(), None)]
    while sys.platform.startswith("linux") and pending:
        pid, parent = pending.pop()
        proc = Path(f"/proc/{pid}")
        try:
            if parent is not None and (proc / "exe").samefile(executable_path):
                # Chrome may rewrite argv into a single space-separated title.
                title = (proc / "cmdline").read_text(encoding="utf-8", errors="replace")
                args = re.split(r"[\0\s]+", title)
                if any(arg.startswith("--type=") for arg in args):
                    continue
                engine = (
                    read_process_identity(parent) if parent != os.getpid() else None
                )
                return BrowserObservation(
                    browser_processes=[read_process_identity(pid)],
                    engine_process=engine,
                    sandbox=sandbox_from_launch_args(
                        args if chromium and title else None
                    ),
                )
            for task in (proc / "task").iterdir():
                children = (task / "children").read_text(encoding="ascii")
                pending.extend((int(child), pid) for child in children.split())
        except OSError:
            # A subprocess exited or the host does not expose its processes.
            continue
    return BrowserObservation([], None, {"state": "unknown"})


def read_process_identity(pid: int) -> dict[str, Any]:
    """Read OS process identity (`pid`, Linux `start_time_ticks`, and `boot_id`)."""
    identity: dict[str, Any] = {"pid": int(pid)}
    if sys.platform.startswith("linux"):
        stat_text: str | None = None
        try:
            stat_text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        except OSError:
            stat_text = None
        if stat_text is not None:
            rparen = stat_text.rfind(")")
            if rparen >= 0:
                fields = stat_text[rparen + 1 :].lstrip().split()
                if len(fields) > 19 and fields[19].isdigit():
                    identity["start_time_ticks"] = int(fields[19])
        boot_id: str | None = None
        try:
            boot_id = (
                Path("/proc/sys/kernel/random/boot_id")
                .read_text(encoding="utf-8")
                .strip()
            )
        except OSError:
            boot_id = None
        if boot_id:
            identity["boot_id"] = boot_id
    return identity


def compute_steady_rate(
    delivered: int,
    first_result_ms: float | None,
    last_consumed_ms: float | None,
) -> float | None:
    """Compute steady-state pages/sec between first and last delivered results."""
    if (
        delivered < 2
        or first_result_ms is None
        or last_consumed_ms is None
        or first_result_ms < 0
        or last_consumed_ms <= first_result_ms
    ):
        return None
    return (delivered - 1) / ((last_consumed_ms - first_result_ms) / 1000.0)


def build_delivery_timing(
    delivered: int,
    first_result_ms: float | None,
    last_consumed_ms: float | None,
    close_completed_ms: float,
) -> dict[str, Any]:
    """Build a `DeliveryTiming`-compatible wire dict."""
    return {
        "first_result_ms": first_result_ms,
        "last_consumed_ms": last_consumed_ms,
        "close_completed_ms": close_completed_ms,
        "steady_rate_per_sec": compute_steady_rate(
            delivered,
            first_result_ms,
            last_consumed_ms,
        ),
    }


def build_rendered_lifetime(
    *,
    spec: Mapping[str, Any],
    engine_instance_id: str,
    browser_instance_id: str | None = None,
    engine_process: dict[str, Any] | None = None,
    sandbox: Mapping[str, str],
    browser_lifetime: str = "fresh_per_job",
    session_reuse: str = "fresh_per_job",
    browser_processes: list[dict[str, Any]] | None = None,
    open_elapsed_ms: float | None = None,
    chrome_version: str | None = None,
) -> dict[str, Any]:
    """Build a `RenderedLifetimeEvidence`-compatible wire dict."""
    settings = spec.get("extra")
    extra = settings if isinstance(settings, Mapping) else {}
    driver_proc = read_process_identity(os.getpid())
    missing_metric: dict[str, Any] = {
        "status": "missing",
        "data": {"reason": "no_samples_collected"},
    }
    lifetime: dict[str, Any] = {
        "driver_process": driver_proc,
        "engine_instance_id": engine_instance_id,
        "browser_processes": list(browser_processes or []),
        "browser_instance_ids": [browser_instance_id] if browser_instance_id else [],
        "browser_lifetime": browser_lifetime,
        "session_reuse": session_reuse,
        "requested_page_cache": parse_page_cache_mode(extra.get("page_cache")),
        "applied_page_cache": parse_page_cache_mode(extra.get("applied_page_cache")),
        "requested_browser_cache_verify": "changed",
        "applied_browser_cache_verify": "changed",
        "opening_metrics": {
            "cpu_seconds": missing_metric,
            "bytes_read": missing_metric,
            "elapsed_opening_ms": (
                {"status": "measured", "data": open_elapsed_ms}
                if open_elapsed_ms is not None
                else missing_metric
            ),
            "cache_verify_mode": "changed",
        },
        "lending_isolation": {
            "distinct_context_per_session": True,
            "lending_quarantine_respected": True,
            "borrowed_browser_preserved": True,
        },
        "sandbox": dict(sandbox),
    }
    if engine_process is not None:
        lifetime["engine_process"] = engine_process
    if chrome_version:
        lifetime["chrome_version"] = chrome_version
    return lifetime


def build_browser_trial_output(
    *,
    label: str,
    spec: Mapping[str, Any],
    items: list[dict[str, Any]],
    started: float,
    open_elapsed_ms: float,
    first_result_ms: float | None,
    last_consumed_ms: float | None,
    observation: BrowserObservation,
    chrome_version: str | None = None,
) -> dict[str, Any]:
    """Finish a job after closing its browser, driver and other owned resources."""
    close_ms = (time.perf_counter() - started) * 1000.0
    target = max(1, int(spec.get("expected_pages") or 1))
    ok = len(items) == target
    engine = observation.engine_process
    instance = (
        f"{label}-{engine['pid']}-{engine.get('start_time_ticks', '')}"
        if engine
        else next_instance_id(label)
    )
    return {
        "ok": ok,
        "error": None if ok else f"{label} fetched {len(items)}/{target} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": True,
        "elapsed_ms": close_ms,
        "delivery_timing": build_delivery_timing(
            len(items), first_result_ms, last_consumed_ms, close_ms
        ),
        "rendered_lifetime": build_rendered_lifetime(
            spec=spec,
            engine_instance_id=instance,
            engine_process=engine,
            browser_processes=observation.browser_processes,
            session_reuse=(
                "shared_within_job"
                if spec["scenario"] == "rendered"
                else "fresh_per_job"
            ),
            sandbox=observation.sandbox,
            open_elapsed_ms=open_elapsed_ms,
            chrome_version=chrome_version,
        ),
    }


def empty_handled_fields() -> dict[str, str | None]:
    """Return a 20-field `handled` record initialized with `None` values."""
    return {name: None for name, _, _ in HANDLED_FIELD_XPATHS}


def extract_handled_fields_from_lxml(doc: _XPathDocument) -> dict[str, str | None]:
    """Extract all 20 handled fields from a parsed `lxml.html` document."""
    fields: dict[str, str | None] = {}
    for name, expr, attr in HANDLED_FIELD_XPATHS:
        matches = doc.xpath(expr)
        if not matches:
            fields[name] = None
            continue
        el = matches[0]
        if attr is not None:
            raw = el.get(attr)
            fields[name] = collapse_ws(str(raw)) if raw is not None else None
        else:
            fields[name] = collapse_ws(el.text_content())
    return fields


def is_w8_scenario(scenario: object) -> bool:
    """Return True when `scenario` names a W8 anti-bot workload cell."""
    norm = str(scenario or "").strip().lower()
    return norm in ("w8-antibot", "w8") or norm.startswith(("w8-", "w8_"))


def grade_browser_build_age(
    browser_major: int,
    stable_table: Sequence[tuple[int, str]],
    *,
    default_stable: int,
    as_of: str = W8_DEFAULT_AS_OF,
) -> dict[str, Any]:
    """Grade browser major version lag against a release-date reference table."""
    eligible = [major for major, date in stable_table if date <= as_of]
    stable_major = max(eligible) if eligible else default_stable
    versions_behind = max(0, stable_major - browser_major)
    if versions_behind == 0:
        level = "current"
    elif versions_behind == 1:
        level = "info"
    elif versions_behind in (2, 3):
        level = "notice"
    else:
        level = "warning"
    return {
        "as_of": as_of,
        "browser_major": browser_major,
        "stable_major": stable_major,
        "versions_behind": versions_behind,
        "level": level,
    }


def grade_chrome_build_age(
    browser_major: int,
    as_of: str = W8_DEFAULT_AS_OF,
) -> dict[str, Any]:
    """Grade Chromium major version lag against `W8_CHROME_STABLE`."""
    return grade_browser_build_age(
        browser_major,
        W8_CHROME_STABLE,
        default_stable=159,
        as_of=as_of,
    )


def grade_firefox_build_age(
    browser_major: int,
    as_of: str = W8_DEFAULT_AS_OF,
) -> dict[str, Any]:
    """Grade Firefox major version lag against `W8_FIREFOX_STABLE`."""
    return grade_browser_build_age(
        browser_major,
        W8_FIREFOX_STABLE,
        default_stable=162,
        as_of=as_of,
    )


def parse_w8_html_records(html: str) -> list[dict[str, str]]:
    """Extract `<article class="... record ..." data-id="...">` code spans."""
    records: list[dict[str, str]] = []
    for match in _ARTICLE_RECORD_RE.finditer(html):
        rec_id, body = match.group(1), match.group(2)
        code_match = _CODE_SPAN_RE.search(body)
        if code_match:
            records.append({"id": rec_id, "code": code_match.group(1).strip()})
    return records


def extract_chrome_major(text: str, fallback: int) -> int:
    """Extract the Chromium major version integer from a UA or version string."""
    match = _CHROME_MAJOR_RE.search(text or "")
    if match:
        for group in match.groups():
            if group:
                return int(group)
    return fallback


def extract_firefox_major(text: str, fallback: int) -> int:
    """Extract the Firefox major version integer from a UA or version string."""
    match = _FIREFOX_MAJOR_RE.search(text or "")
    if match:
        for group in match.groups():
            if group:
                return int(group)
    return fallback


def extract_w8_as_of(html: str, default: str = W8_DEFAULT_AS_OF) -> str:
    """Extract `<time datetime="...">` reference date from W8 `/version` HTML."""
    match = _TIME_DATETIME_RE.search(html)
    return match.group(1) if match else default


def w8_url_pathname(url: str, fallback_path: str) -> str:
    """Return the parsed URL path component or `fallback_path`."""
    return urllib.parse.urlparse(url).path or fallback_path


def is_w8_report_page(pathname: str) -> bool:
    """Return True when `pathname` posts a terminal W8 `/reports` payload."""
    return pathname in ("/probe", "/cdp-probe") or pathname.startswith("/detectors/")


def build_inspected_item(
    data: Mapping[str, Any],
    *,
    scenario: str,
    sandbox: Mapping[str, str],
    status: int | None = None,
) -> dict[str, Any]:
    """Build the delivered item from a single post-load read of the actual page."""
    browser = scenario == "browser"
    url = data.get("url")
    parsed = urllib.parse.urlsplit(url) if isinstance(url, str) else None
    size = data.get("bytes", 0)
    navigation_status = data.get("status")
    if status is None:
        status = navigation_status
    width = data.get("width")
    height = data.get("height")
    marker = data.get("scriptMarker")
    text = data.get("mainText")
    if (
        data.get("readyState") != "complete"
        or parsed is None
        or parsed.scheme not in ("http", "https")
        or not parsed.netloc
        or type(size) is not int
        or size < 0
        or type(status) is not int
        or (status != 200 and not (browser and status == 0))
        or (navigation_status and navigation_status != status)
        or type(width) is not int
        or width <= 0
        or type(height) is not int
        or height <= 0
        or not isinstance(marker, str)
        or not marker.strip()
        or (browser and (not isinstance(text, str) or not text.strip()))
        or not isinstance(data.get("hrefs"), list)
    ):
        msg = (
            f"Invalid {scenario} page evidence for {url} (status {status}, "
            f"state {data.get('readyState')}, viewport {width}x{height}, "
            f"bytes {size}, marker present {bool(marker)}, text present {bool(text)})"
        )
        raise ValueError(msg)
    page: dict[str, object] = {
        "account": "public",
        "viewport": {"width": width, "height": height},
        "sandbox": dict(sandbox),
    }
    if not browser:
        page["public_context_marker"] = data.get("publicContextMarker")
    item = {
        "url": url,
        "status": status,
        "script_marker": marker,
        "rendered_page": page,
        "bytes": size,
    }
    if browser:
        item.update(main_text=text, format="text")
    return item


async def crawl_rendered_page_pool(
    *,
    context: _BrowserContext,
    seed_url: str,
    target_pages: int,
    concurrency: int,
    timeout_ms: int,
    started: float,
    scenario: str,
    sandbox: Mapping[str, str],
) -> tuple[list[dict[str, Any]], float | None, float | None]:
    """Drive a bounded pool of Playwright-compatible pages over a same-origin site."""
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    items: list[dict[str, Any]] = []
    visited: set[str] = {seed_url}
    queue: deque[str] = deque([seed_url])
    in_flight = 0
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    cond = asyncio.Condition()

    async def worker() -> None:
        nonlocal in_flight, first_result_ms, last_consumed_ms
        page = await context.new_page()
        try:
            while True:
                async with cond:
                    while not queue and in_flight > 0 and len(items) < target_pages:
                        await cond.wait()
                    if len(items) >= target_pages or not queue:
                        cond.notify_all()
                        return
                    current = queue.popleft()
                    in_flight += 1

                try:
                    resp = await page.goto(
                        current,
                        wait_until="load",
                        timeout=timeout_ms,
                    )
                    ev = await page.evaluate(RENDERED_PAGE_EVAL_FN)
                    item = build_inspected_item(
                        ev,
                        scenario=scenario,
                        sandbox=sandbox,
                        status=resp.status if resp is not None else None,
                    )
                    if item["url"] != current:
                        msg = f"Unexpected document URL {item['url']} for {current}"
                        raise ValueError(msg)
                    async with cond:
                        if len(items) < target_pages:
                            items.append(item)
                            now_ms = (time.perf_counter() - started) * 1000.0
                            if first_result_ms is None:
                                first_result_ms = now_ms
                            last_consumed_ms = now_ms
                        if len(items) < target_pages:
                            for raw_href in ev["hrefs"]:
                                if not isinstance(raw_href, str):
                                    continue
                                clean = normalize_in_scope_url(
                                    current, raw_href, seed_origin=seed_origin
                                )
                                if clean is not None and clean not in visited:
                                    visited.add(clean)
                                    queue.append(clean)
                            cond.notify_all()
                finally:
                    async with cond:
                        in_flight -= 1
                        cond.notify_all()
        finally:
            await page.close()

    pool_size = min(max(1, concurrency), target_pages)
    await asyncio.gather(*(worker() for _ in range(pool_size)))
    return items, first_result_ms, last_consumed_ms


def emit_ndjson(
    payload: Mapping[str, Any],
    *,
    stream: TextIO | None = None,
) -> None:
    """Write a single JSON line to `stream` (default `sys.stdout`) and flush."""
    out = sys.stdout if stream is None else stream
    out.write(json.dumps(payload) + "\n")
    out.flush()


def _arg_value(args: Sequence[str], flag: str) -> str | None:
    try:
        idx = args.index(flag)
    except ValueError:
        return None
    if idx + 1 >= len(args):
        return None
    return args[idx + 1]


def parse_adapter_cli_args(
    argv: Sequence[str] | None = None,
) -> tuple[bool, Path | None, Path | None]:
    """Parse symmetric `--warm` or `--spec <in> --out <out>` adapter CLI flags."""
    raw_args = list(sys.argv[1:] if argv is None else argv)
    warm = "--warm" in raw_args
    spec_raw = _arg_value(raw_args, "--spec")
    out_raw = _arg_value(raw_args, "--out")
    return (
        warm,
        Path(spec_raw) if spec_raw else None,
        Path(out_raw) if out_raw else None,
    )


def run_sync_warm_loop(
    run_trial: Callable[[dict[str, Any]], dict[str, Any]],
    *,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    on_before_quit: Callable[[], None] | None = None,
    ignore_invalid_json: bool = False,
) -> int:
    """Serve the symmetric warm NDJSON loop synchronously (`ready`/`run`/`quit`)."""
    in_stream = sys.stdin if stdin is None else stdin
    out_stream = sys.stdout if stdout is None else stdout
    emit_ndjson(
        {"type": "ready", "protocol": WARM_PROTOCOL_VERSION, "pid": os.getpid()},
        stream=out_stream,
    )
    for raw_line in in_stream:
        line = raw_line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            if ignore_invalid_json:
                continue
            raise
        kind = msg.get("type")
        if kind == "quit":
            if on_before_quit is not None:
                on_before_quit()
            return 0
        if kind == "run":
            req_id = msg.get("id")
            try:
                result = run_trial(msg["spec"])
                emit_ndjson(
                    {"type": "done", "id": req_id, "result": result},
                    stream=out_stream,
                )
            except Exception as exc:
                emit_ndjson(
                    {"type": "error", "id": req_id, "message": str(exc)},
                    stream=out_stream,
                )
    return 0


async def run_async_warm_loop(
    run_trial: Callable[[dict[str, Any]], Awaitable[dict[str, Any]]],
    *,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    read_stdin_in_executor: bool = False,
    ignore_invalid_json: bool = False,
) -> int:
    """Serve the symmetric warm NDJSON loop asynchronously."""
    in_stream = sys.stdin if stdin is None else stdin
    out_stream = sys.stdout if stdout is None else stdout
    emit_ndjson(
        {"type": "ready", "protocol": WARM_PROTOCOL_VERSION, "pid": os.getpid()},
        stream=out_stream,
    )
    loop = asyncio.get_running_loop() if read_stdin_in_executor else None
    while True:
        if loop is not None:
            raw_line = await loop.run_in_executor(None, in_stream.readline)
        else:
            raw_line = in_stream.readline()
        if not raw_line:
            break
        line = raw_line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            if ignore_invalid_json:
                continue
            raise
        kind = msg.get("type")
        if kind == "quit":
            break
        if kind == "run":
            req_id = msg.get("id")
            try:
                result = await run_trial(msg["spec"])
                emit_ndjson(
                    {"type": "done", "id": req_id, "result": result},
                    stream=out_stream,
                )
            except Exception as exc:
                emit_ndjson(
                    {"type": "error", "id": req_id, "message": str(exc)},
                    stream=out_stream,
                )
    return 0


def run_sync_adapter_cli(
    run_trial: Callable[[dict[str, Any]], dict[str, Any]],
    *,
    argv: Sequence[str] | None = None,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    redirect_stdout_to_stderr: bool = False,
    usage: str = "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n",
    on_warm_start: Callable[[], None] | None = None,
    ignore_invalid_json: bool = False,
) -> int:
    """Run a synchronous competitor adapter in `--warm` or `--spec`/`--out` mode."""
    err_stream = sys.stderr if stderr is None else stderr
    proto_out = sys.stdout if stdout is None else stdout
    saved_stdout = sys.stdout
    if redirect_stdout_to_stderr:
        sys.stdout = err_stream
    try:
        warm, spec_path, out_path = parse_adapter_cli_args(argv)
        if warm:
            if on_warm_start is not None:
                on_warm_start()
            return run_sync_warm_loop(
                run_trial,
                stdin=stdin,
                stdout=proto_out,
                ignore_invalid_json=ignore_invalid_json,
            )
        if spec_path is None or out_path is None:
            err_stream.write(usage)
            return 2
        spec = json.loads(spec_path.read_text(encoding="utf-8"))
        result = run_trial(spec)
        out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
        return 0
    finally:
        if redirect_stdout_to_stderr:
            sys.stdout = saved_stdout


def run_async_adapter_cli(
    run_trial: Callable[
        [dict[str, Any], str | None], Coroutine[Any, Any, dict[str, Any]]
    ],
    *,
    warm_prefix: str | None = None,
    on_warm_start: Callable[[], None] | None = None,
    argv: Sequence[str] | None = None,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    redirect_stdout_to_stderr: bool = False,
    usage: str = "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n",
    ignore_invalid_json: bool = False,
) -> int:
    """Run an `asyncio` competitor adapter in `--warm` or `--spec`/`--out` mode."""
    err_stream = sys.stderr if stderr is None else stderr
    proto_out = sys.stdout if stdout is None else stdout
    saved_stdout = sys.stdout
    if redirect_stdout_to_stderr:
        sys.stdout = err_stream
    try:
        warm, spec_path, out_path = parse_adapter_cli_args(argv)
        if warm:

            async def _warm_entry() -> int:
                if on_warm_start is not None:
                    on_warm_start()
                warm_id = next_instance_id(warm_prefix) if warm_prefix else None
                return await run_async_warm_loop(
                    lambda spec: run_trial(spec, warm_id),
                    stdin=stdin,
                    stdout=proto_out,
                    ignore_invalid_json=ignore_invalid_json,
                )

            return asyncio.run(_warm_entry())
        if spec_path is None or out_path is None:
            err_stream.write(usage)
            return 2
        spec = json.loads(spec_path.read_text(encoding="utf-8"))
        result = asyncio.run(run_trial(spec, None))
        out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
        return 0
    finally:
        if redirect_stdout_to_stderr:
            sys.stdout = saved_stdout


def run_pod_adapter_cli(
    create_pod: Callable[[str, int], _PodT],
    execute_trial: Callable[[_PodT, dict[str, Any], str | None, bool], dict[str, Any]],
    *,
    warm_prefix: str | None = None,
    argv: Sequence[str] | None = None,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    usage: str = "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n",
) -> int:
    """Run a container-pod competitor adapter with guaranteed pod teardown."""
    err_stream = sys.stderr if stderr is None else stderr
    proto_out = sys.stdout if stdout is None else stdout
    warm, spec_path, out_path = parse_adapter_cli_args(argv)
    if warm:
        pod = create_pod("127.0.0.1", 80)
        warm_id = next_instance_id(warm_prefix) if warm_prefix else None
        try:

            def _run_warm_one(spec: dict[str, Any]) -> dict[str, Any]:
                pod.tracker.reset_window()
                return execute_trial(pod, spec, warm_id, False)

            return run_sync_warm_loop(
                _run_warm_one,
                stdin=stdin,
                stdout=proto_out,
            )
        finally:
            pod.close()

    if spec_path is None or out_path is None:
        err_stream.write(usage)
        return 2

    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    pg_host, pg_port = parse_host_port(str(spec.get("proving_ground_addr") or ""))
    pod = create_pod(pg_host, pg_port)
    try:
        result = execute_trial(pod, spec, None, True)
    finally:
        pod.close()
    out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0
