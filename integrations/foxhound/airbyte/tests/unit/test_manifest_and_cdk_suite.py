"""Offline manifest validation, QA checks, and CDK spec/catalog checks (#1526)."""

from __future__ import annotations

import pytest
from source_goodfetch_foxhound import (
    load_manifest,
    load_metadata,
    run_airbyte_cdk,
    validate_manifest,
    validate_metadata,
)

pytestmark = pytest.mark.xdist_group("airbyte-runtime")


@pytest.mark.covers("story:11-1141")
def test_manifest_and_metadata_offline_qa_pass() -> None:
    """Connector Builder manifest validates against Airbyte CDK's declarative schema."""
    manifest = load_manifest()
    assert validate_manifest(manifest) == []

    metadata = load_metadata()
    assert validate_metadata(metadata) == []

    outcome = run_airbyte_cdk("validate-manifest")
    assert outcome["ok"] is True
    conn_spec = outcome["connection_specification"]
    props = conn_spec["properties"]
    assert props["token"]["airbyte_secret"] is True
    assert set(conn_spec["required"]) == {"url", "token", "run_id", "datasets"}


@pytest.mark.covers("story:11-1141")
def test_discover_materializes_dynamic_streams_passing_airbyte_catalog_checks() -> None:
    """`discover` emits one incremental stream per configured Dataset passing CDK QA."""
    outcome = run_airbyte_cdk("validate-manifest")
    streams = outcome["streams"]
    assert [s["name"] for s in streams] == ["catalog", "reviews"]
    for stream in streams:
        assert stream["supported_sync_modes"] == ["full_refresh", "incremental"]
        assert stream["source_defined_cursor"] is True
        assert stream["default_cursor_field"] == ["number"]
        assert stream["source_defined_primary_key"] == [["number"]]


@pytest.mark.covers("story:11-1141")
def test_manifest_transformations_protect_all_five_envelope_keys() -> None:
    """Manifest's `RemoveFields` + `DpathFlattenFields` protect all 5 envelope keys."""
    outcome = run_airbyte_cdk("validate-manifest")
    assert outcome["transformed_collision"] == {
        "number": 7,
        "request_id": "req-7",
        "url": "http://shop.test/item/7",
        "committed_at": "2026-11-29T00:00:07Z",
        "provenance": {"fetch_tier": "http"},
        "sku": "SKU-007",
    }
    assert outcome["transformed_scalar"] == {
        "number": 8,
        "url": "http://shop.test/item/8",
        "value": "raw-text",
    }
