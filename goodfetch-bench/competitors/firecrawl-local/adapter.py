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

import argparse
import http.client
import importlib.util
import json
import os
import re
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
IMAGE_TAG = "localhost/goodfetch-firecrawl-local:0.1.1"
HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)
TITLE_RE = re.compile(r"<title[^>]*>(.*?)</title>", re.IGNORECASE | re.DOTALL)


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


def _inspect_local_image_digest(runtime: str, image: str) -> str:
    proc = subprocess.run(
        [runtime, "image", "inspect", image, "--format", "{{.Id}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    raw = proc.stdout.strip()
    if raw.startswith("sha256:"):
        return raw
    if len(raw) == 64:
        return f"sha256:{raw}"
    return "sha256:" + ("0" * 64)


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
            applies = agent in ("*", "firecrawllocal")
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


def _scrape_via_firecrawl_local(
    port: int,
    url: str,
    formats: list[str],
    timeout_ms: int,
) -> dict[str, Any]:
    body = json.dumps(
        {
            "url": url,
            "formats": formats,
            "onlyMainContent": "markdown" in formats,
            "timeout": min(timeout_ms, 20_000),
        }
    ).encode("utf-8")
    conn = http.client.HTTPConnection(
        "127.0.0.1", port, timeout=max(5.0, timeout_ms / 1000.0)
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
            raise RuntimeError(
                f"firecrawl-local /v2/scrape HTTP {resp.status}: {raw[:200]}"
            )
        return json.loads(raw)
    finally:
        conn.close()


class _FirecrawlLocalPodSession:
    """Manages one rootless container pod running standalone `firecrawl-local`."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        self.runtime = container_pod.detect_runtime()
        self.proxy = container_pod.LocalForwardProxy(pg_host, pg_port)
        self.api_port = container_pod.pick_free_port()
        self.image_digest = _inspect_local_image_digest(self.runtime, IMAGE_TAG)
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
                image=IMAGE_TAG,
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
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def _execute_trial(
    pod: _FirecrawlLocalPodSession,
    spec: dict[str, Any],
    *,
    teardown_on_finish: bool,
) -> dict[str, Any]:
    started = time.perf_counter()
    target_pages = max(1, int(spec.get("expected_pages") or 1))
    timeout_ms = max(5_000, int(spec.get("timeout_ms") or 30_000))
    seed_url = str(spec["seed_url"])
    seed_parsed = urllib.parse.urlparse(seed_url)
    seed_origin = f"{seed_parsed.scheme}://{seed_parsed.netloc}"
    pg_addr = str(spec.get("proving_ground_addr") or "127.0.0.1:80")
    pg_host, pg_port_raw = pg_addr.rsplit(":", 1)
    pod.proxy.set_target(pg_host, int(pg_port_raw))

    respect_robots = bool(spec.get("respect_robots", False))
    extract_main = bool(spec.get("extract_main_content", False))
    formats = ["markdown", "rawHtml", "links"] if extract_main else ["rawHtml", "links"]

    queue: deque[str] = deque([seed_url])
    visited: set[str] = set()
    robots_cache: dict[str, list[str]] = {}
    items: list[dict[str, Any]] = []

    while queue and len(items) < target_pages:
        url = queue.popleft()
        if url in visited:
            continue
        visited.add(url)
        parsed = urllib.parse.urlparse(url)

        if respect_robots and parsed.netloc not in robots_cache:
            robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
            try:
                rob = _scrape_via_firecrawl_local(
                    pod.api_port, robots_url, ["rawHtml"], timeout_ms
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

        resp = _scrape_via_firecrawl_local(pod.api_port, url, formats, timeout_ms)
        pod.tracker.sample()
        data = resp.get("data") or {}
        meta = data.get("metadata") or {}
        status = int(meta.get("statusCode") or (200 if resp.get("success") else 500))
        raw_html = str(data.get("rawHtml") or data.get("html") or "")
        markdown = str(data.get("markdown") or "")
        title = str(meta.get("title") or "")
        if not title and raw_html:
            m = TITLE_RE.search(raw_html)
            if m:
                title = m.group(1).strip()

        if status == 200:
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
            items.append(item)

            candidate_links = [
                lnk for lnk in (data.get("links") or []) if isinstance(lnk, str)
            ]
            candidate_links.extend(HREF_RE.findall(raw_html))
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

    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None
        if ok
        else f"firecrawl-local fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": False,
        "elapsed_ms": (time.perf_counter() - started) * 1000.0,
        "container_pod": pod_evidence,
    }


def _emit_ndjson(payload: dict[str, Any]) -> None:
    _PROTO_OUT.write(json.dumps(payload) + "\n")
    _PROTO_OUT.flush()


def main() -> int:
    """Run the container-only Firecrawl Local adapter (`--warm` or `--spec`/`--out`)."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    if args.warm:
        pod = _FirecrawlLocalPodSession("127.0.0.1", 80)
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
                        res = _execute_trial(pod, msg["spec"], teardown_on_finish=False)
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
    pod = _FirecrawlLocalPodSession(pg_host, int(pg_port_raw))
    try:
        result = _execute_trial(pod, spec, teardown_on_finish=True)
    finally:
        pod.close()
    args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
