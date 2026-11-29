"""Isolated Airbyte CDK runner for `source-goodfetch-foxhound` (#1526).

Runs inside `integrations/foxhound/airbyte/runtime/.venv` (which isolates
`airbyte-cdk==7.49.0` and its GPL/advisory transitive dependencies from the
shipped workspace lockfile per ADR 0018) and executes Airbyte CDK's real
`YamlDeclarativeSource`, `ConcurrentDeclarativeSource`, spec lint, catalog
checks, secret-leak checks, future-state assertions, and declarative
transformations against `manifest.yaml` and a real Foxhound Daemon HTTP
listener.
"""

from __future__ import annotations

import json
import logging
import sys
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import yaml
from airbyte_cdk.models.airbyte_protocol import (
    AirbyteMessage,
    AirbyteStateMessage,
    ConfiguredAirbyteCatalog,
    ConfiguredAirbyteStream,
    DestinationSyncMode,
    Status,
    SyncMode,
    Type,
)
from airbyte_cdk.models.airbyte_protocol_serializers import (
    AirbyteStateMessageSerializer,
)
from airbyte_cdk.sources.declarative.concurrent_declarative_source import (
    ConcurrentDeclarativeSource,
)
from airbyte_cdk.sources.declarative.models.declarative_component_schema import (
    DpathFlattenFields as DpathFlattenFieldsModel,
)
from airbyte_cdk.sources.declarative.models.declarative_component_schema import (
    RemoveFields as RemoveFieldsModel,
)
from airbyte_cdk.sources.declarative.parsers.model_to_component_factory import (
    ModelToComponentFactory,
)
from airbyte_cdk.sources.declarative.yaml_declarative_source import (
    YamlDeclarativeSource,
)
from airbyte_cdk.test.entrypoint_wrapper import discover, read
from airbyte_cdk.test.standard_tests._catalog_checks import find_catalog_problems
from airbyte_cdk.test.standard_tests._future_state import assert_future_state_read
from airbyte_cdk.test.standard_tests._spec_lint import (
    assert_no_secrets_in_output,
    assert_spec_is_valid,
)

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

PACKAGE_ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = PACKAGE_ROOT / "src" / "source_goodfetch_foxhound" / "manifest.yaml"
TEST_LOGGER = logging.getLogger("airbyte_cdk.runner.source_goodfetch_foxhound")
CONNECTOR_NAME = "source-goodfetch-foxhound"


class _FoxhoundDeclarativeSource(YamlDeclarativeSource):
    """Thin `YamlDeclarativeSource` subclass bound to `manifest.yaml`."""

    def __init__(
        self,
        catalog: ConfiguredAirbyteCatalog | None = None,
        config: Mapping[str, Any] | None = None,
        state: list[AirbyteStateMessage] | None = None,
        *,
        path_to_yaml: Path = MANIFEST_PATH,
    ) -> None:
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
        if state and not self._initial_state_provided:
            stateful = _FoxhoundDeclarativeSource(
                catalog=catalog,
                config=config,
                state=state,
                path_to_yaml=Path(self._path_to_yaml),
            )
            return stateful.read(logger, config, catalog, state)
        return super().read(logger, config, catalog, state)


def _cursor_from_state(state_message: AirbyteStateMessage) -> int:
    dumped = cast("dict[str, Any]", AirbyteStateMessageSerializer.dump(state_message))
    stream_obj = cast("dict[str, Any]", dumped["stream"])
    state_dict = cast("dict[str, Any]", stream_obj["stream_state"])
    if "number" in state_dict:
        return int(state_dict["number"])
    slices = cast("list[dict[str, Any]]", state_dict.get("slices", []))
    assert slices, f"unexpected Airbyte state shape: {state_dict}"
    last = slices[-1]
    return int(last.get("most_recent_cursor_value", last["end"]))


def _configured_catalog(
    catalog_streams: list[Any],
    *,
    sync_mode: SyncMode,
    selected: set[str] | None = None,
) -> ConfiguredAirbyteCatalog:
    return ConfiguredAirbyteCatalog(
        streams=[
            ConfiguredAirbyteStream(
                stream=stream,
                sync_mode=sync_mode,
                destination_sync_mode=DestinationSyncMode.append,
                cursor_field=["number"],
                primary_key=[["number"]],
            )
            for stream in catalog_streams
            if selected is None or stream.name in selected
        ]
    )


