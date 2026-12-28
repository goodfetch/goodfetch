"""Package-internal helpers for `goodfetch_collie_client` (never part of public API)."""

from __future__ import annotations

from typing import TYPE_CHECKING
from weakref import WeakKeyDictionary

from goodfetch_collie_client.secrets import reject_secret_placeholder

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from pydantic import BaseModel, JsonValue

    from goodfetch_collie_client.generated.models import Form

    SyncModelCaller = Callable[
        [str, Mapping[str, JsonValue] | None, Form | str | None], JsonValue
    ]
    AsyncModelCaller = Callable[
        [str, Mapping[str, JsonValue] | None, Form | str | None], Awaitable[JsonValue]
    ]
    SyncCrawlRunOpener = Callable[[str], object]
    AsyncCrawlRunOpener = Callable[[str], Awaitable[object]]

_handle_ids: WeakKeyDictionary[object, object] = WeakKeyDictionary()
_sync_model_callers: WeakKeyDictionary[object, SyncModelCaller] = WeakKeyDictionary()
_async_model_callers: WeakKeyDictionary[object, AsyncModelCaller] = WeakKeyDictionary()
_sync_model_crawl_run_openers: WeakKeyDictionary[object, SyncCrawlRunOpener] = (
    WeakKeyDictionary()
)
_async_model_crawl_run_openers: WeakKeyDictionary[object, AsyncCrawlRunOpener] = (
    WeakKeyDictionary()
)


def wire_params(params: BaseModel) -> dict[str, object]:
    """Serializes `params` as the wire spells them, omitting unset fields."""
    return params.model_dump(
        mode="json",
        by_alias=True,
        exclude_unset=True,
        warnings=False,
        fallback=reject_secret_placeholder,
    )


def register_handle_id(handle: object, handle_id: object) -> None:
    """Records the wire ID carried by `handle` for package-internal callers."""
    _handle_ids[handle] = handle_id


def handle_id_of(handle: object) -> object:
    """Returns the wire ID registered for `handle`."""
    return _handle_ids[handle]


def register_sync_model_caller(connection: object, caller: SyncModelCaller) -> None:
    """Records a sync SDK Connection's trusted model-acting raw caller (ADR 0092)."""
    _sync_model_callers[connection] = caller


def register_async_model_caller(connection: object, caller: AsyncModelCaller) -> None:
    """Records an async SDK Connection's trusted model-acting raw caller (ADR 0092)."""
    _async_model_callers[connection] = caller


def sync_model_caller_of(connection: object) -> SyncModelCaller | None:
    """Returns the sync model-acting caller registered for `connection`, if any."""
    try:
        return _sync_model_callers.get(connection)
    except TypeError:
        return None


def async_model_caller_of(connection: object) -> AsyncModelCaller | None:
    """Returns the async model-acting caller registered for `connection`, if any."""
    try:
        return _async_model_callers.get(connection)
    except TypeError:
        return None


def register_sync_model_crawl_run_opener(
    connection: object, opener: SyncCrawlRunOpener
) -> None:
    """Records a sync Foxhound Connection's model-acting `open_crawl_run` factory."""
    _sync_model_crawl_run_openers[connection] = opener


def register_async_model_crawl_run_opener(
    connection: object, opener: AsyncCrawlRunOpener
) -> None:
    """Records an async Foxhound Connection's model-acting `open_crawl_run` factory."""
    _async_model_crawl_run_openers[connection] = opener


def sync_model_crawl_run_opener_of(connection: object) -> SyncCrawlRunOpener | None:
    """Returns the sync model-acting crawl-run opener registered for `connection`."""
    try:
        return _sync_model_crawl_run_openers.get(connection)
    except TypeError:
        return None


def async_model_crawl_run_opener_of(connection: object) -> AsyncCrawlRunOpener | None:
    """Returns the async model-acting crawl-run opener registered for `connection`."""
    try:
        return _async_model_crawl_run_openers.get(connection)
    except TypeError:
        return None
