"""Shared JSON-line protocol runtime and typed outcomes for Python bench adapters."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal, TypeAlias, TypedDict

if TYPE_CHECKING:
    from collections.abc import Callable

__all__ = [
    "AdapterRunResult",
    "AdapterTask",
    "FailureError",
    "FailureResult",
    "PreparedContext",
    "SuccessResult",
    "UnsupportedResult",
    "resolve_runtime_python",
    "run_isolated_python",
    "serve_competitor_adapter",
    "split_address",
]


class SuccessResult(TypedDict):
    """Successful adapter run outcome with extracted records."""

    status: Literal["success"]
    records: list[dict[str, Any]]


class UnsupportedResult(TypedDict):
    """Unsupported task outcome with reason."""

    status: Literal["unsupported"]
    reason: str


class FailureError(TypedDict):
    """Structured error code for a failed run outcome."""

    code: str


class FailureResult(TypedDict):
    """Failed adapter run outcome."""

    status: Literal["failure"]
    records: list[dict[str, Any]]
    error: FailureError


AdapterRunResult: TypeAlias = SuccessResult | UnsupportedResult | FailureResult


@dataclass(frozen=True)
class AdapterTask:
    """One task delivered to an adapter's `run` method."""

    id: str
    kind: str
    start_url: str
    family: str | None = None
    description: str | None = None


@dataclass(frozen=True)
class PreparedContext:
    """Prepared session state handed to an adapter."""

    proving_ground_address: str
    concurrency: int


def split_address(address: str) -> tuple[str, int]:
    """Splits a `host:port` proving-ground address into `(host, port)`."""
    sep = address.rfind(":")
    if sep <= 0:
        raise ValueError(f"invalid proving_ground address: {address}")
    raw_port = address[sep + 1 :]
    if not raw_port.isdigit():
        raise ValueError(f"invalid proving_ground port: {address}")
    port = int(raw_port)
    if port < 1 or port > 65535:
        raise ValueError(f"invalid proving_ground port: {address}")
    return address[:sep], port


def resolve_runtime_python(*, env_var: str, default_path: Path, sync_hint: str) -> Path:
    """Resolves an isolated competitor runtime Python binary or raises."""
    override = os.environ.get(env_var)
    path = Path(override) if override else default_path
    if not path.is_file():
        raise RuntimeError(f"runtime python not found at {path}; run '{sync_hint}'")
    return path


def run_isolated_python(
    python_bin: Path, runner: Path, args: list[str]
) -> list[dict[str, Any]]:
    """Executes an isolated competitor runner script and parses its JSON output."""
    completed = subprocess.run(
        [str(python_bin), "-B", str(runner), *args],
        check=True,
        capture_output=True,
        text=True,
    )
    loaded: list[dict[str, Any]] = json.loads(completed.stdout)
    return loaded


def _write_json_line(payload: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def serve_competitor_adapter(
    *,
    capabilities: list[str],
    max_concurrency: int,
    run_task: Callable[[AdapterTask, PreparedContext], AdapterRunResult],
    prepare: Callable[[PreparedContext], object] | None = None,
) -> None:
    """Runs the bench JSON-line adapter protocol on stdin/stdout."""
    ctx: PreparedContext | None = None
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            message: dict[str, Any] = json.loads(line)
            msg_id = message["id"]
            method = message["method"]
            params: dict[str, Any] = message.get("params") or {}
        except Exception as exc:
            _write_json_line(
                {"version": 1, "id": 0, "error": f"invalid request: {exc}"}
            )
            continue
        if method == "hello":
            _write_json_line(
                {
                    "version": 1,
                    "id": msg_id,
                    "result": {
                        "capabilities": capabilities,
                        "max_concurrency": max_concurrency,
                    },
                }
            )
        elif method == "prepare":
            try:
                pg = params["proving_ground"]
                conc = int(params.get("concurrency", 1))
                prepared_ctx = PreparedContext(
                    proving_ground_address=str(pg["address"]), concurrency=conc
                )
                if prepare is not None:
                    prepare(prepared_ctx)
                ctx = prepared_ctx
            except Exception as exc:
                _write_json_line({"version": 1, "id": msg_id, "error": str(exc)})
            else:
                _write_json_line({"version": 1, "id": msg_id, "result": {}})
        elif method == "run":
            if ctx is None:
                _write_json_line(
                    {"version": 1, "id": msg_id, "error": "run before prepare"}
                )
                continue
            try:
                raw_task = params["task"]
                task = AdapterTask(
                    id=str(raw_task["id"]),
                    kind=str(raw_task["kind"]),
                    start_url=str(raw_task["start_url"]),
                    family=str(raw_task["family"]) if "family" in raw_task else None,
                    description=str(raw_task["description"])
                    if "description" in raw_task
                    else None,
                )
                result = run_task(task, ctx)
            except Exception as exc:
                _write_json_line({"version": 1, "id": msg_id, "error": str(exc)})
            else:
                _write_json_line({"version": 1, "id": msg_id, "result": result})
        elif method == "close":
            _write_json_line({"version": 1, "id": msg_id, "result": {}})
            return
        else:
            _write_json_line(
                {"version": 1, "id": msg_id, "error": f"unknown method {method}"}
            )
