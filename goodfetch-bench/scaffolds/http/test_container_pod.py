"""Contract tests for the HTTP and CDP container collectors."""

from __future__ import annotations

import http.client
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import container_pod


def test_pod_ram_uses_same_decimal_gb_seconds_as_host() -> None:
    """The host integrates 1,000,000,000 bytes for one second as exactly 1 GB·s."""
    assert container_pod.ram_gb_seconds(1_000_000_000, 1.0) == 1
    assert container_pod.ram_gb_seconds(250_000_000, 0.5) == 0.125
    for invalid in [0.0, -1.0, float("inf"), float("nan")]:
        assert container_pod.ram_gb_seconds(10, invalid) == 0


def test_pod_cpu_counts_each_process_once_after_reaping() -> None:
    """Reaped child time in the parent must not duplicate child high-water marks."""
    stat = "42 (worker (1)) S 1 1 1 0 -1 0 0 0 0 0 125 250 100 125 20 0 1 0 789"
    assert container_pod.process_cpu_sample(stat, 250.0) == (0.5, 1.0, 789)
    for invalid in [0.0, -1.0, float("inf"), float("nan")]:
        assert container_pod.process_cpu_sample(stat, invalid) is None


@pytest.mark.parametrize("stat", ["", "42 (worker) S 1 1 1", "42 (broken"])
def test_malformed_process_sample_never_becomes_zero(stat: str) -> None:
    """Missing CPU is not a measured zero."""
    assert container_pod.process_cpu_sample(stat, 100.0) is None


def test_pod_matches_the_observed_image_kind_for_each_service() -> None:
    """Local builds pin a configuration ID, registry images a manifest digest."""
    digest = "sha256:" + "1" * 64
    config = "sha256:" + "2" * 64
    observed = {"image_digest": digest, "image_id": config}
    assert container_pod.observed_image(observed, {"image_digest": digest}) == digest
    assert container_pod.observed_image(observed, {"image_digest": config}) == config
    for invalid in ["", "sha256:abc", "sha256:" + "0" * 64, "sha256:" + "3" * 64]:
        with pytest.raises(RuntimeError, match="image"):
            container_pod.observed_image(observed, {"image_digest": invalid})
    with pytest.raises(RuntimeError, match="image"):
        container_pod.observed_image({}, {"image_digest": digest})


def test_pod_checks_disjoint_processes_and_cgroups() -> None:
    """A service and its ancestor cannot both be charged as dedicated cgroups."""
    one: dict[str, Any] = {"name": "a", "pid": 42, "cgroup_path": "/pods/a"}
    two = {"name": "b", "pid": 43, "cgroup_path": "/pods/ab"}
    container_pod.verify_disjoint_services([one, two])
    for duplicate in [
        {**two, "pid": 42},
        {**two, "cgroup_path": "/pods/a/nested"},
        {**two, "cgroup_path": "/pods"},
        {**two, "cgroup_path": "/pods/a"},
    ]:
        with pytest.raises(RuntimeError, match="overlap"):
            container_pod.verify_disjoint_services([one, duplicate])


def test_reverse_proxy_records_the_actual_upstream_status_once_per_url() -> None:
    """Keep distinct origins separate and never infer success from the API code."""

    class Origin(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
            body = b'<nav><a href="/second">go</a></nav>'
            self.send_response(503 if self.headers["Host"] == "a.localhost" else 200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Origin) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        proxy = container_pod.LocalReverseProxy(
            "127.0.0.1", server.server_port, bind_ip="127.0.0.1"
        )
        conn = http.client.HTTPConnection(proxy.bind_ip, proxy.port, timeout=1)
        try:
            for url, status in [
                ("http://a.localhost/x", 503),
                ("http://b.localhost/x", 200),
            ]:
                conn.request("GET", urlsplit(proxy.wrap_url(url)).path)
                response = conn.getresponse()
                body = response.read()
                assert response.status == status
                assert proxy.take_response(url) == (status, body)
                assert proxy.take_response(url) == (0, b"")
                assert not response.will_close
        finally:
            conn.close()
            proxy.close()
            server.shutdown()
            thread.join()
