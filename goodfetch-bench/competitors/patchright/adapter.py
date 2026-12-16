"""Layer 3 Patchright (`patchright==1.64.4`) competitor adapter (#4667, #4671).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Patchright's stealth-patched
Playwright Chromium driver on the canonical `CHROME_BIN` with strict version parity.
"""

from __future__ import annotations

import contextlib
import json
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

from patchright.async_api import async_playwright

if TYPE_CHECKING:
    from patchright.async_api import Page, Response

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt


def _is_w8_terminal_report_response(res: Response, expected_pathname: str) -> bool:
    req = res.request
    if req.method != "POST":
        return False
    if not rt.w8_url_pathname(res.url, "").endswith("/reports"):
        return False
    body = req.post_data or ""
    try:
        parsed = json.loads(body)
        if not isinstance(parsed, dict):
            return False
        if parsed.get("check") not in ("ran", "detector_error"):
            return False
        page_path = parsed.get("page")
        return not isinstance(page_path, str) or page_path == expected_pathname
    except (TypeError, ValueError):
        return '"ran"' in body or '"detector_error"' in body


async def _goto_w8_page(
    page: Page, url: str, task_path: str, timeout_ms: int
) -> Response | None:
    pathname = rt.w8_url_pathname(url, task_path)
    if rt.is_w8_report_page(pathname):
        resp: Response | None = None
        try:
            async with page.expect_response(
                lambda res: _is_w8_terminal_report_response(res, pathname),
                timeout=min(timeout_ms, 16_000),
            ):
                resp = await page.goto(url, wait_until="load", timeout=timeout_ms)
        except Exception as exc:
            if resp is None:
                raise
            if (
                "Timeout" not in type(exc).__name__
                and "timeout" not in str(exc).lower()
            ):
                raise
        return resp
    resp = await page.goto(url, wait_until="load", timeout=timeout_ms)
    with contextlib.suppress(Exception):
        await page.wait_for_load_state("networkidle", timeout=min(timeout_ms, 5_000))
    return resp


async def _run_w8_trial(
    spec: dict[str, Any],
    started: float,
    warm_engine_instance_id: str | None,
) -> dict[str, Any]:
    chrome_info = rt.resolve_canonical_chrome(spec)
    timeout_ms = max(5000, int(spec.get("timeout_ms") or 30_000))
    host_ip, pg_port = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = rt.sandbox_from_require(require_sandbox)
    raw_plan = extra.get("w8_plan")
    plan = (
        raw_plan
        if isinstance(raw_plan, list) and raw_plan
        else list(rt.W8_DEFAULT_PLAN)
    )
    url_overrides = extra.get("w8_task_urls")
    overrides = url_overrides if isinstance(url_overrides, dict) else {}

    launch_args = [
        f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}"
    ]
    if not require_sandbox:
        launch_args.append("--no-sandbox")

    browser_instance_id = rt.next_instance_id("patchright-browser")
    engine_instance_id = warm_engine_instance_id or rt.next_instance_id(
        "patchright-cold"
    )
    fallback_major = rt.extract_chrome_major(chrome_info.version_string, 159)
    observed_major = fallback_major
    observed_ua: str | None = None
    observed_as_of = rt.W8_DEFAULT_AS_OF

    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False

    async with async_playwright() as pw:
        open_start = time.perf_counter()
        browser = await pw.chromium.launch(
            headless=True,
            executable_path=chrome_info.executable_path,
            args=launch_args,
        )
        open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0
        launched = True
        try:
            rt.assert_launched_chrome_parity(browser.version, chrome_info, "Patchright")
            context = await browser.new_context(
                ignore_https_errors=True,
                viewport=viewport,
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
                        resp = await _goto_w8_page(page, url, path, timeout_ms)
                        status = resp.status if resp is not None else 0
                        html = await page.content()
                        title = await page.title()
                        if task_id == "access/4" or path == "/version":
                            ua_val = await page.evaluate("() => navigator.userAgent")
                            if isinstance(ua_val, str) and ua_val:
                                observed_ua = ua_val
                                observed_major = rt.extract_chrome_major(
                                    ua_val, fallback_major
                                )
                            observed_as_of = rt.extract_w8_as_of(
                                html, default=observed_as_of
                            )
                            age = rt.grade_chrome_build_age(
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
            await browser.close()

    dimensions = {
        "fingerprint_method": "engine",
        "engine": "chromium",
        "access_mode": "stealth",
        "browser_major": observed_major,
        "build_age": rt.grade_chrome_build_age(observed_major, observed_as_of),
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
        else f"Patchright completed {len(items)}/{target_pages} W8 tasks",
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
            chrome_version=chrome_info.version_string,
        ),
    }


async def _run_trial(
    spec: dict[str, Any],
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    if rt.is_w8_scenario(spec.get("scenario")):
        return await _run_w8_trial(spec, started, warm_engine_instance_id)
    chrome_info = rt.resolve_canonical_chrome(spec)
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    concurrency = max(1, int(spec.get("concurrency") or 4))
    timeout_ms = max(5000, int(spec.get("timeout_ms") or 30_000))
    seed_url = str(spec["seed_url"])
    host_ip, _ = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = rt.sandbox_from_require(require_sandbox)

    launch_args = [
        f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}"
    ]
    if not require_sandbox:
        launch_args.append("--no-sandbox")

    browser_instance_id = rt.next_instance_id("patchright-browser")
    engine_instance_id = warm_engine_instance_id or rt.next_instance_id(
        "patchright-cold"
    )

    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False

    async with async_playwright() as pw:
        open_start = time.perf_counter()
        browser = await pw.chromium.launch(
            headless=True,
            executable_path=chrome_info.executable_path,
            args=launch_args,
        )
        open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0
        launched = True
        try:
            rt.assert_launched_chrome_parity(browser.version, chrome_info, "Patchright")
            context = await browser.new_context(
                ignore_https_errors=True,
                viewport=viewport,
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
            await browser.close()

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None
        if ok
        else f"Patchright fetched {len(items)}/{target_pages} pages",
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
            chrome_version=chrome_info.version_string,
        ),
    }


def _verify_warm_chrome() -> None:
    rt.resolve_canonical_chrome(None)


def main() -> int:
    """Entry point for cold (`--spec`/`--out`) and warm (`--warm`) modes."""
    return rt.run_async_adapter_cli(
        _run_trial,
        warm_prefix="patchright-warm",
        on_warm_start=_verify_warm_chrome,
        redirect_stdout_to_stderr=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
