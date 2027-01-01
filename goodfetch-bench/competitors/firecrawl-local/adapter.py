"""Out-of-process container-only Firecrawl Local (`AGPL-3.0`, `apps/local` v0.1.1).

Spec #4667, ticket #4672, ADR 0018, ADR 0025.

Explicitly distinct from full self-hosted multi-service `firecrawl` (#4744):
runs Firecrawl's standalone zero-DB Rust binary (`firecrawl-local serve`) inside
an isolated rootless container pod with `FIRECRAWL_CLOUD=off` and `--browser never`,
drives it strictly over loopback HTTP (`POST /v2/scrape`) using Python stdlib only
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
from build_image import IMAGE_TAG, verified_image_digest


class _FirecrawlLocalPodSession:
    """Manages one rootless container pod running standalone `firecrawl-local`."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.runtime = container_pod.detect_runtime()
        self.image_digest = verified_image_digest(self.runtime)
        self.proxy = container_pod.LocalForwardProxy(pg_host, pg_port)
        self.api_port = container_pod.pick_free_port()
        self.pod_name = (
            f"gf-firecrawl-local-{os.getpid()}-{int(time.time() * 1000) % 1000000}"
        )
        self.container_name = f"{self.pod_name}-firecrawl-local"
        self.effective_options = {
            "FIRECRAWL_CLOUD": "off",
            "HTTP_PROXY": self.proxy.url,
            "allow_private": "true",
            "browser": "never",
            "host": "127.0.0.1",
            "port": str(self.api_port),
        }
        self.services = [
            {
                "name": "firecrawl-local",
                "role": "primary",
                "image": IMAGE_TAG,
                "image_digest": self.image_digest,
                "executable": "firecrawl-local",
                "required": True,
                "effective_options": dict(self.effective_options),
            }
        ]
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
                image=self.image_digest,
                extra_args=["--pull=never"],
                env={
                    "FIRECRAWL_CLOUD": "off",
                    "HTTP_PROXY": self.proxy.url,
                    "http_proxy": self.proxy.url,
                    "NO_PROXY": "",
                    "no_proxy": "",
                },
                command=[
                    "serve",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(self.api_port),
                    "--allow-private",
                    "--browser",
                    "never",
                ],
            )
            container_pod.wait_tcp_ready("127.0.0.1", self.api_port, timeout_s=20.0)
            self.tracker = container_pod.PodTelemetryTracker(
                self.runtime,
                self.pod_name,
                deployment_shape="standalone-zero-db-local",
                executable="firecrawl-local",
                image_digest=self.image_digest,
                services=self.services,
                effective_options=self.effective_options,
                unavailable_hosted_features=[
                    "firecrawl-cloud-search",
                    "firecrawl-cloud-anti-bot-fallback",
                    "firecrawl-alexandria-data-providers",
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


def main() -> int:
    """Run the container-only Firecrawl Local adapter (`--warm` or `--spec`/`--out`)."""
    return rt.run_pod_adapter_cli(
        _FirecrawlLocalPodSession,
        lambda pod, spec, _warm_id, teardown: service_crawl.execute_trial(
            pod,
            spec,
            teardown,
            service="firecrawl-local",
        ),
    )


if __name__ == "__main__":
    raise SystemExit(main())
