"""Runs extracted Python docs code samples against a local Proving ground."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, cast

DOCS_ORIGIN_PLACEHOLDER = "__GOODFETCH_DOCS_ORIGIN__"
DOCS_ONLINE_ORIGIN = "https://proving-ground.goodfetch.dev"
DOCS_PROVING_GROUND_HOST = "search.test"


def proving_ground_docs_origin(address: str) -> str:
    """Returns the local Proving ground origin reachable via ``reaching()``."""
    _, sep, port = address.rpartition(":")
    suffix = f":{port}" if sep else ""
    return f"http://{DOCS_PROVING_GROUND_HOST}{suffix}"


DocsSampleProduct = Literal["collie", "foxhound"]
DocsSampleCheck = Literal["run", "static", "listed"]


@dataclass(frozen=True, slots=True)
class DocsSample:
    """One entry from ``target/docs-samples/manifest.json``."""

    page: str
    rendering: str
    line: int
    language: str
    markers: tuple[str, ...]
    runner: str
    product: DocsSampleProduct
    check: DocsSampleCheck
    file: str | None
    origin: tuple[int, ...]


def read_manifest(manifest_path: Path) -> list[DocsSample]:
    """Reads and validates ``target/docs-samples/manifest.json``."""
    raw: object = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        msg = f"{manifest_path}: expected an object with a 'samples' list"
        raise ValueError(msg)
    root = cast("dict[str, object]", raw)
    raw_samples = root.get("samples")
    if not isinstance(raw_samples, list):
        msg = f"{manifest_path}: expected an object with a 'samples' list"
        raise ValueError(msg)
    entries: list[DocsSample] = []
    for raw_item in cast("list[object]", raw_samples):
        if not isinstance(raw_item, dict):
            msg = f"{manifest_path}: sample entry must be an object"
            raise ValueError(msg)
        item = cast("dict[str, object]", raw_item)
        product = item.get("product")
        check = item.get("check")
        if product not in ("collie", "foxhound"):
            msg = f"{manifest_path}: invalid product {product!r}"
            raise ValueError(msg)
        if check not in ("run", "static", "listed"):
            msg = f"{manifest_path}: invalid check {check!r}"
            raise ValueError(msg)
        file_val = item.get("file")
        raw_markers = item.get("markers")
        markers = (
            tuple(str(m) for m in cast("list[object]", raw_markers))
            if isinstance(raw_markers, list)
            else ()
        )
        raw_origin = item.get("origin")
        origin = (
            tuple(
                n
                for n in cast("list[object]", raw_origin)
                if isinstance(n, int) and not isinstance(n, bool)
            )
            if isinstance(raw_origin, list)
            else ()
        )
        raw_line = item.get("line")
        line = raw_line if isinstance(raw_line, int) else 0
        entries.append(
            DocsSample(
                page=str(item.get("page", "")),
                rendering=str(item.get("rendering", "")),
                line=line,
                language=str(item.get("language", "")),
                markers=markers,
                runner=str(item.get("runner", "")),
                product=product,
                check=check,
                file=file_val if isinstance(file_val, str) else None,
                origin=origin,
            )
        )
    return entries


def select_samples(
    samples: list[DocsSample],
    *,
    runner: str,
    product: DocsSampleProduct,
    check: DocsSampleCheck = "run",
) -> list[DocsSample]:
    """Selects manifest entries matching ``runner``, ``product`` and ``check``."""
    return [
        entry
        for entry in samples
        if entry.runner == runner and entry.product == product and entry.check == check
    ]


def materialize_sample(source_path: Path, target_path: Path, origin: str) -> str:
    """Copies ``source_path`` to ``target_path`` with ``origin`` substituted."""
    raw = source_path.read_text(encoding="utf-8")
    substituted = raw.replace(DOCS_ORIGIN_PLACEHOLDER, origin)
    if DOCS_ONLINE_ORIGIN in substituted:
        msg = f"{source_path}: still contains online origin {DOCS_ONLINE_ORIGIN}"
        raise ValueError(msg)
    target_path.parent.mkdir(parents=True, exist_ok=True)
    target_path.write_text(substituted, encoding="utf-8")
    return substituted


def lint_python_samples(paths: list[Path], *, cwd: Path) -> None:
    """Runs Ruff lint on extracted Python sample files."""
    if not paths:
        return
    result = subprocess.run(
        [
            "ruff",
            "check",
            "--no-fix",
            "--ignore=D100,D103,T201,INP001,S101",
            *(str(p) for p in paths),
        ],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        msg = f"ruff check failed on docs samples:\n{result.stdout}{result.stderr}"
        raise RuntimeError(msg)


def typecheck_foxhound_samples(paths: list[Path], *, cwd: Path) -> None:
    """Runs pyright static type-checking on Foxhound-rendered Python samples."""
    if not paths:
        return
    result = subprocess.run(
        ["pyright", *(str(p) for p in paths)],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        msg = (
            f"pyright failed on Foxhound docs samples:\n{result.stdout}{result.stderr}"
        )
        raise RuntimeError(msg)


def _is_path_var(name: str) -> bool:
    return name.upper() == "PATH" if sys.platform == "win32" else name == "PATH"


def run_python_sample(
    source_path: Path,
    *,
    origin: str,
    work_dir: Path,
    cwd: Path,
    env: dict[str, str] | None = None,
    timeout_seconds: float = 60.0,
) -> subprocess.CompletedProcess[str]:
    """Runs one extracted Python sample against ``origin``.

    Samples guarded by ``if __name__ == "__main__":`` and standalone scripts run
    as the main module via ``python <file>``; pytest snippets run via
    ``python -m pytest -q <file>``.
    """
    target_path = work_dir / source_path.name
    content = materialize_sample(source_path, target_path, origin)
    target_path = target_path.resolve()
    # Strip ambient GOODFETCH_* variables from the host/harness environment so
    # SDKs and executables only see the allowlisted deployment variables passed
    # in `env` (ADR 0034, ADR 0059); `__GOODFETCH_DOCS_ORIGIN__` is already
    # substituted into the materialized file.
    run_env = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("GOODFETCH_")
    }
    if env is not None:
        for key, value in env.items():
            if _is_path_var(key):
                existing_keys = [k for k in run_env if _is_path_var(k)]
                # `TestEnv` sets `PATH=""` on Windows so isolated children can
                # import `trio`; preserve the host's non-empty `PATH` unless
                # the caller provides an explicit non-empty override.
                if not value and any(run_env[k] for k in existing_keys):
                    continue
                for existing in existing_keys:
                    del run_env[existing]
            run_env[key] = value

    is_pytest_sample = "def test_" in content or "async def test_" in content
    if is_pytest_sample and 'if __name__ == "__main__":' not in content:
        # Clear pyproject.toml's addopts so nested pytest never overwrites the
        # outer session's target/junit/pytest.xml or target/case-logs/pytest.jsonl.
        cmd = [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-o",
            "addopts=",
            "-o",
            f"python_files={target_path.name}",
            "-p",
            "no:langsmith_plugin",
            str(target_path),
        ]
    else:
        cmd = [sys.executable, str(target_path)]

    result = subprocess.run(
        cmd,
        cwd=cwd,
        env=run_env,
        capture_output=True,
        text=True,
        timeout=timeout_seconds,
        check=False,
    )
    if result.returncode != 0:
        msg = (
            f"Python docs sample {source_path} failed (exit {result.returncode}):\n"
            f"{result.stdout}{result.stderr}"
        )
        raise RuntimeError(msg)
    return result


def read_samples_filter_from_env() -> frozenset[str] | None:
    """Reads an optional JSON sample filter from ``GOODFETCH_DOCS_SAMPLES_FILTER``."""
    raw_path = os.environ.get("GOODFETCH_DOCS_SAMPLES_FILTER")
    if not raw_path:
        return None
    filter_path = Path(raw_path)
    parsed: object = json.loads(filter_path.read_text(encoding="utf-8"))
    if not isinstance(parsed, list) or not all(
        isinstance(item, str) for item in cast("list[object]", parsed)
    ):
        msg = f"{filter_path}: expected a JSON array of sample file paths"
        raise ValueError(msg)
    return frozenset(cast("list[str]", parsed))


def filter_samples(
    samples: list[DocsSample],
    selected_files: frozenset[str] | None,
) -> list[DocsSample]:
    """Filters ``samples`` to those whose ``file`` is in ``selected_files`` when set."""
    if selected_files is None:
        return samples
    return [
        entry
        for entry in samples
        if entry.file is not None and entry.file in selected_files
    ]


def docs_samples_counts_dir(repo_root: Path) -> Path:
    """Returns the external per-run counts directory for docs-samples reports."""
    override = os.environ.get("GOODFETCH_DOCS_SAMPLES_COUNTS_DIR", "")
    if override:
        return Path(override)
    return repo_root / "target" / "docs-samples-counts"


def active_docs_samples_run_id() -> str | None:
    """Returns the active docs-samples run ID from ``GOODFETCH_DOCS_SAMPLES_RUN_ID``."""
    value = os.environ.get("GOODFETCH_DOCS_SAMPLES_RUN_ID", "")
    return value or None


def write_runner_count(
    output_path: Path,
    *,
    runner: str,
    product: DocsSampleProduct,
    count: int,
    check: DocsSampleCheck | None = None,
    run_id: str | None = None,
) -> None:
    """Writes a runner case-count JSON report for ``xtask docs-samples check``."""
    payload: dict[str, object] = {
        "runner": runner,
        "product": product,
        "count": count,
    }
    if check is not None:
        payload["check"] = check
    if run_id is not None:
        payload["run_id"] = run_id
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(f"{json.dumps(payload, indent=2)}\n", encoding="utf-8")