def _cmd_validate_manifest() -> dict[str, Any]:
    manifest = cast(
        "dict[str, Any]",
        yaml.safe_load(MANIFEST_PATH.read_text(encoding="utf-8")),
    )
    sample_config: dict[str, Any] = {
        "url": "http://127.0.0.1:7801",
        "token": "offline-validation-token",
        "run_id": "run-1526",
        "datasets": ["catalog", "reviews"],
    }
    declarative = ConcurrentDeclarativeSource(
        source_config=manifest,
        config=sample_config,
    )
    assert declarative.streams(config=sample_config)

    source = _FoxhoundDeclarativeSource(config=sample_config)
    spec = source.spec(TEST_LOGGER)
    assert_spec_is_valid(spec, connector_name=CONNECTOR_NAME)

    catalog = source.discover(TEST_LOGGER, sample_config)
    problems = find_catalog_problems(catalog)
    assert not problems, f"catalog problems: {problems}"

    raw_transforms: list[dict[str, Any]] = manifest["definitions"][
        "dataset_stream_template"
    ]["transformations"]
    factory = ModelToComponentFactory()
    transforms = [
        factory.create_component(
            RemoveFieldsModel
            if t["type"] == "RemoveFields"
            else DpathFlattenFieldsModel,
            t,
            config={},
        )
        for t in raw_transforms
    ]

    record_with_collisions: dict[str, Any] = {
        "number": 7,
        "request_id": "req-7",
        "url": "http://shop.test/item/7",
        "committed_at": "2026-11-29T00:00:07Z",
        "provenance": {"fetch_tier": "http"},
        "value": {
            "sku": "SKU-007",
            "number": 999,
            "request_id": "spoofed-req",
            "url": "http://spoofed.example/bad",
            "committed_at": "1970-01-01T00:00:00Z",
            "provenance": {"fetch_tier": "spoofed"},
        },
    }
    for transform in transforms:
        transform.transform(record_with_collisions)

    scalar_record: dict[str, Any] = {
        "number": 8,
        "url": "http://shop.test/item/8",
        "value": "raw-text",
    }
    for transform in transforms:
        transform.transform(scalar_record)

    return {
        "ok": True,
        "connection_specification": spec.connectionSpecification,
        "streams": [
            {
                "name": s.name,
                "supported_sync_modes": [m.value for m in s.supported_sync_modes],
                "source_defined_cursor": s.source_defined_cursor,
                "default_cursor_field": s.default_cursor_field,
                "source_defined_primary_key": s.source_defined_primary_key,
            }
            for s in catalog.streams
        ],
        "transformed_collision": record_with_collisions,
        "transformed_scalar": scalar_record,
    }


