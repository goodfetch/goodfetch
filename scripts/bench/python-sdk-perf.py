"""On-demand Python SDK import-time, pyperf, and Memray performance checks (#4710).

Runs strictly outside fast PR merge gates:
    uv run python scripts/bench/python-sdk-perf.py
    uv run python scripts/bench/python-sdk-perf.py --mode importtime
    uv run --with pyperf python scripts/bench/python-sdk-perf.py --mode pyperf
    uv run --with memray python scripts/bench/python-sdk-perf.py --mode memray
"""

from __future__ import annotations

import argparse
import base64
import gc
import importlib
import importlib.util
import json
import statistics
import subprocess
import sys
import tempfile
import time
import tracemalloc
from pathlib import Path
from typing import TYPE_CHECKING, Protocol, cast

from goodfetch_collie_client._file_saving import iter_decoded_base64_chunks
from goodfetch_collie_client._framing import LineReader, Result, object_members

if TYPE_CHECKING:
    from collections.abc import Callable
    from contextlib import AbstractContextManager


class _PyperfBenchmark(Protocol):
    def mean(self) -> float: ...


class _PyperfRunner(Protocol):
    def bench_func(self, name: str, func: Callable[[], int]) -> _PyperfBenchmark: ...


class _PyperfModule(Protocol):
    def Runner(self, *, values: int, warmups: int, processes: int) -> _PyperfRunner: ...


class _MemrayMetadata(Protocol):
    peak_memory: int
    total_allocations: int


class _MemrayFileReader(Protocol):
    metadata: _MemrayMetadata


class _MemrayModule(Protocol):
    def Tracker(self, path: Path) -> AbstractContextManager[object]: ...
    def FileReader(self, path: Path) -> _MemrayFileReader: ...


def _measure_importtime(statement: str) -> dict[str, object]:
    """Runs a fresh interpreter with `-X importtime` and parses timing rows."""
    proc = subprocess.run(
        [sys.executable, "-X", "importtime", "-c", statement],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    models_loaded = False
    total_us = 0
    for line in proc.stderr.splitlines():
        if not line.startswith("import time:"):
            continue
        parts = [part.strip() for part in line.removeprefix("import time:").split("|")]
        if len(parts) != 3:
            continue
        self_us_text, cum_us_text, module_name = parts
        if not cum_us_text.isdigit():
            continue
        cum_us = int(cum_us_text)
        total_us = max(total_us, cum_us)
        if module_name == "goodfetch_collie_client.generated.models":
            models_loaded = True
            _ = self_us_text
    return {
        "statement": statement,
        "cumulative_ms": round(total_us / 1000.0, 2),
        "generated_models_loaded": models_loaded,
    }


def run_importtime() -> dict[str, object]:
    """Measures `-X importtime` across client, Collie SDK, and generated models."""
    collie_client = _measure_importtime("import goodfetch_collie_client")
    collie_sdk = _measure_importtime("import goodfetch_collie")
    models_only = _measure_importtime("import goodfetch_collie_client.generated.models")
    return {
        "goodfetch_collie_client": collie_client,
        "goodfetch_collie": collie_sdk,
        "generated_models": models_only,
    }


def run_pyperf() -> dict[str, object]:
    """Benchmarks framing decode and streaming base64 decode (pyperf when available)."""
    sample_frame = (
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"url": "https://example.test", "status": 200, "ok": True},
            },
            separators=(",", ":"),
        )
        + "\n"
    ).encode("utf-8")
    payload_b64 = base64.b64encode(b"0123456789abcdef" * 16_384).decode("ascii")
    reader = LineReader()

    def bench_framing() -> int:
        count = 0
        for _ in range(500):
            for frame in reader.feed(sample_frame):
                if isinstance(frame, Result):
                    _ = object_members(frame.result)
                    count += 1
        return count

    def bench_b64() -> int:
        total = 0
        for chunk in iter_decoded_base64_chunks(payload_b64):
            total += len(chunk)
        return total

    has_pyperf = importlib.util.find_spec("pyperf") is not None
    if has_pyperf:
        pyperf = cast("_PyperfModule", importlib.import_module("pyperf"))

        runner = pyperf.Runner(values=3, warmups=1, processes=1)
        framing_bench = runner.bench_func("framing_500_lines", bench_framing)
        b64_bench = runner.bench_func("base64_stream_256kib", bench_b64)
        return {
            "runner": "pyperf",
            "framing_500_lines_mean_ms": round(framing_bench.mean() * 1000.0, 3),
            "base64_stream_256kib_mean_ms": round(b64_bench.mean() * 1000.0, 3),
        }

    # Deterministic fallback when pyperf is not installed in the workspace venv.
    bench_framing()
    bench_b64()
    framing_samples: list[float] = []
    b64_samples: list[float] = []
    for _ in range(5):
        t0 = time.perf_counter()
        bench_framing()
        framing_samples.append((time.perf_counter() - t0) * 1000.0)
        t1 = time.perf_counter()
        bench_b64()
        b64_samples.append((time.perf_counter() - t1) * 1000.0)
    return {
        "runner": "stdlib-fallback",
        "hint": (
            "Run with `uv run --with pyperf python "
            "scripts/bench/python-sdk-perf.py --mode pyperf`"
        ),
        "framing_500_lines_median_ms": round(statistics.median(framing_samples), 3),
        "base64_stream_256kib_median_ms": round(statistics.median(b64_samples), 3),
    }


