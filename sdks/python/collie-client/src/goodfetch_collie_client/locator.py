"""Playwright-style locator helpers, declarative filters, and Secret placeholders.

Building and composing locators never talks to the engine: every helper returns
a wire `Locator` value resolved in one page evaluation when an action, read or
wait runs (ADRs 0081, 0085 and 0092). TypeScript's `locator.ts` is its twin.
"""

from __future__ import annotations

import re
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal, TypeAlias

from goodfetch_collie_client.generated import models

if TYPE_CHECKING:
    from collections.abc import Callable, Sequence

__all__ = [
    "SecretPlaceholder",
    "SelectOptionValue",
    "TextInput",
    "TextMatch",
    "secret",
]

TextMatch: TypeAlias = str | re.Pattern[str]
"""Text matched by `get_by_text`, `get_by_label`, `get_by_placeholder`,
`get_by_alt_text`, `get_by_title`, `get_by_test_id`, `get_by_role`'s `name`, or
`filter`'s `has_text` / `has_not_text` (ADRs 0081 and 0085).

A `str` matches as a case-insensitive substring after whitespace normalization,
or whole and case-sensitive with `exact=True`. A compiled `re.Pattern[str]` runs
in the engine in the `regex` crate's syntax (`pattern_unsupported` on
unsupported constructs such as look-around).
"""

SelectOptionValue: TypeAlias = str | models.SelectOption
"""One `<option>` matcher passed to `locator.select_option` (ADR 0085)."""


@dataclass(frozen=True)
class SecretPlaceholder:
    """A named Secret placeholder accepted only by Secret-taking positions (ADR 0092).

    Construct with `secret("name")`. Passed to `locator.fill` and
    `locator.press_sequentially`; holds only the placeholder's name, never a
    Secret value.
    """

    name: str
    """The placeholder's name, matching a `secrets.<name>` binding."""

    def __repr__(self) -> str:
        """Never shows a Secret value; shows only the placeholder name."""
        return f"SecretPlaceholder({self.name!r})"


def secret(name: str) -> SecretPlaceholder:
    """Builds a `SecretPlaceholder` naming the bound Secret `name` (ADR 0092).

    Pass the returned placeholder to `locator.fill` or
    `locator.press_sequentially`; the engine resolves it at the moment of use
    only on the placeholder's bound domains.
    """
    return SecretPlaceholder(name=name)


TextInput: TypeAlias = str | SecretPlaceholder
"""Text input accepted by `locator.fill` and `locator.press_sequentially`:
either a literal string or a `SecretPlaceholder` (ADRs 0085 and 0092).
"""


def _regex_flags(flags: int) -> str | None:
    """Maps Python `re` flag bits to the wire `LocatorRegex` flags (`i`, `m`, `s`)."""
    mapped: list[str] = []
    if flags & re.IGNORECASE:
        mapped.append("i")
    if flags & re.MULTILINE:
        mapped.append("m")
    if flags & re.DOTALL:
        mapped.append("s")
    return "".join(mapped) if mapped else None


def text_match_on_wire(match: TextMatch) -> models.LocatorText:
    """Encodes `match` as a wire `LocatorText`."""
    if isinstance(match, str):
        return models.LocatorText(match)
    flags = _regex_flags(match.flags)
    regex = models.LocatorRegex(pattern=match.pattern)
    if flags is not None:
        regex.flags = flags
    return models.LocatorText(regex)


def _query_of(locator: models.Locator) -> models.LocatorQuery:
    """Builds a wire `LocatorQuery` from a wire `Locator`."""
    query = models.LocatorQuery()
    if locator.selector:
        query.selector = locator.selector
    if locator.by is not None:
        query.by = locator.by
    if locator.steps:
        query.steps = list(locator.steps)
    return query


