"""Offline manifest validation, QA checks, and CDK spec/catalog checks (#1526)."""

from __future__ import annotations

import logging
from typing import Any

import pytest
from airbyte_cdk.models.airbyte_protocol import SyncMode
from airbyte_cdk.sources.declarative.models.declarative_component_schema import (
    DpathFlattenFields as DpathFlattenFieldsModel,
)
from airbyte_cdk.sources.declarative.models.declarative_component_schema import (
    RemoveFields as RemoveFieldsModel,
)
from airbyte_cdk.sources.declarative.parsers.model_to_component_factory import (
    ModelToComponentFactory,
)
from airbyte_cdk.test.standard_tests._catalog_checks import find_catalog_problems
from airbyte_cdk.test.standard_tests._spec_lint import assert_spec_is_valid
from source_goodfetch_foxhound import (
    SourceGoodfetchFoxhound,
    load_manifest,
    load_metadata,
    validate_manifest,
    validate_metadata,
)

TEST_LOGGER = logging.getLogger("test.source_goodfetch_foxhound")


@pytest.mark.covers("story:11-1141")
def test_manifest_and_metadata_offline_qa_pass() -> None:
    """Connector Builder manifest validates against Airbyte CDK's declarative schema."""
    manifest = load_manifest()
    assert validate_manifest(manifest) == []

    metadata = load_metadata()
    assert validate_metadata(metadata) == []

    source = SourceGoodfetchFoxhound()
    spec = source.spec(TEST_LOGGER)
    assert_spec_is_valid(spec, connector_name="source-goodfetch-foxhound")

    props = spec.connectionSpecification["properties"]
    assert props["token"]["airbyte_secret"] is True
    assert set(spec.connectionSpecification["required"]) == {
        "url",
        "token",
        "run_id",
        "datasets",
    }


@pytest.mark.covers("story:11-1141")
def test_discover_materializes_dynamic_streams_passing_airbyte_catalog_checks() -> None:
    """`discover` emits one incremental stream per configured Dataset passing CDK QA."""
    config: dict[str, Any] = {
        "url": "http://127.0.0.1:7801",
        "token": "offline-validation-token",
        "run_id": "run-1526",
        "datasets": ["catalog", "reviews"],
    }
    source = SourceGoodfetchFoxhound(config=config)
    catalog = source.discover(TEST_LOGGER, config)

    problems = find_catalog_problems(catalog)
    assert not problems, problems

    assert [s.name for s in catalog.streams] == ["catalog", "reviews"]
    for stream in catalog.streams:
        assert stream.supported_sync_modes == [
            SyncMode.full_refresh,
            SyncMode.incremental,
        ]
        assert stream.source_defined_cursor is True
        assert stream.default_cursor_field == ["number"]
        assert stream.source_defined_primary_key == [["number"]]


@pytest.mark.covers("story:11-1141")
def test_manifest_transformations_protect_all_five_envelope_keys() -> None:
    """Manifest's `RemoveFields` + `DpathFlattenFields` protect all 5 envelope keys."""
    manifest = load_manifest()
    raw_transformations: list[dict[str, Any]] = manifest["definitions"][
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
        for t in raw_transformations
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

    assert record_with_collisions == {
        "number": 7,
        "request_id": "req-7",
        "url": "http://shop.test/item/7",
        "committed_at": "2026-11-29T00:00:07Z",
        "provenance": {"fetch_tier": "http"},
        "sku": "SKU-007",
    }

    scalar_record: dict[str, Any] = {
        "number": 8,
        "url": "http://shop.test/item/8",
        "value": "raw-text",
    }
    for transform in transforms:
        transform.transform(scalar_record)
    assert scalar_record == {
        "number": 8,
        "url": "http://shop.test/item/8",
        "value": "raw-text",
    }
