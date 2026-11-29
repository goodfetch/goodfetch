"""Isolated Skyvern runner using skyvern.client.Skyvern (spec #152, #183)."""

from __future__ import annotations

import http.client
import json
import os
import sys
from typing import Any

from skyvern.client import Skyvern


def _set_time_step(pg_addr: str, step: int) -> None:
    sep = pg_addr.rfind(":")
    host, port = pg_addr[:sep], int(pg_addr[sep + 1 :])
    body = json.dumps({"step": step}).encode("utf-8")
    conn = http.client.HTTPConnection(host, port, timeout=30)
    try:
        conn.request(
            "PUT",
            "/time-step",
            body=body,
            headers={
                "Host": pg_addr,
                "Content-Type": "application/json",
                "Content-Length": str(len(body)),
                "Connection": "close",
            },
        )
        resp = conn.getresponse()
        resp.read()
        if resp.status not in (200, 204):
            raise RuntimeError(f"PUT /time-step {step} failed: {resp.status}")
    finally:
        conn.close()


def _run(task_id: str, start_url: str, pg_addr: str) -> list[dict[str, Any]]:
    base_url = os.environ.get("SKYVERN_BASE_URL", "").strip()
    if not base_url:
        raise RuntimeError(
            "SKYVERN_BASE_URL is not set; start Skyvern self-hosted (or the local "
            "v1 stand-in) and set SKYVERN_BASE_URL"
        )
    client = Skyvern(base_url=base_url, api_key="fake-key")
    steps = list(range(4)) if task_id == "agent/2" else [None]
    all_records: list[dict[str, Any]] = []
    for step in steps:
        if step is not None:
            _set_time_step(pg_addr, step)
        response = client.run_task(
            prompt=f"Extract records for {start_url}",
            url=start_url,
            engine="skyvern-2.0",
        )
        output = response.output
        if isinstance(output, dict):
            recs = output.get("records", [])
            if isinstance(recs, list):
                all_records.extend(recs)
        elif isinstance(output, list):
            all_records.extend(output)
    return all_records


def main() -> None:
    """CLI entry point invoked by goodfetch_bench_skyvern.adapter."""
    task_id, start_url, pg_addr = sys.argv[1], sys.argv[2], sys.argv[3]
    records = _run(task_id, start_url, pg_addr)
    sys.stdout.write(json.dumps(records))


if __name__ == "__main__":
    main()
