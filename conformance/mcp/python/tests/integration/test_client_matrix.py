"""MCP Python client matrix tests (ADR 0070, ticket #416)."""

from __future__ import annotations

import os
import sys
import tomllib
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from goodfetch_mcp_conformance.runner import (
    REPO_ROOT,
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
from goodfetch_test_support import Tool

if TYPE_CHECKING:
    from goodfetch_test_support import ProvingGround, TestEnv

MATRIX_SEED = 416


def _read_python_cells() -> list[tuple[McpTransportKind, McpRevision]]:
    data = tomllib.loads(
        (REPO_ROOT / "conformance/mcp/matrix.toml").read_text(encoding="utf-8")
    )
    cells_raw = cast("list[dict[str, str]]", data.get("cell", []))
    cells: list[tuple[McpTransportKind, McpRevision]] = [
        (
            cast("McpTransportKind", entry["transport"]),
            cast("McpRevision", entry["revision"]),
        )
        for entry in cells_raw
        if entry.get("client") == "python"
    ]
    assert cells, "no python cells found in conformance/mcp/matrix.toml"
    return cells


PYTHON_CELLS: list[tuple[McpTransportKind, McpRevision]] = _read_python_cells()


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


@pytest.mark.covers("story:11-233")
@pytest.mark.parametrize(("transport", "revision"), PYTHON_CELLS)
def test_python_mcp_matrix_cell(
    request: pytest.FixtureRequest,
    transport: McpTransportKind,
    revision: McpRevision,
) -> None:
    """Every Python client matrix cell passes against `goodfetch-collie mcp`."""
    # ADR 0070 (#1369): Pre-merge runs the newest revision on TS v2 only; Release
    # and T3 (`GOODFETCH_MCP_MATRIX_FULL=1`) run every cell on Linux and the
    # stdio cells on every OS. Resolve fixtures lazily so skipped cells do not
    # spawn TestEnv + ProvingGround subprocesses.
    full_matrix = (
        os.environ.get("GOODFETCH_TEST_SUITE") == "release"
        or os.environ.get("GOODFETCH_MCP_MATRIX_FULL") == "1"
    )
    if not full_matrix and os.environ.get("GOODFETCH_TEST_SUITE") == "pre-merge":
        pytest.skip(
            "Python MCP matrix runs in release or with GOODFETCH_MCP_MATRIX_FULL=1"
        )
    if sys.platform != "linux" and transport != "stdio":
        pytest.skip(
            f"HTTP MCP client matrix runs on Linux only (platform={sys.platform})"
        )
    test_env = cast("TestEnv", request.getfixturevalue("test_env"))
    proving_ground = cast("ProvingGround", request.getfixturevalue("proving_ground"))
    cell = MatrixCell(client="python", transport=transport, revision=revision)
    target = _target_for(proving_ground)
    collie = test_env.tools.path(Tool.COLLIE)

    async def run() -> object:
        return await run_python_matrix_cell(cell, target, binary=collie)

    result = anyio.run(run)
    from goodfetch_mcp_conformance.runner import MatrixCellResult

    assert isinstance(result, MatrixCellResult)
    assert result.negotiated_version == revision
    assert result.tool_count > 0
    assert result.cancelled_cleanly is True
    assert "Goodfetch Collie" in result.docs_preview


# Covers: story:11-1134, mcp-profile:crawl
@pytest.mark.parametrize(
    ("transport", "revision"),
    [
        ("stdio", "2025-11-25"),
        ("http", "2025-11-25"),
        ("stdio", "2026-07-28"),
        ("http", "2026-07-28"),
    ],
)
def test_python_mcp_matrix_foxhound(
    test_env: TestEnv,
    proving_ground: ProvingGround,
    transport: McpTransportKind,
    revision: McpRevision,
) -> None:
    """Python MCP client connects to `goodfetch-foxhound mcp` over stdio and HTTP."""
    cell = MatrixCell(client="python", transport=transport, revision=revision)
    target = _target_for(proving_ground)
    foxhound = test_env.tools.path(Tool.FOXHOUND)

    async def run() -> object:
        return await run_python_matrix_cell(cell, target, binary=foxhound)

    result = anyio.run(run)
    from goodfetch_mcp_conformance.runner import MatrixCellResult

    assert isinstance(result, MatrixCellResult)
    assert result.negotiated_version == revision
    assert result.tool_count > 0
    assert result.cancelled_cleanly is True
    assert "Goodfetch Foxhound" in result.docs_preview


@pytest.mark.covers("story:11-233")
def test_python_mcp_negotiation_edge_cases(test_env: TestEnv) -> None:
    """Verify unsupported older, unknown newer, and 2026-07-28 missing/stale `_meta`."""
    collie = test_env.tools.path(Tool.COLLIE)

    async def run() -> object:
        return await run_http_negotiation_cases(binary=collie)

    from goodfetch_mcp_conformance.runner import NegotiationReport

    report = anyio.run(run)
    assert isinstance(report, NegotiationReport)
    assert report.unsupported_older_reply_version == "2025-11-25"
    assert report.unknown_newer_reply_version == "2025-11-25"
    assert report.missing_meta_rejected is True
    assert report.stale_meta_rejected is True


def test_python_mcp_negotiation_fails_on_broken_server() -> None:
    """Negotiation check fails cleanly on invalid HTTP server startup JSON."""

    async def run_bad() -> None:
        await run_http_negotiation_cases(
            binary=Path(sys.executable),
            base_args=("-c", "import sys; sys.stdout.write('not json\\n')"),
        )

    with pytest.raises((ValueError, RuntimeError)):
        anyio.run(run_bad)


def test_python_strict_stdout_catches_bad_output() -> None:
    """StrictStdout rejects a child writing non-JSON-RPC text to stdout."""
    with pytest.raises(StrictStdoutError):
        anyio.run(
            check_strict_stdio_child,
            [sys.executable, "-c", "import sys; sys.stdout.write('stray log line\\n')"],
        )


@pytest.mark.parametrize("transport", ["stdio", "http"])
def test_python_cell_failure_names_client_transport_and_revision(
    proving_ground: ProvingGround,
    transport: McpTransportKind,
) -> None:
    """A failing cell error names client, transport, and revision for stdio and HTTP."""
    cell = MatrixCell(client="python", transport=transport, revision="2026-07-28")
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
    assert transport in message
    assert "2026-07-28" in message
