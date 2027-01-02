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


def _remaining(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("HTTP request timed out")
    return remaining


def _http_get(
    pg_addr: str, raw_url: str, timeout_s: float
) -> tuple[int, str, int, str | None]:
    parsed = urlparse(raw_url)
    host, port = rt.parse_host_port(pg_addr)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    conn = http.client.HTTPConnection(host, port, timeout=timeout_s)
    deadline = time.monotonic() + timeout_s
    try:
        headers = {"Host": parsed.netloc, "Connection": "close"}
        conn.request("GET", path, headers=headers)
        # getresponse() detaches the socket on Connection: close. Keep it
        # to apply the remaining hop timeout instead of renewing it per read.
        sock = conn.sock
        if sock is None:
            raise ConnectionError("HTTP connection closed before response")
        sock.settimeout(_remaining(deadline))
        with conn.getresponse() as resp:
            body = bytearray()
            while not resp.isclosed():
                sock.settimeout(_remaining(deadline))
                chunk = resp.read1(64 * 1024)
                if not chunk:
                    break
                body.extend(chunk)
            if resp.length:
                raise http.client.IncompleteRead(bytes(body), resp.length)
            _remaining(deadline)
        if resp.status == 429 or resp.status >= 500:
            raise http.client.HTTPException(f"{raw_url} returned HTTP {resp.status}")
        text = body.decode("utf-8", errors="replace")
        return resp.status, text, len(body), resp.getheader("Location")
    finally:
        conn.close()


def _run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    started = time.perf_counter()
    timeout_ms = max(1, int(spec.get("timeout_ms", 30_000)))
    timeout_s = timeout_ms / 1000
    target_pages = max(1, int(spec.get("expected_pages", 1)))
    pg_addr = str(spec["proving_ground_addr"])
    respect_robots = bool(spec.get("respect_robots", False))

    queue: deque[str] = deque([str(spec["seed_url"])])
    visited: set[str] = set()
    robots_cache: dict[str, list[str]] = {}
    items: list[dict[str, Any]] = []
    page_attempts = 0
    error = None

    while queue and len(items) < target_pages:
        current = queue.popleft()
        if current in visited:
            continue
        visited.add(current)

        parsed = urlparse(current)
        try:
            if respect_robots:
                if parsed.netloc not in robots_cache:
                    robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
                    r_status, r_body, _, _ = _http_get(pg_addr, robots_url, timeout_s)
                    if 300 <= r_status < 400:
                        raise http.client.HTTPException("unsupported robots redirect")
                    robots_cache[parsed.netloc] = (
                        rt.parse_disallow_rules(r_body) if r_status == 200 else []
                    )
                if rt.is_disallowed(parsed.path or "/", robots_cache[parsed.netloc]):
                    continue

            page_attempts += 1
            status, body, size, location = _http_get(pg_addr, current, timeout_s)
            if status == 301 and location:
                # The realistic site moves a page once within its origin.
                current = urljoin(current, location)
                target = urlparse(current)
                if (target.scheme, target.netloc) != (parsed.scheme, parsed.netloc):
                    raise http.client.HTTPException("cross-origin redirect")
                if current in visited or (
                    respect_robots
                    and rt.is_disallowed(
                        target.path or "/", robots_cache[parsed.netloc]
                    )
                ):
                    continue
                visited.add(current)
                status, body, size, _ = _http_get(pg_addr, current, timeout_s)
            if 300 <= status < 400:
                raise http.client.HTTPException("unsupported page redirect")
        except (OSError, http.client.HTTPException) as exc:
            error = str(exc)
            break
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
        "error": None if ok else error or f"fetched {len(items)}/{target_pages} pages",
        "pages_fetched": len(items),
        "items": items,
        "browser_launched": False,
        "http_client": {
            "page_attempts": page_attempts,
            "budget_rejections": None,
            "settings": {
                "worker_limit": 1,
                "page_budget": None,
                "request_timeout_ms": timeout_ms,
                "retry_limit": 0,
                "transport_retry_limit": 0,
                "client_scope": "request",
                "policy_scope": "job" if respect_robots else "disabled",
                "document_cache": "bypassed",
            },
        },
        "elapsed_ms": elapsed_ms,
    }


def main() -> int:
    """Run the Python scaffold adapter in `--warm` or `--spec`/`--out` mode."""
    return rt.run_sync_adapter_cli(_run_trial)


if __name__ == "__main__":
    raise SystemExit(main())
