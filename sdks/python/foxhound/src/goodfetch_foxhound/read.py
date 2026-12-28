"""Direct read (`crawl.read`, spec #4753, #4816).

Reads one URL directly as a single-seed code-free crawl without following
links, committing its Record to the Run's `pages` Dataset and answering its
metadata, requested formats, extracted fields and outcome in one round trip.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.markers import warn_entry

from goodfetch_foxhound._run_inputs import async_prepare_run_inputs
from goodfetch_foxhound.generated.models import CrawlReadParams, CrawlReadResult
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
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

    from goodfetch_foxhound._run_inputs import CallerSite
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
    caller_site: CallerSite | None = None,
) -> CrawlReadResult:
    """Sends `crawl.read` on `connection` and returns its `CrawlReadResult`."""
    warn_entry("crawl.read", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    connection.ensure_owner("crawl.read")
    prepared = await async_prepare_run_inputs(
        connection,
        run_id=run_id,
        tags=tags,
        limits=limits,
        timeout=timeout,
        settings=settings,
        recording=recording,
        caller_site=caller_site,
    )
    params_fields: dict[str, Any] = {"url": url, **prepared.fields}
    if formats is not None:
        params_fields["formats"] = formats
    if fields is not None:
        params_fields["fields"] = dict(fields)
    params = CrawlReadParams.model_construct(None, **params_fields)
    return result_of(CrawlReadResult, await connection.call("crawl.read", params))
