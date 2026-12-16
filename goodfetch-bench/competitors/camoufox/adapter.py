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
import sys
import time
import urllib.parse
from pathlib import Path
from typing import TYPE_CHECKING, Any

from camoufox.async_api import AsyncCamoufox

if TYPE_CHECKING:
    from playwright.async_api import Page, Response

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt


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


async def _goto_w8_page(
    page: Page,
    url: str,
    task_path: str,
    timeout_ms: int,
    report_tracker: _W8ReportTracker,
) -> Response | None:
    pathname = rt.w8_url_pathname(url, task_path)
    report_event = (
        report_tracker.arm(pathname) if rt.is_w8_report_page(pathname) else None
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
    pg_host, pg_port = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    sandbox = rt.sandbox_from_require(extra.get("require_sandbox") is not False)
    raw_plan = extra.get("w8_plan")
    plan = (
        raw_plan
        if isinstance(raw_plan, list) and raw_plan
        else list(rt.W8_DEFAULT_PLAN)
    )
    url_overrides = extra.get("w8_task_urls")
    overrides = url_overrides if isinstance(url_overrides, dict) else {}

    browser_instance_id = rt.next_instance_id("camoufox-browser")
    engine_instance_id = warm_engine_instance_id or rt.next_instance_id("camoufox-cold")
    observed_major = 162
    observed_ua: str | None = None
    observed_as_of = rt.W8_DEFAULT_AS_OF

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
                                observed_major = rt.extract_firefox_major(ua_val, 162)
                            observed_as_of = rt.extract_w8_as_of(
                                html, default=observed_as_of
                            )
                            age = rt.grade_firefox_build_age(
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
                            records = rt.parse_w8_html_records(html)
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
        "build_age": rt.grade_firefox_build_age(observed_major, observed_as_of),
    }
    for item in items:
        item["fields"]["access_dimensions"] = dimensions
        if observed_ua is not None:
            item["fields"]["user_agent"] = observed_ua

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    target_pages = max(1, int(spec.get("expected_pages") or len(plan)))
    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None
        if ok
        else f"Camoufox completed {len(items)}/{target_pages} W8 tasks",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": launched,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            len(items), first_result_ms, last_consumed_ms, close_completed_ms
        ),
        "rendered_lifetime": rt.build_rendered_lifetime(
            spec=spec,
            engine_instance_id=engine_instance_id,
            browser_instance_id=browser_instance_id,
            sandbox=sandbox,
            open_elapsed_ms=open_elapsed_ms,
        ),
    }


async def _run_trial(
    spec: dict[str, Any],
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    if rt.is_w8_scenario(spec.get("scenario")):
        return await _run_w8_trial(spec, started, warm_engine_instance_id)
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    concurrency = max(1, int(spec.get("concurrency") or 4))
    timeout_ms = max(10_000, int(spec.get("timeout_ms") or 60_000))
    seed_url = str(spec["seed_url"])
    pg_host, pg_port = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    sandbox = rt.sandbox_from_require(extra.get("require_sandbox") is not False)

    browser_instance_id = rt.next_instance_id("camoufox-browser")
    engine_instance_id = warm_engine_instance_id or rt.next_instance_id("camoufox-cold")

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
                (
                    items,
                    first_result_ms,
                    last_consumed_ms,
                ) = await rt.crawl_rendered_page_pool(
                    context=context,
                    seed_url=seed_url,
                    target_pages=target_pages,
                    concurrency=concurrency,
                    timeout_ms=timeout_ms,
                    started=started,
                    viewport=viewport,
                    account=account,
                    sandbox=sandbox,
                )
            finally:
                await context.close()
    finally:
        proxy_server.close()
        await proxy_server.wait_closed()

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None if ok else f"Camoufox fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": launched,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            len(items), first_result_ms, last_consumed_ms, close_completed_ms
        ),
        "rendered_lifetime": rt.build_rendered_lifetime(
            spec=spec,
            engine_instance_id=engine_instance_id,
            browser_instance_id=browser_instance_id,
            sandbox=sandbox,
            open_elapsed_ms=open_elapsed_ms,
        ),
    }


def main() -> int:
    """Entry point for cold (`--spec`/`--out`) and warm (`--warm`) modes."""
    return rt.run_async_adapter_cli(
        _run_trial,
        warm_prefix="camoufox-warm",
        redirect_stdout_to_stderr=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
