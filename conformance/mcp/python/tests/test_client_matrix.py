"""MCP Python client matrix tests (ADR 0070, ticket #416)."""

from __future__ import annotations

import sys
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from goodfetch_mcp_conformance.runner import (
    MatrixCell,
    MatrixCellError,
    McpRevision,
    McpTransportKind,
    ProvingGroundTarget,
    StrictStdoutError,
    check_strict_stdio_child,
    run_http_negotiation_cases,
    run_python_matrix_cell,
)

if TYPE_CHECKING:
    from goodfetch_test_support import ProvingGround

MATRIX_SEED = 416

PYTHON_CELLS: list[tuple[McpTransportKind, McpRevision]] = [
    ("stdio", "2025-03-26"),
    ("http", "2025-03-26"),
    ("stdio", "2025-06-18"),
    ("http", "2025-06-18"),
    ("stdio", "2025-11-25"),
    ("http", "2025-11-25"),
    ("stdio", "2026-07-28"),
    ("http", "2026-07-28"),
]


@pytest.fixture
def proving_ground_seed() -> int:
    """Use a fixed deterministic Proving ground seed for the client matrix."""
    return MATRIX_SEED


def _target_for(proving_ground: ProvingGround) -> ProvingGroundTarget:
    url = proving_ground.start_url("catalog/2")
    resolve = {host: [addr] for host, addr in proving_ground.resolve.items()}

    def count_observations() -> int:
        obs = proving_ground.observations()
        requests = cast("list[object]", obs.get("requests", []))
        return len(requests)

    return ProvingGroundTarget(
        url=url,
        resolve=resolve,
        private_ranges=list(proving_ground.resolve.keys()),
        count_observations=count_observations,
    )


@pytest.mark.parametrize(("transport", "revision"), PYTHON_CELLS)
def test_python_mcp_matrix_cell(
    proving_ground: ProvingGround,
    transport: McpTransportKind,
    revision: McpRevision,
) -> None:
    """Every Python client matrix cell passes against `goodfetch-collie mcp`."""
    cell = MatrixCell(client="python", transport=transport, revision=revision)
    target = _target_for(proving_ground)
    result = anyio.run(run_python_matrix_cell, cell, target)
    assert result.negotiated_version == revision
    assert result.tool_count > 0
    assert result.cancelled_cleanly is True
    assert "Goodfetch Collie" in result.docs_preview


def test_python_mcp_negotiation_edge_cases() -> None:
    """Verify unsupported older, unknown newer, and 2026-07-28 missing/stale `_meta`."""
    report = anyio.run(run_http_negotiation_cases)
    assert report.unsupported_older_reply_version == "2025-11-25"
    assert report.unknown_newer_reply_version == "2025-11-25"
    assert report.missing_meta_rejected is True
    assert report.stale_meta_rejected is True


def test_python_strict_stdout_catches_bad_output() -> None:
    """StrictStdout rejects a child writing non-JSON-RPC text to stdout."""
    with pytest.raises(StrictStdoutError):
        anyio.run(
            check_strict_stdio_child,
            [sys.executable, "-c", "import sys; sys.stdout.write('stray log line\\n')"],
        )


def test_python_cell_failure_names_client_transport_and_revision(
    proving_ground: ProvingGround,
) -> None:
    """A failing cell error names client, transport, and revision."""
    cell = MatrixCell(client="python", transport="stdio", revision="2026-07-28")
    target = _target_for(proving_ground)

    async def run_bad() -> None:
        await run_python_matrix_cell(
            cell,
            target,
            binary=Path(sys.executable),
            base_args=("-c", "import sys; sys.stdout.write('not jsonrpc\\n')"),
        )

    with pytest.raises(MatrixCellError) as exc_info:
        anyio.run(run_bad)
    message = str(exc_info.value)
    assert "python" in message
    assert "stdio" in message
    assert "2026-07-28" in message