def _filter_step(
    *,
    has_text: TextMatch | None,
    has_not_text: TextMatch | None,
    has: object | None,
    has_not: object | None,
    visible: bool | None,
    wire_of: Callable[[object], models.Locator],
) -> models.LocatorStep | None:
    if (
        has_text is None
        and has_not_text is None
        and has is None
        and has_not is None
        and visible is None
    ):
        return None
    step = models.LocatorStep1(kind="filter")
    if has_text is not None:
        step.has_text = text_match_on_wire(has_text)
    if has_not_text is not None:
        step.has_not_text = text_match_on_wire(has_not_text)
    if has is not None:
        step.has = _query_of(wire_of(has))
    if has_not is not None:
        step.has_not = _query_of(wire_of(has_not))
    if visible is not None:
        step.visible = visible
    return models.LocatorStep(step)


def _append_step(parent: models.Locator, step: models.LocatorStep) -> models.Locator:
    steps = list(parent.steps) if parent.steps else []
    steps.append(step)
    composed = models.Locator(
        page_id=parent.page_id,
        selector=parent.selector,
        steps=steps,
    )
    if parent.by is not None:
        composed.by = parent.by
    return composed


def locator_on_page(
    page_id: models.PageId,
    selector: str,
    *,
    has_text: TextMatch | None = None,
    has_not_text: TextMatch | None = None,
    has: object | None = None,
    has_not: object | None = None,
    visible: bool | None = None,
    wire_of: Callable[[object], models.Locator],
) -> models.Locator:
    """Builds a root CSS/XPath `Locator` on `page_id`, with optional filter."""
    base = models.Locator(page_id=page_id, selector=selector)
    step = _filter_step(
        has_text=has_text,
        has_not_text=has_not_text,
        has=has,
        has_not=has_not,
        visible=visible,
        wire_of=wire_of,
    )
    return base if step is None else _append_step(base, step)


def locator_by_on_page(page_id: models.PageId, by: models.LocatorBy) -> models.Locator:
    """Builds a root semantic `get_by_*` `Locator` on `page_id`."""
    return models.Locator(page_id=page_id, selector="", by=by)


def locator_child(
    parent: models.Locator,
    selector: str,
    *,
    has_text: TextMatch | None = None,
    has_not_text: TextMatch | None = None,
    has: object | None = None,
    has_not: object | None = None,
    visible: bool | None = None,
    wire_of: Callable[[object], models.Locator],
) -> models.Locator:
    """Builds a nested CSS/XPath `Locator` scoped under `parent`."""
    nested = _append_step(
        parent,
        models.LocatorStep(
            models.LocatorStep7(
                kind="locator", locator=models.LocatorQuery(selector=selector)
            )
        ),
    )
    step = _filter_step(
        has_text=has_text,
        has_not_text=has_not_text,
        has=has,
        has_not=has_not,
        visible=visible,
        wire_of=wire_of,
    )
    return nested if step is None else _append_step(nested, step)


def locator_by_child(parent: models.Locator, by: models.LocatorBy) -> models.Locator:
    """Builds a nested semantic `get_by_*` `Locator` scoped under `parent`."""
    return _append_step(
        parent,
        models.LocatorStep(
            models.LocatorStep7(kind="locator", locator=models.LocatorQuery(by=by))
        ),
    )


def locator_filter(
    parent: models.Locator,
    *,
    has_text: TextMatch | None = None,
    has_not_text: TextMatch | None = None,
    has: object | None = None,
    has_not: object | None = None,
    visible: bool | None = None,
    wire_of: Callable[[object], models.Locator],
) -> models.Locator:
    """Appends a `filter` step onto `parent`."""
    step = _filter_step(
        has_text=has_text,
        has_not_text=has_not_text,
        has=has,
        has_not=has_not,
        visible=visible,
        wire_of=wire_of,
    )
    if step is None:
        return models.Locator(
            page_id=parent.page_id,
            selector=parent.selector,
            by=parent.by,
            steps=list(parent.steps) if parent.steps else None,
        )
    return _append_step(parent, step)


def locator_combine(
    parent: models.Locator,
    kind: Literal["and", "or"],
    other: object,
    wire_of: Callable[[object], models.Locator],
) -> models.Locator:
    """Appends an `and` or `or` step combining `parent` with `other`."""
    query = _query_of(wire_of(other))
    if kind == "and":
        step = models.LocatorStep(models.LocatorStep2(kind="and", locator=query))
    else:
        step = models.LocatorStep(models.LocatorStep3(kind="or", locator=query))
    return _append_step(parent, step)


