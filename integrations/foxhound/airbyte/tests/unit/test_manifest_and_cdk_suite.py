"""Manifest validation, offline QA, and Airbyte CDK standard suite (#1526)."""

from __future__ import annotations

import json
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import TYPE_CHECKING, Any

import pytest
from source_goodfetch_foxhound import (
    SourceGoodfetchFoxhound,
    flatten_dataset_record,
    load_manifest,
    load_metadata,
    validate_manifest,
    validate_metadata,
)

if TYPE_CHECKING:
    from collections.abc import Iterator

TEST_TOKEN = "gf-airbyte-test-token-1526"
SAMPLE_RECORDS: list[dict[str, Any]] = [
    {
        "number": i,
        "value": {"sku": f"SKU-{i:03d}", "title": f"Item {i}", "price": i * 10},
        "request_id": f"req-{i}",
        "url": f"http://shop.test/catalog/{i}",
        "committed_at": f"2026-11-29T00:00:0{i}Z",
        "provenance": {"fetch_tier": "http"},
    }
    for i in range(1, 6)
]


@pytest.fixture
def local_records_server() -> Iterator[tuple[str, list[tuple[int, int | None]]]]:
    """Run a local loopback HTTP stand-in for Foxhound's Records route."""
    seen_ranges: list[tuple[int, int | None]] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if self.headers.get("Authorization") != f"Bearer {TEST_TOKEN}":
                self.send_response(401)
                self.end_headers()
                return
            parsed = urllib.parse.urlparse(self.path)
            qs = urllib.parse.parse_qs(parsed.query)
            from_num = int(qs.get("from", ["1"])[0])
            to_num = int(qs["to"][0]) if "to" in qs else None
            seen_ranges.append((from_num, to_num))

            matching = [
                r
                for r in SAMPLE_RECORDS
                if r["number"] >= from_num and (to_num is None or r["number"] <= to_num)
            ]
            last_num = matching[-1]["number"] if matching else None
            has_more = last_num is not None and any(
                r["number"] > last_num for r in SAMPLE_RECORDS
            )
            next_num = last_num + 1 if has_more and last_num is not None else None
            payload = {
                "dataset": "catalog",
                "from": from_num,
                "to": last_num if last_num is not None else from_num,
                "records": matching,
                "next": next_num,
            }
            body = json.dumps(payload).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            _ = (format, args)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield (f"http://127.0.0.1:{port}", seen_ranges)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.mark.covers("story:11-1141")
def test_manifest_and_metadata_offline_qa_pass() -> None:
    """Connector Builder manifest and Airbyte metadata pass offline QA validation."""
    manifest = load_manifest()
    assert validate_manifest(manifest) == []

    metadata = load_metadata()
    assert validate_metadata(metadata) == []

    source = SourceGoodfetchFoxhound(manifest)
    spec = source.spec()
    props = spec["connectionSpecification"]["properties"]
    assert props["token"]["airbyte_secret"] is True
    assert set(spec["connectionSpecification"]["required"]) == {
        "url",
        "token",
        "run_id",
        "datasets",
    }


@pytest.mark.covers("story:11-1141")
def test_cdk_standard_suite_check_discover_and_incremental_read(
    local_records_server: tuple[str, list[tuple[int, int | None]]],
) -> None:
    """CDK suite: `check`, `discover`, paginated `read`, and incremental state."""
    base_url, seen_ranges = local_records_server
    source = SourceGoodfetchFoxhound()
    config: dict[str, Any] = {
        "url": base_url,
        "token": TEST_TOKEN,
        "run_id": "run-1526",
        "datasets": ["catalog"],
        "page_size": 2,
    }

    # 1. `check` succeeds with valid token and fails with wrong token or bad config.
    assert source.check(config).status == "SUCCEEDED"
    bad_token_cfg = {**config, "token": "wrong-token"}
    assert source.check(bad_token_cfg).status == "FAILED"
    assert source.check({"url": "not-a-url"}).status == "FAILED"

    # 2. `discover` returns one incremental stream per Dataset with `number` cursor/PK.
    catalog = source.discover(config)
    assert len(catalog["streams"]) == 1
    stream = catalog["streams"][0]
    assert stream["name"] == "catalog"
    assert stream["supported_sync_modes"] == ["full_refresh", "incremental"]
    assert stream["default_cursor_field"] == ["number"]
    assert stream["source_defined_primary_key"] == [["number"]]

    # 3. Full `read` pages across `next` (page_size=2 over 5 records -> 3 requests).
    seen_ranges.clear()
    messages = source.read(config)
    records = [m.data for m in messages if m.type == "RECORD"]
    states = [m.data for m in messages if m.type == "STATE"]
    assert [r["number"] for r in records] == [1, 2, 3, 4, 5]
    assert records[0] == flatten_dataset_record(SAMPLE_RECORDS[0])
    assert records[0]["sku"] == "SKU-001"
    assert seen_ranges == [(1, 2), (3, 4), (5, 6)]
    assert len(states) == 1
    assert states[0]["stream"]["stream_state"] == {"number": 5}

    # 4. Incremental `read` from saved state=2 requests `from=3` and returns only 3..5.
    seen_ranges.clear()
    inc_messages = source.read(config, state={"catalog": {"number": 2}})
    inc_records = [m.data for m in inc_messages if m.type == "RECORD"]
    inc_states = [m.data for m in inc_messages if m.type == "STATE"]
    assert [r["number"] for r in inc_records] == [3, 4, 5]
    assert seen_ranges[0] == (3, 4)
    assert inc_states[-1]["stream"]["stream_state"] == {"number": 5}

    # 5. Incremental `read` from saved state=5 returns 0 records and preserves state=5.
    seen_ranges.clear()
    caught_up = source.read(config, state={"catalog": {"number": 5}})
    assert [m for m in caught_up if m.type == "RECORD"] == []
    assert caught_up[-1].data["stream"]["stream_state"] == {"number": 5}
    assert seen_ranges == [(6, 7)]
