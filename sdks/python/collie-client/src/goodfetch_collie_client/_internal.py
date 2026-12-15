"""Package-internal helpers for `goodfetch_collie_client` (never part of public API)."""

from __future__ import annotations

from typing import TYPE_CHECKING
from weakref import WeakKeyDictionary

from goodfetch_collie_client.secrets import reject_secret_placeholder

if TYPE_CHECKING:
    from pydantic import BaseModel

_handle_ids: WeakKeyDictionary[object, object] = WeakKeyDictionary()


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
