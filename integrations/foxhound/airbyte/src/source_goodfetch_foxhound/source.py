"""Airbyte Connector Builder manifest loader, offline QA, and CDK runtime bridge.

`source-goodfetch-foxhound` is a `language:manifest-only` Airbyte Connector
Builder source backed by `manifest.yaml` and `metadata.yaml` (ADRs 0018, 0027,
0070 and 0095; spec #611, #1526). Validation and CDK execution run through the
isolated `integrations/foxhound/airbyte/runtime` environment so `airbyte-cdk`
(a test/platform runtime with GPL transitive dependencies) never enters the
shipped workspace lockfile.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import uuid
from pathlib import Path
from typing import Any, cast

import jsonschema
import yaml

__all__ = [
    "MANIFEST_PATH",
    "METADATA_PATH",
    "RUNTIME_DIR",
    "load_manifest",
    "load_metadata",
    "run_airbyte_cdk",
    "validate_manifest",
    "validate_metadata",
]

PACKAGE_DIR = Path(__file__).resolve().parent
PACKAGE_ROOT = PACKAGE_DIR.parents[1]
MANIFEST_PATH = PACKAGE_DIR / "manifest.yaml"
METADATA_PATH = PACKAGE_DIR / "metadata.yaml"
RUNTIME_DIR = PACKAGE_ROOT / "runtime"
_RUNNER_PATH = RUNTIME_DIR / "runner.py"


def _as_dict(value: object) -> dict[str, Any] | None:
    if isinstance(value, dict):
        return cast("dict[str, Any]", value)
    return None


def load_manifest(path: Path = MANIFEST_PATH) -> dict[str, Any]:
    """Load the Connector Builder YAML manifest."""
    raw = _as_dict(yaml.safe_load(path.read_text(encoding="utf-8")))
    if raw is None:
        msg = f"manifest at {path} must be a YAML mapping"
        raise ValueError(msg)
    return raw


def load_metadata(path: Path = METADATA_PATH) -> dict[str, Any]:
    """Load Airbyte's `metadata.yaml`."""
    raw = _as_dict(yaml.safe_load(path.read_text(encoding="utf-8")))
    if raw is None:
        msg = f"metadata at {path} must be a YAML mapping"
        raise ValueError(msg)
    return raw


def _runtime_command(command: str) -> list[str]:
    env_python = (
        RUNTIME_DIR
        / ".venv"
        / ("Scripts" if sys.platform == "win32" else "bin")
        / ("python.exe" if sys.platform == "win32" else "python")
    )
    if env_python.is_file():
        return [str(env_python), str(_RUNNER_PATH), command]
    return [
        "uv",
        "run",
        "--frozen",
        "--offline",
        "--directory",
        str(RUNTIME_DIR),
        "python",
        str(_RUNNER_PATH),
        command,
    ]


def run_airbyte_cdk(
    command: str,
    payload: dict[str, Any] | None = None,
    *,
    timeout: float = 120.0,
) -> dict[str, Any]:
    """Invoke Airbyte CDK's real declarative runtime in `runtime/.venv`."""
    env = dict(os.environ)
    env.pop("VIRTUAL_ENV", None)
    completed = subprocess.run(
        _runtime_command(command),
        input=json.dumps(payload or {}),
        capture_output=True,
        text=True,
        timeout=timeout,
        env=env,
        check=False,
    )
    if completed.returncode != 0:
        msg = (
            f"airbyte-cdk runtime `{command}` failed (exit {completed.returncode}):\n"
            f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
        )
        raise RuntimeError(msg)
    lines = [line for line in completed.stdout.splitlines() if line.strip()]
    if not lines:
        msg = f"airbyte-cdk runtime `{command}` produced no JSON output"
        raise RuntimeError(msg)
    parsed = _as_dict(json.loads(lines[-1]))
    if parsed is None:
        msg = f"airbyte-cdk runtime `{command}` did not return a JSON object"
        raise ValueError(msg)
    return parsed


def validate_manifest(manifest: dict[str, Any]) -> list[str]:
    """Validate `manifest` against JSON Schema Draft-7 and Airbyte CDK's schema.

    Returns a list of human-readable validation errors (empty when valid).
    """
    errors: list[str] = []
    spec = _as_dict(manifest.get("spec"))
    conn_spec = (
        _as_dict(spec.get("connection_specification")) if spec is not None else None
    )
    if conn_spec is None:
        errors.append("manifest.spec.connection_specification must be a mapping")
        return errors
    try:
        jsonschema.Draft7Validator.check_schema(conn_spec)
    except jsonschema.SchemaError as exc:
        errors.append(f"invalid connection_specification schema: {exc.message}")

    props = _as_dict(conn_spec.get("properties"))
    token_prop = _as_dict(props.get("token")) if props is not None else None
    if token_prop is None or token_prop.get("airbyte_secret") is not True:
        errors.append("token property must set airbyte_secret: true")

    try:
        run_airbyte_cdk("validate-manifest")
    except Exception as exc:
        errors.append(f"Airbyte declarative manifest validation failed: {exc}")

    return errors


def validate_metadata(metadata: dict[str, Any]) -> list[str]:
    """Validate Airbyte connector `metadata.yaml` offline QA fields."""
    errors: list[str] = []
    if metadata.get("metadataSpecVersion") != "1.0":
        errors.append("metadataSpecVersion must be '1.0'")
    data = _as_dict(metadata.get("data"))
    if data is None:
        errors.append("metadata.data must be a mapping")
        return errors
    if data.get("connectorType") != "source":
        errors.append("metadata.data.connectorType must be 'source'")
    required_keys = (
        "definitionId",
        "dockerRepository",
        "dockerImageTag",
        "documentationUrl",
        "license",
        "name",
        "releaseStage",
        "supportLevel",
    )
    errors.extend(
        f"metadata.data.{key} must be a non-empty string"
        for key in required_keys
        if not isinstance(data.get(key), str) or not data[key]
    )
    def_id = data.get("definitionId")
    if isinstance(def_id, str) and def_id:
        try:
            uuid.UUID(def_id)
        except ValueError:
            errors.append("metadata.data.definitionId must be a valid UUID")
    tags = data.get("tags")
    if not isinstance(tags, list) or "language:manifest-only" not in tags:
        errors.append("metadata.data.tags must include 'language:manifest-only'")
    return errors
