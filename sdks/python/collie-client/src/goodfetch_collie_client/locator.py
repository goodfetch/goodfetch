"""Composed locator constructors and combinators (ADR 0085).

`get_by_role`, `get_by_text`, `get_by_label`, `get_by_placeholder`,
`get_by_alt_text`, `get_by_title`, `get_by_test_id`, `locator`, `filter`,
`and_`, `or_`, `first`, `last`, `nth`, and `all` on both the async and sync
page and locator handles. Every constructor and combinator builds a lazy value
without I/O; `all()` calls `count()` once without waiting and returns
`[nth(0), ..., nth(n - 1)]`.
"""

from __future__ import annotations

import re
from abc import ABC, abstractmethod
from typing import TYPE_CHECKING, TypeAlias

from goodfetch_collie_client.raw_call import AsyncHandle, Handle, carried_id

if TYPE_CHECKING:
    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.generated.closed_values import AriaRoleName
    from goodfetch_collie_client.generated.handles import AsyncLocator, Locator

__all__ = ["TextMatch"]

TextMatch: TypeAlias = str | re.Pattern[str]
"""Text matched by a semantic locator constructor or filter (ADR 0085).

Either a string or a compiled regular expression.
"""


def _text_match(value: TextMatch) -> models.LocatorText:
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


