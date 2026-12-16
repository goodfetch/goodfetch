"""Discovery map (`crawl.map`, spec #4753, #4822).

Maps allowed sitemaps and seed HTTP HTML without visiting candidates,
returning classified candidates, source statuses, and bounded omissions.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.models import (
    CrawlMapParams,
    CrawlMapResult,
    MapLimits,
    MapPriority,
    MapSources,
)
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
    AsyncFoxhoundOperations,
)
from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection

    from goodfetch_foxhound.generated.settings import CrawlSettings


async def async_map(
    connection: ClientConnection,
    url: str,
    *,
    sources: MapSources | None = None,
    map_limits: MapLimits | None = None,
    priority: MapPriority | None = None,
    after: str | None = None,
    limit: int | None = None,
    max_bytes: int | None = None,
    timeout: timedelta | NotGiven | None = not_given,
    settings: CrawlSettings | None = None,
) -> CrawlMapResult:
    """Sends `crawl.map` on `connection` and returns its `CrawlMapResult`."""
    warn_entry("crawl.map", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    warn_deprecated_settings(settings, FOXHOUND_DEPRECATED_SETTINGS)
    connection.ensure_owner("crawl.map")
    params_fields: dict[str, Any] = {"url": url}
    if sources is not None:
        params_fields["sources"] = sources
    if map_limits is not None:
        params_fields["map_limits"] = map_limits
    if priority is not None:
        params_fields["priority"] = priority
    if after is not None:
        params_fields["after"] = after
    if limit is not None:
        params_fields["limit"] = limit
    if max_bytes is not None:
        params_fields["max_bytes"] = max_bytes
    if not isinstance(timeout, NotGiven):
        params_fields["timeout"] = timeout_of(timeout, "timeout.run")
    if settings is not None:
        params_fields["settings"] = settings_on_wire(settings)
    project = connection.project
    if project is not None:
        params_fields["project"] = project
    params = CrawlMapParams.model_construct(None, **params_fields)
    operations = AsyncFoxhoundOperations(connection)
    return await operations.crawl_map(params)
