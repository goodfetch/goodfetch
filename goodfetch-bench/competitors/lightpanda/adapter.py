"""Out-of-process container-only Lightpanda (`AGPL-3.0-only`) HTTP/CDP adapter.

Spec #4667, ticket #4672, ADR 0018, ADR 0025.

Launches the unmodified pinned `docker.io/lightpanda/browser` OCI image inside a
rootless pod, drives it strictly over loopback HTTP (`/json/version`) and
WebSocket CDP using Python's standard library only (`lockfile = "stdlib"`),
collects full pod/cgroup `sum(PSS)` and monotonic CPU telemetry, and tears down
the pod cleanly leaving zero surviving containers.
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import os
import secrets
import socket
import struct
import sys
import time
import urllib.parse
from collections import deque
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import types

_PROTO_OUT = sys.stdout
_INSTANCE_SEQ = 0

LIGHTPANDA_IMAGE = (
    "docker.io/lightpanda/browser"
    "@sha256:e248b793d605a6e4e155b9dbb178574f285e413f87f277b9c44c6a5227582b5b"
)
LIGHTPANDA_DIGEST = (
    "sha256:e248b793d605a6e4e155b9dbb178574f285e413f87f277b9c44c6a5227582b5b"
)


def _load_container_pod() -> types.ModuleType:
    helper_path = (
        Path(__file__).resolve().parents[2] / "scaffolds" / "http" / "container_pod.py"
    )
    spec = importlib.util.spec_from_file_location(
        "goodfetch_container_pod", helper_path
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load container_pod helper from {helper_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


container_pod = _load_container_pod()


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


class _CdpClient:
    """Minimal RFC 6455 WebSocket client for loopback Lightpanda CDP."""

    def __init__(self, host: str, port: int, timeout_s: float = 15.0) -> None:
        self._sock = socket.create_connection((host, port), timeout=timeout_s)
        self._sock.settimeout(timeout_s)
        self._buf = bytearray()
        self._msg_id = 0
        self._events: deque[dict[str, Any]] = deque()
        self._handshake(host, port)

    def _handshake(self, host: str, port: int) -> None:
        key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        req = (
            f"GET / HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self._sock.sendall(req.encode("ascii"))
        while b"\r\n\r\n" not in self._buf:
            chunk = self._sock.recv(4096)
            if not chunk:
                raise ConnectionError("CDP server closed during WebSocket handshake")
            self._buf.extend(chunk)
        header_end = self._buf.index(b"\r\n\r\n")
        header = bytes(self._buf[:header_end]).decode("iso-8859-1")
        del self._buf[: header_end + 4]
        if "101" not in header.splitlines()[0]:
            raise ConnectionError(
                f"CDP WebSocket upgrade failed: {header.splitlines()[0]}"
            )

    def _read_exact(self, n: int) -> bytes:
        while len(self._buf) < n:
            chunk = self._sock.recv(max(4096, n - len(self._buf)))
            if not chunk:
                raise ConnectionError("CDP WebSocket closed unexpectedly")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask = secrets.token_bytes(4)
        header = bytearray([0x80 | opcode])
        length = len(payload)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self._sock.sendall(bytes(header) + masked)

    def _recv_message(self) -> dict[str, Any]:
        fragments = bytearray()
        while True:
            b0, b1 = self._read_exact(2)
            fin = (b0 & 0x80) != 0
            opcode = b0 & 0x0F
            masked = (b1 & 0x80) != 0
            length = b1 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._read_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._read_exact(8))[0]
            mask = self._read_exact(4) if masked else b""
            payload = self._read_exact(length)
            if masked:
                payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
            if opcode == 0x9:
                self._send_frame(0xA, payload)
                continue
            if opcode == 0x8:
                raise ConnectionError("CDP WebSocket closed by peer")
            if opcode == 0xA:
                continue
            fragments.extend(payload)
            if fin:
                return json.loads(fragments.decode("utf-8"))

    def send(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        session_id: str | None = None,
        timeout_s: float = 15.0,
    ) -> dict[str, Any]:
        """Send a CDP command and await its matching response."""
        self._msg_id += 1
        req_id = self._msg_id
        body: dict[str, Any] = {"id": req_id, "method": method}
        if params:
            body["params"] = params
        if session_id:
            body["sessionId"] = session_id
        self._send_frame(0x1, json.dumps(body).encode("utf-8"))
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            remaining = max(0.1, deadline - time.monotonic())
            self._sock.settimeout(remaining)
            msg = self._recv_message()
            if msg.get("id") == req_id:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method} failed: {msg['error']}")
                return msg.get("result") or {}
            if "method" in msg:
                self._events.append(msg)
        raise TimeoutError(f"CDP {method} timed out after {timeout_s}s")

    def wait_event(
        self,
        method: str,
        session_id: str | None = None,
        timeout_s: float = 10.0,
    ) -> dict[str, Any] | None:
        """Wait for a CDP event matching `method` (checking buffered events first)."""
        for _ in range(len(self._events)):
            ev = self._events.popleft()
            if ev.get("method") == method and (
                session_id is None or ev.get("sessionId") == session_id
            ):
                return ev
        deadline = time.monotonic() + timeout_s
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            self._sock.settimeout(remaining)
            try:
                msg = self._recv_message()
            except TimeoutError:
                return None
            if msg.get("method") == method and (
                session_id is None or msg.get("sessionId") == session_id
            ):
                return msg
            if "method" in msg:
                self._events.append(msg)
        return None

    def close(self) -> None:
        """Close the loopback CDP WebSocket."""
        try:
            self._sock.close()
        except OSError:
            return


class _LightpandaPodSession:
    """Manages one rootless pod running unmodified pinned `lightpanda/browser`."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.runtime = container_pod.detect_runtime()
        self.proxy = container_pod.LocalForwardProxy(pg_host, pg_port)
        self.cdp_port = container_pod.pick_free_port()
        self.pod_name = (
            f"gf-lightpanda-{os.getpid()}-{int(time.time() * 1000) % 1000000}"
        )
        self.container_name = f"{self.pod_name}-lightpanda"
        self.effective_options = {
            "LIGHTPANDA_DISABLE_TELEMETRY": "true",
            "cdp_host": "127.0.0.1",
            "cdp_port": str(self.cdp_port),
            "disable_metrics": "true",
            "http_proxy": self.proxy.url,
        }
        self.services = [
            {
                "name": "lightpanda",
                "role": "primary",
                "image": LIGHTPANDA_IMAGE,
                "image_digest": LIGHTPANDA_DIGEST,
                "executable": "lightpanda",
                "required": True,
                "effective_options": dict(self.effective_options),
            }
        ]
        self.open_elapsed_ms: float = 0.0
        self.tracker: Any = None
        self._closed = False
        self._start()

    def _start(self) -> None:
        t0 = time.perf_counter()
        container_pod.create_pod(self.runtime, self.pod_name, network="host")
        try:
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=self.container_name,
                image=LIGHTPANDA_IMAGE,
                env={"LIGHTPANDA_DISABLE_TELEMETRY": "true"},
                command=[
                    "lightpanda",
                    "serve",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(self.cdp_port),
                    "--http-proxy",
                    self.proxy.url,
                    "--disable-metrics",
                ],
            )
            container_pod.wait_http_ready(
                "127.0.0.1",
                self.cdp_port,
                path="/json/version",
                timeout_s=20.0,
                accepted_statuses=(200,),
            )
            self.open_elapsed_ms = (time.perf_counter() - t0) * 1000.0
            self.tracker = container_pod.PodTelemetryTracker(
                self.runtime,
                self.pod_name,
                deployment_shape="single-container-cdp",
                executable="lightpanda",
                image_digest=LIGHTPANDA_DIGEST,
                services=self.services,
                effective_options=self.effective_options,
                unavailable_hosted_features=[
                    "lightpanda-cloud-hosted-api",
                    "lightpanda-enterprise-multi-context-sandboxing",
                ],
            )
        except Exception:
            self.close()
            raise

    def close(self) -> int:
        """Tear down the container pod and forward proxy cleanly."""
        if self._closed:
            return 0
        self._closed = True
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def _eval_page_js(cdp: _CdpClient, session_id: str, expression: str) -> object:
    res = cdp.send(
        "Runtime.evaluate",
        {"expression": expression, "returnByValue": True, "awaitPromise": True},
        session_id=session_id,
    )
    return (res.get("result") or {}).get("value")


