"""Regression tests for Key-value store ADR 0030 warning attribution and exports."""

from __future__ import annotations

import json
import subprocess
import sys

from goodfetch_collie_client import key_value_store
from goodfetch_collie_client._key_value_store_core import KEY


def _probe_keys_warning(cls_name: str) -> dict[str, object]:
    script = f"""
import json, warnings
from goodfetch_collie_client.generated.models import RunId
from goodfetch_collie_client.key_value_store import {cls_name}
from goodfetch_collie_client.markers import ExperimentalWarning

class Host:
    id = RunId("run-1")
    def read(self, operation, params, item_of):
        return (operation, params)

store = {cls_name}(Host())
with warnings.catch_warnings(record=True) as heard:
    warnings.simplefilter("always")
    result = store.keys(prefix="p:")

exp = [w for w in heard if issubclass(w.category, ExperimentalWarning)]
print(json.dumps({{
    "count": len(exp),
    "filename": exp[0].filename if exp else None,
    "lineno": exp[0].lineno if exp else None,
    "operation": result[0],
    "params": result[1],
}}))
"""
    completed = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    )
    payload: dict[str, object] = json.loads(completed.stdout)
    return payload


def test_key_notification_constant_re_exported() -> None:
    """`key_value_store.KEY` stays re-exported for notification callers."""
    assert KEY == "$/key"
    assert key_value_store.KEY == "$/key"


def test_sync_store_keys_attributes_experimental_warning_to_caller() -> None:
    """`KeyValueStore.keys()` warns at the caller, not in `key_value_store.py`."""
    probe = _probe_keys_warning("KeyValueStore")
    assert probe["count"] == 1
    assert probe["filename"] == "<string>"
    assert probe["lineno"] == 15
    assert probe["operation"] == "key_value_store.keys"
    assert probe["params"] == {"run_id": "run-1", "prefix": "p:"}


def test_async_store_keys_attributes_experimental_warning_to_caller() -> None:
    """`AsyncKeyValueStore.keys()` warns at the caller, not `key_value_store.py`."""
    probe = _probe_keys_warning("AsyncKeyValueStore")
    assert probe["count"] == 1
    assert probe["filename"] == "<string>"
    assert probe["lineno"] == 15
    assert probe["operation"] == "key_value_store.keys"
    assert probe["params"] == {"run_id": "run-1", "prefix": "p:"}
