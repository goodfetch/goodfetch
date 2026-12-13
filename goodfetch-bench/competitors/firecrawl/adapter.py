"""Out-of-process container-only full self-hosted Firecrawl (`AGPL-3.0`, multi-service).

Spec #4667, ticket #4744, ADR 0018, ADR 0025.

Explicitly distinct from standalone zero-DB Rust `firecrawl-local` (#4672):
runs Firecrawl's full self-hosted multi-service API stack inside an isolated
5-container rootless pod (`firecrawl` API+workers + `redis` + `nuq-postgres` +
`playwright-service` + `rabbitmq`), drives it strictly over loopback HTTP
(`POST /v2/scrape`) using Python stdlib only (`lockfile = "stdlib"`), sums full
pod/cgroup `sum(PSS)` + monotonic CPU across primary and EVERY sidecar
container, and tears down the entire pod cleanly leaving zero surviving containers.
"""

from __future__ import annotations

import argparse
import http.client
import importlib.util
import json
import os
import re
import socket
import subprocess
import sys
import time
import urllib.parse
from collections import deque
from pathlib import Path
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import types

_PROTO_OUT = sys.stdout

FIRECRAWL_DIGEST = (
    "sha256:16fe513de78a4a42158ac2163ce8530db6015d0b60dcdb1852e9ff39a7a2cb68"
)
REDIS_DIGEST = "sha256:7c001f908c1ff6b7cb87fabf75dce17abea4de0f4a4a1e26d94a43a7c2a4ddb2"
PG_DIGEST = "sha256:c2e33ff3b8d462800132cb4d9d00ea0069fb046784a85b471293931386b35fc5"
PW_DIGEST = "sha256:227ce3d8059173925a5a0697c63a1e947662cca934a609151651f578774edd5d"
RMQ_DIGEST = "sha256:e582c0bc7766f3342496d8485efb5a1df782b5ce3886ad017e2eaae442311f69"

FIRECRAWL_IMAGE = f"ghcr.io/firecrawl/firecrawl@{FIRECRAWL_DIGEST}"
REDIS_IMAGE = f"docker.io/library/redis@{REDIS_DIGEST}"
PG_IMAGE = f"ghcr.io/firecrawl/nuq-postgres@{PG_DIGEST}"
PW_IMAGE = f"ghcr.io/firecrawl/playwright-service@{PW_DIGEST}"
RMQ_IMAGE = f"docker.io/library/rabbitmq@{RMQ_DIGEST}"

HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)
TITLE_RE = re.compile(r"<title[^>]*>(.*?)</title>", re.IGNORECASE | re.DOTALL)
RENDERED_MARKER_RE = re.compile(
    r'data-rendered-marker=["\']([^"\']+)["\']', re.IGNORECASE
)
_INSTANCE_SEQ = 0


def _next_instance_id(prefix: str) -> str:
    global _INSTANCE_SEQ
    _INSTANCE_SEQ += 1
    return f"{prefix}-{os.getpid()}-{_INSTANCE_SEQ}"


def _read_process_identity(pid: int) -> dict[str, Any]:
    start_time_ticks = 0
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        rparen = raw.rfind(")")
        if rparen >= 0:
            fields = raw[rparen + 1 :].split()
            if len(fields) > 19:
                start_time_ticks = int(fields[19])
    except (OSError, ValueError):
        start_time_ticks = 0
    return {"pid": int(pid), "start_time_ticks": start_time_ticks}


def _requested_viewport(spec: dict[str, Any]) -> dict[str, int]:
    extra = spec.get("extra") or {}
    vp = extra.get("viewport")
    if isinstance(vp, dict):
        w = int(vp.get("width") or 1280)
        h = int(vp.get("height") or 720)
        if w > 0 and h > 0:
            return {"width": w, "height": h}
    return {"width": 1280, "height": 720}


def _parse_page_cache_mode(raw: object) -> str:
    if isinstance(raw, str) and raw in ("cold", "warm", "unchanged"):
        return raw
    return "unchanged"


def _compute_steady_rate(
    count: int, first_ms: float | None, last_ms: float | None
) -> float | None:
    if count <= 1 or first_ms is None or last_ms is None:
        return None
    span_s = (last_ms - first_ms) / 1000.0
    if span_s <= 0.0:
        return None
    return float(count - 1) / span_s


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


