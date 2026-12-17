"""Unit tests for `run.compare_quality` (spec #4752, #4849)."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import RunNotFoundError
from goodfetch_collie_client.generated.models import RunId
from goodfetch_foxhound import (
    QualityPopulation,
    QualityStatus,
    QualityThresholds,
    RunCompareQualityParams,
    RunCompareQualityResult,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over

if TYPE_CHECKING:
    from collections.abc import Callable


class _CompareFakeEngine(ByteStream):
    """In-memory fake engine answering `hello`, `run.compare_quality`, and `bye`."""

    def __init__(
        self,
        on_compare: Callable[[dict[str, object]], dict[str, object]],
    ) -> None:
        self._on_compare = on_compare
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self._buf = bytearray()
        self.calls: list[dict[str, object]] = []

    async def _send_json(self, message: dict[str, object]) -> None:
        await self._send.send((json.dumps(message) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._recv.receive()

    async def send(self, item: bytes) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            message = json.loads(raw.decode("utf-8"))
            method = message.get("method")
            req_id = message.get("id")
            if method == "hello":
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "run.compare_quality":
                params = message.get("params", {})
                self.calls.append(params)
                reply = self._on_compare(params)
                await self._send_json({"jsonrpc": "2.0", "id": req_id, **reply})
            elif method == "bye":
                await self._send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._send.aclose()

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


_SAMPLE_RESULT: dict[str, object] = {
    "result": {
        "run_id": "cur-1",
        "dataset": "pages",
        "status": "warned",
        "population": "sample",
        "window": 5,
        "sample_size": 2,
        "reads_performed": 2,
        "incomplete_coverage": True,
        "suppressed_reasons": [],
        "current": {
            "run_id": "cur-1",
            "accessible": True,
            "comparable": True,
            "lifecycle": "finished",
            "verdict": "verified",
            "completeness": "complete",
            "eligibility": "committed",
            "records_total": 4,
            "records_inspected": 2,
            "errors": {
                "succeeded": 4,
                "blocked": 0,
                "response_unavailable": 0,
                "failed": 0,
                "skipped": 0,
                "denominator": 4,
                "blocked_bps": 0,
                "unavailable_bps": 0,
                "failed_bps": 0,
            },
            "prior_endings": [],
        },
        "history": [
            {
                "run_id": "hist-1",
                "accessible": True,
                "comparable": True,
                "lifecycle": "finished",
                "verdict": "verified",
                "completeness": "complete",
                "eligibility": "committed",
                "records_total": 4,
                "records_inspected": 2,
                "prior_endings": [],
            }
        ],
        "field_coverage": [
            {
                "field": "price",
                "numerator": 1,
                "denominator": 2,
                "coverage_bps": 5000,
                "baseline_numerator": 2,
                "baseline_denominator": 2,
                "baseline_coverage_bps": 10000,
                "delta_bps": -5000,
            }
        ],
        "findings": [
            {
                "code": "field_coverage_drop",
                "severity": "warn",
                "field": "price",
                "observed_bps": 5000,
                "threshold_bps": 4000,
                "baseline_bps": 10000,
                "message": "Field `price` coverage dropped by 5000 bps.",
            }
        ],
    }
}


@pytest.mark.covers("operation:run.compare_quality")
@pytest.mark.anyio
async def test_async_compare_quality_frames_params_and_decodes_result() -> None:
    """AsyncFoxhound.compare_quality sends run.compare_quality and decodes result."""
    fake = _CompareFakeEngine(lambda _params: _SAMPLE_RESULT)
    async with async_connect_over(fake) as foxhound:
        result = await foxhound.compare_quality(
            RunCompareQualityParams(
                run_id=RunId("cur-1"),
                history_run_ids=[RunId("hist-1")],
                dataset="pages",
                fields=["price"],
                window=5,
                sample_size=2,
                thresholds=QualityThresholds(max_field_drop_bps=4000),
            )
        )

    assert isinstance(result, RunCompareQualityResult)
    assert len(fake.calls) == 1
    assert fake.calls[0]["run_id"] == "cur-1"
    assert fake.calls[0]["history_run_ids"] == ["hist-1"]
    assert fake.calls[0]["sample_size"] == 2
    assert result.status == QualityStatus.warned
    assert result.population == QualityPopulation.sample
    assert result.reads_performed == 2
    assert result.incomplete_coverage is True
    assert result.field_coverage is not None
    assert result.field_coverage[0].coverage_bps == 5000
    assert result.field_coverage[0].delta_bps == -5000


def test_sync_compare_quality_frames_params_and_decodes_result() -> None:
    """Sync Foxhound.compare_quality matches async behavior."""
    fake = _CompareFakeEngine(lambda _params: _SAMPLE_RESULT)
    with connect_over(fake) as foxhound:
        result = foxhound.compare_quality(
            RunCompareQualityParams(run_id=RunId("cur-1"), disabled=False)
        )

    assert isinstance(result, RunCompareQualityResult)
    assert result.status == QualityStatus.warned
    assert len(fake.calls) == 1


@pytest.mark.anyio
async def test_async_compare_quality_maps_run_not_found_error() -> None:
    """Engine run_not_found refusal maps to RunNotFoundError."""
    fake = _CompareFakeEngine(
        lambda _params: {
            "error": {
                "code": -32001,
                "message": "Run `missing` not found",
                "data": {
                    "code": "run_not_found",
                    "retryable": False,
                    "run_id": "missing",
                },
            }
        }
    )
    async with async_connect_over(fake) as foxhound:
        with pytest.raises(RunNotFoundError):
            await foxhound.compare_quality(
                RunCompareQualityParams(run_id=RunId("missing"))
            )
