"""Cross-platform HTTP-server competitor adapter scaffold (spec #4144, ticket #4172).

Starts a local loopback HTTP service on an ephemeral port (modeling server-based
competitors such as Firecrawl or Crawl4AI), dispatches trial jobs over HTTP POST
`/crawl`, and guarantees clean shutdown before exit so zero child processes remain.
"""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import socketserver
import sys
import threading
import time
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urljoin, urlparse

HREF_RE = re.compile(r'<a\s[^>]*href=["\']([^"\']+)["\']', re.IGNORECASE)


def _remaining(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("HTTP request timed out")
    return remaining


def _fetch(
    pg_addr: str, raw_url: str, timeout_s: float
) -> tuple[int, str, int, str | None]:
    parsed = urlparse(raw_url)
    host, port_str = pg_addr.rsplit(":", 1)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    conn = http.client.HTTPConnection(host, int(port_str), timeout=timeout_s)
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


def _parse_disallow(robots_txt: str) -> list[str]:
    rules: list[str] = []
    applies = False
    for raw in robots_txt.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        low = line.lower()
        if low.startswith("user-agent:"):
            applies = line.split(":", 1)[1].strip() == "*"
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


def _execute_crawl(spec: dict[str, Any]) -> dict[str, Any]:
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
        url = queue.popleft()
        if url in visited:
            continue
        visited.add(url)
        parsed = urlparse(url)
        try:
            if respect_robots:
                if parsed.netloc not in robots_cache:
                    robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
                    status, body, _, _ = _fetch(pg_addr, robots_url, timeout_s)
                    if 300 <= status < 400:
                        raise http.client.HTTPException("unsupported robots redirect")
                    rules = _parse_disallow(body) if status == 200 else []
                    robots_cache[parsed.netloc] = rules
                if _disallowed(parsed.path or "/", robots_cache[parsed.netloc]):
                    continue

            page_attempts += 1
            status, body, size, location = _fetch(pg_addr, url, timeout_s)
            if status == 301 and location:
                # The realistic site moves a page once within its origin.
                url = urljoin(url, location)
                target = urlparse(url)
                if (target.scheme, target.netloc) != (parsed.scheme, parsed.netloc):
                    raise http.client.HTTPException("cross-origin redirect")
                if url in visited or (
                    respect_robots
                    and _disallowed(target.path or "/", robots_cache[parsed.netloc])
                ):
                    continue
                visited.add(url)
                status, body, size, _ = _fetch(pg_addr, url, timeout_s)
            if 300 <= status < 400:
                raise http.client.HTTPException("unsupported page redirect")
        except (OSError, http.client.HTTPException) as exc:
            error = str(exc)
            break
        if status == 200:
            items.append({"url": url, "status": status, "bytes": size})
            for href in HREF_RE.findall(body):
                nxt = urljoin(url, href)
                if nxt not in visited:
                    queue.append(nxt)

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
        "elapsed_ms": (time.perf_counter() - started) * 1000.0,
    }


class _CrawlHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        del format, args

    def do_POST(self) -> None:
        if self.path != "/crawl":
            self.send_response(404)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", "0"))
        spec = json.loads(self.rfile.read(length).decode("utf-8"))
        payload = json.dumps(_execute_crawl(spec)).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class _LoopbackHTTPServer(ThreadingHTTPServer):
    """Loopback-only HTTP server that skips `socket.getfqdn()` during bind."""

    def server_bind(self) -> None:
        socketserver.TCPServer.server_bind(self)
        self.server_name = "127.0.0.1"
        self.server_port = int(self.server_address[1])


def _call_service(port: int, spec: dict[str, Any]) -> dict[str, Any]:
    body = json.dumps(spec).encode("utf-8")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    try:
        headers = {
            "Content-Type": "application/json",
            "Content-Length": str(len(body)),
        }
        conn.request("POST", "/crawl", body=body, headers=headers)
        resp = conn.getresponse()
        result = json.loads(resp.read().decode("utf-8"))
        if not isinstance(result, dict):
            raise ValueError("expected a crawl result object")
        return result
    finally:
        conn.close()


def _emit_ndjson(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload) + "\n")
    sys.stdout.flush()


def main() -> int:
    """Run the HTTP-server scaffold adapter in `--warm` or `--spec`/`--out` mode."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--spec", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--warm", action="store_true")
    args = parser.parse_args()

    server = _LoopbackHTTPServer(("127.0.0.1", 0), _CrawlHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        if args.warm:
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
                        res = _call_service(port, msg["spec"])
                        _emit_ndjson({"type": "done", "id": msg["id"], "result": res})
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
        result = _call_service(port, spec)
        args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
        return 0
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2.0)


if __name__ == "__main__":
    raise SystemExit(main())
