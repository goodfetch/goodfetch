"""Isolated Crawl4AI runner using LLMExtractionStrategy (spec #152, #183)."""

from __future__ import annotations

import http.client
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import urlsplit

from crawl4ai import LLMConfig, LLMExtractionStrategy


def _split(addr: str) -> tuple[str, int]:
    sep = addr.rfind(":")
    return addr[:sep], int(addr[sep + 1 :])


def _pg_request(
    pg_addr: str,
    host_header: str,
    path: str,
    *,
    method: str = "GET",
    body: bytes | None = None,
    content_type: str | None = None,
) -> tuple[int, bytes, str]:
    host, port = _split(pg_addr)
    headers: dict[str, str] = {"Host": host_header, "Connection": "close"}
    if content_type:
        headers["Content-Type"] = content_type
    if body is not None:
        headers["Content-Length"] = str(len(body))
    conn = http.client.HTTPConnection(host, port, timeout=30)
    try:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        return (
            resp.status,
            resp.read(),
            resp.getheader("Content-Type") or "application/json",
        )
    finally:
        conn.close()


def _start_model_proxy(pg_addr: str) -> tuple[ThreadingHTTPServer, str]:
    _, pg_port = _split(pg_addr)
    model_host = f"model.test:{pg_port}"

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            status, payload, ctype = _pg_request(
                pg_addr,
                model_host,
                self.path,
                method="POST",
                body=raw,
                content_type=self.headers.get("Content-Type") or "application/json",
            )
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, _format: str, *_args: object) -> None:
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_port}/v1"


def _flatten_records(raw: list[dict[str, Any]]) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    for item in raw:
        nested = item.get("records")
        if isinstance(nested, list):
            records.extend(entry for entry in nested if isinstance(entry, dict))
        elif "id" in item:
            records.append(item)
    return records


def _run(task_id: str, start_url: str, pg_addr: str) -> list[dict[str, Any]]:
    parsed = urlsplit(start_url)
    path = parsed.path or "/"
    if parsed.query:
        path = f"{path}?{parsed.query}"
    steps = list(range(4)) if task_id == "agent/2" else [None]

    server, proxy_v1 = _start_model_proxy(pg_addr)
    try:
        strategy = LLMExtractionStrategy(
            llm_config=LLMConfig(
                provider="openai/fake-model",
                api_token="fake-key",
                base_url=proxy_v1,
            ),
            extraction_type="block",
            instruction=f"Extract records for {start_url}",
            input_format="html",
            apply_chunking=False,
            verbose=False,
        )
        all_records: list[dict[str, Any]] = []
        for step in steps:
            if step is not None:
                step_body = json.dumps({"step": step}).encode("utf-8")
                status, _, _ = _pg_request(
                    pg_addr,
                    pg_addr,
                    "/time-step",
                    method="PUT",
                    body=step_body,
                    content_type="application/json",
                )
                if status not in (200, 204):
                    raise RuntimeError(f"PUT /time-step {step} failed: {status}")
            _, body, _ = _pg_request(pg_addr, parsed.netloc, path)
            html = body.decode("utf-8", errors="replace")
            extracted = strategy.extract(start_url, 0, html)
            all_records.extend(_flatten_records(extracted))
        return all_records
    finally:
        server.shutdown()
        server.server_close()


def main() -> None:
    """CLI entry point invoked by goodfetch_bench_crawl4ai.adapter."""
    task_id, start_url, pg_addr = sys.argv[1], sys.argv[2], sys.argv[3]
    records = _run(task_id, start_url, pg_addr)
    sys.stdout.write(json.dumps(records))


if __name__ == "__main__":
    main()
