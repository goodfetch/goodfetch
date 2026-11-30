"""Cross-platform Python competitor adapter scaffold (spec #4144, ticket #4172).

Speaks both `--spec <in> --out <out>` (cold) and `--warm` NDJSON
(`ready` -> `run` -> `done` -> `quit`) using only the Python standard library.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import sys
import time
from collections import deque
from pathlib import Path
from typing import Any
from urllib.parse import urljoin, urlparse

HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)


def _parse_host_port(addr: str) -> tuple[str, int]:
    host, port_str = addr.rsplit(":", 1)
    return host, int(port_str)


def _http_get(pg_addr: str, raw_url: str, timeout_s: float) -> tuple[int, str, int]:
    parsed = urlparse(raw_url)
    host, port = _parse_host_port(pg_addr)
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


def _parse_disallow_rules(robots_txt: str) -> list[str]:
    rules: list[str] = []
    applies = False
    for raw_line in robots_txt.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        lower = line.lower()
        if lower.startswith("user-agent:"):
            agent = line.split(":", 1)[1].strip()
            applies = agent == "*"
        elif applies and lower.startswith("disallow:"):
            pattern = line.split(":", 1)[1].strip()
            if pattern:
                rules.append(pattern)
    return rules


def _is_disallowed(pathname: str, rules: list[str]) -> bool:
    for rule in rules:
        if "*" in rule:
            regex = "^" + re.escape(rule).replace(r"\*", ".*")
            if re.match(regex, pathname):
                return True
        elif pathname.startswith(rule):
            return True
    return False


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
                    _parse_disallow_rules(r_body) if r_status == 200 else []
                )
            if _is_disallowed(parsed.path or "/", robots_cache[parsed.netloc]):
                continue

        status, body, size = _http_get(pg_addr, current, timeout_s)
        if status == 200:
            items.append({"url": current, "status": status, "bytes": size})
            for href in HREF_RE.findall(body):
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


def _emit_ndjson(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload) + "\n")
    sys.stdout.flush()


def main() -> int:
    """Run the Python scaffold adapter in `--warm` or `--spec`/`--out` mode."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    if args.warm:
        _emit_ndjson({"type": "ready", "protocol": 1, "pid": os.getpid()})
        for raw_line in sys.stdin:
            line = raw_line.strip()
            if not line:
                continue
            msg = json.loads(line)
            if msg.get("type") == "quit":
                return 0
            if msg.get("type") == "run":
                try:
                    result = _run_trial(msg["spec"])
                    _emit_ndjson({"type": "done", "id": msg["id"], "result": result})
                except Exception as exc:
                    _emit_ndjson(
                        {"type": "error", "id": msg.get("id"), "message": str(exc)}
                    )
        return 0

    if args.spec is None or args.out is None:
        sys.stderr.write(
            "usage: adapter.py --spec <spec.json> --out <out.json> | --warm\n"
        )
        return 2

    spec = json.loads(args.spec.read_text(encoding="utf-8"))
    result = _run_trial(spec)
    args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