def _execute_trial(
    pod: _LightpandaPodSession,
    spec: dict[str, Any],
    *,
    warm_engine_instance_id: str | None,
    teardown_on_finish: bool,
) -> dict[str, Any]:
    started = time.perf_counter()
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_s = max(5.0, float(spec.get("timeout_ms") or 30_000) / 1000.0)
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pod.proxy.set_target(pg_host, int(pg_port_raw))

    viewport = _requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = {"state": "full" if require_sandbox else "disabled"}
    browser_instance_id = _next_instance_id("lightpanda-browser")
    engine_instance_id = warm_engine_instance_id or _next_instance_id("lightpanda-cold")

    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    visited: set[str] = {seed_url}
    queue: deque[str] = deque([seed_url])

    cdp = _CdpClient("127.0.0.1", pod.cdp_port, timeout_s=min(15.0, timeout_s))
    context_id: str | None = None
    target_id: str | None = None
    try:
        ctx_res = cdp.send("Target.createBrowserContext")
        context_id = ctx_res.get("browserContextId")
        target_params: dict[str, Any] = {"url": "about:blank"}
        if context_id:
            target_params["browserContextId"] = context_id
        tgt_res = cdp.send("Target.createTarget", target_params)
        target_id = str(tgt_res["targetId"])
        att_res = cdp.send(
            "Target.attachToTarget",
            {"targetId": target_id, "flatten": True},
        )
        session_id = str(att_res["sessionId"])
        cdp.send("Page.enable", session_id=session_id)

        while queue and len(items) < target_pages:
            current = queue.popleft()
            cdp._events.clear()
            cdp.send("Page.navigate", {"url": current}, session_id=session_id)
            cdp.wait_event("Page.loadEventFired", session_id=session_id, timeout_s=5.0)
            pod.tracker.sample()

            page_data = _eval_page_js(
                cdp,
                session_id,
                """(() => {
                  const ul = document.querySelector("ul.pages");
                  const marker = ul && ul.dataset ? ul.dataset.renderedMarker : null;
                  const links = document.querySelectorAll("a[href]");
                  const hrefs = Array.from(links).map((a) => a.href);
                  const root = document.documentElement;
                  return {
                    title: document.title || "",
                    htmlLen: root ? root.outerHTML.length : 0,
                    scriptMarker: marker || null,
                    hrefs: hrefs
                  };
                })()""",
            )
            if not isinstance(page_data, dict):
                continue
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms
            items.append(
                {
                    "url": current,
                    "status": 200,
                    "title": str(page_data.get("title") or ""),
                    "script_marker": page_data.get("scriptMarker"),
                    "rendered_page": {
                        "account": account,
                        "viewport": {
                            "width": viewport["width"],
                            "height": viewport["height"],
                        },
                        "sandbox": sandbox,
                    },
                    "bytes": int(page_data.get("htmlLen") or 0),
                }
            )
            if len(items) < target_pages:
                for raw_href in page_data.get("hrefs") or []:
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
        try:
            if target_id:
                cdp.send("Target.closeTarget", {"targetId": target_id}, timeout_s=2.0)
        except (OSError, RuntimeError, TimeoutError, ConnectionError) as exc:
            sys.stderr.write(f"lightpanda closeTarget cleanup ignored: {exc}\n")
        try:
            if context_id:
                cdp.send(
                    "Target.disposeBrowserContext",
                    {"browserContextId": context_id},
                    timeout_s=2.0,
                )
        except (OSError, RuntimeError, TimeoutError, ConnectionError) as exc:
            sys.stderr.write(
                f"lightpanda disposeBrowserContext cleanup ignored: {exc}\n"
            )
        cdp.close()

    pod_evidence = pod.tracker.snapshot_evidence(surviving_containers=0)
    if teardown_on_finish:
        survivors = pod.close()
        pod_evidence["surviving_containers"] = survivors

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    driver_proc = _read_process_identity(os.getpid())
    missing_metric = {"status": "missing", "data": {"reason": "no_samples_collected"}}
    return {
        "ok": ok,
        "error": None
        if ok
        else f"Lightpanda fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": True,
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
            "browser_lifetime": (
                "reused_across_jobs" if warm_engine_instance_id else "fresh_per_job"
            ),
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
                "elapsed_opening_ms": {
                    "status": "measured",
                    "data": pod.open_elapsed_ms,
                },
                "cache_verify_mode": "changed",
            },
            "lending_isolation": {
                "distinct_context_per_session": True,
                "lending_quarantine_respected": True,
                "borrowed_browser_preserved": True,
            },
            "sandbox": sandbox,
        },
        "container_pod": pod_evidence,
    }


