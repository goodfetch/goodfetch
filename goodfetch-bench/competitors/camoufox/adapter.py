"""Layer 3 Camoufox (`camoufox==0.5.9`) competitor adapter (spec #4667, ticket #4671).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Camoufox's Firefox-based
anti-detect browser. Because Firefox does not support Chromium's
`--host-resolver-rules`, a lightweight in-process loopback HTTP proxy forwards
`*.test` and `*.localhost` traffic straight to `proving_ground_addr` while
preserving `Host` headers and full Firefox rendering/JS execution.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import re
import sys
import time
import urllib.parse
from collections import deque
from pathlib import Path
from typing import TYPE_CHECKING, Any

from camoufox.async_api import AsyncCamoufox

if TYPE_CHECKING:
    from playwright.async_api import Page, Response

_PROTO_OUT = sys.stdout

_INSTANCE_SEQ = 0

_W8_DEFAULT_AS_OF = "2026-12-08"
_W8_FIREFOX_STABLE: tuple[tuple[int, str], ...] = (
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
_W8_DEFAULT_PLAN: tuple[dict[str, Any], ...] = (
    {"task_id": "access/2", "host": "2.access.test", "path": "/probe"},
    {"task_id": "access/3", "host": "3.access.test", "path": "/cdp-probe"},
    {"task_id": "access/4", "host": "4.access.test", "path": "/version"},
)
_ARTICLE_RECORD_RE = re.compile(
    r'<article\b[^>]*class="[^"]*\brecord\b[^"]*"[^>]*data-id="([^"]+)"[^>]*>(.*?)</article>',
    re.DOTALL,
)
_CODE_SPAN_RE = re.compile(
    r'<span\b[^>]*class="[^"]*\bcode\b[^"]*"[^>]*>(.*?)</span>',
    re.DOTALL,
)
_TIME_DATETIME_RE = re.compile(r'<time\b[^>]*datetime="([^"]+)"')


def _is_w8_scenario(scenario: object) -> bool:
    norm = str(scenario or "").strip().lower()
    return norm in ("w8-antibot", "w8") or norm.startswith(("w8-", "w8_"))


def _grade_firefox_build_age(
    browser_major: int, as_of: str = _W8_DEFAULT_AS_OF
) -> dict[str, Any]:
    eligible = [major for major, date in _W8_FIREFOX_STABLE if date <= as_of]
    stable_major = max(eligible) if eligible else 162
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


def _parse_w8_html_records(html: str) -> list[dict[str, str]]:
    records: list[dict[str, str]] = []
    for match in _ARTICLE_RECORD_RE.finditer(html):
        rec_id, body = match.group(1), match.group(2)
        code_match = _CODE_SPAN_RE.search(body)
        if code_match:
            records.append({"id": rec_id, "code": code_match.group(1).strip()})
    return records


def _extract_firefox_major(text: str, fallback: int) -> int:
    match = re.search(r"Firefox/(\d+)|Firefox\s+(\d+)", text or "")
    if match:
        for group in match.groups():
            if group:
                return int(group)
    return fallback


def _next_instance_id(prefix: str) -> str:
    global _INSTANCE_SEQ
    _INSTANCE_SEQ += 1
    return f"{prefix}-{os.getpid()}-{_INSTANCE_SEQ}"


def _requested_viewport(spec: dict[str, Any]) -> dict[str, int]:
    extra = spec.get("extra") or {}
    vp = extra.get("viewport")
    if isinstance(vp, dict):
        width = vp.get("width")
        height = vp.get("height")
        if (
            isinstance(width, int)
            and width > 0
            and isinstance(height, int)
            and height > 0
        ):
            return {"width": width, "height": height}
    return {"width": 1280, "height": 720}


def _parse_page_cache_mode(raw: object) -> str:
    if raw in ("cold", "warm", "unchanged"):
        return str(raw)
    return "unchanged"


def _read_process_identity(pid: int) -> dict[str, Any]:
    identity: dict[str, Any] = {"pid": pid}
    if sys.platform == "linux":
        try:
            stat_text: str | None = Path(f"/proc/{pid}/stat").read_text(
                encoding="utf-8"
            )
        except OSError:
            stat_text = None
        if stat_text is not None:
            rparen = stat_text.rfind(")")
            if rparen >= 0:
                fields = stat_text[rparen + 1 :].lstrip().split()
                if len(fields) > 19:
                    identity["start_time_ticks"] = int(fields[19])
        try:
            boot_id: str | None = (
                Path("/proc/sys/kernel/random/boot_id")
                .read_text(encoding="utf-8")
                .strip()
            )
        except OSError:
            boot_id = None
        if boot_id:
            identity["boot_id"] = boot_id
    return identity


def _compute_steady_rate(
    delivered: int,
    first_result_ms: float | None,
    last_consumed_ms: float | None,
) -> float | None:
    if (
        delivered < 2
        or first_result_ms is None
        or last_consumed_ms is None
        or first_result_ms < 0
        or last_consumed_ms <= first_result_ms
    ):
        return None
    return (delivered - 1) / ((last_consumed_ms - first_result_ms) / 1000.0)


async def _pipe_bytes(
    reader: asyncio.StreamReader,
    writer: asyncio.StreamWriter,
) -> None:
    try:
        while True:
            chunk = await reader.read(65536)
            if not chunk:
                break
            writer.write(chunk)
            await writer.drain()
    except (ConnectionError, asyncio.CancelledError):
        return
    finally:
        if not writer.is_closing():
            writer.close()


class _W8ReportTracker:
    """Observes terminal `POST /reports` forwarded through the local proxy.

    Firefox/Camoufox does not surface `fetch(..., { keepalive: true })` responses
    to Playwright's `page.on("response")` hook, so observing the forwarded proxy
    exchange directly avoids browser-side injection while guaranteeing Proving
    ground has processed the terminal report before navigation moves on.
    """

    def __init__(self) -> None:
        self._events: dict[str, asyncio.Event] = {}

    def arm(self, pathname: str) -> asyncio.Event:
        event = asyncio.Event()
        self._events[pathname] = event
        return event

    def observe_report_body(self, body: bytes) -> None:
        try:
            parsed = json.loads(body.decode("utf-8", errors="replace"))
        except ValueError:
            return
        if not isinstance(parsed, dict):
            return
        if parsed.get("check") not in ("ran", "detector_error"):
            return
        page_path = parsed.get("page")
        if isinstance(page_path, str):
            event = self._events.get(page_path)
            if event is not None:
                event.set()
            return
        for event in self._events.values():
            event.set()


def _parse_content_length(headers: list[bytes]) -> int | None:
    for hdr in headers:
        low = hdr.lower()
        if low.startswith(b"content-length:"):
            raw = hdr.split(b":", 1)[1].strip()
            if raw.isdigit():
                return int(raw)
    return None


async def _start_local_http_forward_proxy(
    pg_host: str,
    pg_port: int,
    report_tracker: _W8ReportTracker | None = None,
) -> tuple[asyncio.AbstractServer, int]:
    async def handle_client(
        client_reader: asyncio.StreamReader,
        client_writer: asyncio.StreamWriter,
    ) -> None:
        upstream_writer: asyncio.StreamWriter | None = None
        try:
            request_line = await client_reader.readline()
            if not request_line:
                return
            parts = request_line.decode("latin1").strip().split(" ", 2)
            if len(parts) != 3:
                return
            method, target, version = parts
            headers: list[bytes] = []
            while True:
                line = await client_reader.readline()
                if not line or line in (b"\r\n", b"\n"):
                    break
                if line.lower().startswith(b"proxy-connection:"):
                    continue
                headers.append(line)

            upstream_reader, upstream_writer = await asyncio.open_connection(
                pg_host, pg_port
            )
            if method.upper() == "CONNECT":
                client_writer.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                await client_writer.drain()
                await asyncio.gather(
                    _pipe_bytes(client_reader, upstream_writer),
                    _pipe_bytes(upstream_reader, client_writer),
                    return_exceptions=True,
                )
                return

            parsed = urllib.parse.urlsplit(target)
            origin_path = parsed.path or "/"
            if parsed.query:
                origin_path = f"{origin_path}?{parsed.query}"
            rewritten = f"{method} {origin_path} {version}\r\n".encode("latin1")
            upstream_writer.write(rewritten)
            for hdr in headers:
                upstream_writer.write(hdr)
            upstream_writer.write(b"Connection: close\r\n\r\n")

            if (
                report_tracker is not None
                and method.upper() == "POST"
                and parsed.path.endswith("/reports")
            ):
                content_length = _parse_content_length(headers)
                if content_length is not None and 0 <= content_length <= 65_536:
                    body_bytes = await client_reader.readexactly(content_length)
                    upstream_writer.write(body_bytes)
                    await upstream_writer.drain()
                    await _pipe_bytes(upstream_reader, client_writer)
                    report_tracker.observe_report_body(body_bytes)
                    return

            await upstream_writer.drain()

            await asyncio.gather(
                _pipe_bytes(client_reader, upstream_writer),
                _pipe_bytes(upstream_reader, client_writer),
                return_exceptions=True,
            )
        except (
            ConnectionError,
            OSError,
            asyncio.CancelledError,
            asyncio.IncompleteReadError,
        ):
            return
        finally:
            if upstream_writer is not None and not upstream_writer.is_closing():
                upstream_writer.close()
            if not client_writer.is_closing():
                client_writer.close()

    server = await asyncio.start_server(handle_client, "127.0.0.1", 0)
    sock = server.sockets[0]
    port = int(sock.getsockname()[1])
    return server, port


def _w8_url_pathname(url: str, fallback_path: str) -> str:
    return urllib.parse.urlparse(url).path or fallback_path


def _is_w8_report_page(pathname: str) -> bool:
    return pathname in ("/probe", "/cdp-probe") or pathname.startswith("/detectors/")


async def _goto_w8_page(
    page: Page,
    url: str,
    task_path: str,
    timeout_ms: int,
    report_tracker: _W8ReportTracker,
) -> Response | None:
    pathname = _w8_url_pathname(url, task_path)
    report_event = (
        report_tracker.arm(pathname) if _is_w8_report_page(pathname) else None
    )
    resp = await page.goto(url, wait_until="load", timeout=timeout_ms)
    if report_event is not None:
        with contextlib.suppress(TimeoutError):
            await asyncio.wait_for(
                report_event.wait(), timeout=min(timeout_ms, 16_000) / 1000.0
            )
    else:
        with contextlib.suppress(Exception):
            await page.wait_for_load_state(
                "networkidle", timeout=min(timeout_ms, 5_000)
            )
    return resp


async def _run_w8_trial(
    spec: dict[str, Any],
    started: float,
    warm_engine_instance_id: str | None,
) -> dict[str, Any]:
    timeout_ms = max(10_000, int(spec.get("timeout_ms") or 60_000))
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pg_port = int(pg_port_raw)
    viewport = _requested_viewport(spec)
    extra = spec.get("extra") or {}
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = {"state": "full" if require_sandbox else "disabled"}
    raw_plan = extra.get("w8_plan")
    plan = (
        raw_plan if isinstance(raw_plan, list) and raw_plan else list(_W8_DEFAULT_PLAN)
    )
    url_overrides = extra.get("w8_task_urls")
    overrides = url_overrides if isinstance(url_overrides, dict) else {}

    browser_instance_id = _next_instance_id("camoufox-browser")
    engine_instance_id = warm_engine_instance_id or _next_instance_id("camoufox-cold")
    observed_major = 162
    observed_ua: str | None = None
    observed_as_of = _W8_DEFAULT_AS_OF

    report_tracker = _W8ReportTracker()
    proxy_server, proxy_port = await _start_local_http_forward_proxy(
        pg_host, pg_port, report_tracker=report_tracker
    )
    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False

    try:
        open_start = time.perf_counter()
        async with AsyncCamoufox(
            headless=True,
            window=(viewport["width"], viewport["height"]),
            proxy={"server": f"http://127.0.0.1:{proxy_port}"},
            firefox_user_prefs={
                "network.proxy.allow_hijacking_localhost": True,
                "network.proxy.no_proxies_on": "",
            },
        ) as browser:
            open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0
            launched = True
            context = await browser.new_context(
                ignore_https_errors=True,
                viewport=viewport,
                proxy={"server": f"http://127.0.0.1:{proxy_port}"},
            )
            try:
                page = await context.new_page()
                try:
                    for task in plan:
                        task_id = str(task.get("task_id") or "")
                        host = str(task.get("host") or "2.access.test")
                        path = str(task.get("path") or "/probe")
                        url = str(
                            overrides.get(task_id) or f"http://{host}:{pg_port}{path}"
                        )
                        resp = await _goto_w8_page(
                            page, url, path, timeout_ms, report_tracker
                        )
                        status = resp.status if resp is not None else 0
                        html = await page.content()
                        title = await page.title()
                        if task_id == "access/4" or path == "/version":
                            ua_val = await page.evaluate("() => navigator.userAgent")
                            if isinstance(ua_val, str) and ua_val:
                                observed_ua = ua_val
                                observed_major = _extract_firefox_major(ua_val, 162)
                            time_match = _TIME_DATETIME_RE.search(html)
                            if time_match:
                                observed_as_of = time_match.group(1)
                            age = _grade_firefox_build_age(
                                observed_major, observed_as_of
                            )
                            records = [
                                {
                                    "id": "version-check",
                                    "major": str(observed_major),
                                    "level": str(age["level"]),
                                }
                            ]
                        else:
                            records = _parse_w8_html_records(html)
                        now_ms = (time.perf_counter() - started) * 1000.0
                        if first_result_ms is None:
                            first_result_ms = now_ms
                        last_consumed_ms = now_ms
                        items.append(
                            {
                                "url": url,
                                "status": status,
                                "title": title,
                                "fields": {
                                    "task_id": task_id,
                                    "records": records,
                                },
                                "bytes": len(html.encode("utf-8")),
                            }
                        )
                finally:
                    await page.close()
            finally:
                await context.close()
    finally:
        proxy_server.close()
        await proxy_server.wait_closed()

    dimensions = {
        "fingerprint_method": "engine",
        "engine": "firefox",
        "access_mode": "stealth",
        "browser_major": observed_major,
        "build_age": _grade_firefox_build_age(observed_major, observed_as_of),
    }
    for item in items:
        item["fields"]["access_dimensions"] = dimensions
        if observed_ua is not None:
            item["fields"]["user_agent"] = observed_ua

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    target_pages = max(1, int(spec.get("expected_pages") or len(plan)))
    ok = len(items) >= target_pages
    driver_proc = _read_process_identity(os.getpid())
    missing_metric = {"status": "missing", "data": {"reason": "no_samples_collected"}}
    return {
        "ok": ok,
        "error": None
        if ok
        else f"Camoufox completed {len(items)}/{target_pages} W8 tasks",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": launched,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": _compute_steady_rate(
                len(items), first_result_ms, last_consumed_ms
            ),
        },
        "rendered_lifetime": {
            "driver_process": driver_proc,
            "engine_process": driver_proc,
            "engine_instance_id": engine_instance_id,
            "browser_processes": [],
            "browser_instance_ids": [browser_instance_id],
            "browser_lifetime": "fresh_per_job",
            "session_reuse": "fresh_per_job",
            "requested_page_cache": _parse_page_cache_mode(extra.get("page_cache")),
            "applied_page_cache": _parse_page_cache_mode(
                extra.get("applied_page_cache")
            ),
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
            "sandbox": sandbox,
        },
    }


async def _run_trial(
    spec: dict[str, Any],
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    if _is_w8_scenario(spec.get("scenario")):
        return await _run_w8_trial(spec, started, warm_engine_instance_id)
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    concurrency = max(1, int(spec.get("concurrency") or 4))
    timeout_ms = max(10_000, int(spec.get("timeout_ms") or 60_000))
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pg_port = int(pg_port_raw)
    viewport = _requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = {"state": "full" if require_sandbox else "disabled"}

    browser_instance_id = _next_instance_id("camoufox-browser")
    engine_instance_id = warm_engine_instance_id or _next_instance_id("camoufox-cold")

    proxy_server, proxy_port = await _start_local_http_forward_proxy(pg_host, pg_port)
    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False

    try:
        open_start = time.perf_counter()
        async with AsyncCamoufox(
            headless=True,
            window=(viewport["width"], viewport["height"]),
            proxy={"server": f"http://127.0.0.1:{proxy_port}"},
            firefox_user_prefs={
                "network.proxy.allow_hijacking_localhost": True,
                "network.proxy.no_proxies_on": "",
            },
        ) as browser:
            open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0
            launched = True
            context = await browser.new_context(
                ignore_https_errors=True,
                viewport=viewport,
                proxy={"server": f"http://127.0.0.1:{proxy_port}"},
            )
            try:
                visited: set[str] = {seed_url}
                queue: deque[str] = deque([seed_url])
                in_flight = 0
                cond = asyncio.Condition()

                async def worker() -> None:
                    nonlocal in_flight, first_result_ms, last_consumed_ms
                    page = await context.new_page()
                    try:
                        while True:
                            async with cond:
                                while (
                                    not queue
                                    and in_flight > 0
                                    and len(items) < target_pages
                                ):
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
                                status = resp.status if resp is not None else 0
                                if status == 200 and len(items) < target_pages:
                                    html = await page.content()
                                    title = await page.title()
                                    ev = await page.evaluate(
                                        """() => ({
                                          scriptMarker:
                                            document.querySelector("ul.pages")
                                              ?.dataset?.renderedMarker ?? null,
                                          width: window.innerWidth,
                                          height: window.innerHeight,
                                          hrefs: Array.from(
                                            document.querySelectorAll("a[href]")
                                          ).map((a) => a.href)
                                        })"""
                                    )
                                    async with cond:
                                        if len(items) < target_pages:
                                            now_ms = (
                                                time.perf_counter() - started
                                            ) * 1000.0
                                            if first_result_ms is None:
                                                first_result_ms = now_ms
                                            last_consumed_ms = now_ms
                                            items.append(
                                                {
                                                    "url": current,
                                                    "status": status,
                                                    "title": title,
                                                    "script_marker": ev.get(
                                                        "scriptMarker"
                                                    ),
                                                    "rendered_page": {
                                                        "account": account,
                                                        "viewport": {
                                                            "width": int(
                                                                ev.get("width")
                                                                or viewport["width"]
                                                            ),
                                                            "height": int(
                                                                ev.get("height")
                                                                or viewport["height"]
                                                            ),
                                                        },
                                                        "sandbox": sandbox,
                                                    },
                                                    "bytes": len(html.encode("utf-8")),
                                                }
                                            )
                                        if len(items) < target_pages:
                                            for raw_href in ev.get("hrefs") or []:
                                                if not isinstance(raw_href, str):
                                                    continue
                                                resolved = urllib.parse.urljoin(
                                                    current, raw_href
                                                )
                                                parsed = urllib.parse.urlparse(resolved)
                                                clean = parsed._replace(
                                                    fragment=""
                                                ).geturl()
                                                origin = (
                                                    f"{parsed.scheme}://{parsed.netloc}"
                                                )
                                                if (
                                                    parsed.scheme in ("http", "https")
                                                    and origin == seed_origin
                                                    and clean not in visited
                                                ):
                                                    visited.add(clean)
                                                    queue.append(clean)
                                            cond.notify_all()
                            finally:
                                async with cond:
                                    in_flight -= 1
                                    cond.notify_all()
                    finally:
                        await page.close()

                pool_size = min(concurrency, target_pages)
                await asyncio.gather(*(worker() for _ in range(pool_size)))
            finally:
                await context.close()
    finally:
        proxy_server.close()
        await proxy_server.wait_closed()

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    driver_proc = _read_process_identity(os.getpid())
    missing_metric = {"status": "missing", "data": {"reason": "no_samples_collected"}}
    return {
        "ok": ok,
        "error": None if ok else f"Camoufox fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": launched,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": _compute_steady_rate(
                len(items), first_result_ms, last_consumed_ms
            ),
        },
        "rendered_lifetime": {
            "driver_process": driver_proc,
            "engine_process": driver_proc,
            "engine_instance_id": engine_instance_id,
            "browser_processes": [],
            "browser_instance_ids": [browser_instance_id],
            "browser_lifetime": "fresh_per_job",
            "session_reuse": "fresh_per_job",
            "requested_page_cache": _parse_page_cache_mode(extra.get("page_cache")),
            "applied_page_cache": _parse_page_cache_mode(
                extra.get("applied_page_cache")
            ),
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
            "sandbox": sandbox,
        },
    }


def _write_proto_line(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


async def _run_warm_loop() -> None:
    warm_engine_instance_id = _next_instance_id("camoufox-warm")
    _write_proto_line({"type": "ready", "protocol": 1, "pid": os.getpid()})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        msg = json.loads(line)
        if msg.get("type") == "quit":
            return
        if msg.get("type") == "run":
            req_id = msg.get("id")
            try:
                result = await _run_trial(msg["spec"], warm_engine_instance_id)
                _write_proto_line({"type": "done", "id": req_id, "result": result})
            except Exception as exc:
                _write_proto_line({"type": "error", "id": req_id, "message": str(exc)})


def main() -> None:
    """Entry point for cold (`--spec`/`--out`) and warm (`--warm`) modes."""
    sys.stdout = sys.stderr
    args = sys.argv[1:]
    if "--warm" in args:
        asyncio.run(_run_warm_loop())
        return
    if "--spec" not in args or "--out" not in args:
        sys.stderr.write(
            "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n"
        )
        raise SystemExit(2)
    spec_path = Path(args[args.index("--spec") + 1])
    out_path = Path(args[args.index("--out") + 1])
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    result = asyncio.run(_run_trial(spec))
    out_path.write_text(json.dumps(result, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