def _cmd_cdk_suite(payload: dict[str, Any]) -> dict[str, Any]:
    config = cast("dict[str, Any]", payload["config"])
    host = str(payload["host"])
    total_catalog = int(payload["total_catalog_records"])
    mid_cursor = int(payload["mid_cursor"])

    source = _FoxhoundDeclarativeSource(config=config)
    spec = source.spec(TEST_LOGGER)
    assert_spec_is_valid(spec, connector_name=CONNECTOR_NAME)

    ok_status = source.check(TEST_LOGGER, config)
    assert ok_status.status == Status.SUCCEEDED, ok_status.message

    bad_token_cfg = {**config, "token": "wrong-bearer-token"}
    bad_status = _FoxhoundDeclarativeSource(config=bad_token_cfg).check(
        TEST_LOGGER, bad_token_cfg
    )
    assert bad_status.status == Status.FAILED

    bad_run_cfg = {**config, "run_id": "nonexistent-run-1526"}
    bad_run_status = _FoxhoundDeclarativeSource(config=bad_run_cfg).check(
        TEST_LOGGER, bad_run_cfg
    )
    assert bad_run_status.status == Status.FAILED

    discover_out = discover(source, config)
    assert not discover_out.errors, discover_out.errors
    assert discover_out.catalog is not None
    discovered_catalog = discover_out.catalog.catalog
    assert discovered_catalog is not None
    assert not find_catalog_problems(discovered_catalog)
    assert [s.name for s in discovered_catalog.streams] == ["catalog", "reviews"]
    assert_no_secrets_in_output(
        discover_out,
        config=config,
        spec=spec,
        verb="discover",
        connector_name=CONNECTOR_NAME,
    )

    full_catalog = _configured_catalog(
        discovered_catalog.streams,
        sync_mode=SyncMode.full_refresh,
    )
    full_out = read(
        _FoxhoundDeclarativeSource(config=config, catalog=full_catalog),
        config=config,
        catalog=full_catalog,
    )
    assert not full_out.errors, full_out.errors
    assert_no_secrets_in_output(
        full_out,
        config=config,
        spec=spec,
        verb="read",
        connector_name=CONNECTOR_NAME,
    )

    catalog_records = [
        m.record.data
        for m in full_out.records
        if m.record is not None and m.record.stream == "catalog"
    ]
    review_records = [
        m.record.data
        for m in full_out.records
        if m.record is not None and m.record.stream == "reviews"
    ]
    assert [r["number"] for r in catalog_records] == list(range(1, total_catalog + 1))
    assert [r["number"] for r in review_records] == [1, 2]

    first = catalog_records[0]
    assert first["sku"].startswith("SKU-")
    assert first["url"].startswith(f"http://{host}:")
    assert first["request_id"] != "spoofed-request"
    assert first["committed_at"] != "1970-01-01T00:00:00Z"
    assert isinstance(first["provenance"], dict)
    provenance = cast("dict[str, Any]", first["provenance"])
    assert provenance.get("fetch_tier") != "spoofed"
    assert "value" not in first

    catalog_states = [
        m.state
        for m in full_out.state_messages
        if m.state is not None
        and m.state.stream is not None
        and m.state.stream.stream_descriptor.name == "catalog"
    ]
    assert catalog_states
    assert _cursor_from_state(catalog_states[-1]) == total_catalog

    inc_catalog = _configured_catalog(
        discovered_catalog.streams,
        sync_mode=SyncMode.incremental,
        selected={"catalog"},
    )
    mid_state = [
        AirbyteStateMessageSerializer.load(
            {
                "type": "STREAM",
                "stream": {
                    "stream_descriptor": {"name": "catalog"},
                    "stream_state": {"number": mid_cursor},
                },
            }
        )
    ]
    mid_out = read(
        _FoxhoundDeclarativeSource(
            config=config,
            catalog=inc_catalog,
            state=mid_state,
        ),
        config=config,
        catalog=inc_catalog,
        state=mid_state,
    )
    assert not mid_out.errors, mid_out.errors
    mid_numbers = [
        m.record.data["number"] for m in mid_out.records if m.record is not None
    ]
    assert mid_numbers == list(range(mid_cursor + 1, total_catalog + 1))
    assert mid_out.state_messages
    assert mid_out.state_messages[-1].state is not None
    assert _cursor_from_state(mid_out.state_messages[-1].state) == total_catalog

    emitted_state = [m.state for m in mid_out.state_messages if m.state is not None][
        -1:
    ]
    caught_up_out = read(
        _FoxhoundDeclarativeSource(
            config=config,
            catalog=inc_catalog,
            state=emitted_state,
        ),
        config=config,
        catalog=inc_catalog,
        state=emitted_state,
    )
    assert not caught_up_out.errors, caught_up_out.errors
    assert caught_up_out.records == []
    assert caught_up_out.state_messages

    future_state = [
        AirbyteStateMessageSerializer.load(
            {
                "type": "STREAM",
                "stream": {
                    "stream_descriptor": {"name": "catalog"},
                    "stream_state": {"number": 999_999},
                },
            }
        )
    ]
    future_out = read(
        _FoxhoundDeclarativeSource(
            config=config,
            catalog=inc_catalog,
            state=future_state,
        ),
        config=config,
        catalog=inc_catalog,
        state=future_state,
    )
    assert not future_out.errors, future_out.errors
    assert_future_state_read(
        records=iter(m for m in future_out.records if m.type == Type.RECORD),
        state_messages=future_out.state_messages,
        catalog=inc_catalog,
        display_path=Path("inline-future-state"),
    )

    return {
        "ok": True,
        "catalog_count": len(catalog_records),
        "reviews_count": len(review_records),
        "mid_numbers": mid_numbers,
    }


