"""Airbyte Connector Builder source for Goodfetch Foxhound Datasets."""

from __future__ import annotations

from source_goodfetch_foxhound.source import (
    AirbyteMessage,
    CheckResult,
    SourceGoodfetchFoxhound,
    flatten_dataset_record,
    load_manifest,
    load_metadata,
    validate_manifest,
    validate_metadata,
)

__all__ = [
    "AirbyteMessage",
    "CheckResult",
    "SourceGoodfetchFoxhound",
    "flatten_dataset_record",
    "load_manifest",
    "load_metadata",
    "validate_manifest",
    "validate_metadata",
]
