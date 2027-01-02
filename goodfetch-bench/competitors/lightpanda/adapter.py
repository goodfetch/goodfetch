"""Out-of-process container-only Lightpanda (`AGPL-3.0-only`) HTTP/CDP adapter.

Spec #4667, ticket #4672, ADR 0018, ADR 0025.

Launches the unmodified pinned `docker.io/lightpanda/browser` OCI image inside a
rootless pod, drives it strictly over loopback HTTP (`/json/version`) and
WebSocket CDP using Python's standard library only (`lockfile = "stdlib"`),
collects full pod/cgroup `sum(PSS)` and monotonic CPU telemetry, and tears down
the pod cleanly leaving zero surviving containers.
"""

from __future__ import annotations

import base64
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
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "http"))

import container_pod
import runtime as rt
from service_browser import ServiceBrowser

LIGHTPANDA_IMAGE = (
    "docker.io/lightpanda/browser"
    "@sha256:e248b793d605a6e4e155b9dbb178574f285e413f87f277b9c44c6a5227582b5b"
)
LIGHTPANDA_DIGEST = (
    "sha256:e248b793d605a6e4e155b9dbb178574f285e413f87f277b9c44c6a5227582b5b"
)


class _CdpClient:
    """Minimal RFC 6455 WebSocket client for loopback Lightpanda CDP."""

    def __init__(self, host: str, port: int, timeout_s: float = 15.0) -> None:
        self._deadline = time.monotonic() + timeout_s
        self._sock = socket.create_connection((host, port), timeout=timeout_s)
        self._sock.settimeout(timeout_s)
        self._buf = bytearray()
        self._msg_id = 0
        self._events: deque[dict[str, Any]] = deque()
        try:
            self._handshake(host, port)
        except Exception:
            self._sock.close()
            raise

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
                message = json.loads(fragments.decode("utf-8"))
                if not isinstance(message, dict):
                    raise ValueError("invalid Lightpanda CDP message")
                return message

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
        deadline = min(self._deadline, time.monotonic() + timeout_s)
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
        deadline = min(self._deadline, time.monotonic() + timeout_s)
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
        self.browser = ServiceBrowser("lightpanda")
        self.tracker: Any = None
        self._closed = False
        self._start()

    def _start(self) -> None:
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
        if self.tracker is not None:
            self.tracker.stop_sampling()
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def _eval_page_js(cdp: _CdpClient, session_id: str, expression: str) -> object:
    res = cdp.send(
        "Runtime.evaluate",
        {"expression": expression, "returnByValue": True, "awaitPromise": True},
        session_id=session_id,
    )
    if "exceptionDetails" in res:
        raise RuntimeError(f"CDP page inspection failed: {res['exceptionDetails']}")
    return (res.get("result") or {}).get("value")


def _execute_trial(
    pod: _LightpandaPodSession,
    spec: dict[str, Any],
    *,
    teardown_on_finish: bool,
) -> dict[str, Any]:
    scenario = str(spec["scenario"])
    if scenario not in ("browser", "rendered") or int(spec["concurrency"]) != 1:
        raise ValueError("Lightpanda requires a serial rendered or browser trial")
    started = time.perf_counter()
    target_pages = int(spec["expected_pages"])
    timeout_s = int(spec["timeout_ms"]) / 1000
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pod.proxy.set_target(*rt.parse_host_port(str(spec["proving_ground_addr"])))
    viewport = rt.requested_viewport(spec)
    lifetime = pod.browser.lifetime(pod.tracker, spec)

    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    visited: set[str] = {seed_url}
    queue: deque[str] = deque([seed_url])

    cdp: _CdpClient | None = None
    error: str | None = None
    pod.tracker.start_sampling(warm=not teardown_on_finish)
    context_id: str | None = None
    target_id: str | None = None
    try:
        cdp = _CdpClient("127.0.0.1", pod.cdp_port, timeout_s=timeout_s)
        ctx_res = cdp.send("Target.createBrowserContext")
        context_id = ctx_res.get("browserContextId")
        if not context_id:
            raise RuntimeError("Lightpanda did not create an isolated browser context")
        # A single CDP target serves the entire rendered graph for this job.
        if scenario == "rendered":
            lifetime["session_reuse"] = "shared_within_job"
        tgt_res = cdp.send(
            "Target.createTarget",
            {"url": "about:blank", "browserContextId": context_id},
        )
        target_id = str(tgt_res["targetId"])
        att_res = cdp.send(
            "Target.attachToTarget",
            {"targetId": target_id, "flatten": True},
        )
        session_id = str(att_res["sessionId"])
        cdp.send("Page.enable", session_id=session_id)
        cdp.send(
            "Emulation.setDeviceMetricsOverride",
            {**viewport, "deviceScaleFactor": 1, "mobile": False},
            session_id=session_id,
        )

        while queue and len(items) < target_pages:
            current = queue.popleft()
            cdp._events.clear()
            navigation = cdp.send(
                "Page.navigate",
                {"url": current},
                session_id=session_id,
                timeout_s=timeout_s,
            )
            if navigation.get("errorText"):
                raise RuntimeError(
                    f"Lightpanda navigation failed: {navigation['errorText']}"
                )
            loaded = cdp.wait_event(
                "Page.loadEventFired", session_id=session_id, timeout_s=timeout_s
            )
            if loaded is None:
                raise TimeoutError("Lightpanda did not report page load")
            page_data = _eval_page_js(
                cdp, session_id, f"({rt.RENDERED_PAGE_EVAL_FN})()"
            )
            if not isinstance(page_data, dict) or page_data.get("url") != current:
                raise RuntimeError(
                    f"Lightpanda did not load the requested URL {current}"
                )
            item = rt.build_inspected_item(
                page_data, scenario=scenario, sandbox=lifetime["sandbox"]
            )
            item["rendered_page"].update(
                browser_pid=lifetime["browser_processes"][0]["pid"],
                browser_context_id=context_id,
            )
            items.append(item)
            last_consumed_ms = (time.perf_counter() - started) * 1000
            if first_result_ms is None:
                first_result_ms = last_consumed_ms
            if len(items) < target_pages:
                for raw_href in page_data.get("hrefs") or []:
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
    except (OSError, RuntimeError, ValueError, KeyError) as exc:
        error = str(exc)
    finally:
        if cdp is not None:
            try:
                if target_id:
                    cdp.send("Target.closeTarget", {"targetId": target_id}, timeout_s=2)
                if context_id:
                    cdp.send(
                        "Target.disposeBrowserContext",
                        {"browserContextId": context_id},
                        timeout_s=2,
                    )
            except (OSError, RuntimeError, ValueError) as exc:
                error = error or f"Lightpanda context cleanup failed: {exc}"
            finally:
                cdp.close()

    pod_evidence = pod.tracker.snapshot_evidence(surviving_containers=0)
    if teardown_on_finish:
        survivors = pod.close()
        pod_evidence["surviving_containers"] = survivors

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = error is None and len(items) == target_pages
    return {
        "ok": ok,
        "error": None
        if ok
        else error or f"Lightpanda fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": True,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            len(items), first_result_ms, last_consumed_ms, close_completed_ms
        ),
        "rendered_lifetime": lifetime,
        "container_pod": pod_evidence,
    }


def main() -> int:
    """Run the container-only Lightpanda adapter (`--warm` or `--spec`/`--out`)."""
    return rt.run_pod_adapter_cli(
        _LightpandaPodSession,
        lambda pod, spec, _warm_id, teardown: _execute_trial(
            pod, spec, teardown_on_finish=teardown
        ),
    )


if __name__ == "__main__":
    raise SystemExit(main())
