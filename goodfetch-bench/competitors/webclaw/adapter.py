"""Out-of-process container-only Webclaw (`AGPL-3.0`, `ghcr.io/0xmassi/webclaw:v0.7.7`).

Spec #4667, ticket #4744, ADR 0018, ADR 0025.

Runs the unmodified pinned upstream `ghcr.io/0xmassi/webclaw:v0.7.7` container
image (`webclaw-server`) inside an isolated rootless container pod, drives it
strictly over loopback HTTP (`POST /v1/scrape`) using Python stdlib only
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
IMAGE_DIGEST = "sha256:2bd590231c86ad8b2e804e4c3f1259e2aa670799ece6c8f059d390f616ebfb0c"
IMAGE_REF = f"ghcr.io/0xmassi/webclaw@{IMAGE_DIGEST}"
HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)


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
            applies = agent in ("*", "webclaw")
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


def _scrape_via_webclaw(
    port: int,
    url: str,
    fmt: str,
    timeout_ms: int,
) -> dict[str, Any]:
    body = json.dumps({"url": url, "format": fmt}).encode("utf-8")
    conn = http.client.HTTPConnection(
        "127.0.0.1", port, timeout=max(5.0, timeout_ms / 1000.0)
    )
    try:
        conn.request(
            "POST",
            "/v1/scrape",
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
                f"webclaw-server /v1/scrape HTTP {resp.status}: {raw[:200]}"
            )
        return json.loads(raw)
    finally:
        conn.close()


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
            "format": "json",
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
        survivors = container_pod.teardown_pod(self.runtime, self.pod_name)
        self.proxy.close()
        return survivors


def _crawl_via_webclaw_in_pod(
    pod: _WebclawPodSession,
    seed_url: str,
    target_pages: int,
    timeout_ms: int,
) -> list[dict[str, Any]]:
    """Run Webclaw's built-in crawler inside the running pod container.

    `webclaw-server`'s stateless `/v1/scrape` strips `<nav>` chrome before
    returning extracted content; running `webclaw --crawl` inside the same
    pod container uses Webclaw's native link frontier while keeping all
    processes inside the measured pod cgroup/PID namespace.
    """
    proxied_seed = pod.proxy.wrap_direct_url(seed_url)
    parsed_seed = urllib.parse.urlparse(seed_url)
    timeout_s = max(10.0, timeout_ms / 1000.0)
    proc = subprocess.run(
        [
            pod.runtime,
            "exec",
            pod.container_name,
            "webclaw",
            "--crawl",
            "--max-pages",
            str(target_pages),
            "--depth",
            "3",
            "--concurrency",
            "2",
            "--timeout",
            str(max(5, int(timeout_s))),
            "-f",
            "jsonl",
            proxied_seed,
        ],
        capture_output=True,
        text=True,
        timeout=timeout_s + 10.0,
        check=False,
    )
    pod.tracker.sample()
    items: list[dict[str, Any]] = []
    seen_urls: set[str] = set()
    for raw_line in proc.stdout.splitlines():
        line = raw_line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        if rec.get("error"):
            continue
        raw_url = str(rec.get("url") or "")
        canonical_url = pod.proxy.unwrap_url(
            raw_url,
            fallback_scheme=parsed_seed.scheme or "http",
            fallback_netloc=parsed_seed.netloc,
        )
        if canonical_url in seen_urls:
            continue
        seen_urls.add(canonical_url)
        ext = rec.get("extraction") or {}
        content = ext.get("content") or {}
        meta = ext.get("metadata") or {}
        markdown = str(content.get("markdown") or "")
        plain_text = str(content.get("plain_text") or markdown)
        title = str(meta.get("title") or "").strip()
        item: dict[str, Any] = {
            "url": canonical_url,
            "status": 200,
            "bytes": len(markdown.encode("utf-8"))
            if markdown
            else len(plain_text.encode("utf-8")),
            "main_text": plain_text.strip(),
            "format": "text",
        }
        if title:
            item["title"] = title
        items.append(item)
        if len(items) >= target_pages:
            break
    if not items and proc.returncode != 0:
        raise RuntimeError(
            f"webclaw --crawl exited {proc.returncode}: {proc.stderr.strip()[:240]}"
        )
    return items


def _execute_trial(
    pod: _WebclawPodSession,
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
    pod.proxy.set_target(pg_host, int(pg_port_raw), default_host=seed_parsed.netloc)

    respect_robots = bool(spec.get("respect_robots", False))
    extract_main = bool(spec.get("extract_main_content", False))

    if extract_main and not respect_robots:
        items = _crawl_via_webclaw_in_pod(pod, seed_url, target_pages, timeout_ms)
        pod_evidence = pod.tracker.snapshot_evidence(surviving_containers=0)
        if teardown_on_finish:
            survivors = pod.close()
            pod_evidence["surviving_containers"] = survivors
        ok = len(items) >= target_pages
        return {
            "ok": ok,
            "error": None
            if ok
            else f"webclaw fetched {len(items)}/{target_pages} pages",
            "pages_fetched": len(items),
            "items": items,
            "browser_launched": False,
            "elapsed_ms": (time.perf_counter() - started) * 1000.0,
            "container_pod": pod_evidence,
        }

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
                rob = _scrape_via_webclaw(
                    pod.api_port,
                    pod.proxy.wrap_url(robots_url),
                    "text",
                    timeout_ms,
                )
                rob_body = str(rob.get("text") or "")
                robots_cache[parsed.netloc] = _parse_disallow(rob_body)
            except (OSError, RuntimeError, ValueError):
                robots_cache[parsed.netloc] = []
        if respect_robots and _disallowed(
            parsed.path or "/", robots_cache[parsed.netloc]
        ):
            continue

        proxied_url = pod.proxy.wrap_url(url)
        resp = _scrape_via_webclaw(pod.api_port, proxied_url, "json", timeout_ms)
        pod.tracker.sample()

        payload = resp.get("json") or {}
        content = payload.get("content") or {}
        meta = payload.get("metadata") or resp.get("metadata") or {}
        markdown = str(content.get("markdown") or "")
        plain_text = str(content.get("plain_text") or markdown)
        title = str(meta.get("title") or "").strip()

        item: dict[str, Any] = {
            "url": url,
            "status": 200,
            "bytes": len(markdown.encode("utf-8"))
            if markdown
            else len(plain_text.encode("utf-8")),
        }
        if title:
            item["title"] = title
        if extract_main:
            item["main_text"] = plain_text.strip()
            item["format"] = "text"
        items.append(item)

        raw_links = content.get("links") or []
        candidate_links: list[str] = []
        for entry in raw_links:
            if isinstance(entry, dict) and isinstance(entry.get("href"), str):
                candidate_links.append(entry["href"])
            elif isinstance(entry, str):
                candidate_links.append(entry)

        # Also scan HTML links if readability stripped navigation links.
        if len(queue) + len(items) < target_pages and not candidate_links:
            html_resp = _scrape_via_webclaw(
                pod.api_port, proxied_url, "html", timeout_ms
            )
            candidate_links.extend(HREF_RE.findall(str(html_resp.get("html") or "")))

        for raw_href in candidate_links:
            unwrapped = pod.proxy.unwrap_url(
                raw_href,
                fallback_scheme=parsed.scheme or "http",
                fallback_netloc=parsed.netloc,
            )
            resolved = urllib.parse.urljoin(url, unwrapped)
            rp = urllib.parse.urlparse(resolved)
            clean = rp._replace(fragment="").geturl()
            origin = f"{rp.scheme}://{rp.netloc}"
            same_pg_host = origin == seed_origin or (
                respect_robots
                and rp.port == seed_parsed.port
                and (rp.hostname or "").endswith(".localhost")
            )
            if rp.scheme in ("http", "https") and same_pg_host and clean not in visited:
                queue.append(clean)

    pod_evidence = pod.tracker.snapshot_evidence(surviving_containers=0)
    if teardown_on_finish:
        survivors = pod.close()
        pod_evidence["surviving_containers"] = survivors

    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None if ok else f"webclaw fetched {len(items)}/{target_pages} pages",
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
    """Run the container-only Webclaw adapter (`--warm` or `--spec`/`--out`)."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    if args.warm:
        pod = _WebclawPodSession("127.0.0.1", 80)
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
    pod = _WebclawPodSession(pg_host, int(pg_port_raw))
    try:
        result = _execute_trial(pod, spec, teardown_on_finish=True)
    finally:
        pod.close()
    args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