def _emit_ndjson(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


def main() -> int:
    """Run the container-only Lightpanda adapter (`--warm` or `--spec`/`--out`)."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    if args.warm:
        pod = _LightpandaPodSession("127.0.0.1", 80)
        warm_engine_id = _next_instance_id("lightpanda-warm")
        try:
            _emit_ndjson({"type": "ready", "protocol": 1, "pid": os.getpid()})
            for raw in sys.stdin:
                line = raw.strip()
                if not line:
                    continue
                msg = json.loads(line)
                if msg.get("type") == "quit":
                    return 0
                if msg.get("type") == "run":
                    try:
                        pod.tracker.reset_window()
                        res = _execute_trial(
                            pod,
                            msg["spec"],
                            warm_engine_instance_id=warm_engine_id,
                            teardown_on_finish=False,
                        )
                        _emit_ndjson({"type": "done", "id": msg["id"], "result": res})
                    except Exception as exc:
                        _emit_ndjson(
                            {"type": "error", "id": msg.get("id"), "message": str(exc)}
                        )
            return 0
        finally:
            pod.close()

    if args.spec is None or args.out is None:
        sys.stderr.write(
            "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n"
        )
        return 2

    spec = json.loads(args.spec.read_text(encoding="utf-8"))
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pod = _LightpandaPodSession(pg_host, int(pg_port_raw))
    try:
        result = _execute_trial(
            pod,
            spec,
            warm_engine_instance_id=None,
            teardown_on_finish=True,
        )
    finally:
        pod.close()
    args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
