"""Pure wire-model builders shared by async and sync locator handles (ADR 0085).

Every function here builds immutable `models.Locator`, `models.LocatorBy`, or
`models.LocatorStep` values without I/O, deferring `generated.models` imports
so importing `goodfetch_collie_client` stays lightweight.
"""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, TypeAlias

from goodfetch_collie_client.raw_call import carried_id

if TYPE_CHECKING:
    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.generated.closed_values import AriaRoleName
    from goodfetch_collie_client.raw_call import AsyncHandle, Handle

TextMatch: TypeAlias = str | re.Pattern[str]
"""Text matched by a semantic locator constructor or filter (ADR 0085).

Either a string or a compiled regular expression.
"""


def text_match(value: TextMatch) -> models.LocatorText:
    """Converts a string or `re.Pattern` into the wire `LocatorText` model."""
    from goodfetch_collie_client.generated import models

    if isinstance(value, str):
        return models.LocatorText(value)
    flags = ""
    if value.flags & re.IGNORECASE:
        flags += "i"
    if value.flags & re.MULTILINE:
        flags += "m"
    if value.flags & re.DOTALL:
        flags += "s"
    if value.flags & re.ASCII:
        flags += "a"
    if value.flags & re.LOCALE:
        flags += "L"
    if value.flags & re.VERBOSE:
        flags += "x"
    regex = (
        models.LocatorRegex(pattern=value.pattern, flags=flags)
        if flags
        else models.LocatorRegex(pattern=value.pattern)
    )
    return models.LocatorText(regex)


def role_by(
    role: models.AriaRole | AriaRoleName,
    *,
    name: TextMatch | None = None,
    exact: bool | None = None,
    checked: bool | None = None,
    disabled: bool | None = None,
    expanded: bool | None = None,
    include_hidden: bool | None = None,
    level: int | None = None,
    pressed: bool | None = None,
    selected: bool | None = None,
) -> models.LocatorBy:
    """Builds a wire `LocatorBy` payload for `get_by_role`."""
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {
        "kind": "role",
        "role": models.AriaRole(role),
    }
    if name is not None:
        payload["name"] = text_match(name)
    if exact is not None:
        payload["exact"] = exact
    if checked is not None:
        payload["checked"] = checked
    if disabled is not None:
        payload["disabled"] = disabled
    if expanded is not None:
        payload["expanded"] = expanded
    if include_hidden is not None:
        payload["include_hidden"] = include_hidden
    if level is not None:
        payload["level"] = level
    if pressed is not None:
        payload["pressed"] = pressed
    if selected is not None:
        payload["selected"] = selected
    return models.LocatorBy.model_validate(payload)


def text_by(
    kind: str, text: TextMatch, *, exact: bool | None = None
) -> models.LocatorBy:
    """Builds a wire `LocatorBy` payload for text-based locator constructors."""
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {"kind": kind, "text": text_match(text)}
    if exact is not None:
        payload["exact"] = exact
    return models.LocatorBy.model_validate(payload)


def test_id_by(test_id: TextMatch) -> models.LocatorBy:
    """Builds a wire `LocatorBy` payload for `get_by_test_id`."""
    from goodfetch_collie_client.generated import models

    return models.LocatorBy.model_validate(
        {"kind": "test_id", "test_id": text_match(test_id)}
    )


def query_of(locator: models.Locator) -> models.LocatorQuery:
    """Projects a wire `Locator` into a relative `LocatorQuery`."""
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {}
    if locator.selector:
        payload["selector"] = locator.selector
    if locator.by is not None:
        payload["by"] = locator.by
    if locator.steps:
        payload["steps"] = list(locator.steps)
    return models.LocatorQuery.model_validate(payload)


def wire_locator(locator: AsyncHandle | Handle) -> models.Locator:
    """Extracts the carried wire `Locator` ID from an async or sync locator handle."""
    from goodfetch_collie_client.generated import models

    raw = carried_id(locator)
    if not isinstance(raw, models.Locator):
        msg = f"expected models.Locator, got {type(raw).__name__}"
        raise TypeError(msg)
    return raw


def locator_for_by(page_id: models.PageId, by: models.LocatorBy) -> models.Locator:
    """Builds a page-rooted wire `Locator` for a semantic `LocatorBy` query."""
    from goodfetch_collie_client.generated import models

    return models.Locator(page_id=page_id, selector="", by=by)


def append_step(current: models.Locator, step: models.LocatorStep) -> models.Locator:
    """Returns a new wire `Locator` with `step` appended without mutating `current`."""
    from goodfetch_collie_client.generated import models

    steps = [*current.steps, step] if current.steps else [step]
    payload: dict[str, object] = {
        "page_id": current.page_id,
        "selector": current.selector,
        "steps": steps,
    }
    if current.by is not None:
        payload["by"] = current.by
    if current.frames:
        payload["frames"] = list(current.frames)
    return models.Locator.model_validate(payload)


def nested_by_step(by: models.LocatorBy) -> models.LocatorStep:
    """Builds a descendant `locator` step carrying a semantic `LocatorBy` query."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate(
        {"kind": "locator", "locator": models.LocatorQuery(by=by)}
    )


def selector_step(selector: str) -> models.LocatorStep:
    """Builds a descendant `locator` step carrying a CSS or XPath selector."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate(
        {"kind": "locator", "locator": models.LocatorQuery(selector=selector)}
    )


def filter_step(
    *,
    has_text: TextMatch | None = None,
    has_not_text: TextMatch | None = None,
    has: AsyncHandle | Handle | None = None,
    has_not: AsyncHandle | Handle | None = None,
    visible: bool | None = None,
) -> models.LocatorStep:
    """Builds a `filter` step from optional text, sub-locator, and visibility guards."""
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {"kind": "filter"}
    if has_text is not None:
        payload["has_text"] = text_match(has_text)
    if has_not_text is not None:
        payload["has_not_text"] = text_match(has_not_text)
    if has is not None:
        payload["has"] = query_of(wire_locator(has))
    if has_not is not None:
        payload["has_not"] = query_of(wire_locator(has_not))
    if visible is not None:
        payload["visible"] = visible
    return models.LocatorStep.model_validate(payload)


def and_step(locator: AsyncHandle | Handle) -> models.LocatorStep:
    """Builds an `and` combinator step against `locator`."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate(
        {"kind": "and", "locator": query_of(wire_locator(locator))}
    )


def or_step(locator: AsyncHandle | Handle) -> models.LocatorStep:
    """Builds an `or` combinator step against `locator`."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate(
        {"kind": "or", "locator": query_of(wire_locator(locator))}
    )


def first_step() -> models.LocatorStep:
    """Builds a `first` index-selection step."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate({"kind": "first"})


def last_step() -> models.LocatorStep:
    """Builds a `last` index-selection step."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate({"kind": "last"})


def nth_step(index: int) -> models.LocatorStep:
    """Builds an `nth` index-selection step for `index`."""
    from goodfetch_collie_client.generated import models

    return models.LocatorStep.model_validate({"kind": "nth", "index": index})
