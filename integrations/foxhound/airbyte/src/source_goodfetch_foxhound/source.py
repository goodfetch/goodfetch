"""Airbyte Connector Builder source for Goodfetch Foxhound Datasets.

Backed directly by `airbyte_cdk`'s `YamlDeclarativeSource` and `manifest.yaml`
(ADRs 0027, 0070 and 0095; spec #611, #1526).
"""

from __future__ import annotations

import uuid
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import jsonschema
import yaml
from airbyte_cdk.sources.declarative.concurrent_declarative_source import (
    ConcurrentDeclarativeSource,
)
from airbyte_cdk.sources.declarative.yaml_declarative_source import (
    YamlDeclarativeSource,
)

if TYPE_CHECKING:
    import logging
    from collections.abc import Iterator, Mapping

    from airbyte_cdk.models.airbyte_protocol import (
        AirbyteMessage,
        AirbyteStateMessage,
        ConfiguredAirbyteCatalog,
    )

__all__ = [
    "MANIFEST_PATH",
    "METADATA_PATH",
    "SourceGoodfetchFoxhound",
    "load_manifest",
    "load_metadata",
    "validate_manifest",
    "validate_metadata",
]

PACKAGE_DIR = Path(__file__).resolve().parent
MANIFEST_PATH = PACKAGE_DIR / "manifest.yaml"
METADATA_PATH = PACKAGE_DIR / "metadata.yaml"

_VALIDATION_SAMPLE_CONFIG: dict[str, Any] = {
    "url": "http://127.0.0.1:7801",
    "token": "validation-token",
    "run_id": "validation-run",
    "datasets": ["catalog"],
}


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


def validate_manifest(manifest: dict[str, Any]) -> list[str]:
    """Validate `manifest` against Airbyte CDK's declarative schema and spec rules.

    Returns a list of human-readable validation errors (empty when valid).
    """
    errors: list[str] = []
    try:
        source = ConcurrentDeclarativeSource(
            source_config=manifest,
            config=_VALIDATION_SAMPLE_CONFIG,
        )
    except Exception as exc:
        errors.append(f"Airbyte declarative manifest validation failed: {exc}")
        return errors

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

    # Verify dynamic streams materialize cleanly from the validated manifest.
    if not source.streams(config=_VALIDATION_SAMPLE_CONFIG):
        errors.append("manifest produced no streams for configured datasets")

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


class SourceGoodfetchFoxhound(YamlDeclarativeSource):
    """Airbyte declarative source for Goodfetch Foxhound Datasets."""

    def __init__(
        self,
        catalog: ConfiguredAirbyteCatalog | None = None,
        config: Mapping[str, Any] | None = None,
        state: list[AirbyteStateMessage] | None = None,
        *,
        path_to_yaml: Path | str = MANIFEST_PATH,
    ) -> None:
        """Instantiate the Airbyte CDK `YamlDeclarativeSource` from `manifest.yaml`."""
        self._initial_state_provided = bool(state)
        super().__init__(
            path_to_yaml=str(path_to_yaml),
            catalog=catalog,
            config=config,
            state=state,
        )

    def read(
        self,
        logger: logging.Logger,
        config: Mapping[str, Any],
        catalog: ConfiguredAirbyteCatalog,
        state: list[AirbyteStateMessage] | None = None,
    ) -> Iterator[AirbyteMessage]:
        """Read selected streams, rebuilding the concurrent source when `state` is set.

        `ConcurrentDeclarativeSource` initializes cursors from the `state` given at
        construction time rather than `read`'s argument; delegating to a source
        built with `(config, catalog, state)` mirrors `source-declarative-manifest`
        and Airbyte CDK's `DeclarativeSourceTestSuite`.
        """
        if state and not self._initial_state_provided:
            stateful = SourceGoodfetchFoxhound(
                catalog=catalog,
                config=config,
                state=state,
                path_to_yaml=self._path_to_yaml,
            )
            return stateful.read(logger, config, catalog, state)
        return super().read(logger, config, catalog, state)