def run_memray() -> dict[str, object]:
    """Profiles framing + streaming base64 heap allocations (Memray if installed)."""
    sample_frame = (
        json.dumps(
            {"jsonrpc": "2.0", "id": 7, "result": {"written": False, "bytes": 65536}},
            separators=(",", ":"),
        )
        + "\n"
    ).encode("utf-8")
    payload_b64 = base64.b64encode(b"a" * (512 * 1024)).decode("ascii")
    reader = LineReader()

    def workload() -> int:
        total = 0
        for _ in range(1000):
            for frame in reader.feed(sample_frame):
                if isinstance(frame, Result):
                    total += 1
        for _ in range(4):
            for part in iter_decoded_base64_chunks(payload_b64):
                total += len(part)
        return total

    has_memray = importlib.util.find_spec("memray") is not None
    if has_memray:
        memray = cast("_MemrayModule", importlib.import_module("memray"))

        with tempfile.TemporaryDirectory() as tmpdir:
            capture = Path(tmpdir) / "capture.bin"
            with memray.Tracker(capture):
                processed = workload()
            reader_obj = memray.FileReader(capture)
            peak_bytes = int(reader_obj.metadata.peak_memory)
            total_allocs = int(reader_obj.metadata.total_allocations)
        return {
            "profiler": "memray",
            "processed_units": processed,
            "peak_memory_kib": round(peak_bytes / 1024.0, 2),
            "total_allocations": total_allocs,
        }

    gc.collect()
    tracemalloc.start()
    try:
        before, _ = tracemalloc.get_traced_memory()
        tracemalloc.reset_peak()
        processed = workload()
        gc.collect()
        after, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    return {
        "profiler": "tracemalloc-fallback",
        "hint": (
            "Run with `uv run --with memray python "
            "scripts/bench/python-sdk-perf.py --mode memray`"
        ),
        "processed_units": processed,
        "peak_traced_kib": round(peak / 1024.0, 2),
        "retained_delta_bytes": after - before,
    }


def main() -> None:
    """Runs selected on-demand Python SDK performance checks and prints JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=("importtime", "pyperf", "memray", "all"),
        default="all",
    )
    args = parser.parse_args()
    report: dict[str, object] = {}
    if args.mode in ("importtime", "all"):
        report["importtime"] = run_importtime()
    if args.mode in ("pyperf", "all"):
        report["pyperf"] = run_pyperf()
    if args.mode in ("memray", "all"):
        report["memray"] = run_memray()
    sys.stdout.write(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
