"""Airbyte Connector Builder manifest runner and validator for Goodfetch Foxhound.

Implements the Airbyte Source Protocol (`spec`, `check`, `discover`, `read`)
driven directly by `manifest.yaml` (ADRs 0027, 0070 and 0095; spec #611, #1526).
"""

from __future__ import annotations

import json
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal, cast

import jsonschema
import yaml

PACKAGE_DIR = Path(__file__).resolve().parent
MANIFEST_PATH = PACKAGE_DIR / "manifest.yaml"
METADATA_PATH = PACKAGE_DIR / "metadata.yaml"

DEFAULT_PAGE_SIZE = 1000
MAX_PAGE_SIZE = 1000
DEFAULT_TIMEOUT_SECONDS = 30.0


def _as_dict(value: object) -> dict[str, Any] | None:
    if isinstance(value, dict):
        return cast("dict[str, Any]", value)
    return None


@dataclass(frozen=True)
class CheckResult:
    """Outcome of Airbyte `check`."""

    status: Literal["SUCCEEDED", "FAILED"]
    message: str | None = None


@dataclass(frozen=True)
class AirbyteMessage:
    """One Airbyte Protocol message emitted by `read`."""

    type: Literal["RECORD", "STATE"]
    stream: str
    data: dict[str, Any]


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


def _validate_spec(spec: dict[str, Any] | None, errors: list[str]) -> None:
    if spec is None or spec.get("type") != "Spec":
        errors.append("manifest.spec must be a Spec mapping")
        return
    conn_spec = _as_dict(spec.get("connection_specification"))
    if conn_spec is None:
        errors.append("manifest.spec.connection_specification must be a mapping")
        return
    try:
        jsonschema.Draft7Validator.check_schema(conn_spec)
    except jsonschema.SchemaError as exc:
        errors.append(f"invalid connection_specification schema: {exc.message}")
    required = set(conn_spec.get("required", []))
    errors.extend(
        f"connection_specification.required must include '{field}'"
        for field in ("url", "token", "run_id", "datasets")
        if field not in required
    )
    props = _as_dict(conn_spec.get("properties"))
    if props is None:
        errors.append("connection_specification.properties must be a mapping")
        return
    token_prop = _as_dict(props.get("token"))
    if token_prop is None or token_prop.get("airbyte_secret") is not True:
        errors.append("token property must set airbyte_secret: true")


def _validate_definitions(
    definitions: dict[str, Any] | None,
    errors: list[str],
) -> None:
    if definitions is None:
        errors.append("manifest.definitions must be a mapping")
        return
    requester = _as_dict(definitions.get("base_requester"))
    if requester is None or requester.get("type") != "HttpRequester":
        errors.append("definitions.base_requester must be an HttpRequester")
    else:
        auth = _as_dict(requester.get("authenticator"))
        if auth is None or auth.get("type") != "BearerAuthenticator":
            errors.append("base_requester.authenticator must be BearerAuthenticator")

    template = _as_dict(definitions.get("dataset_stream_template"))
    if template is None or template.get("type") != "DeclarativeStream":
        errors.append("dataset_stream_template must be a DeclarativeStream")
    else:
        if template.get("primary_key") != ["number"]:
            errors.append("dataset_stream_template.primary_key must be ['number']")
        schema_loader = _as_dict(template.get("schema_loader"))
        schema_obj = (
            _as_dict(schema_loader.get("schema")) if schema_loader is not None else None
        )
        if schema_obj is None:
            errors.append("dataset_stream_template.schema_loader.schema missing")
        else:
            try:
                jsonschema.Draft7Validator.check_schema(schema_obj)
            except jsonschema.SchemaError as exc:
                errors.append(f"invalid stream JSON Schema: {exc.message}")

    inc = _as_dict(definitions.get("dataset_incremental_sync"))
    if inc is None or inc.get("cursor_field") != "number":
        errors.append("dataset_incremental_sync.cursor_field must be 'number'")


