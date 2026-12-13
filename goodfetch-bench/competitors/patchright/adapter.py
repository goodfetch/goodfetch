"""Layer 3 Patchright (`patchright==1.64.4`) competitor adapter (#4667, #4671).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Patchright's stealth-patched
Playwright Chromium driver on the canonical `CHROME_BIN` with strict version parity.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
import subprocess
import sys
import time
import urllib.parse
from collections import deque
from pathlib import Path
from typing import Any

from patchright.async_api import async_playwright

_PROTO_OUT = sys.stdout

_CHROME_VERSION_CACHE: dict[str, dict[str, str | None]] = {}
_INSTANCE_SEQ = 0


def _next_instance_id(prefix: str) -> str:
    global _INSTANCE_SEQ
    _INSTANCE_SEQ += 1
    return f"{prefix}-{os.getpid()}-{_INSTANCE_SEQ}"


def _extract_chrome_numeric_version(version_text: str) -> str | None:
    match = re.search(r"\b(\d+\.\d+\.\d+\.\d+)\b", version_text or "")
    return match.group(1) if match else None


def _probe_chrome_version(executable_path: str) -> dict[str, str | None]:
    cached = _CHROME_VERSION_CACHE.get(executable_path)
    if cached is not None:
        return cached
    proc = subprocess.run(
        [executable_path, "--version"],
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )
    version_string = proc.stdout.strip()
    if not version_string:
        msg = f"`{executable_path} --version` returned an empty version string"
        raise RuntimeError(msg)
    info: dict[str, str | None] = {
        "executable_path": executable_path,
        "version_string": version_string,
        "numeric_version": _extract_chrome_numeric_version(version_string),
    }
    _CHROME_VERSION_CACHE[executable_path] = info
    return info


def _assert_chrome_version_matches(
    actual_info: dict[str, str | None],
    expected_raw: str | None,
) -> None:
    expected = (expected_raw or "").strip()
    if not expected:
        return
    expected_numeric = _extract_chrome_numeric_version(expected)
    actual_full = actual_info["version_string"] or ""
    actual_num = actual_info["numeric_version"]
    matches_full = actual_full == expected
    matches_numeric = (
        expected_numeric is not None
        and actual_num is not None
        and expected == expected_numeric
        and actual_num == expected_numeric
    )
    if not matches_full and not matches_numeric:
        msg = (
            f"CHROME_BIN version mismatch for `{actual_info['executable_path']}`: "
            f"expected `{expected}`, got `{actual_full}`"
        )
        raise RuntimeError(msg)


def _resolve_canonical_chrome(spec: dict[str, Any] | None) -> dict[str, str | None]:
    env_bin = (os.environ.get("CHROME_BIN") or "").strip()
    if not env_bin:
        msg = "CHROME_BIN must be set for canonical Chromium parity"
        raise RuntimeError(msg)
    if not Path(env_bin).is_file():
        msg = f"injected CHROME_BIN does not exist: {env_bin}"
        raise RuntimeError(msg)
    info = _probe_chrome_version(env_bin)
    extra = (spec or {}).get("extra") or {}
    expected = (
        extra.get("expected_chrome_version")
        or os.environ.get("GOODFETCH_EXPECTED_CHROME_VERSION")
        or os.environ.get("EXPECTED_CHROME_VERSION")
        or ""
    )
    _assert_chrome_version_matches(info, str(expected))
    return info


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


async def _run_trial(
    spec: dict[str, Any],
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    chrome_info = _resolve_canonical_chrome(spec)
    executable_path = str(chrome_info["executable_path"])
    chrome_version = str(chrome_info["version_string"])
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    concurrency = max(1, int(spec.get("concurrency") or 4))
    timeout_ms = max(5000, int(spec.get("timeout_ms") or 30_000))
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:0")
    host_ip = pg_addr.rsplit(":", 1)[0] if ":" in pg_addr else "127.0.0.1"
    viewport = _requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = {"state": "full" if require_sandbox else "disabled"}

    launch_args = [
        f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}"
    ]
    if not require_sandbox:
        launch_args.append("--no-sandbox")

    browser_instance_id = _next_instance_id("patchright-browser")
    engine_instance_id = warm_engine_instance_id or _next_instance_id("patchright-cold")

    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False

    async with async_playwright() as pw:
        open_start = time.perf_counter()
        browser = await pw.chromium.launch(
            headless=True,
            executable_path=executable_path,
            args=launch_args,
        )
        open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0
        launched = True
        try:
            launched_num = _extract_chrome_numeric_version(browser.version)
            if (
                chrome_info["numeric_version"]
                and launched_num
                and launched_num != chrome_info["numeric_version"]
            ):
                msg = (
                    f"launched Patchright browser version `{browser.version}` does not "
                    f"match CHROME_BIN `{chrome_version}`"
                )
                raise RuntimeError(msg)

            context = await browser.new_context(
                ignore_https_errors=True,
                viewport=viewport,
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
            await browser.close()

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    driver_proc = _read_process_identity(os.getpid())
    missing_metric = {"status": "missing", "data": {"reason": "no_samples_collected"}}
    return {
        "ok": ok,
        "error": None
        if ok
        else f"Patchright fetched {len(items)}/{target_pages} pages",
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
            "chrome_version": chrome_version,
        },
    }


def _write_proto_line(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


async def _run_warm_loop() -> None:
    _resolve_canonical_chrome(None)
    warm_engine_instance_id = _next_instance_id("patchright-warm")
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
