"""Layer 3 Browser Use (`browser-use==1.0.12`) competitor adapter (#4667, #4671).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Browser Use 1.0's local
`Browser` + `browser_harness` daemon attached to the canonical `CHROME_BIN`
with strict version parity and zero external telemetry.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse
from collections import deque
from pathlib import Path
from typing import Any

from browser_harness import helpers as bh_helpers
from browser_use import Browser

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt

_INSPECT_PAGE_JS = """
(() => ({
  title: document.title || "",
  htmlLength: document.documentElement ? document.documentElement.outerHTML.length : 0,
  scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
  width: window.innerWidth,
  height: window.innerHeight,
  hrefs: Array.from(document.querySelectorAll("a[href]")).map((a) => a.href)
}))()
""".strip()


def _launch_chrome_with_devtools(
    executable_path: str,
    user_data_dir: Path,
    host_ip: str,
    viewport: dict[str, int],
    require_sandbox: bool,
    timeout_s: float,
) -> tuple[subprocess.Popen[bytes], str]:
    args = [
        executable_path,
        "--headless=new",
        "--remote-debugging-port=0",
        "--remote-debugging-address=127.0.0.1",
        f"--user-data-dir={user_data_dir}",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-dev-shm-usage",
        "--ignore-certificate-errors",
        f"--window-size={viewport['width']},{viewport['height']}",
        f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}",
        "about:blank",
    ]
    if not require_sandbox:
        args.append("--no-sandbox")
    proc = subprocess.Popen(
        args,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    active_port_file = user_data_dir / "DevToolsActivePort"
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            msg = f"canonical Chrome exited early with code {proc.returncode}"
            raise RuntimeError(msg)
        if active_port_file.is_file():
            content = active_port_file.read_text(encoding="utf-8", errors="replace")
            lines = [line.strip() for line in content.splitlines() if line.strip()]
            if len(lines) >= 2:
                port = int(lines[0])
                ws_path = lines[1]
                return proc, f"ws://127.0.0.1:{port}{ws_path}"
        time.sleep(0.05)
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
    msg = "timed out waiting for canonical Chrome DevToolsActivePort"
    raise RuntimeError(msg)


def _terminate_process(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def _wait_for_page_ready(target_url: str, timeout_s: float) -> dict[str, Any]:
    deadline = time.monotonic() + timeout_s
    last_data: dict[str, Any] = {}
    while time.monotonic() < deadline:
        ready = bh_helpers.js("document.readyState")
        if ready == "complete":
            data = bh_helpers.js(_INSPECT_PAGE_JS)
            if isinstance(data, dict):
                last_data = data
                if "rendered.localhost" not in target_url or data.get("scriptMarker"):
                    return data
        time.sleep(0.05)
    return last_data


async def _run_trial(
    spec: dict[str, Any],
    warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    chrome_info = rt.resolve_canonical_chrome(spec)
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_s = max(10.0, float(spec.get("timeout_ms") or 60_000) / 1000.0)
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    host_ip, _ = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = rt.sandbox_from_require(require_sandbox)

    browser_instance_id = rt.next_instance_id("browser-use-browser")
    engine_instance_id = warm_engine_instance_id or rt.next_instance_id(
        "browser-use-cold"
    )

    tmp_dir = Path(tempfile.mkdtemp(prefix="gf-browser-use-"))
    chrome_proc: subprocess.Popen[bytes] | None = None
    browser: Browser | None = None
    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    open_elapsed_ms: float | None = None
    launched = False
    browser_pid: int | None = None

    try:
        open_start = time.perf_counter()
        chrome_proc, ws_url = _launch_chrome_with_devtools(
            executable_path=chrome_info.executable_path,
            user_data_dir=tmp_dir / "profile",
            host_ip=host_ip,
            viewport=viewport,
            require_sandbox=require_sandbox,
            timeout_s=min(30.0, timeout_s),
        )
        launched = True
        browser_pid = chrome_proc.pid

        browser = Browser(cdp_url=ws_url, keep_alive=True)
        daemon_env = await browser.start()
        open_elapsed_ms = (time.perf_counter() - open_start) * 1000.0

        saved_env: dict[str, str | None] = {}
        for key, value in daemon_env.items():
            saved_env[key] = os.environ.get(key)
            os.environ[key] = value
        try:
            if browser.name:
                bh_helpers.use_browser(browser.name)
            bh_helpers.cdp(
                "Emulation.setDeviceMetricsOverride",
                width=viewport["width"],
                height=viewport["height"],
                deviceScaleFactor=1,
                mobile=False,
            )

            visited: set[str] = {seed_url}
            queue: deque[str] = deque([seed_url])
            while queue and len(items) < target_pages:
                current = queue.popleft()
                bh_helpers.goto_url(current)
                data = _wait_for_page_ready(current, timeout_s)
                now_ms = (time.perf_counter() - started) * 1000.0
                if first_result_ms is None:
                    first_result_ms = now_ms
                last_consumed_ms = now_ms
                items.append(
                    {
                        "url": current,
                        "status": 200,
                        "title": str(data.get("title") or ""),
                        "script_marker": (
                            str(data["scriptMarker"])
                            if isinstance(data.get("scriptMarker"), str)
                            else None
                        ),
                        "rendered_page": {
                            "account": account,
                            "viewport": {
                                "width": int(data.get("width") or viewport["width"]),
                                "height": int(data.get("height") or viewport["height"]),
                            },
                            "sandbox": sandbox,
                        },
                        "bytes": int(data.get("htmlLength") or 0),
                    }
                )
                if len(items) < target_pages and isinstance(data.get("hrefs"), list):
                    for raw_href in data["hrefs"]:
                        if not isinstance(raw_href, str):
                            continue
                        clean = rt.normalize_in_scope_url(
                            current,
                            raw_href,
                            seed_origin=seed_origin,
                        )
                        if clean is not None and clean not in visited:
                            visited.add(clean)
                            queue.append(clean)
        finally:
            for key, prev in saved_env.items():
                if prev is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = prev
    finally:
        if browser is not None:
            try:
                await browser.stop()
            except Exception as exc:
                sys.stderr.write(f"browser-use stop warning: {exc}\n")
        _terminate_process(chrome_proc)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    browser_procs = [rt.read_process_identity(browser_pid)] if browser_pid else []
    return {
        "ok": ok,
        "error": None
        if ok
        else f"browser-use fetched {len(items)}/{target_pages} pages",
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
            browser_processes=browser_procs,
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
        warm_prefix="browser-use-warm",
        on_warm_start=_verify_warm_chrome,
        redirect_stdout_to_stderr=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
