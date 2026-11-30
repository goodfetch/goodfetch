"""Open `FetchTier` in reported results vs closed `fetch.tier` in settings (#3968)."""

from __future__ import annotations

from typing import Literal, NotRequired, get_args, get_origin, get_type_hints

import pytest
from goodfetch_foxhound.generated.models import (
    BrowserRequiredDetails,
    CrawlRequestHandleParams,
    TierProvenance,
)
from goodfetch_foxhound.generated.settings import (
    ConnectionFetchSettings,
    LabelFetchSettings,
    RunFetchSettings,
)
from pydantic import ValidationError


@pytest.mark.covers("story:11-1085")
def test_unknown_reported_fetch_tier_reads_as_string() -> None:
    """Unknown tiers in handle params, TierProvenance and error details read as str."""
    handle = CrawlRequestHandleParams.model_validate(
        {
            "run_id": "r-1",
            "crawl_request": {
                "id": "req-1",
                "url": "https://example.test/",
                "label": "page",
                "depth": 0,
                "method": "GET",
                "headers": {},
            },
            "attempt": 1,
            "lease_epoch": 1,
            "session": {"id": "sess-1", "proxy_tier": "none", "revalidate": False},
            "tier": "future_tier",
            "page_id": "page-1",
        }
    )
    assert handle.tier == "future_tier"
    assert handle.page_id.root == "page-1"

    provenance = TierProvenance.model_validate(
        {
            "tier": "future_tier",
            "chosen": "compared",
            "calls_sent_on": "future_calls_tier",
        }
    )
    assert provenance.tier == "future_tier"
    assert provenance.calls_sent_on == "future_calls_tier"

    details = BrowserRequiredDetails.model_validate(
        {
            "key": "fetch.tier",
            "tier": "future_tier",
            "call": "page.evaluate",
            "fix": "`fetch.tier: auto`",
        }
    )
    assert details.tier == "future_tier"


@pytest.mark.covers("story:11-1085")
def test_fetch_tier_setting_remains_closed_literal() -> None:
    """`fetch.tier` settings remain a closed Literal of 6 known values (#3968 AC2)."""
    expected_tiers = (
        "auto",
        "http",
        "discovered_api",
        "browser_fetch",
        "light_browser",
        "browser",
    )
    for settings_cls in (
        ConnectionFetchSettings,
        RunFetchSettings,
        LabelFetchSettings,
    ):
        hints = get_type_hints(settings_cls)
        tier_hint = hints["tier"]
        if get_origin(tier_hint) is NotRequired:
            (tier_hint,) = get_args(tier_hint)
        assert get_origin(tier_hint) is Literal, (
            f"{settings_cls.__name__}.tier={tier_hint!r}"
        )
        args: tuple[object, ...] = get_args(tier_hint)
        assert tier_hint is not str
        assert str not in args
        assert args == expected_tiers


def test_crawl_request_handle_params_requires_tier_and_page_id() -> None:
    """`CrawlRequestHandleParams` refuses missing `tier` or `page_id` (#2511)."""
    base: dict[str, object] = {
        "run_id": "r-1",
        "crawl_request": {
            "id": "req-1",
            "url": "https://example.test/",
            "label": "page",
            "depth": 0,
            "method": "GET",
            "headers": {},
        },
        "attempt": 1,
        "lease_epoch": 1,
        "session": {"id": "sess-1", "proxy_tier": "none", "revalidate": False},
        "tier": "http",
        "page_id": "page-1",
    }
    parsed = CrawlRequestHandleParams.model_validate(base)
    assert parsed.tier == "http"
    assert parsed.page_id.root == "page-1"

    no_tier = {k: v for k, v in base.items() if k != "tier"}
    with pytest.raises(ValidationError):
        CrawlRequestHandleParams.model_validate(no_tier)

    no_page = {k: v for k, v in base.items() if k != "page_id"}
    with pytest.raises(ValidationError):
        CrawlRequestHandleParams.model_validate(no_page)
