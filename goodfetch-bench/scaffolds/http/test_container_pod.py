"""Contract tests for the HTTP and CDP container collectors."""

from __future__ import annotations

import http.client
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))

import container_pod


@pytest.mark.parametrize(
    ("pss_bytes", "seconds", "expected"),
    [
        pytest.param(1_000_000_000, 1.0, 1.0, id="one-gb-second"),
        pytest.param(250_000_000, 0.5, 0.125, id="fractional"),
        pytest.param(10, 0.0, 0.0, id="zero"),
        pytest.param(10, -1.0, 0.0, id="negative"),
        pytest.param(10, float("inf"), 0.0, id="infinite"),
        pytest.param(10, float("nan"), 0.0, id="nan"),
    ],
)
def test_pod_ram_uses_same_decimal_gb_seconds_as_host(
    pss_bytes: int, seconds: float, expected: float
) -> None:
    """Only a finite positive interval contributes to the host's decimal GB·s."""
    assert container_pod.ram_gb_seconds(pss_bytes, seconds) == expected


@pytest.mark.parametrize(
    ("ticks_per_sec", "expected"),
    [
        pytest.param(250.0, (0.5, 1.0, 789), id="own-cpu-only"),
        pytest.param(0.0, None, id="zero"),
        pytest.param(-1.0, None, id="negative"),
        pytest.param(float("inf"), None, id="infinite"),
        pytest.param(float("nan"), None, id="nan"),
    ],
)
def test_pod_cpu_counts_each_process_once_after_reaping(
    ticks_per_sec: float, expected: tuple[float, float, int] | None
) -> None:
    """Reaped child time in the parent must not duplicate child high-water marks."""
    stat = "42 (worker (1)) S 1 1 1 0 -1 0 0 0 0 0 125 250 100 125 20 0 1 0 789"
    assert container_pod.process_cpu_sample(stat, ticks_per_sec) == expected


@pytest.mark.parametrize(
    "stat",
    [
        pytest.param("", id="empty"),
        pytest.param("42 (worker) S 1 1 1", id="truncated"),
        pytest.param("42 (broken", id="unclosed-name"),
    ],
)
def test_malformed_process_sample_never_becomes_zero(stat: str) -> None:
    """Missing CPU is not a measured zero."""
    assert container_pod.process_cpu_sample(stat, 100.0) is None


_MANIFEST = "sha256:" + "1" * 64
_CONFIG = "sha256:" + "2" * 64
_PLACEHOLDER = "sha256:" + "0" * 64


def _inspected_image() -> dict[str, str]:
    return {"image_digest": _MANIFEST, "image_id": _CONFIG}


@pytest.mark.parametrize(
    "pin", [pytest.param(_MANIFEST, id="registry"), pytest.param(_CONFIG, id="local")]
)
def test_pod_matches_the_observed_image_kind_for_each_service(pin: str) -> None:
    """Local builds pin a configuration ID, registry images a manifest digest."""
    observed = _inspected_image()
    assert container_pod.observed_image(observed, {"image_digest": pin}) == pin


@pytest.mark.parametrize(
    ("observed", "pin"),
    [
        pytest.param({}, _MANIFEST, id="missing-observation"),
        pytest.param(_inspected_image(), "", id="empty"),
        pytest.param(_inspected_image(), "sha256:abc", id="truncated"),
        pytest.param(_inspected_image(), _PLACEHOLDER, id="placeholder"),
        pytest.param(_inspected_image(), "sha256:" + "3" * 64, id="other-image"),
        pytest.param({"image_id": "sha256:abc"}, "sha256:abc", id="matching-truncated"),
        pytest.param(
            {"image_digest": _PLACEHOLDER}, _PLACEHOLDER, id="matching-placeholder"
        ),
    ],
)
def test_pod_rejects_unverified_images(observed: dict[str, str], pin: str) -> None:
    """Even a matching inspection cannot turn an invalid pin into evidence."""
    with pytest.raises(RuntimeError):
        container_pod.observed_image(observed, {"image_digest": pin})


# The collector's own PID is reserved, even in a small container PID namespace.
_FIRST_PID = os.getpid() + 1
_SECOND_PID = _FIRST_PID + 1


def test_pod_checks_disjoint_processes_and_cgroups() -> None:
    """Sibling cgroups with a common name prefix are distinct."""
    container_pod.verify_disjoint_services(
        [
            {"name": "a", "pid": _FIRST_PID, "cgroup_path": "/pods/a"},
            {"name": "b", "pid": _SECOND_PID, "cgroup_path": "/pods/ab"},
        ]
    )


@pytest.mark.parametrize(
    ("pid", "group"),
    [
        pytest.param(_FIRST_PID, "/pods/ab", id="duplicate-pid"),
        pytest.param(_SECOND_PID, "/pods/a/nested", id="descendant"),
        pytest.param(_SECOND_PID, "/pods", id="ancestor"),
        pytest.param(_SECOND_PID, "/pods/a", id="same-group"),
    ],
)
def test_pod_rejects_overlapping_services(pid: int, group: str) -> None:
    """A service and its ancestor cannot both be charged as dedicated cgroups."""
    with pytest.raises(RuntimeError):
        container_pod.verify_disjoint_services(
            [
                {"name": "a", "pid": _FIRST_PID, "cgroup_path": "/pods/a"},
                {"name": "b", "pid": pid, "cgroup_path": group},
            ]
        )


def test_reverse_proxy_records_the_actual_upstream_status_once_per_url() -> None:
    """Keep distinct origins separate and never infer success from the API code."""
    body = b'<nav><a href="/second">go</a></nav>'
    first = "http://a.localhost/x"
    second = "http://b.localhost/x"

    class Origin(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self) -> None:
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

        def request(url: str) -> tuple[int, bytes, bool]:
            conn.request("GET", urlsplit(proxy.wrap_url(url)).path)
            response = conn.getresponse()
            return response.status, response.read(), response.will_close

        try:
            # Keep both responses pending on the same connection and path.
            failed = request(first)
            succeeded = request(second)
            assert failed == (503, body, False)
            assert succeeded == (200, body, False)
            assert proxy.take_response(first) == (503, body)
            assert proxy.take_response(first) == (0, b"")
            assert proxy.take_response(second) == (200, body)
            assert proxy.take_response(second) == (0, b"")
        finally:
            conn.close()
            proxy.close()
            server.shutdown()
            thread.join()