def validate_manifest(manifest: dict[str, Any]) -> list[str]:
    """Validate Airbyte Connector Builder manifest structure and invariants.

    Returns a list of human-readable validation errors (empty when valid).
    """
    errors: list[str] = []
    if manifest.get("type") != "DeclarativeSource":
        errors.append("manifest.type must be 'DeclarativeSource'")
    if not isinstance(manifest.get("version"), str) or not manifest["version"]:
        errors.append("manifest.version must be a non-empty string")

    _validate_spec(_as_dict(manifest.get("spec")), errors)

    check = _as_dict(manifest.get("check"))
    if check is None or check.get("type") != "CheckStream":
        errors.append("manifest.check must be a CheckStream mapping")

    _validate_definitions(_as_dict(manifest.get("definitions")), errors)

    dynamic_streams = manifest.get("dynamic_streams")
    if not isinstance(dynamic_streams, list) or not dynamic_streams:
        errors.append("manifest.dynamic_streams must declare at least one stream")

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
        "name",
        "license",
    )
    errors.extend(
        f"metadata.data.{key} must be a non-empty string"
        for key in required_keys
        if not isinstance(data.get(key), str) or not data[key]
    )
    return errors


def flatten_dataset_record(record: dict[str, Any]) -> dict[str, Any]:
    """Flatten a Foxhound `DatasetRecord` into a single Airbyte record dict.

    Spreads object keys from `record["value"]` at top level while preserving
    envelope metadata (`request_id`, `url`, `committed_at`, `provenance`) and
    always keeping the authoritative integer `number` cursor / primary key.
    """
    flattened: dict[str, Any] = {}
    for envelope_key in ("request_id", "url", "committed_at", "provenance"):
        if envelope_key in record:
            flattened[envelope_key] = record[envelope_key]
    value = record.get("value")
    value_dict = _as_dict(value)
    if value_dict is not None:
        for key, val in value_dict.items():
            if key != "number":
                flattened[str(key)] = val
    elif value is not None:
        flattened["value"] = value
    flattened["number"] = int(record["number"])
    return flattened


