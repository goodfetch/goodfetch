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
from typing import TYPE_CHECKING, cast

from goodfetch_collie_client._locator_core import (
    TextMatch,
    and_step,
    append_step,
    filter_step,
    first_step,
    last_step,
    locator_for_by,
    nested_by_step,
    nth_step,
    or_step,
    query_of,
    role_by,
    selector_step,
    test_id_by,
    text_by,
    wire_locator,
)
from goodfetch_collie_client.raw_call import AsyncHandle, Handle

if TYPE_CHECKING:
    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.generated.closed_values import AriaRoleName
    from goodfetch_collie_client.generated.handles import AsyncLocator, Locator

__all__ = ["TextMatch", "pause_until_on_wire"]


class AsyncPageLocators(AsyncHandle, ABC):
    """Semantic locator constructors inherited by generated `AsyncPage` (ADR 0085)."""

    @abstractmethod
    def _page_id(self) -> models.PageId: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> AsyncLocator: ...

    def _by(self, by: models.LocatorBy) -> AsyncLocator:
        return self._make_locator(locator_for_by(self._page_id(), by))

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
            role_by(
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
        return self._by(text_by("text", text, exact=exact))

    def get_by_label(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches form controls by associated label text (ADR 0085)."""
        return self._by(text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `placeholder` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("placeholder", text, exact=exact))

    def get_by_alt_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `alt` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("alt_text", text, exact=exact))

    def get_by_title(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches elements whose `title` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> AsyncLocator:
        """Matches elements by `locator.test_id_attribute` (ADR 0085)."""
        return self._by(test_id_by(test_id))


class PageLocators(Handle, ABC):
    """Semantic locator constructors inherited by generated `Page` (ADR 0085)."""

    @abstractmethod
    def _page_id(self) -> models.PageId: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> Locator: ...

    def _by(self, by: models.LocatorBy) -> Locator:
        return self._make_locator(locator_for_by(self._page_id(), by))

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
            role_by(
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
        return self._by(text_by("text", text, exact=exact))

    def get_by_label(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches form controls by associated label text (ADR 0085)."""
        return self._by(text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> Locator:
        """Matches elements whose `placeholder` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("placeholder", text, exact=exact))

    def get_by_alt_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches elements whose `alt` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("alt_text", text, exact=exact))

    def get_by_title(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches elements whose `title` attribute matches `text` (ADR 0085)."""
        return self._by(text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> Locator:
        """Matches elements by `locator.test_id_attribute` (ADR 0085)."""
        return self._by(test_id_by(test_id))


class AsyncLocatorMethods(AsyncHandle, ABC):
    """Locator constructors and combinators for `AsyncLocator` (ADR 0085)."""

    @abstractmethod
    def _locator_id(self) -> models.Locator: ...

    @abstractmethod
    def _make_locator(self, value: models.Locator) -> AsyncLocator: ...

    @abstractmethod
    async def _count_matches(self) -> int: ...

    def _with_step(self, step: models.LocatorStep) -> AsyncLocator:
        return self._make_locator(append_step(self._locator_id(), step))

    def _nested_by(self, by: models.LocatorBy) -> AsyncLocator:
        return self._with_step(nested_by_step(by))

    def locator(self, selector: str) -> AsyncLocator:
        """Matches descendants by CSS or XPath selector (ADR 0085).

        Whether it reaches inside a closed shadow root depends on the browser
        (ADR 0121): on Chromium CSS and `getBy*` also reach closed author
        shadow roots (never user-agent roots, never through XPath), so a
        locator unique on Firefox or WebKit can raise `target_not_unique`
        there.
        """
        return self._with_step(selector_step(selector))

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
            role_by(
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
        return self._nested_by(text_by("text", text, exact=exact))

    def get_by_label(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendant form controls by associated label text (ADR 0085)."""
        return self._nested_by(text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `placeholder` matches `text` (ADR 0085)."""
        return self._nested_by(text_by("placeholder", text, exact=exact))

    def get_by_alt_text(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `alt` attribute matches `text` (ADR 0085)."""
        return self._nested_by(text_by("alt_text", text, exact=exact))

    def get_by_title(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> AsyncLocator:
        """Matches descendants whose `title` attribute matches `text` (ADR 0085)."""
        return self._nested_by(text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> AsyncLocator:
        """Matches descendants by `locator.test_id_attribute` (ADR 0085)."""
        return self._nested_by(test_id_by(test_id))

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
            filter_step(
                has_text=has_text,
                has_not_text=has_not_text,
                has=has,
                has_not=has_not,
                visible=visible,
            )
        )

    def and_(self, locator: AsyncLocator) -> AsyncLocator:
        """Keeps only elements matched by both locators (ADR 0085)."""
        return self._with_step(and_step(locator))

    def or_(self, locator: AsyncLocator) -> AsyncLocator:
        """Matches elements from either locator in document order (ADR 0085)."""
        return self._with_step(or_step(locator))

    @property
    def first(self) -> AsyncLocator:
        """Picks the first matched element (index 0), or none if empty (ADR 0085)."""
        return self._with_step(first_step())

    @property
    def last(self) -> AsyncLocator:
        """Picks the last matched element, or none if empty (ADR 0085)."""
        return self._with_step(last_step())

    def nth(self, index: int) -> AsyncLocator:
        """Picks the zero-based indexed match; negative counts from end (ADR 0085)."""
        return self._with_step(nth_step(index))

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
        return self._make_locator(append_step(self._locator_id(), step))

    def _nested_by(self, by: models.LocatorBy) -> Locator:
        return self._with_step(nested_by_step(by))

    def locator(self, selector: str) -> Locator:
        """Matches descendants by CSS or XPath selector (ADR 0085).

        Whether it reaches inside a closed shadow root depends on the browser
        (ADR 0121): on Chromium CSS and `getBy*` also reach closed author
        shadow roots (never user-agent roots, never through XPath), so a
        locator unique on Firefox or WebKit can raise `target_not_unique`
        there.
        """
        return self._with_step(selector_step(selector))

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
            role_by(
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
        return self._nested_by(text_by("text", text, exact=exact))

    def get_by_label(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendant form controls by associated label text (ADR 0085)."""
        return self._nested_by(text_by("label", text, exact=exact))

    def get_by_placeholder(
        self, text: TextMatch, *, exact: bool | None = None
    ) -> Locator:
        """Matches descendants whose `placeholder` matches `text` (ADR 0085)."""
        return self._nested_by(text_by("placeholder", text, exact=exact))

    def get_by_alt_text(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendants whose `alt` attribute matches `text` (ADR 0085)."""
        return self._nested_by(text_by("alt_text", text, exact=exact))

    def get_by_title(self, text: TextMatch, *, exact: bool | None = None) -> Locator:
        """Matches descendants whose `title` attribute matches `text` (ADR 0085)."""
        return self._nested_by(text_by("title", text, exact=exact))

    def get_by_test_id(self, test_id: TextMatch) -> Locator:
        """Matches descendants by `locator.test_id_attribute` (ADR 0085)."""
        return self._nested_by(test_id_by(test_id))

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
            filter_step(
                has_text=has_text,
                has_not_text=has_not_text,
                has=has,
                has_not=has_not,
                visible=visible,
            )
        )

    def and_(self, locator: Locator) -> Locator:
        """Keeps only elements matched by both locators (ADR 0085)."""
        return self._with_step(and_step(locator))

    def or_(self, locator: Locator) -> Locator:
        """Matches elements from either locator in document order (ADR 0085)."""
        return self._with_step(or_step(locator))

    @property
    def first(self) -> Locator:
        """Picks the first matched element (index 0), or none if empty (ADR 0085)."""
        return self._with_step(first_step())

    @property
    def last(self) -> Locator:
        """Picks the last matched element, or none if empty (ADR 0085)."""
        return self._with_step(last_step())

    def nth(self, index: int) -> Locator:
        """Picks the zero-based indexed match; negative counts from end (ADR 0085)."""
        return self._with_step(nth_step(index))

    def all(self) -> list[Locator]:
        """Returns one `nth(i)` locator per current match from `count()` (ADR 0085)."""
        total = self._count_matches()
        return [self.nth(index) for index in range(total)]


def pause_until_on_wire(
    until: (
        AsyncLocator
        | Locator
        | models.UrlMatcher
        | models.PauseUntil
        | str
        | re.Pattern[str]
        | None
    ),
) -> models.PauseUntil | None:
    """Converts a `page.pause(until=...)` input into a wire `PauseUntil` (ADR 0092)."""
    if until is None:
        return None
    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.url_pattern import translate_regex_pattern

    if isinstance(until, str):
        return models.PauseUntil.model_validate(
            {"kind": "url", "url": {"kind": "glob", "pattern": until}}
        )
    if isinstance(until, re.Pattern):
        return models.PauseUntil.model_validate(
            {
                "kind": "url",
                "url": {"kind": "regex", "pattern": translate_regex_pattern(until)},
            }
        )
    if isinstance(until, (AsyncLocatorMethods, LocatorMethods)):
        return models.PauseUntil.model_validate(
            {"kind": "visible", "locator": query_of(wire_locator(until))}
        )
    if isinstance(until, models.UrlMatcher):
        return models.PauseUntil.model_validate({"kind": "url", "url": until})
    candidate = cast("object", until)
    if isinstance(candidate, models.PauseUntil):
        return candidate
    msg = (
        "until must be a Locator, UrlMatcher, URL glob str, re.Pattern[str], "
        f"PauseUntil, or None, got {type(candidate).__name__}"
    )
    raise TypeError(msg)
