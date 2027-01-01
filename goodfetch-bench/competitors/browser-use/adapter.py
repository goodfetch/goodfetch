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

from browser_harness import _ipc as bh_ipc
from browser_harness import helpers as bh_helpers
from browser_use import Browser

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt


def _launch_chrome_with_devtools(
    executable_path: str,
    user_data_dir: Path,
    host_ip: str,
    viewport: rt.ViewportSize,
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


async def _run_trial(
    spec: dict[str, Any],
    _warm_engine_instance_id: str | None = None,
) -> dict[str, Any]:
    started = time.perf_counter()
    chrome_info = rt.resolve_canonical_chrome(spec)
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_s = float(spec.get("timeout_ms") or 30_000) / 1000.0
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    host_ip, _ = rt.parse_host_port(str(spec.get("proving_ground_addr") or ""))
    viewport = rt.requested_viewport(spec)
    extra = spec.get("extra") or {}
    require_sandbox = extra.get("require_sandbox") is not False

    tmp_dir = Path(tempfile.mkdtemp(prefix="gf-browser-use-"))
    chrome_proc: subprocess.Popen[bytes] | None = None
    browser: Browser | None = None
    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

    try:
        chrome_proc, ws_url = _launch_chrome_with_devtools(
            executable_path=chrome_info.executable_path,
            user_data_dir=tmp_dir / "profile",
            host_ip=host_ip,
            viewport=viewport,
            require_sandbox=require_sandbox,
            timeout_s=min(30.0, timeout_s),
        )

        browser = Browser(cdp_url=ws_url, keep_alive=True)
        daemon_env = await browser.start()
        daemon_pid = bh_ipc.identify(browser.name) if browser.name else None
        observation = rt.BrowserObservation(
            browser_processes=[rt.read_process_identity(chrome_proc.pid)],
            engine_process=rt.read_process_identity(daemon_pid) if daemon_pid else None,
            sandbox=rt.observe_browser(chrome_info.executable_path).sandbox,
        )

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

            open_elapsed_ms = (time.perf_counter() - started) * 1000.0
            visited: set[str] = {seed_url}
            queue: deque[str] = deque([seed_url])
            while queue and len(items) < target_pages:
                current = queue.popleft()
                navigation = bh_helpers.goto_url(current)
                if navigation.get("errorText"):
                    raise RuntimeError(navigation["errorText"])
                result = bh_helpers.cdp(
                    "Runtime.evaluate",
                    expression=f"({rt.RENDERED_PAGE_EVAL_FN})()",
                    awaitPromise=True,
                    returnByValue=True,
                    timeout=timeout_s * 1000,
                    _response_timeout=timeout_s,
                )
                data = result.get("result", {}).get("value")
                if not isinstance(data, dict) or data.get("url") != current:
                    msg = f"Missing loaded document for {current}"
                    raise RuntimeError(msg)
                items.append(
                    rt.build_inspected_item(
                        data,
                        scenario=spec["scenario"],
                        sandbox=observation.sandbox,
                    )
                )
                now_ms = (time.perf_counter() - started) * 1000.0
                if first_result_ms is None:
                    first_result_ms = now_ms
                last_consumed_ms = now_ms
                if len(items) < target_pages:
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
        try:
            if browser is not None:
                await browser.stop()
        finally:
            _terminate_process(chrome_proc)
            shutil.rmtree(tmp_dir, ignore_errors=True)

    return rt.build_browser_trial_output(
        label="browser-use",
        spec=spec,
        items=items,
        started=started,
        open_elapsed_ms=open_elapsed_ms,
        first_result_ms=first_result_ms,
        last_consumed_ms=last_consumed_ms,
        observation=observation,
        chrome_version=chrome_info.version_string,
    )


def _verify_warm_chrome() -> None:
    rt.resolve_canonical_chrome(None)


def main() -> int:
    """Entry point for cold (`--spec`/`--out`) and warm (`--warm`) modes."""
    return rt.run_async_adapter_cli(
        _run_trial,
        on_warm_start=_verify_warm_chrome,
        redirect_stdout_to_stderr=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())