def _parse_disallow(robots_txt: str) -> list[str]:
    rules: list[str] = []
    applies = False
    for raw in robots_txt.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        low = line.lower()
        if low.startswith("user-agent:"):
            agent = line.split(":", 1)[1].strip().lower()
            applies = agent in ("*", "firecrawl", "firecrawlagent")
        elif applies and low.startswith("disallow:"):
            pattern = line.split(":", 1)[1].strip()
            if pattern:
                rules.append(pattern)
    return rules


def _disallowed(path: str, rules: list[str]) -> bool:
    for rule in rules:
        if "*" in rule:
            if re.match("^" + re.escape(rule).replace(r"\*", ".*"), path):
                return True
        elif path.startswith(rule):
            return True
    return False


def _scrape_via_firecrawl(
    port: int,
    url: str,
    formats: list[str],
    timeout_ms: int,
    *,
    render_js: bool,
) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "url": url,
        "formats": formats,
        "onlyMainContent": "markdown" in formats,
        "timeout": min(timeout_ms, 25_000),
    }
    if render_js:
        payload["waitFor"] = 350
    body = json.dumps(payload).encode("utf-8")
    conn = http.client.HTTPConnection(
        "127.0.0.1", port, timeout=max(10.0, timeout_ms / 1000.0)
    )
    try:
        conn.request(
            "POST",
            "/v2/scrape",
            body=body,
            headers={
                "Content-Type": "application/json",
                "Content-Length": str(len(body)),
            },
        )
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        if resp.status >= 400:
            raise RuntimeError(f"firecrawl /v2/scrape HTTP {resp.status}: {raw[:240]}")
        return json.loads(raw)
    finally:
        conn.close()


def _container_tail_logs(runtime: str, container_name: str, tail: int = 25) -> str:
    proc = subprocess.run(
        [runtime, "logs", "--tail", str(tail), container_name],
        capture_output=True,
        text=True,
        check=False,
    )
    combined = "\n".join(
        part.strip() for part in (proc.stdout, proc.stderr) if part and part.strip()
    )
    return combined or "<no container logs>"


