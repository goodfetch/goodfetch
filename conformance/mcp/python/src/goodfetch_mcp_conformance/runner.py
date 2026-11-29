"""Python MCP client matrix runner using the pinned `mcp` SDK (ADR 0070, #416).

Drives `goodfetch-collie mcp` over stdio (with strict JSON-RPC stdout framing
under `trace` logging) and Streamable HTTP across all supported MCP revisions:
`2025-03-26`, `2025-06-18`, `2025-11-25`, and `2026-07-28`.
"""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Literal, cast

import anyio
import httpx
import httpx2
import mcp.types as mcp_types
from mcp.client import Client
from mcp.client.session import ClientSession
from mcp.client.streamable_http import streamable_http_client
from mcp.shared.message import SessionMessage
from pydantic import TypeAdapter

if TYPE_CHECKING:
    from collections.abc import (
        AsyncGenerator,
        AsyncIterator,
        Callable,
        Coroutine,
        Mapping,
        Sequence,
    )

    from anyio.abc import ByteReceiveStream
    from mcp.shared._stream_protocols import ReadStream, WriteStream

McpTransportKind = Literal["stdio", "http"]
McpRevision = Literal["2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28"]

REPO_ROOT = Path(__file__).resolve().parents[5]
_JSONRPC_ADAPTER: TypeAdapter[mcp_types.JSONRPCMessage] = TypeAdapter(
    mcp_types.JSONRPCMessage
)


@dataclass(frozen=True)
class MatrixCell:
    """One cell of the Python MCP client matrix."""

    client: Literal["python"]
    transport: McpTransportKind
    revision: McpRevision


@dataclass(frozen=True)
class ProvingGroundTarget:
    """Live Proving ground target used by each matrix cell."""

    url: str
    resolve: Mapping[str, Sequence[str]]
    private_ranges: Sequence[str]
    count_observations: Callable[[], int]


@dataclass(frozen=True)
class MatrixCellResult:
    """Verified outcome of one Python MCP client matrix cell."""

    cell: MatrixCell
    negotiated_version: str
    tool_count: int
    page_text: str
    docs_preview: str
    cancelled_cleanly: bool


@dataclass(frozen=True)
class NegotiationReport:
    """Outcomes of the MCP version-negotiation edge cases."""

    unsupported_older_reply_version: str
    unknown_newer_reply_version: str
    missing_meta_rejected: bool
    stale_meta_rejected: bool


class MatrixCellError(RuntimeError):
    """Raised when a matrix cell fails, naming client, transport, and revision."""

    def __init__(self, cell: MatrixCell, detail: str) -> None:
        """Create an error prefixed with `[client / transport / revision]`."""
        msg = f"[{cell.client} / {cell.transport} / {cell.revision}] {detail}"
        super().__init__(msg)
        self.cell = cell


class StrictStdoutError(RuntimeError):
    """Raised when a stdio child writes a non-JSON-RPC line to stdout."""

    def __init__(self, offending_line: str, reason: str) -> None:
        """Create an error identifying the offending stdout line."""
        super().__init__(f"StrictStdout violation ({reason}): {offending_line!r}")
        self.offending_line = offending_line


class _StreamTransport:
    """Adapt an open `(read_stream, write_stream)` pair to `mcp.client.Client`."""

    def __init__(
        self,
        read_stream: ReadStream[SessionMessage | Exception],
        write_stream: WriteStream[SessionMessage],
    ) -> None:
        self._streams = (read_stream, write_stream)

    async def __aenter__(
        self,
    ) -> tuple[ReadStream[SessionMessage | Exception], WriteStream[SessionMessage]]:
        return self._streams

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: object,
    ) -> None:
        return None


def collie_binary_path() -> Path:
    """Resolve `goodfetch-collie` (`GOODFETCH_TEST_TOOLS` first, then target dir)."""
    manifest_raw = os.environ.get("GOODFETCH_TEST_TOOLS")
    if manifest_raw:
        manifest_path = Path(manifest_raw)
        if manifest_path.is_file():
            try:
                manifest = cast(
                    "dict[str, object]",
                    json.loads(manifest_path.read_text(encoding="utf-8")),
                )
            except (OSError, json.JSONDecodeError) as exc:
                msg = (
                    f"failed to read GOODFETCH_TEST_TOOLS manifest "
                    f"{manifest_path}: {exc}"
                )
                raise RuntimeError(msg) from exc
            collie = manifest.get("collie")
            if isinstance(collie, str) and collie:
                return Path(collie)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", str(REPO_ROOT / "target")))
    suffix = ".exe" if os.name == "nt" else ""
    profile = "ci-test" if os.environ.get("CI") else "debug"
    candidate = target_dir / profile / f"goodfetch-collie{suffix}"
    if candidate.is_file():
        return candidate
    return target_dir / "debug" / f"goodfetch-collie{suffix}"


