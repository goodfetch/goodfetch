"""Out-of-process container-only full self-hosted Firecrawl (`AGPL-3.0`, multi-service).

Spec #4667, ticket #4744, ADR 0018, ADR 0025.

Explicitly distinct from standalone zero-DB Rust `firecrawl-local` (#4672):
runs Firecrawl's full self-hosted multi-service API stack inside an isolated
rootless pod (`firecrawl` API and workers, `redis`, `nuq-postgres` and `rabbitmq`,
plus `playwright-service` for rendering), drives it strictly over loopback HTTP
(`POST /v2/scrape`) using Python stdlib only (`lockfile = "stdlib"`), sums full
pod/cgroup `sum(PSS)` + monotonic CPU across primary and EVERY sidecar
container, and tears down the entire pod cleanly leaving zero surviving containers.
"""

from __future__ import annotations

import http.client
import os
import random
import socket
import subprocess
import sys
import time
from contextlib import ExitStack
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "http"))

import container_pod
import runtime as rt
import service_crawl
from service_browser import ServiceBrowser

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


def _pick_listener_ports(
    count: int, width: int, reserved: set[int], max_attempts: int = 256
) -> list[int]:
    """Choose distinct service listeners outside the host's outbound TCP range.

    NuQ opens the worker, prefetch and reconciler metrics listeners only after
    the database and queue start. A bind-to-zero probe releases a port that
    outbound connections can immediately reclaim, including the middle of
    this three-port block.
    """
    if sys.platform == "linux":
        config = Path("/proc/sys/net/ipv4/ip_local_port_range")
        low, high = map(int, config.read_text(encoding="ascii").split())
    else:
        low, high = 49_152, 65_535
    ports: list[int] = []
    for _ in range(max_attempts):
        base = random.randrange(1024, 58_000)
        end = base + width - 1
        if end >= 58_000 or (base <= high and end >= low):
            continue
        if not reserved.isdisjoint(range(base - 4, end + 5)):
            continue
        try:
            with ExitStack() as stack:
                for port in range(base, end + 1):
                    sock = stack.enter_context(
                        socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                    )
                    sock.bind(("0.0.0.0", port))
        except OSError:
            continue
        ports.append(base)
        reserved.update(range(base - 4, end + 5))
        if len(ports) == count:
            return ports
    raise RuntimeError(
        f"unable to allocate {count} groups of {width} free listener ports "
        f"after {max_attempts} attempts (allocated {len(ports)})"
    )


class _FirecrawlFullPodSession:
    """Manages one 5-container rootless pod for full self-hosted Firecrawl."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.scenario = os.environ.get("GOODFETCH_BENCH_SCENARIO")
        if self.scenario not in {"raw", "polite", "extraction", "rendered"}:
            raise ValueError("Firecrawl requires GOODFETCH_BENCH_SCENARIO")
        self.render_js = self.scenario == "rendered"
        self.runtime = container_pod.detect_runtime()
        self.proxy: container_pod.LocalForwardProxy | container_pod.LocalReverseProxy
        self.reverse: container_pod.LocalReverseProxy | None
        if self.render_js:
            self.proxy = container_pod.LocalForwardProxy(pg_host, pg_port)
            self.reverse = None
            self.proxy_server = self.proxy.url
            proxy_endpoint = self.proxy.url
        else:
            self.proxy = container_pod.LocalReverseProxy(
                pg_host, pg_port, bind_ip="127.0.0.1"
            )
            self.reverse = self.proxy
            self.proxy_server = ""
            proxy_endpoint = self.proxy.origin
        reserved_ports = {self.proxy.port, pg_port}
        try:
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
            ) = _pick_listener_ports(11, 1, reserved_ports)
            # harness.js binds NUQ_WORKER_START_PORT (+0 worker, +1 prefetch,
            # +2 reconciler).
            (self.nuq_worker_start_port,) = _pick_listener_ports(1, 3, reserved_ports)
        except (OSError, ValueError, RuntimeError):
            self.proxy.close()
            raise
        self.pod_name = (
            f"gf-firecrawl-{os.getpid()}-{int(time.time() * 1000) % 1000000}"
        )
        self.effective_options = {
            "ALLOW_LOCAL_WEBHOOKS": "true",
            "NUQ_WORKER_COUNT": "1",
            "scrape_engine": "playwright" if self.render_js else "fetch",
            "PORT": str(self.api_port),
            "service_proxy": proxy_endpoint,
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
                    "PROXY_SERVER": self.proxy_server,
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
        if not self.render_js:
            self.services = [
                s for s in self.services if s["name"] != "playwright-service"
            ]
        self.tracker: Any = None
        self.browser = ServiceBrowser("playwright-service") if self.render_js else None
        self._closed = False
        self._start()

    def _start(self) -> None:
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
            if self.render_js:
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
                        "PROXY_SERVER": self.proxy_server,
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
            if self.render_js:
                _wait_tcp_or_crash(
                    self.runtime,
                    pw_container,
                    "127.0.0.1",
                    self.pw_port,
                    timeout_s=45.0,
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
                        if self.render_js
                        else ""
                    ),
                    "PROXY_SERVER": self.proxy_server,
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
            _ensure_container_running(self.runtime, firecrawl_container)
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
        """Tear down the selected deployment and its local proxy."""
        if self._closed:
            return 0
        self._closed = True
        if self.tracker is not None:
            self.tracker.stop_sampling()
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def main() -> int:
    """Run full self-hosted Firecrawl adapter (`--warm` or `--spec`/`--out`)."""
    return rt.run_pod_adapter_cli(
        _FirecrawlFullPodSession,
        lambda pod, spec, _warm_id, teardown: service_crawl.execute_trial(
            pod,
            spec,
            teardown,
            service="firecrawl",
            reverse=pod.reverse,
            browser=pod.browser,
        ),
    )


if __name__ == "__main__":
    raise SystemExit(main())
