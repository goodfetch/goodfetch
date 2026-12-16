"""Direct read (`crawl.read`, spec #4753, #4816).

Reads one URL directly as a single-seed code-free crawl without following
links, committing its Record to the Run's `pages` Dataset and answering its
metadata, requested formats, extracted fields and outcome in one round trip.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.limits import limit_list
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.models import CrawlReadParams, CrawlReadResult
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
    AsyncFoxhoundOperations,
)
from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    from collections.abc import Iterable, Mapping
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import (
        FormatsRequest,
        PageField,
        Recording,
    )
    from goodfetch_collie_client.limits import Limits

    from goodfetch_foxhound.generated.settings import CrawlSettings


async def async_read(
    connection: ClientConnection,
    url: str,
    *,
    formats: FormatsRequest | None = None,
    fields: Mapping[str, PageField] | None = None,
    run_id: str | None = None,
    tags: Iterable[str] | None = None,
    limits: Limits | None = None,
    timeout: timedelta | NotGiven | None = not_given,
    settings: CrawlSettings | None = None,
    recording: Recording | None = None,
) -> CrawlReadResult:
    """Sends `crawl.read` on `connection` and returns its `CrawlReadResult`."""
    warn_entry("crawl.read", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    warn_deprecated_settings(settings, FOXHOUND_DEPRECATED_SETTINGS)
    connection.ensure_owner("crawl.read")
    params_fields: dict[str, Any] = {"url": url}
    if formats is not None:
        params_fields["formats"] = formats
    if fields is not None:
        params_fields["fields"] = dict(fields)
    if run_id is not None:
        params_fields["run_id"] = run_id
    if tags is not None:
        params_fields["tags"] = list(tags)
    run_limits = limit_list(limits)
    if run_limits:
        params_fields["limits"] = run_limits
    if not isinstance(timeout, NotGiven):
        params_fields["timeout"] = timeout_of(timeout, "timeout.run")
    if settings is not None:
        params_fields["settings"] = settings_on_wire(settings)
    prepared_recording, recording_bytes = await connection.prepare_recording(recording)
    if prepared_recording is not None:
        params_fields["recording"] = prepared_recording
    if recording_bytes is not None:
        params_fields["recording_bytes"] = recording_bytes
    project = connection.project
    if project is not None:
        params_fields["project"] = project
    params = CrawlReadParams.model_construct(None, **params_fields)
    operations = AsyncFoxhoundOperations(connection)
    return await operations.crawl_read(params)
