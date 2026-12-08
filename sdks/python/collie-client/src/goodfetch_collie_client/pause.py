"""Human pause `until` input conversion (ADRs 0092 and 0099).

Accepts a `Locator`/`AsyncLocator` (plain or composed/semantic), a URL glob
string, a compiled `re.Pattern`, a `UrlMatcher`, or a raw wire `PauseUntil`
value, and lowers it to `models.PauseUntil`.
"""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, TypeAlias, Union

from goodfetch_collie_client.generated import models
from goodfetch_collie_client.locator import AsyncLocatorMethods, LocatorMethods
from goodfetch_collie_client.raw_call import carried_id
from goodfetch_collie_client.url_pattern import translate_regex_pattern

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.handles import AsyncLocator, Locator

__all__ = ["AsyncPauseUntilInput", "PauseUntilInput", "pause_until_on_wire"]

AsyncPauseUntilInput: TypeAlias = Union[
    "AsyncLocator",
    str,
    re.Pattern[str],
    models.UrlMatcher,
    models.PauseUntil,
]
"""What `AsyncPage.pause(until=...)` accepts (ADR 0092)."""

PauseUntilInput: TypeAlias = Union[
    "Locator",
    str,
    re.Pattern[str],
    models.UrlMatcher,
    models.PauseUntil,
]
"""What `Page.pause(until=...)` accepts (ADR 0092)."""


def pause_until_on_wire(
    value: AsyncPauseUntilInput | PauseUntilInput | None,
) -> models.PauseUntil | None:
    """Lowers a Human pause `until` input to the wire `PauseUntil` model."""
    if value is None:
        return None
    if isinstance(value, str):
        return models.PauseUntil.model_validate(
            {"kind": "url", "url": {"kind": "glob", "pattern": value}}
        )
    if isinstance(value, re.Pattern):
        return models.PauseUntil.model_validate(
            {
                "kind": "url",
                "url": {"kind": "regex", "pattern": translate_regex_pattern(value)},
            }
        )
    if isinstance(value, models.PauseUntil):
        return value
    if isinstance(value, models.UrlMatcher):
        return models.PauseUntil.model_validate({"kind": "url", "url": value})
    if isinstance(value, (AsyncLocatorMethods, LocatorMethods)):
        raw = carried_id(value)
        if not isinstance(raw, models.Locator):
            msg = f"expected models.Locator, got {type(raw).__name__}"
            raise TypeError(msg)
        payload: dict[str, object] = {"kind": "visible"}
        if raw.selector:
            payload["selector"] = raw.selector
        if raw.by is not None:
            payload["by"] = raw.by
        if raw.steps:
            payload["steps"] = list(raw.steps)
        return models.PauseUntil.model_validate(payload)
    msg = f"unsupported pause until condition: {type(value).__name__}"
    raise TypeError(msg)
