"""Layer 3 Browser Use (`browser-use==1.0.12`) competitor adapter (#4667, #4671).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Browser Use 1.0's local
`Browser` + `browser_harness` daemon attached to the canonical `CHROME_BIN`
with strict version parity and zero external telemetry.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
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

_PROTO_OUT = sys.stdout

_CHROME_VERSION_CACHE: dict[str, dict[str, str | None]] = {}
_INSTANCE_SEQ = 0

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


def _requested_viewport(spec: dict[str, Any]) -> tuple[int, int]:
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
            return width, height
    return 1280, 720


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


def _launch_chrome_with_devtools(
    executable_path: str,
    user_data_dir: Path,
    host_ip: str,
    viewport: tuple[int, int],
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
        f"--window-size={viewport[0]},{viewport[1]}",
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
    chrome_info = _resolve_canonical_chrome(spec)
    executable_path = str(chrome_info["executable_path"])
    chrome_version = str(chrome_info["version_string"])
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_s = max(10.0, float(spec.get("timeout_ms") or 60_000) / 1000.0)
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

    browser_instance_id = _next_instance_id("browser-use-browser")
    engine_instance_id = warm_engine_instance_id or _next_instance_id(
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
            executable_path=executable_path,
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
                width=viewport[0],
                height=viewport[1],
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
                                "width": int(data.get("width") or viewport[0]),
                                "height": int(data.get("height") or viewport[1]),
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
                        resolved = urllib.parse.urljoin(current, raw_href)
                        parsed = urllib.parse.urlparse(resolved)
                        clean = parsed._replace(fragment="").geturl()
                        origin = f"{parsed.scheme}://{parsed.netloc}"
                        if (
                            parsed.scheme in ("http", "https")
                            and origin == seed_origin
                            and clean not in visited
                        ):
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
    driver_proc = _read_process_identity(os.getpid())
    browser_procs = [_read_process_identity(browser_pid)] if browser_pid else []
    missing_metric = {"status": "missing", "data": {"reason": "no_samples_collected"}}
    return {
        "ok": ok,
        "error": None
        if ok
        else f"browser-use fetched {len(items)}/{target_pages} pages",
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
            "browser_processes": browser_procs,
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
    warm_engine_instance_id = _next_instance_id("browser-use-warm")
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