def _role_by(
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
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {
        "kind": "role",
        "role": models.AriaRole(role),
    }
    if name is not None:
        payload["name"] = _text_match(name)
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


def _text_by(
    kind: str, text: TextMatch, *, exact: bool | None = None
) -> models.LocatorBy:
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {"kind": kind, "text": _text_match(text)}
    if exact is not None:
        payload["exact"] = exact
    return models.LocatorBy.model_validate(payload)


def _test_id_by(test_id: TextMatch) -> models.LocatorBy:
    from goodfetch_collie_client.generated import models

    return models.LocatorBy.model_validate(
        {"kind": "test_id", "test_id": _text_match(test_id)}
    )


def _query_of(locator: models.Locator) -> models.LocatorQuery:
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {}
    if locator.selector:
        payload["selector"] = locator.selector
    if locator.by is not None:
        payload["by"] = locator.by
    if locator.steps:
        payload["steps"] = list(locator.steps)
    return models.LocatorQuery.model_validate(payload)


def _wire_locator(locator: AsyncHandle | Handle) -> models.Locator:
    from goodfetch_collie_client.generated import models

    raw = carried_id(locator)
    if not isinstance(raw, models.Locator):
        msg = f"expected models.Locator, got {type(raw).__name__}"
        raise TypeError(msg)
    return raw


def _append_step(current: models.Locator, step: models.LocatorStep) -> models.Locator:
    from goodfetch_collie_client.generated import models

    steps = [*current.steps, step] if current.steps else [step]
    if current.by is not None:
        return models.Locator(
            page_id=current.page_id,
            selector=current.selector,
            by=current.by,
            steps=steps,
        )
    return models.Locator(
        page_id=current.page_id,
        selector=current.selector,
        steps=steps,
    )


def _filter_step(
    *,
    has_text: TextMatch | None = None,
    has_not_text: TextMatch | None = None,
    has: models.Locator | None = None,
    has_not: models.Locator | None = None,
    visible: bool | None = None,
) -> models.LocatorStep:
    from goodfetch_collie_client.generated import models

    payload: dict[str, object] = {"kind": "filter"}
    if has_text is not None:
        payload["has_text"] = _text_match(has_text)
    if has_not_text is not None:
        payload["has_not_text"] = _text_match(has_not_text)
    if has is not None:
        payload["has"] = _query_of(has)
    if has_not is not None:
        payload["has_not"] = _query_of(has_not)
    if visible is not None:
        payload["visible"] = visible
    return models.LocatorStep.model_validate(payload)


class AsyncPageLocators(AsyncHandle, ABC):
    """Semantic locator constructors inherited by generated `AsyncPage` (ADR 0085)."""

    @abstractmethod
    def _page_id(self) -> models.PageId: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> AsyncLocator: ...

    def _by(self, by: models.LocatorBy) -> AsyncLocator:
        from goodfetch_collie_client.generated import models

        return self._make_locator(
            models.Locator(page_id=self._page_id(), selector="", by=by)
        )

    def get_by_role(
        self,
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
    ) -> AsyncLocator:
        """Matches elements by explicit or implicit WAI-ARIA role (ADR 0085)."""
        return self._by(
            _role_by(
                role,
                name=name,
                exact=exact,
                checked=checked,
                disabled=disabled,
                expanded=expanded,
                include_hidden=include_hidden,
                level=level,
                pressed=pressed,
                selected=selected,
            )
        )

    def get_by_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches deepest elements whose normalized text matches `text` (ADR 0085)."""
        return self._by(_text_by("text", text, exact=exact))

    def get_by_label(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches form controls by associated label text (ADR 0085)."""
        return self._by(_text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `placeholder` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("placeholder", text, exact=exact))

    def get_by_alt_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `alt` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("alt_text", text, exact=exact))

    def get_by_title(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `title` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> AsyncLocator:
        """Matches elements by `locator.test_id_attribute` (ADR 0085)."""
        return self._by(_test_id_by(test_id))


class PageLocators(Handle, ABC):
    """Semantic locator constructors inherited by generated `Page` (ADR 0085)."""

    @abstractmethod
    def _page_id(self) -> models.PageId: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> Locator: ...

    def _by(self, by: models.LocatorBy) -> Locator:
        from goodfetch_collie_client.generated import models

        return self._make_locator(
            models.Locator(page_id=self._page_id(), selector="", by=by)
        )

    def get_by_role(
        self,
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
    ) -> Locator:
        """Matches elements by explicit or implicit WAI-ARIA role (ADR 0085)."""
        return self._by(
            _role_by(
                role,
                name=name,
                exact=exact,
                checked=checked,
                disabled=disabled,
                expanded=expanded,
                include_hidden=include_hidden,
                level=level,
                pressed=pressed,
                selected=selected,
            )
        )

    def get_by_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches deepest elements whose normalized text matches `text` (ADR 0085)."""
        return self._by(_text_by("text", text, exact=exact))

    def get_by_label(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches form controls by associated label text (ADR 0085)."""
        return self._by(_text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> Locator:
        """Matches elements whose `placeholder` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("placeholder", text, exact=exact))

    def get_by_alt_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches elements whose `alt` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("alt_text", text, exact=exact))

    def get_by_title(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches elements whose `title` attribute matches `text` (ADR 0085)."""
        return self._by(_text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> Locator:
        """Matches elements by `locator.test_id_attribute` (ADR 0085)."""
        return self._by(_test_id_by(test_id))


class AsyncLocatorMethods(AsyncHandle, ABC):
    """Locator constructors and combinators for `AsyncLocator` (ADR 0085)."""

    @abstractmethod
    def _locator_id(self) -> models.Locator: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> AsyncLocator: ...

    @abstractmethod
    async def _count_matches(self) -> int: ...

    def _with_step(self, step: models.LocatorStep) -> AsyncLocator:
        return self._make_locator(_append_step(self._locator_id(), step))

    def _nested_by(self, by: models.LocatorBy) -> AsyncLocator:
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "locator", "locator": models.LocatorQuery(by=by)}
        )
        return self._with_step(step)

    def locator(self, selector: str) -> AsyncLocator:
        """Matches descendants by CSS or XPath selector (ADR 0085).

        Whether it reaches inside a closed shadow root depends on the browser
        (ADR 0121): on Chromium CSS and `getBy*` also reach closed author
        shadow roots (never user-agent roots, never through XPath), so a
        locator unique on Firefox or WebKit can raise `target_not_unique`
        there.
        """
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "locator", "locator": models.LocatorQuery(selector=selector)}
        )
        return self._with_step(step)

    def get_by_role(
        self,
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
    ) -> AsyncLocator:
        """Matches descendants by explicit or implicit WAI-ARIA role (ADR 0085)."""
        return self._nested_by(
            _role_by(
                role,
                name=name,
                exact=exact,
                checked=checked,
                disabled=disabled,
                expanded=expanded,
                include_hidden=include_hidden,
                level=level,
                pressed=pressed,
                selected=selected,
            )
        )

    def get_by_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches deepest descendants whose normalized text matches (ADR 0085)."""
        return self._nested_by(_text_by("text", text, exact=exact))

    def get_by_label(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendant form controls by associated label text (ADR 0085)."""
        return self._nested_by(_text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `placeholder` matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("placeholder", text, exact=exact))

    def get_by_alt_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `alt` attribute matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("alt_text", text, exact=exact))

    def get_by_title(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `title` attribute matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> AsyncLocator:
        """Matches descendants by `locator.test_id_attribute` (ADR 0085)."""
        return self._nested_by(_test_id_by(test_id))

    def filter(
        self,
        *,
        has_text: TextMatch | None = None,
        has_not_text: TextMatch | None = None,
        has: AsyncLocator | None = None,
        has_not: AsyncLocator | None = None,
        visible: bool | None = None,
    ) -> AsyncLocator:
        """Narrows matched elements by text, sub-locator, or visibility (ADR 0085)."""
        return self._with_step(
            _filter_step(
                has_text=has_text,
                has_not_text=has_not_text,
                has=None if has is None else _wire_locator(has),
                has_not=None if has_not is None else _wire_locator(has_not),
                visible=visible,
            )
        )

    def and_(self, locator: AsyncLocator) -> AsyncLocator:
        """Keeps only elements matched by both locators (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "and", "locator": _query_of(_wire_locator(locator))}
        )
        return self._with_step(step)

    def or_(self, locator: AsyncLocator) -> AsyncLocator:
        """Matches elements from either locator in document order (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "or", "locator": _query_of(_wire_locator(locator))}
        )
        return self._with_step(step)

    @property
    def first(self) -> AsyncLocator:
        """Picks the first matched element (index 0), or none if empty (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(models.LocatorStep.model_validate({"kind": "first"}))

    @property
    def last(self) -> AsyncLocator:
        """Picks the last matched element, or none if empty (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(models.LocatorStep.model_validate({"kind": "last"}))

    def nth(self, index: int) -> AsyncLocator:
        """Picks the zero-based indexed match; negative counts from end (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(
            models.LocatorStep.model_validate({"kind": "nth", "index": index})
        )

    async def all(self) -> list[AsyncLocator]:
        """Returns one `nth(i)` locator per current match from `count()` (ADR 0085)."""
        total = await self._count_matches()
        return [self.nth(index) for index in range(total)]


class LocatorMethods(Handle, ABC):
    """Locator constructors and combinators for sync `Locator` (ADR 0085)."""

    @abstractmethod
    def _locator_id(self) -> models.Locator: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> Locator: ...

    @abstractmethod
    def _count_matches(self) -> int: ...

    def _with_step(self, step: models.LocatorStep) -> Locator:
        return self._make_locator(_append_step(self._locator_id(), step))

    def _nested_by(self, by: models.LocatorBy) -> Locator:
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "locator", "locator": models.LocatorQuery(by=by)}
        )
        return self._with_step(step)

    def locator(self, selector: str) -> Locator:
        """Matches descendants by CSS or XPath selector (ADR 0085).

        Whether it reaches inside a closed shadow root depends on the browser
        (ADR 0121): on Chromium CSS and `getBy*` also reach closed author
        shadow roots (never user-agent roots, never through XPath), so a
        locator unique on Firefox or WebKit can raise `target_not_unique`
        there.
        """
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "locator", "locator": models.LocatorQuery(selector=selector)}
        )
        return self._with_step(step)

    def get_by_role(
        self,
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
    ) -> Locator:
        """Matches descendants by explicit or implicit WAI-ARIA role (ADR 0085)."""
        return self._nested_by(
            _role_by(
                role,
                name=name,
                exact=exact,
                checked=checked,
                disabled=disabled,
                expanded=expanded,
                include_hidden=include_hidden,
                level=level,
                pressed=pressed,
                selected=selected,
            )
        )

    def get_by_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches deepest descendants whose normalized text matches (ADR 0085)."""
        return self._nested_by(_text_by("text", text, exact=exact))

    def get_by_label(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendant form controls by associated label text (ADR 0085)."""
        return self._nested_by(_text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> Locator:
        """Matches descendants whose `placeholder` matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("placeholder", text, exact=exact))

    def get_by_alt_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendants whose `alt` attribute matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("alt_text", text, exact=exact))

    def get_by_title(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendants whose `title` attribute matches `text` (ADR 0085)."""
        return self._nested_by(_text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> Locator:
        """Matches descendants by `locator.test_id_attribute` (ADR 0085)."""
        return self._nested_by(_test_id_by(test_id))

    def filter(
        self,
        *,
        has_text: TextMatch | None = None,
        has_not_text: TextMatch | None = None,
        has: Locator | None = None,
        has_not: Locator | None = None,
        visible: bool | None = None,
    ) -> Locator:
        """Narrows matched elements by text, sub-locator, or visibility (ADR 0085)."""
        return self._with_step(
            _filter_step(
                has_text=has_text,
                has_not_text=has_not_text,
                has=None if has is None else _wire_locator(has),
                has_not=None if has_not is None else _wire_locator(has_not),
                visible=visible,
            )
        )

    def and_(self, locator: Locator) -> Locator:
        """Keeps only elements matched by both locators (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "and", "locator": _query_of(_wire_locator(locator))}
        )
        return self._with_step(step)

    def or_(self, locator: Locator) -> Locator:
        """Matches elements from either locator in document order (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        step = models.LocatorStep.model_validate(
            {"kind": "or", "locator": _query_of(_wire_locator(locator))}
        )
        return self._with_step(step)

    @property
    def first(self) -> Locator:
        """Picks the first matched element (index 0), or none if empty (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(models.LocatorStep.model_validate({"kind": "first"}))

    @property
    def last(self) -> Locator:
        """Picks the last matched element, or none if empty (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(models.LocatorStep.model_validate({"kind": "last"}))

    def nth(self, index: int) -> Locator:
        """Picks the zero-based indexed match; negative counts from end (ADR 0085)."""
        from goodfetch_collie_client.generated import models

        return self._with_step(
            models.LocatorStep.model_validate({"kind": "nth", "index": index})
        )

    def all(self) -> list[Locator]:
        """Returns one `nth(i)` locator per current match from `count()` (ADR 0085)."""
        total = self._count_matches()
        return [self.nth(index) for index in range(total)]