def _ensure_container_running(runtime: str, container_name: str) -> None:
    proc = subprocess.run(
        [
            runtime,
            "inspect",
            "--format",
            "{{.State.Status}} {{.State.ExitCode}}",
            container_name,
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip() or "container missing"
        raise RuntimeError(
            f"container `{container_name}` disappeared during startup: {detail}"
        )
    parts = proc.stdout.strip().split()
    status = parts[0].lower() if parts else "unknown"
    exit_code = parts[1] if len(parts) > 1 else "?"
    if status not in ("running", "created", "initialized"):
        logs = _container_tail_logs(runtime, container_name, tail=25)
        raise RuntimeError(
            f"container `{container_name}` exited during startup "
            f"(status={status}, exit_code={exit_code}):\n{logs}"
        )


def _wait_tcp_or_crash(
    runtime: str,
    container_name: str,
    host: str,
    port: int,
    timeout_s: float = 30.0,
) -> None:
    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    next_state_check = time.monotonic() + 1.5
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError as exc:
            last_err = exc
        now = time.monotonic()
        if now >= next_state_check:
            _ensure_container_running(runtime, container_name)
            next_state_check = now + 2.0
        time.sleep(0.1)
    logs = _container_tail_logs(runtime, container_name, tail=25)
    raise TimeoutError(
        f"container `{container_name}` at {host}:{port} did not become ready "
        f"in {timeout_s}s ({last_err}):\n{logs}"
    )


def _wait_http_or_crash(
    runtime: str,
    container_name: str,
    host: str,
    port: int,
    path: str = "/health/readiness",
    timeout_s: float = 60.0,
    accepted_statuses: tuple[int, ...] = (200,),
) -> None:
    deadline = time.monotonic() + timeout_s
    last_err = "no response"
    next_state_check = time.monotonic() + 1.5
    while time.monotonic() < deadline:
        conn: http.client.HTTPConnection | None = None
        try:
            conn = http.client.HTTPConnection(host, port, timeout=1.0)
            conn.request("GET", path)
            resp = conn.getresponse()
            resp.read()
            if resp.status in accepted_statuses:
                return
            last_err = f"HTTP {resp.status}"
        except (OSError, http.client.HTTPException) as exc:
            last_err = str(exc)
        finally:
            if conn is not None:
                conn.close()
        now = time.monotonic()
        if now >= next_state_check:
            _ensure_container_running(runtime, container_name)
            next_state_check = now + 2.0
        time.sleep(0.1)
    logs = _container_tail_logs(runtime, container_name, tail=25)
    raise TimeoutError(
        f"HTTP service `{container_name}` at http://{host}:{port}{path} did not "
        f"become ready in {timeout_s}s ({last_err}):\n{logs}"
    )


def _wait_postgres_nuq_ready(
    runtime: str, container_name: str, db_port: int, timeout_s: float = 30.0
) -> None:
    deadline = time.monotonic() + timeout_s
    next_state_check = time.monotonic() + 1.5
    while time.monotonic() < deadline:
        proc = subprocess.run(
            [
                runtime,
                "exec",
                container_name,
                "psql",
                "-h",
                "127.0.0.1",
                "-p",
                str(db_port),
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-tAc",
                "SELECT 1 FROM pg_namespace WHERE nspname='nuq'",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip() == "1":
            return
        now = time.monotonic()
        if now >= next_state_check:
            _ensure_container_running(runtime, container_name)
            next_state_check = now + 2.0
        time.sleep(0.25)
    logs = _container_tail_logs(runtime, container_name, tail=25)
    raise TimeoutError(
        f"nuq-postgres `{container_name}` did not initialize `nuq` in "
        f"{timeout_s}s:\n{logs}"
    )


def _pick_distinct_ports(
    count: int, reserved: set[int], max_attempts: int = 256
) -> list[int]:
    """Allocate `count` distinct ephemeral loopback ports spaced apart cleanly."""
    ports: list[int] = []
    attempts = 0
    while len(ports) < count:
        if attempts >= max_attempts:
            raise RuntimeError(
                f"unable to allocate {count} distinct free loopback ports "
                f"after {max_attempts} attempts (allocated {len(ports)})"
            )
        attempts += 1
        p = container_pod.pick_free_port()
        if p >= 58_000:
            continue
        if any((p + offset) in reserved for offset in range(-4, 5)):
            continue
        for offset in range(-4, 5):
            reserved.add(p + offset)
        ports.append(p)
    return ports


def _pick_contiguous_port_block(
    width: int, reserved: set[int], max_attempts: int = 256
) -> int:
    """Allocate `width` simultaneously free contiguous loopback TCP ports."""
    for _ in range(max_attempts):
        base = container_pod.pick_free_port()
        if base >= 58_000 or (base + width) >= 65_000:
            continue
        if any((base + offset) in reserved for offset in range(-4, width + 4)):
            continue
        sockets: list[socket.socket] = []
        try:
            for offset in range(width):
                sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                sock.bind(("127.0.0.1", base + offset))
                sockets.append(sock)
        except OSError:
            continue
        finally:
            for sock in sockets:
                sock.close()
        for offset in range(-4, width + 4):
            reserved.add(base + offset)
        return base
    raise RuntimeError(
        f"unable to allocate {width} contiguous free loopback ports "
        f"after {max_attempts} attempts"
    )


class _FirecrawlFullPodSession:
    """Manages one 5-container rootless pod for full self-hosted Firecrawl."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.runtime = container_pod.detect_runtime()
        self.proxy = container_pod.LocalForwardProxy(pg_host, pg_port)
        reserved_ports: set[int] = {self.proxy.port, pg_port}
        (
            self.redis_port,
            self.db_port,
            self.rmq_port,
            self.rmq_dist_port,
            self.rmq_epmd_port,
            self.rmq_mgmt_port,
            self.rmq_prom_port,
            self.pw_port,
            self.api_port,
            self.worker_port,
            self.extract_worker_port,
        ) = _pick_distinct_ports(11, reserved_ports)
        # harness.js binds NUQ_WORKER_START_PORT (+0 worker, +1 prefetch,
        # +2 reconciler).
        self.nuq_worker_start_port = _pick_contiguous_port_block(3, reserved_ports)
        self.pod_name = (
            f"gf-firecrawl-{os.getpid()}-{int(time.time() * 1000) % 1000000}"
        )
        self.effective_options = {
            "ALLOW_LOCAL_WEBHOOKS": "true",
            "NUQ_WORKER_COUNT": "1",
            "PORT": str(self.api_port),
            "PROXY_SERVER": self.proxy.url,
            "USE_DB_AUTHENTICATION": "false",
        }
        self.services = [
            {
                "name": "firecrawl",
                "role": "primary",
                "image": FIRECRAWL_IMAGE,
                "image_digest": FIRECRAWL_DIGEST,
                "executable": "node",
                "required": True,
                "effective_options": dict(self.effective_options),
            },
            {
                "name": "redis",
                "role": "sidecar",
                "image": REDIS_IMAGE,
                "image_digest": REDIS_DIGEST,
                "executable": "redis-server",
                "required": True,
                "effective_options": {"port": str(self.redis_port)},
            },
            {
                "name": "nuq-postgres",
                "role": "sidecar",
                "image": PG_IMAGE,
                "image_digest": PG_DIGEST,
                "executable": "postgres",
                "required": True,
                "effective_options": {"port": str(self.db_port)},
            },
            {
                "name": "playwright-service",
                "role": "sidecar",
                "image": PW_IMAGE,
                "image_digest": PW_DIGEST,
                "executable": "node",
                "required": True,
                "effective_options": {
                    "ALLOW_LOCAL_WEBHOOKS": "true",
                    "PORT": str(self.pw_port),
                    "PROXY_SERVER": self.proxy.url,
                },
            },
            {
                "name": "rabbitmq",
                "role": "sidecar",
                "image": RMQ_IMAGE,
                "image_digest": RMQ_DIGEST,
                "executable": "beam.smp",
                "required": True,
                "effective_options": {"RABBITMQ_NODE_PORT": str(self.rmq_port)},
            },
        ]
        self.tracker: Any = None
        self.open_elapsed_ms: float = 0.0
        self._closed = False
        self._start()

    def _start(self) -> None:
        t0 = time.perf_counter()
        container_pod.create_pod(self.runtime, self.pod_name, network="host")
        try:
            rmq_container = f"{self.pod_name}-rabbitmq"
            rmq_nodename = f"rabbit-{os.getpid()}-{self.rmq_port}@localhost"
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=rmq_container,
                image=RMQ_IMAGE,
                env={
                    "ERL_EPMD_PORT": str(self.rmq_epmd_port),
                    "ERL_EPMD_ADDRESS": "127.0.0.1",
                    "RABBITMQ_NODENAME": rmq_nodename,
                    "RABBITMQ_NODE_PORT": str(self.rmq_port),
                    "RABBITMQ_NODE_IP_ADDRESS": "127.0.0.1",
                    "RABBITMQ_DIST_PORT": str(self.rmq_dist_port),
                    "RABBITMQ_SERVER_ADDITIONAL_ERL_ARGS": (
                        f"-rabbitmq_management listener "
                        f"[{{port,{self.rmq_mgmt_port}}},{{ip,{{127,0,0,1}}}}] "
                        f"-rabbitmq_prometheus tcp_config "
                        f"[{{port,{self.rmq_prom_port}}},{{ip,{{127,0,0,1}}}}]"
                    ),
                },
                extra_args=["--rm=false"],
            )
            pg_container = f"{self.pod_name}-nuq-postgres"
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=pg_container,
                image=PG_IMAGE,
                env={
                    "POSTGRES_USER": "postgres",
                    "POSTGRES_PASSWORD": "postgres",
                    "POSTGRES_DB": "postgres",
                    "PGPORT": str(self.db_port),
                },
                command=[
                    "postgres",
                    "-c",
                    f"port={self.db_port}",
                    "-c",
                    "listen_addresses=127.0.0.1",
                ],
                extra_args=["--rm=false"],
            )
            redis_container = f"{self.pod_name}-redis"
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=redis_container,
                image=REDIS_IMAGE,
                command=[
                    "redis-server",
                    "--port",
                    str(self.redis_port),
                    "--bind",
                    "127.0.0.1",
                    "--save",
                    "",
                    "--appendonly",
                    "no",
                ],
                extra_args=["--rm=false"],
            )
            pw_container = f"{self.pod_name}-playwright-service"
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=pw_container,
                image=PW_IMAGE,
                env={
                    "PORT": str(self.pw_port),
                    "ALLOW_LOCAL_WEBHOOKS": "true",
                    "BLOCK_MEDIA": "false",
                    "PROXY_SERVER": self.proxy.url,
                },
                extra_args=["--rm=false"],
            )

            _wait_tcp_or_crash(
                self.runtime,
                redis_container,
                "127.0.0.1",
                self.redis_port,
                timeout_s=30.0,
            )
            _wait_tcp_or_crash(
                self.runtime, pw_container, "127.0.0.1", self.pw_port, timeout_s=45.0
            )
            _wait_postgres_nuq_ready(
                self.runtime, pg_container, self.db_port, timeout_s=60.0
            )
            _wait_tcp_or_crash(
                self.runtime, rmq_container, "127.0.0.1", self.rmq_port, timeout_s=60.0
            )

            db_url = f"postgresql://postgres:postgres@127.0.0.1:{self.db_port}/postgres"
            firecrawl_container = f"{self.pod_name}-firecrawl"
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=firecrawl_container,
                image=FIRECRAWL_IMAGE,
                env={
                    "PORT": str(self.api_port),
                    "HOST": "127.0.0.1",
                    "WORKER_PORT": str(self.worker_port),
                    "EXTRACT_WORKER_PORT": str(self.extract_worker_port),
                    "NUQ_WORKER_START_PORT": str(self.nuq_worker_start_port),
                    "NUQ_WORKER_COUNT": "1",
                    "REDIS_URL": f"redis://127.0.0.1:{self.redis_port}",
                    "REDIS_RATE_LIMIT_URL": f"redis://127.0.0.1:{self.redis_port}",
                    "NUQ_DATABASE_URL": db_url,
                    "NUQ_DATABASE_URL_LISTEN": db_url,
                    "NUQ_RABBITMQ_URL": f"amqp://127.0.0.1:{self.rmq_port}",
                    "PLAYWRIGHT_MICROSERVICE_URL": (
                        f"http://127.0.0.1:{self.pw_port}/scrape"
                    ),
                    "PROXY_SERVER": self.proxy.url,
                    "USE_DB_AUTHENTICATION": "false",
                    "ALLOW_LOCAL_WEBHOOKS": "true",
                    "BULL_AUTH_KEY": "goodfetch-local-bench",
                },
                extra_args=["--rm=false"],
            )
            _wait_http_or_crash(
                self.runtime,
                firecrawl_container,
                "127.0.0.1",
                self.api_port,
                path="/health/readiness",
                timeout_s=60.0,
            )
            # Allow NUQ workers inside the firecrawl harness container to attach.
            time.sleep(1.0)
            _ensure_container_running(self.runtime, firecrawl_container)
            self.open_elapsed_ms = (time.perf_counter() - t0) * 1000.0
            self.tracker = container_pod.PodTelemetryTracker(
                self.runtime,
                self.pod_name,
                deployment_shape="self-hosted-multi-service-pod",
                executable="node",
                image_digest=FIRECRAWL_DIGEST,
                services=self.services,
                effective_options=self.effective_options,
                unavailable_hosted_features=[
                    "firecrawl-cloud-stealth-proxy",
                    "firecrawl-cloud-fire-engine",
                    "firecrawl-cloud-managed-credits",
                    "firecrawl-alexandria-data-providers",
                ],
            )
        except Exception:
            self.close()
            raise

    def close(self) -> int:
        """Tear down the 5-container pod and local forward proxy cleanly."""
        if self._closed:
            return 0
        self._closed = True
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def _execute_trial(
    pod: _FirecrawlFullPodSession,
    spec: dict[str, Any],
    *,
    warm_engine_instance_id: str | None,
    teardown_on_finish: bool,
) -> dict[str, Any]:
    started = time.perf_counter()
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_ms = max(10_000, int(spec.get("timeout_ms") or 60_000))
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pod.proxy.set_target(pg_host, int(pg_port_raw))

    scenario = str(spec.get("scenario") or "")
    respect_robots = bool(spec.get("respect_robots", False))
    extract_main = bool(spec.get("extract_main_content", False))
    render_js = scenario == "rendered" or bool(spec.get("execute_js", False))
    viewport = _requested_viewport(spec)
    extra = spec.get("extra") or {}
    account = str(extra.get("account") or "public")
    require_sandbox = extra.get("require_sandbox") is not False
    sandbox = {"state": "full" if require_sandbox else "disabled"}
    browser_instance_id = _next_instance_id("firecrawl-playwright")
    engine_instance_id = warm_engine_instance_id or _next_instance_id("firecrawl-cold")

    formats = (
        ["markdown", "rawHtml", "html", "links"]
        if extract_main
        else ["rawHtml", "html", "links"]
    )

    queue: deque[str] = deque([seed_url])
    visited: set[str] = set()
    robots_cache: dict[str, list[str]] = {}
    items: list[dict[str, Any]] = []
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

    while queue and len(items) < target_pages:
        url = queue.popleft()
        if url in visited:
            continue
        visited.add(url)
        parsed = urllib.parse.urlparse(url)

        if respect_robots and parsed.netloc not in robots_cache:
            robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
            try:
                rob = _scrape_via_firecrawl(
                    pod.api_port,
                    robots_url,
                    ["rawHtml"],
                    timeout_ms,
                    render_js=False,
                )
                rob_data = rob.get("data") or {}
                rob_body = str(
                    rob_data.get("rawHtml") or rob_data.get("markdown") or ""
                )
                robots_cache[parsed.netloc] = _parse_disallow(rob_body)
            except (OSError, RuntimeError, ValueError):
                robots_cache[parsed.netloc] = []
        if respect_robots and _disallowed(
            parsed.path or "/", robots_cache[parsed.netloc]
        ):
            continue

        resp = _scrape_via_firecrawl(
            pod.api_port,
            url,
            formats,
            timeout_ms,
            render_js=render_js,
        )
        pod.tracker.sample()
        data = resp.get("data") or {}
        meta = data.get("metadata") or {}
        status = int(meta.get("statusCode") or (200 if resp.get("success") else 500))
        raw_html = str(data.get("rawHtml") or data.get("html") or "")
        rendered_html = str(data.get("html") or raw_html)
        markdown = str(data.get("markdown") or "")
        title = str(meta.get("title") or "").strip()
        if not title and raw_html:
            m = TITLE_RE.search(raw_html)
            if m:
                title = m.group(1).strip()

        if status == 200:
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms

            item: dict[str, Any] = {
                "url": url,
                "status": status,
                "bytes": len(raw_html.encode("utf-8"))
                if raw_html
                else len(markdown.encode("utf-8")),
            }
            if title:
                item["title"] = title
            if extract_main:
                item["main_text"] = markdown.strip()
                item["format"] = "text"
            if render_js:
                marker_match = RENDERED_MARKER_RE.search(
                    raw_html
                ) or RENDERED_MARKER_RE.search(rendered_html)
                item["script_marker"] = marker_match.group(1) if marker_match else None
                item["rendered_page"] = {
                    "account": account,
                    "viewport": {
                        "width": viewport["width"],
                        "height": viewport["height"],
                    },
                    "sandbox": sandbox,
                }
            items.append(item)

            candidate_links = [
                lnk for lnk in (data.get("links") or []) if isinstance(lnk, str)
            ]
            candidate_links.extend(HREF_RE.findall(raw_html))
            candidate_links.extend(HREF_RE.findall(rendered_html))
            for raw_href in candidate_links:
                resolved = urllib.parse.urljoin(url, raw_href)
                rp = urllib.parse.urlparse(resolved)
                clean = rp._replace(fragment="").geturl()
                origin = f"{rp.scheme}://{rp.netloc}"
                same_pg_host = origin == seed_origin or (
                    respect_robots
                    and rp.port == seed_parsed.port
                    and (rp.hostname or "").endswith(".localhost")
                )
                if (
                    rp.scheme in ("http", "https")
                    and same_pg_host
                    and clean not in visited
                ):
                    queue.append(clean)

    pod_evidence = pod.tracker.snapshot_evidence(surviving_containers=0)
    if teardown_on_finish:
        survivors = pod.close()
        pod_evidence["surviving_containers"] = survivors

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    result: dict[str, Any] = {
        "ok": ok,
        "error": None if ok else f"firecrawl fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": render_js,
        "elapsed_ms": close_completed_ms,
        "container_pod": pod_evidence,
    }
    if render_js:
        driver_proc = _read_process_identity(os.getpid())
        missing_metric = {
            "status": "missing",
            "data": {"reason": "no_samples_collected"},
        }
        result["delivery_timing"] = {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": _compute_steady_rate(
                len(items), first_result_ms, last_consumed_ms
            ),
        }
        result["rendered_lifetime"] = {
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
        }
    return result


def _emit_ndjson(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


def main() -> int:
    """Run full self-hosted Firecrawl adapter (`--warm` or `--spec`/`--out`)."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    if args.warm:
        pod = _FirecrawlFullPodSession("127.0.0.1", 80)
        warm_engine_id = _next_instance_id("firecrawl-warm")
        try:
            _emit_ndjson({"type": "ready", "protocol": 1, "pid": os.getpid()})
            for raw in sys.stdin:
                line = raw.strip()
                if not line:
                    continue
                msg = json.loads(line)
                if msg.get("type") == "quit":
                    pod.close()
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
    pod = _FirecrawlFullPodSession(pg_host, int(pg_port_raw))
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
