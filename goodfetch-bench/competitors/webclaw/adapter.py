"""Out-of-process container-only Webclaw (`AGPL-3.0`, `ghcr.io/0xmassi/webclaw:v0.7.7`).

Spec #4667, ticket #4744, ADR 0018, ADR 0025.

Runs the unmodified pinned upstream `ghcr.io/0xmassi/webclaw:v0.7.7` container
image (`webclaw-server`) inside an isolated rootless container pod, drives it
strictly over loopback HTTP (`POST /v1/scrape`) using Python stdlib only
(`lockfile = "stdlib"`), collects full pod/cgroup `sum(PSS)` + monotonic CPU
telemetry, and tears down the pod cleanly leaving zero surviving containers.
"""

from __future__ import annotations

import os
import sys
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "http"))

import container_pod
import runtime as rt
import service_crawl

IMAGE_DIGEST = "sha256:2bd590231c86ad8b2e804e4c3f1259e2aa670799ece6c8f059d390f616ebfb0c"
IMAGE_REF = f"ghcr.io/0xmassi/webclaw@{IMAGE_DIGEST}"


class _WebclawPodSession:
    """Manages one rootless container pod running unmodified `webclaw-server`."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.runtime = container_pod.detect_runtime()
        self.proxy = container_pod.LocalReverseProxy(pg_host, pg_port)
        self.api_port = container_pod.pick_free_port()
        self.pod_name = f"gf-webclaw-{os.getpid()}-{int(time.time() * 1000) % 1000000}"
        self.container_name = f"{self.pod_name}-webclaw-server"
        allow_cidrs = f"{self.proxy.bind_ip}/32,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16"
        self.effective_options = {
            "WEBCLAW_ALLOW_CIDRS": allow_cidrs,
            "WEBCLAW_HOST": "127.0.0.1",
            "WEBCLAW_PORT": str(self.api_port),
            "api_mode": "open-loopback",
            "format": "html",
        }
        self.services = [
            {
                "name": "webclaw-server",
                "role": "primary",
                "image": IMAGE_REF,
                "image_digest": IMAGE_DIGEST,
                "executable": "webclaw-server",
                "required": True,
                "effective_options": dict(self.effective_options),
            }
        ]
        self.tracker: Any = None
        self._closed = False
        self._start(allow_cidrs)

    def _start(self, allow_cidrs: str) -> None:
        container_pod.create_pod(self.runtime, self.pod_name, network="host")
        try:
            container_pod.start_container(
                self.runtime,
                pod_name=self.pod_name,
                name=self.container_name,
                image=IMAGE_REF,
                env={
                    "WEBCLAW_ALLOW_CIDRS": allow_cidrs,
                    "WEBCLAW_HOST": "127.0.0.1",
                    "WEBCLAW_PORT": str(self.api_port),
                },
                command=[
                    "webclaw-server",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(self.api_port),
                ],
            )
            container_pod.wait_http_ready(
                "127.0.0.1",
                self.api_port,
                path="/health",
                timeout_s=20.0,
                accepted_statuses=(200,),
            )
            self.tracker = container_pod.PodTelemetryTracker(
                self.runtime,
                self.pod_name,
                deployment_shape="single-container-http-server",
                executable="webclaw-server",
                image_digest=IMAGE_DIGEST,
                services=self.services,
                effective_options=self.effective_options,
                unavailable_hosted_features=[
                    "webclaw-hosted-js-render",
                    "webclaw-hosted-anti-bot",
                    "webclaw-hosted-async-jobs",
                    "webclaw-hosted-multi-tenant",
                ],
            )
        except Exception:
            self.close()
            raise

    def close(self) -> int:
        """Tear down the container pod and local reverse proxy cleanly."""
        if self._closed:
            return 0
        self._closed = True
        if self.tracker is not None:
            self.tracker.stop_sampling()
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def main() -> int:
    """Run the container-only Webclaw adapter (`--warm` or `--spec`/`--out`)."""
    return rt.run_pod_adapter_cli(
        _WebclawPodSession,
        lambda pod, spec, _warm_id, teardown: service_crawl.execute_trial(
            pod,
            spec,
            teardown,
            service="webclaw",
            reverse=pod.proxy,
        ),
    )


if __name__ == "__main__":
    raise SystemExit(main())
