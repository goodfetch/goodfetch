"""Cross-platform Python competitor adapter scaffold (spec #4144, ticket #4172).

Speaks both `--spec <in> --out <out>` (cold) and `--warm` NDJSON
(`ready` -> `run` -> `done` -> `quit`) using only the Python standard library.
"""

from __future__ import annotations

import http.client
import sys
import time
from collections import deque
from pathlib import Path
from typing import Any
from urllib.parse import urljoin, urlparse

sys.path.insert(0, str(Path(__file__).resolve().parent))

import runtime as rt


def _http_get(pg_addr: str, raw_url: str, timeout_s: float) -> tuple[int, str, int]:
    parsed = urlparse(raw_url)
    host, port = rt.parse_host_port(pg_addr)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    conn = http.client.HTTPConnection(host, port, timeout=timeout_s)
    try:
        headers = {"Host": parsed.netloc, "Connection": "close"}
        conn.request("GET", path, headers=headers)
        resp = conn.getresponse()
        body = resp.read()
        return resp.status, body.decode("utf-8", errors="replace"), len(body)
    finally:
        conn.close()


def _run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    started = time.perf_counter()
    timeout_s = max(1.0, float(spec.get("timeout_ms", 30000)) / 1000.0)
    target_pages = max(1, int(spec.get("expected_pages", 1)))
    pg_addr = str(spec["proving_ground_addr"])
    respect_robots = bool(spec.get("respect_robots", False))

    queue: deque[str] = deque([str(spec["seed_url"])])
    visited: set[str] = set()
    robots_cache: dict[str, list[str]] = {}
    items: list[dict[str, Any]] = []

    while queue and len(items) < target_pages:
        current = queue.popleft()
        if current in visited:
            continue
        visited.add(current)

        parsed = urlparse(current)
        if respect_robots:
            if parsed.netloc not in robots_cache:
                robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
                r_status, r_body, _ = _http_get(pg_addr, robots_url, timeout_s)
                robots_cache[parsed.netloc] = (
                    rt.parse_disallow_rules(r_body) if r_status == 200 else []
                )
            if rt.is_disallowed(parsed.path or "/", robots_cache[parsed.netloc]):
                continue

        status, body, size = _http_get(pg_addr, current, timeout_s)
        if status == 200:
            items.append({"url": current, "status": status, "bytes": size})
            for href in rt.HREF_RE.findall(body):
                next_url = urljoin(current, href)
                if next_url not in visited:
                    queue.append(next_url)

    elapsed_ms = (time.perf_counter() - started) * 1000.0
    ok = len(items) >= target_pages
    return {
        "ok": ok,
        "error": None if ok else f"fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": False,
        "elapsed_ms": elapsed_ms,
    }


def main() -> int:
    """Run the Python scaffold adapter in `--warm` or `--spec`/`--out` mode."""
    return rt.run_sync_adapter_cli(_run_trial)


if __name__ == "__main__":
    raise SystemExit(main())