def clean_collie_env(home: Path) -> dict[str, str]:
    """Return a child environment stripped of inherited `GOODFETCH_*` variables."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GOODFETCH_")}
    env["GOODFETCH_HOME"] = str(home)
    return env


def make_trace_home(
    prefix: str,
    proving_ground: ProvingGroundTarget | None = None,
) -> Path:
    """Create a temporary `GOODFETCH_HOME` configured with `trace` logging."""
    home = Path(tempfile.mkdtemp(prefix=prefix))
    config_dir = home / "0.0"
    config_dir.mkdir(parents=True, exist_ok=True)
    lines = ['version = "0.1"', "", "[settings.log]", 'level = "trace"', ""]
    if proving_ground is not None and proving_ground.private_ranges:
        ranges = ", ".join(json.dumps(host) for host in proving_ground.private_ranges)
        lines.extend(
            [
                "[settings.egress]",
                f"private_ranges = [{ranges}]",
                "",
                "[settings.network.resolve]",
            ]
        )
        for host, addrs in proving_ground.resolve.items():
            addr_list = ", ".join(json.dumps(addr) for addr in addrs)
            lines.append(f"{json.dumps(host)} = [{addr_list}]")
        lines.append("")
    (config_dir / "configuration.toml").write_text("\n".join(lines), encoding="utf-8")
    return home


def validate_jsonrpc_line(line: str) -> dict[str, object]:
    """Validate that one stdout line is a well-formed JSON-RPC 2.0 object."""
    if not line or line != line.strip():
        raise StrictStdoutError(line, "empty or whitespace-padded stdout line")
    try:
        parsed: object = json.loads(line)
    except json.JSONDecodeError as exc:
        raise StrictStdoutError(line, f"invalid JSON on stdout: {exc}") from exc
    if not isinstance(parsed, dict):
        raise StrictStdoutError(line, "stdout JSON value is not an object")
    obj = cast("dict[str, object]", parsed)
    if obj.get("jsonrpc") != "2.0":
        raise StrictStdoutError(line, "stdout JSON object missing jsonrpc: '2.0'")
    return obj


async def check_strict_stdio_child(
    command: Sequence[str],
    env: Mapping[str, str] | None = None,
) -> None:
    """Run a child process and assert every stdout line is valid JSON-RPC 2.0."""
    proc = await anyio.open_process(
        list(command),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=dict(env) if env is not None else None,
    )
    async with proc:
        assert proc.stdout is not None
        async for raw_line in _iter_lines(proc.stdout):
            validate_jsonrpc_line(raw_line)
        await proc.wait()


async def _iter_lines(stream: ByteReceiveStream) -> AsyncIterator[str]:
    """Yield newline-delimited UTF-8 lines from an anyio byte stream."""
    buf = bytearray()
    while True:
        chunk: bytes = await stream.receive()
        if not chunk:
            break
        buf.extend(chunk)
        while True:
            idx = buf.find(b"\n")
            if idx < 0:
                break
            line_bytes = bytes(buf[:idx])
            del buf[: idx + 1]
            yield line_bytes.rstrip(b"\r").decode("utf-8", errors="replace")
    if buf:
        yield bytes(buf).rstrip(b"\r").decode("utf-8", errors="replace")


@contextlib.asynccontextmanager
async def _strict_stdio_streams(
    binary: Path,
    base_args: Sequence[str],
    home: Path,
    pin_initialize_version: McpRevision | None,
) -> AsyncGenerator[
    tuple[
        ReadStream[SessionMessage | Exception],
        WriteStream[SessionMessage],
        list[StrictStdoutError],
        list[str],
    ],
    None,
]:
    """Spawn Collie over stdio with StrictStdout, captured stderr, and version pin."""
    proc = await anyio.open_process(
        [str(binary), *base_args],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=clean_collie_env(home),
    )
    read_send, read_recv = anyio.create_memory_object_stream[
        SessionMessage | Exception
    ](64)
    write_send, write_recv = anyio.create_memory_object_stream[SessionMessage](64)
    strict_errors: list[StrictStdoutError] = []
    stderr_chunks: list[str] = []

    async def pump_stderr() -> None:
        assert proc.stderr is not None
        with contextlib.suppress(anyio.EndOfStream):
            while True:
                chunk = await proc.stderr.receive()
                if not chunk:
                    break
                stderr_chunks.append(chunk.decode("utf-8", errors="replace"))

    async def pump_stdout() -> None:
        assert proc.stdout is not None
        try:
            with contextlib.suppress(anyio.EndOfStream):
                async for line in _iter_lines(proc.stdout):
                    try:
                        parsed = validate_jsonrpc_line(line)
                        msg = _JSONRPC_ADAPTER.validate_python(parsed)
                        await read_send.send(SessionMessage(msg))
                    except StrictStdoutError as err:
                        strict_errors.append(err)
                        await read_send.send(err)
                        break
        finally:
            await read_send.aclose()

    async def pump_stdin() -> None:
        assert proc.stdin is not None
        try:
            async with write_recv:
                async for session_msg in write_recv:
                    payload = session_msg.message.model_dump(
                        by_alias=True, exclude_none=True
                    )
                    if (
                        pin_initialize_version is not None
                        and payload.get("method") == "initialize"
                        and isinstance(payload.get("params"), dict)
                    ):
                        payload["params"]["protocolVersion"] = pin_initialize_version
                    encoded = (json.dumps(payload) + "\n").encode("utf-8")
                    await proc.stdin.send(encoded)
        finally:
            with contextlib.suppress(Exception):
                await proc.stdin.aclose()

    async with proc, anyio.create_task_group() as tg:
        tg.start_soon(pump_stderr)
        tg.start_soon(pump_stdout)
        tg.start_soon(pump_stdin)
        try:
            yield (read_recv, write_send, strict_errors, stderr_chunks)
        finally:
            await write_send.aclose()
            with contextlib.suppress(ProcessLookupError):
                proc.terminate()
            tg.cancel_scope.cancel()


@contextlib.asynccontextmanager
async def _start_collie_http(
    binary: Path,
    base_args: Sequence[str],
    proving_ground: ProvingGroundTarget | None = None,
) -> AsyncGenerator[tuple[str, str, list[str]], None]:
    """Start `goodfetch-collie mcp --attached --http 127.0.0.1:0` in a trace home."""
    home = make_trace_home("goodfetch-mcp-py-http-", proving_ground)
    proc = await anyio.open_process(
        [str(binary), *base_args, "--http", "127.0.0.1:0"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=clean_collie_env(home),
    )
    stderr_chunks: list[str] = []

    async def pump_stderr() -> None:
        assert proc.stderr is not None
        with contextlib.suppress(anyio.EndOfStream):
            while True:
                chunk = await proc.stderr.receive()
                if not chunk:
                    break
                stderr_chunks.append(chunk.decode("utf-8", errors="replace"))

    try:
        try:
            async with anyio.create_task_group() as tg:
                tg.start_soon(pump_stderr)
                try:
                    assert proc.stdout is not None
                    startup_line = ""
                    with anyio.fail_after(15):
                        async for line in _iter_lines(proc.stdout):
                            startup_line = line
                            break
                    if not startup_line:
                        stderr_text = "".join(stderr_chunks).strip()
                        msg = f"{binary} exited before writing HTTP startup JSON"
                        if stderr_text:
                            msg = f"{msg}\nstderr:\n{stderr_text}"
                        raise RuntimeError(msg)
                    try:
                        startup = cast("dict[str, object]", json.loads(startup_line))
                        address = str(startup["address"])
                        token = str(startup["token"])
                    except (ValueError, KeyError, TypeError) as exc:
                        stderr_text = "".join(stderr_chunks).strip()
                        msg = (
                            f"{binary} wrote invalid HTTP startup JSON: "
                            f"{startup_line!r} ({exc})"
                        )
                        if stderr_text:
                            msg = f"{msg}\nstderr:\n{stderr_text}"
                        raise RuntimeError(msg) from exc
                    yield (address, token, stderr_chunks)
                finally:
                    with contextlib.suppress(ProcessLookupError):
                        proc.terminate()
                    with anyio.move_on_after(3, shield=True):
                        await proc.wait()
                    with contextlib.suppress(ProcessLookupError):
                        proc.kill()
                    tg.cancel_scope.cancel()
        except ExceptionGroup as eg:
            if len(eg.exceptions) == 1:
                raise eg.exceptions[0] from None
            raise
    finally:
        shutil.rmtree(home, ignore_errors=True)


def _wrap_http_streams_with_pin(
    read_stream: ReadStream[SessionMessage | Exception],
    write_stream: WriteStream[SessionMessage],
    revision: McpRevision,
) -> tuple[
    ReadStream[SessionMessage | Exception],
    WriteStream[SessionMessage],
    Callable[[], Coroutine[object, object, None]],
]:
    """Wrap HTTP write stream so outgoing `initialize` pins `revision`."""
    outer_send, outer_recv = anyio.create_memory_object_stream[SessionMessage](64)

    async def forward() -> None:
        async with outer_recv:
            async for session_msg in outer_recv:
                payload = session_msg.message.model_dump(
                    by_alias=True, exclude_none=True
                )
                if payload.get("method") == "initialize" and isinstance(
                    payload.get("params"), dict
                ):
                    payload["params"]["protocolVersion"] = revision
                    rewritten = _JSONRPC_ADAPTER.validate_python(payload)
                    await write_stream.send(
                        SessionMessage(rewritten, metadata=session_msg.metadata)
                    )
                else:
                    await write_stream.send(session_msg)

    return read_stream, outer_send, forward


def _extract_structured(
    result: mcp_types.CallToolResult, label: str
) -> dict[str, object]:
    """Extract structured JSON from a tool result, failing on `isError`."""
    if result.is_error:
        raise RuntimeError(f"{label}: tool returned isError=True: {result.content!r}")
    structured: object = result.structured_content
    if isinstance(structured, dict):
        return cast("dict[str, object]", structured)
    for block in result.content:
        if isinstance(block, mcp_types.TextContent):
            parsed: object = json.loads(block.text)
            if isinstance(parsed, dict):
                return cast("dict[str, object]", parsed)
    raise RuntimeError(f"{label}: missing structuredContent and JSON text")


async def _exercise_session(
    cell: MatrixCell,
    session: ClientSession,
    negotiated_version: str,
    proving_ground: ProvingGroundTarget,
) -> MatrixCellResult:
    """Exercise tools/list, Proving ground Effect + Read, cancel, and docs read."""
    if negotiated_version != cell.revision:
        msg = (
            f"expected negotiated protocolVersion {cell.revision}, "
            f"got {negotiated_version}"
        )
        raise MatrixCellError(cell, msg)

    listed = await session.list_tools()
    tool_names = {tool.name for tool in listed.tools}
    for required in (
        "run_start",
        "run_new_session",
        "session_new_page",
        "page_goto",
        "page_read",
        "run_report",
        "run_finish",
    ):
        if required not in tool_names:
            raise MatrixCellError(
                cell, f"tools/list missing expected tool `{required}`"
            )

    obs_before = proving_ground.count_observations()
    started = _extract_structured(
        await session.call_tool(
            "run_start",
            {"settings": {"network": {"resolve": dict(proving_ground.resolve)}}},
        ),
        "run_start",
    )
    run_id = str(started["run_id"])

    sess = _extract_structured(
        await session.call_tool("run_new_session", {"run_id": run_id}),
        "run_new_session",
    )
    session_id = str(sess["session_id"])

    opened = _extract_structured(
        await session.call_tool("session_new_page", {"session_id": session_id}),
        "session_new_page",
    )
    page_id = str(opened["page_id"])

    # Effect against the Proving ground
    _extract_structured(
        await session.call_tool(
            "page_goto", {"page_id": page_id, "url": proving_ground.url}
        ),
        "page_goto",
    )

    # Read tool against the Proving ground
    read_res = _extract_structured(
        await session.call_tool(
            "page_read",
            {
                "page_id": page_id,
                "fields": {"name": {"locator": {"kind": "css", "selector": "h1.name"}}},
            },
        ),
        "page_read",
    )
    values_val = read_res.get("values")
    name_val = (
        cast("dict[str, object]", values_val).get("name")
        if isinstance(values_val, dict)
        else None
    )
    if not isinstance(name_val, str) or not name_val.strip():
        raise MatrixCellError(cell, f"page_read returned no product name: {read_res!r}")
    page_text = name_val

    obs_after = proving_ground.count_observations()
    if obs_after <= obs_before:
        msg = (
            "Proving ground recorded no request "
            f"(before={obs_before}, after={obs_after})"
        )
        raise MatrixCellError(cell, msg)

    # Cancel a long call (`run_report` on a still-live Run)
    cancelled_cleanly = False
    with anyio.move_on_after(0.35) as scope:
        await session.call_tool("run_report", {"run_id": run_id})
    if scope.cancelled_caught:
        cancelled_cleanly = True
    else:
        raise MatrixCellError(cell, "run_report on a live Run returned before cancel")

    # Finish the Run to verify session health after cancel
    _extract_structured(
        await session.call_tool("run_finish", {"run_id": run_id}),
        "run_finish",
    )

    # Read a docs resource
    resources = await session.list_resources()
    if not any(
        str(res.uri) == "goodfetch://docs/llms.txt" for res in resources.resources
    ):
        raise MatrixCellError(
            cell, "resources/list missing `goodfetch://docs/llms.txt`"
        )
    docs = await session.read_resource("goodfetch://docs/llms.txt")
    docs_text = ""
    for item in docs.contents:
        if isinstance(item, mcp_types.TextResourceContents):
            docs_text = item.text
            break
    if "Goodfetch Collie" not in docs_text and "Goodfetch Foxhound" not in docs_text:
        raise MatrixCellError(
            cell, f"docs resource missing expected title: {docs_text[:120]!r}"
        )

    return MatrixCellResult(
        cell=cell,
        negotiated_version=negotiated_version,
        tool_count=len(listed.tools),
        page_text=page_text[:120],
        docs_preview=docs_text[:80],
        cancelled_cleanly=cancelled_cleanly,
    )


async def run_python_matrix_cell(
    cell: MatrixCell,
    proving_ground: ProvingGroundTarget,
    *,
    binary: Path | None = None,
    base_args: Sequence[str] = ("mcp", "--attached"),
) -> MatrixCellResult:
    """Run one Python MCP matrix cell over stdio or Streamable HTTP."""
    exe = binary or collie_binary_path()
    try:
        if cell.transport == "stdio":
            return await _run_stdio_cell(cell, exe, base_args, proving_ground)
        return await _run_http_cell(cell, exe, base_args, proving_ground)
    except MatrixCellError:
        raise
    except Exception as exc:
        raise MatrixCellError(cell, str(exc)) from exc


async def _run_stdio_cell(
    cell: MatrixCell,
    binary: Path,
    base_args: Sequence[str],
    proving_ground: ProvingGroundTarget,
) -> MatrixCellResult:
    home = make_trace_home("goodfetch-mcp-py-stdio-", proving_ground)
    try:
        pin = None if cell.revision == "2026-07-28" else cell.revision
        async with _strict_stdio_streams(binary, base_args, home, pin) as (
            read_stream,
            write_stream,
            strict_errors,
            stderr_chunks,
        ):
            try:
                if cell.revision == "2026-07-28":
                    transport = _StreamTransport(read_stream, write_stream)
                    async with Client(transport, mode="2026-07-28") as client:
                        result = await _exercise_session(
                            cell,
                            client.session,
                            client.protocol_version or "",
                            proving_ground,
                        )
                else:
                    async with ClientSession(read_stream, write_stream) as session:
                        init = await session.initialize()
                        result = await _exercise_session(
                            cell, session, init.protocol_version, proving_ground
                        )
                if strict_errors:
                    raise strict_errors[0]
                return result
            except Exception as exc:
                stderr_text = "".join(stderr_chunks).strip()
                if stderr_text:
                    raise MatrixCellError(
                        cell, f"{exc}\nstderr:\n{stderr_text}"
                    ) from exc
                raise
    finally:
        shutil.rmtree(home, ignore_errors=True)


async def _run_http_cell(
    cell: MatrixCell,
    binary: Path,
    base_args: Sequence[str],
    proving_ground: ProvingGroundTarget,
) -> MatrixCellResult:
    async with _start_collie_http(binary, base_args, proving_ground) as (
        address,
        token,
        stderr_chunks,
    ):
        headers = {"Authorization": f"Bearer {token}"}
        try:
            async with (
                httpx2.AsyncClient(headers=headers, timeout=60.0) as http_client,
                streamable_http_client(address, http_client=http_client) as (
                    read_stream,
                    write_stream,
                ),
            ):
                if cell.revision == "2026-07-28":
                    transport = _StreamTransport(read_stream, write_stream)
                    async with Client(transport, mode="2026-07-28") as client:
                        return await _exercise_session(
                            cell,
                            client.session,
                            client.protocol_version or "",
                            proving_ground,
                        )
                wrapped_read, wrapped_write, forward = _wrap_http_streams_with_pin(
                    read_stream, write_stream, cell.revision
                )
                result: MatrixCellResult | None = None
                async with anyio.create_task_group() as tg:
                    tg.start_soon(forward)
                    try:
                        async with ClientSession(
                            wrapped_read, wrapped_write
                        ) as session:
                            init = await session.initialize()
                            result = await _exercise_session(
                                cell, session, init.protocol_version, proving_ground
                            )
                    finally:
                        await wrapped_write.aclose()
                        tg.cancel_scope.cancel()
                assert result is not None
                return result
        except Exception as exc:
            stderr_text = "".join(stderr_chunks).strip()
            if stderr_text:
                raise MatrixCellError(cell, f"{exc}\nstderr:\n{stderr_text}") from exc
            raise


def _parse_json_or_sse(text: str) -> dict[str, object] | None:
    """Parse a Streamable HTTP JSON or SSE response body."""
    stripped = text.strip()
    if stripped.startswith("{"):
        return cast("dict[str, object]", json.loads(stripped))
    for raw_line in stripped.splitlines():
        line = raw_line.strip()
        if line.startswith("data:"):
            payload = line.removeprefix("data:").strip()
            if payload.startswith("{"):
                return cast("dict[str, object]", json.loads(payload))
    return None


def _result_protocol_version(parsed: dict[str, object] | None) -> str:
    if parsed is None:
        return ""
    result_obj = parsed.get("result")
    if isinstance(result_obj, dict):
        val = cast("dict[str, object]", result_obj).get("protocolVersion")
        if isinstance(val, str):
            return val
    return ""


async def run_http_negotiation_cases(
    *,
    binary: Path | None = None,
    base_args: Sequence[str] = ("mcp", "--attached"),
) -> NegotiationReport:
    """Verify unsupported older, unknown newer, and 2026-07-28 missing/stale `_meta`."""
    exe = binary or collie_binary_path()
    async with (
        _start_collie_http(exe, base_args) as (address, token, _stderr_chunks),
        httpx.AsyncClient(
            headers={
                "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream",
                "Authorization": f"Bearer {token}",
            }
        ) as client,
    ):
        older_res = await client.post(
            address,
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "py-negotiation-older", "version": "1.0.0"},
                },
            },
        )
        older_ver = _result_protocol_version(_parse_json_or_sse(older_res.text))

        newer_res = await client.post(
            address,
            json={
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2099-01-01",
                    "capabilities": {},
                    "clientInfo": {"name": "py-negotiation-newer", "version": "1.0.0"},
                },
            },
        )
        newer_ver = _result_protocol_version(_parse_json_or_sse(newer_res.text))

        missing_res = await client.post(
            address,
            json={"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}},
        )
        missing_json = _parse_json_or_sse(missing_res.text) or {}
        missing_rejected = missing_res.status_code >= 400 or "error" in missing_json

        stale_res = await client.post(
            address,
            json={
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/list",
                "params": {
                    "_meta": {mcp_types.PROTOCOL_VERSION_META_KEY: "2024-11-05"}
                },
            },
        )
        stale_json = _parse_json_or_sse(stale_res.text) or {}
        stale_rejected = stale_res.status_code >= 400 or "error" in stale_json

        return NegotiationReport(
            unsupported_older_reply_version=older_ver,
            unknown_newer_reply_version=newer_ver,
            missing_meta_rejected=missing_rejected,
            stale_meta_rejected=stale_rejected,
        )