class SourceGoodfetchFoxhound:
    """Airbyte source for Goodfetch Foxhound Datasets backed by `manifest.yaml`."""

    def __init__(
        self,
        manifest: dict[str, Any] | None = None,
        *,
        timeout: float = DEFAULT_TIMEOUT_SECONDS,
    ) -> None:
        """Initialize the source with a validated Connector Builder manifest."""
        self._manifest = manifest if manifest is not None else load_manifest()
        errors = validate_manifest(self._manifest)
        if errors:
            raise ValueError("Invalid Airbyte manifest: " + "; ".join(errors))
        self._timeout = timeout

    @property
    def manifest(self) -> dict[str, Any]:
        """The validated Connector Builder manifest."""
        return self._manifest

    def spec(self) -> dict[str, Any]:
        """Return the Airbyte ConnectorSpecification from `manifest.yaml`."""
        spec_obj = cast("dict[str, Any]", self._manifest["spec"])
        return {
            "documentationUrl": spec_obj.get("documentation_url", ""),
            "connectionSpecification": spec_obj["connection_specification"],
        }

    def validate_config(self, config: dict[str, Any]) -> None:
        """Validate `config` against `spec.connection_specification`."""
        schema = self.spec()["connectionSpecification"]
        jsonschema.validate(instance=config, schema=schema)

    def check(self, config: dict[str, Any]) -> CheckResult:
        """Probe the configured Daemon HTTP listener for each named Dataset."""
        try:
            self.validate_config(config)
        except jsonschema.ValidationError as exc:
            return CheckResult(
                status="FAILED",
                message=f"Invalid configuration: {exc.message}",
            )

        datasets = cast("list[str]", config["datasets"])
        for dataset in datasets:
            try:
                self._fetch_page(config, dataset, from_num=1, to_num=1)
            except Exception as exc:
                return CheckResult(
                    status="FAILED",
                    message=f"Could not read dataset '{dataset}': {exc}",
                )
        return CheckResult(status="SUCCEEDED")

    def discover(self, config: dict[str, Any]) -> dict[str, Any]:
        """Return an AirbyteCatalog with one incremental stream per Dataset."""
        self.validate_config(config)
        template = cast(
            "dict[str, Any]",
            self._manifest["definitions"]["dataset_stream_template"],
        )
        stream_schema = template["schema_loader"]["schema"]
        streams = [
            {
                "name": dataset,
                "json_schema": stream_schema,
                "supported_sync_modes": ["full_refresh", "incremental"],
                "source_defined_cursor": True,
                "default_cursor_field": ["number"],
                "source_defined_primary_key": [["number"]],
            }
            for dataset in cast("list[str]", config["datasets"])
        ]
        return {"streams": streams}

    def read(
        self,
        config: dict[str, Any],
        *,
        streams: list[str] | None = None,
        state: dict[str, dict[str, Any]] | None = None,
    ) -> list[AirbyteMessage]:
        """Read Records for each selected Dataset stream, advancing state by `number`.

        For each stream, starts at `from = saved_number + 1` with
        `to = from + page_size - 1`, follows `next` across pages, flattens each
        `DatasetRecord`, and emits a `STATE` message carrying the highest
        `number` seen.
        """
        self.validate_config(config)
        configured = cast("list[str]", config["datasets"])
        selected = (
            configured if streams is None else [s for s in streams if s in configured]
        )
        page_size = int(config.get("page_size", DEFAULT_PAGE_SIZE))
        if page_size < 1 or page_size > MAX_PAGE_SIZE:
            msg = f"page_size must be in 1..={MAX_PAGE_SIZE}, got {page_size}"
            raise ValueError(msg)

        saved_state = state or {}
        messages: list[AirbyteMessage] = []

        for dataset in selected:
            stream_state = saved_state.get(dataset, {})
            cursor = int(stream_state.get("number", 0))
            next_from: int | None = cursor + 1
            max_number = cursor

            while next_from is not None:
                to_num = next_from + page_size - 1
                page = self._fetch_page(
                    config,
                    dataset,
                    from_num=next_from,
                    to_num=to_num,
                )
                raw_records = cast("list[dict[str, Any]]", page.get("records", []))
                for raw in raw_records:
                    flattened = flatten_dataset_record(raw)
                    rec_num = int(flattened["number"])
                    if rec_num <= cursor:
                        continue
                    max_number = max(max_number, rec_num)
                    messages.append(
                        AirbyteMessage(type="RECORD", stream=dataset, data=flattened)
                    )

                raw_next = page.get("next")
                if isinstance(raw_next, int) and raw_next > next_from:
                    next_from = raw_next
                elif len(raw_records) >= page_size:
                    next_from = max_number + 1
                else:
                    next_from = None

            messages.append(
                AirbyteMessage(
                    type="STATE",
                    stream=dataset,
                    data={
                        "type": "STREAM",
                        "stream": {
                            "stream_descriptor": {"name": dataset},
                            "stream_state": {"number": max_number},
                        },
                    },
                )
            )

        return messages

    def _fetch_page(
        self,
        config: dict[str, Any],
        dataset: str,
        *,
        from_num: int,
        to_num: int,
    ) -> dict[str, Any]:
        base = str(config["url"]).rstrip("/")
        run_id = urllib.parse.quote(str(config["run_id"]), safe="")
        dataset_seg = urllib.parse.quote(dataset, safe="")
        query = urllib.parse.urlencode({"from": str(from_num), "to": str(to_num)})
        url = f"{base}/v1/runs/{run_id}/datasets/{dataset_seg}/records?{query}"

        headers = {
            "Authorization": f"Bearer {config['token']}",
            "Accept": "application/json",
            "Goodfetch-Product": "foxhound",
            "Goodfetch-Protocol": "0.1",
        }
        request = urllib.request.Request(url, headers=headers, method="GET")
        try:
            with urllib.request.urlopen(request, timeout=self._timeout) as response:
                body = response.read().decode("utf-8")
        except urllib.error.HTTPError as exc:
            err_body = exc.read().decode("utf-8", errors="replace")
            msg = f"HTTP {exc.code} from {url}: {err_body}"
            raise RuntimeError(msg) from exc

        parsed = _as_dict(json.loads(body))
        if parsed is None:
            msg = f"Expected JSON object from {url}"
            raise ValueError(msg)
        return parsed
