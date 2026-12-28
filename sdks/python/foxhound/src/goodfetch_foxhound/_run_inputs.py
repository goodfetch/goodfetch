"""Shared Run-input preparation for Foxhound Run-opening entry points (#5128).

Normalizes common Run-level inputs for direct read (`crawl.read`), indexed
batch start (`batch.start`), and crawl start (`crawl.start`): converts
Checkpoint paths uniformly via `os.fspath`, preserves ADR 0080's three-state
`timeout` semantics, encodes `limits` and wire `settings`, invokes
`warn_deprecated_settings` once before awaiting Response recording preparation,
derives `record_path` when recording mode is `record`, and attaches the
Connection's project settings and `detached` flag.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any

from goodfetch_collie_client.generated.models import RecordingMode
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.limits import limit_list
from goodfetch_collie_client.markers import warn_deprecated_settings
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    from collections.abc import Iterable
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import Recording
    from goodfetch_collie_client.limits import Limits

    from goodfetch_foxhound.generated.settings import CrawlSettings


@dataclass(frozen=True, slots=True)
class PreparedRunInputs:
    """Common Run-level wire fields and derived recording save path."""

    fields: dict[str, Any]
    record_path: str | None


async def async_prepare_run_inputs(
    connection: ClientConnection,
    *,
    run_id: str | None = None,
    checkpoint: str | os.PathLike[str] | None = None,
    tags: Iterable[str] | None = None,
    limits: Limits | None = None,
    timeout: timedelta | NotGiven | None = not_given,
    settings: CrawlSettings | None = None,
    recording: Recording | None = None,
    detached: bool = False,
) -> PreparedRunInputs:
    """Normalizes common Run-level inputs synchronously, then prepares recording."""
    fields: dict[str, Any] = {}
    if run_id is not None:
        fields["run_id"] = run_id
    if checkpoint is not None:
        fields["checkpoint"] = os.fspath(checkpoint)
    if tags is not None:
        fields["tags"] = list(tags)
    run_limits = limit_list(limits)
    if run_limits:
        fields["limits"] = run_limits
    if not isinstance(timeout, NotGiven):
        fields["timeout"] = timeout_of(timeout, "timeout.run")
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    warn_deprecated_settings(settings, FOXHOUND_DEPRECATED_SETTINGS)
    prepared_recording, recording_bytes = await connection.prepare_recording(recording)
    record_path: str | None = None
    if prepared_recording is not None:
        fields["recording"] = prepared_recording
        if prepared_recording.mode == RecordingMode.record:
            record_path = prepared_recording.path
    if recording_bytes is not None:
        fields["recording_bytes"] = recording_bytes
    project = connection.project
    if project is not None:
        fields["project"] = project
    if detached:
        fields["detached"] = True
    return PreparedRunInputs(fields=fields, record_path=record_path)
