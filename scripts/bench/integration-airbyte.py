"""On-demand Airbyte Connector Builder streaming and subprocess benchmark.

Measures manifest/metadata loading, NDJSON record-stream serialization throughput,
tracemalloc peak allocation, and isolated `airbyte-cdk` runtime subprocess latency
strictly outside fast PR merge gates (Spec #4664 / #4711):
    uv run python scripts/bench/integration-airbyte.py
"""

from __future__ import annotations

import json
import sys
import time
import tracemalloc
from typing import Any

from source_goodfetch_foxhound import (
    RUNTIME_DIR,
    load_manifest,
    load_metadata,
    run_airbyte_cdk,
)


def bench_manifest_and_metadata(iterations: int = 50) -> dict[str, float]:
    """Benchmarks YAML manifest and metadata parsing latency."""
    start = time.perf_counter()
    for _ in range(iterations):
        load_manifest()
        load_metadata()
    elapsed_ms = (time.perf_counter() - start) * 1000.0
    return {
        "iterations": float(iterations),
        "total_ms": round(elapsed_ms, 2),
        "per_iter_ms": round(elapsed_ms / iterations, 3),
    }


def bench_ndjson_record_stream(record_count: int = 5000) -> dict[str, float]:
    """Benchmarks Airbyte protocol RECORD NDJSON encode/decode streaming throughput."""
    tracemalloc.start()
    start = time.perf_counter()
    total_bytes = 0
    for idx in range(record_count):
        envelope = {
            "type": "RECORD",
            "record": {
                "stream": "dataset_records",
                "emitted_at": 1_765_000_000_000 + idx,
                "data": {
                    "number": idx + 1,
                    "url": f"https://example.test/item/{idx}",
                    "sku": f"SKU-{idx:05d}",
                    "price_cents": 1999 + (idx % 100),
                },
            },
        }
        encoded = json.dumps(envelope, separators=(",", ":"))
        total_bytes += len(encoded)
        decoded: dict[str, Any] = json.loads(encoded)
        if decoded["type"] != "RECORD":
            msg = "unexpected Airbyte message type"
            raise RuntimeError(msg)
    elapsed_s = time.perf_counter() - start
    _, peak_bytes = tracemalloc.get_traced_memory()
    tracemalloc.stop()
    return {
        "records": float(record_count),
        "records_per_sec": round(record_count / max(elapsed_s, 1e-9), 1),
        "total_bytes": float(total_bytes),
        "peak_traced_kib": round(peak_bytes / 1024.0, 2),
        "elapsed_ms": round(elapsed_s * 1000.0, 2),
    }


def bench_cdk_subprocess() -> dict[str, object]:
    """Benchmarks isolated `airbyte-cdk` subprocess validation when provisioned."""
    runtime_venv = RUNTIME_DIR / ".venv"
    if not runtime_venv.is_dir():
        return {"skipped": True, "reason": f"{runtime_venv} not provisioned"}
    start = time.perf_counter()
    result = run_airbyte_cdk("validate-manifest")
    elapsed_ms = (time.perf_counter() - start) * 1000.0
    return {
        "skipped": False,
        "elapsed_ms": round(elapsed_ms, 2),
        "valid": bool(result.get("ok", True)),
    }


def main() -> None:
    """Runs Airbyte streaming and subprocess benchmarks and prints JSON metrics."""
    report = {
        "manifest_and_metadata": bench_manifest_and_metadata(),
        "ndjson_record_stream": bench_ndjson_record_stream(),
        "cdk_subprocess": bench_cdk_subprocess(),
    }
    sys.stdout.write(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