def _cmd_j080_sync(payload: dict[str, Any]) -> dict[str, Any]:
    config = cast("dict[str, Any]", payload["config"])
    mid_cursor = int(payload["mid_cursor"])

    source = _FoxhoundDeclarativeSource(config=config)
    spec = source.spec(TEST_LOGGER)
    assert_spec_is_valid(spec, connector_name=CONNECTOR_NAME)

    check_res = source.check(TEST_LOGGER, config)
    assert check_res.status == Status.SUCCEEDED, check_res.message

    discover_out = discover(source, config)
    assert not discover_out.errors, discover_out.errors
    assert discover_out.catalog is not None
    discovered = discover_out.catalog.catalog
    assert discovered is not None
    assert not find_catalog_problems(discovered)
    assert [s.name for s in discovered.streams] == ["catalog"]

    inc_catalog = _configured_catalog(
        discovered.streams,
        sync_mode=SyncMode.incremental,
    )
    full_out = read(
        _FoxhoundDeclarativeSource(config=config, catalog=inc_catalog),
        config=config,
        catalog=inc_catalog,
    )
    assert not full_out.errors, full_out.errors
    synced_records = [m.record.data for m in full_out.records if m.record is not None]
    states = [m.state for m in full_out.state_messages if m.state is not None]
    assert states
    final_cursor = _cursor_from_state(states[-1])

    mid_state = [
        AirbyteStateMessageSerializer.load(
            {
                "type": "STREAM",
                "stream": {
                    "stream_descriptor": {"name": "catalog"},
                    "stream_state": {"number": mid_cursor},
                },
            }
        )
    ]
    mid_out = read(
        _FoxhoundDeclarativeSource(
            config=config,
            catalog=inc_catalog,
            state=mid_state,
        ),
        config=config,
        catalog=inc_catalog,
        state=mid_state,
    )
    assert not mid_out.errors, mid_out.errors
    mid_numbers = [
        int(m.record.data["number"]) for m in mid_out.records if m.record is not None
    ]
    mid_states = [m.state for m in mid_out.state_messages if m.state is not None]
    assert mid_states
    assert _cursor_from_state(mid_states[-1]) == final_cursor

    end_state = [states[-1]]
    end_out = read(
        _FoxhoundDeclarativeSource(
            config=config,
            catalog=inc_catalog,
            state=end_state,
        ),
        config=config,
        catalog=inc_catalog,
        state=end_state,
    )
    assert not end_out.errors, end_out.errors
    end_numbers = [
        int(m.record.data["number"]) for m in end_out.records if m.record is not None
    ]
    end_states = [m.state for m in end_out.state_messages if m.state is not None]
    assert end_states
    assert _cursor_from_state(end_states[-1]) == final_cursor

    return {
        "ok": True,
        "token_secret": (
            spec.connectionSpecification["properties"]["token"]["airbyte_secret"]
            is True
        ),
        "synced_records": synced_records,
        "final_cursor": final_cursor,
        "mid_numbers": mid_numbers,
        "end_numbers": end_numbers,
    }


def main() -> None:
    """Dispatch one JSON command over stdin/stdout."""
    if len(sys.argv) < 2:
        raise SystemExit("usage: runner.py <validate-manifest|cdk-suite|j080-sync>")
    cmd = sys.argv[1]
    raw_in = sys.stdin.read().strip()
    payload: dict[str, Any] = json.loads(raw_in) if raw_in else {}
    if cmd == "validate-manifest":
        result = _cmd_validate_manifest()
    elif cmd == "cdk-suite":
        result = _cmd_cdk_suite(payload)
    elif cmd == "j080-sync":
        result = _cmd_j080_sync(payload)
    else:
        raise SystemExit(f"unknown command: {cmd}")
    sys.stdout.write(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()