def locator_first(parent: models.Locator) -> models.Locator:
    """Appends `first` onto `parent`."""
    return _append_step(parent, models.LocatorStep(models.LocatorStep4(kind="first")))


def locator_last(parent: models.Locator) -> models.Locator:
    """Appends `last` onto `parent`."""
    return _append_step(parent, models.LocatorStep(models.LocatorStep5(kind="last")))


def locator_nth(parent: models.Locator, index: int) -> models.Locator:
    """Appends `nth` onto `parent`."""
    return _append_step(
        parent, models.LocatorStep(models.LocatorStep6(kind="nth", index=index))
    )


def by_role(
    role: str,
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
    """Builds a `LocatorBy` for `get_by_role`."""
    item = models.LocatorBy1(kind="role", role=models.AriaRole(role))
    if name is not None:
        item.name = text_match_on_wire(name)
    if exact is not None:
        item.exact = exact
    if checked is not None:
        item.checked = checked
    if disabled is not None:
        item.disabled = disabled
    if expanded is not None:
        item.expanded = expanded
    if include_hidden is not None:
        item.include_hidden = include_hidden
    if level is not None:
        item.level = level
    if pressed is not None:
        item.pressed = pressed
    if selected is not None:
        item.selected = selected
    return models.LocatorBy(item)


def by_text(
    kind: Literal["text", "label", "placeholder", "alt_text", "title"],
    text: TextMatch,
    *,
    exact: bool | None = None,
) -> models.LocatorBy:
    """Builds a `LocatorBy` for `get_by_text`, `get_by_label`, etc."""
    wired = text_match_on_wire(text)
    if kind == "text":
        item2 = models.LocatorBy2(kind="text", text=wired)
        if exact is not None:
            item2.exact = exact
        return models.LocatorBy(item2)
    if kind == "label":
        item3 = models.LocatorBy3(kind="label", text=wired)
        if exact is not None:
            item3.exact = exact
        return models.LocatorBy(item3)
    if kind == "placeholder":
        item4 = models.LocatorBy4(kind="placeholder", text=wired)
        if exact is not None:
            item4.exact = exact
        return models.LocatorBy(item4)
    if kind == "alt_text":
        item5 = models.LocatorBy5(kind="alt_text", text=wired)
        if exact is not None:
            item5.exact = exact
        return models.LocatorBy(item5)
    item6 = models.LocatorBy6(kind="title", text=wired)
    if exact is not None:
        item6.exact = exact
    return models.LocatorBy(item6)


def by_test_id(test_id: TextMatch) -> models.LocatorBy:
    """Builds a `LocatorBy` for `get_by_test_id`."""
    return models.LocatorBy(
        models.LocatorBy7(kind="test_id", test_id=text_match_on_wire(test_id))
    )


def select_options_on_wire(
    value: SelectOptionValue | Sequence[SelectOptionValue] | None = None,
    *,
    index: int | Sequence[int] | None = None,
    label: str | Sequence[str] | None = None,
) -> list[models.SelectOption]:
    """Normalizes `select_option` arguments into wire `list[SelectOption]`."""
    options: list[models.SelectOption] = []
    if value is not None:
        items: Sequence[SelectOptionValue] = (
            [value] if isinstance(value, (str, models.SelectOption)) else value
        )
        for item in items:
            if isinstance(item, str):
                options.append(models.SelectOption(value=item))
            else:
                options.append(item)
    if label is not None:
        labels: Sequence[str] = [label] if isinstance(label, str) else label
        options.extend(models.SelectOption(label=item_label) for item_label in labels)
    if index is not None:
        indices: Sequence[int] = [index] if isinstance(index, int) else index
        options.extend(models.SelectOption(index=item_index) for item_index in indices)
    return options


def text_input_on_wire(text: TextInput) -> tuple[str, str | None]:
    """Splits `TextInput` into `(text, secret_name)`."""
    if isinstance(text, SecretPlaceholder):
        return ("", text.name)
    return (text, None)
