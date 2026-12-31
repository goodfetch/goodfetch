"""Direct read (`crawl.read`, spec #4753, #4816) unit tests for Foxhound."""

from __future__ import annotations

from datetime import timedelta

import pytest
from goodfetch_collie_client.generated.errors import (
    SettingInvalidError,
    SettingNotApplicableError,
)
from goodfetch_collie_client.generated.models import (
    Asked,
    FieldLocator,
    FieldLocator2,
    FormatsRequest,
    GridOverflowPolicy,
    MarkdownFormat,
    PageField,
    TableGridOutcome1,
    TablesFormat,
    TablesOptions,
    ValueField,
)
from goodfetch_foxhound import CrawlReadResult
from goodfetch_foxhound.testing import async_connect_over, connect_over

from ._fake_engine import ScriptedFoxhoundEngine

_SAMPLE_RESULT: dict[str, object] = {
    "result": {
        "run_id": "read-1",
        "source_url": "https://news.test/start",
        "final_url": "https://news.test/article",
        "base_url": "https://news.test/article",
        "status": 200,
        "fetched_at": "2026-12-16T00:00:00Z",
        "title": "Article Title",
        "main_content": "found",
        "markdown": "Body without injected title.\n",
        "links": [
            {"href": "https://news.test/other", "text": "Other", "kind": "internal"}
        ],
        "fields": {"author": "Ada"},
        "seed": {"kind": "added", "id": "req-1", "url": "https://news.test/start"},
        "outcome": {
            "position": 1,
            "request": {
                "id": "req-1",
                "url": "https://news.test/start",
                "label": "page",
                "method": "GET",
            },
            "kind": "succeeded",
            "attempts": 1,
            "errors": [],
            "records": [
                {"dataset": "pages", "committed": 1, "dropped": 0, "rejected": 0}
            ],
            "ended_at": "2026-12-16T00:00:01Z",
        },
    }
}


@pytest.mark.covers("operation:crawl.read")
@pytest.mark.anyio
async def test_async_read_frames_params_and_decodes_result() -> None:
    """AsyncFoxhound.read sends crawl.read and decodes flat CrawlReadResult."""
    fake = ScriptedFoxhoundEngine.for_method(
        "crawl.read", lambda _params: _SAMPLE_RESULT
    )
    async with async_connect_over(fake) as foxhound:
        result = await foxhound.read(
            "https://news.test/start",
            formats=FormatsRequest(
                markdown=MarkdownFormat(Asked(True)),
                links=Asked(True),
            ),
            fields={
                "author": PageField(
                    ValueField(
                        locator=FieldLocator(
                            FieldLocator2(
                                kind="xpath",
                                selector="//meta[@name='author']/@content",
                            )
                        )
                    )
                )
            },
            run_id="read-1",
            tags=["direct"],
            timeout=timedelta(seconds=5),
            settings={"fetch": {"tier": "http"}},
        )

    assert isinstance(result, CrawlReadResult)
    assert len(fake.call_params) == 1
    assert fake.call_params[0]["url"] == "https://news.test/start"
    assert fake.call_params[0]["run_id"] == "read-1"
    assert fake.call_params[0]["timeout"] == 5000
    assert fake.call_params[0]["settings"] == {"fetch": {"tier": "http"}}
    assert result.run_id.root == "read-1"
    assert result.source_url == "https://news.test/start"
    assert result.final_url == "https://news.test/article"
    assert result.status == 200
    assert result.title == "Article Title"
    assert result.markdown == "Body without injected title.\n"
    assert result.fields == {"author": "Ada"}
    assert result.outcome is not None
    assert not isinstance(result.outcome.root, dict)
    assert getattr(result.outcome.root, "kind", None) == "succeeded"


def test_sync_read_frames_params_and_refuses_zero_timeout() -> None:
    """Sync Foxhound.read matches async behavior and refuses zero timeout locally."""
    fake = ScriptedFoxhoundEngine.for_method(
        "crawl.read", lambda _params: _SAMPLE_RESULT
    )
    with connect_over(fake) as foxhound:
        with pytest.raises(SettingInvalidError):
            foxhound.read("https://news.test/start", timeout=timedelta(0))
        assert fake.calls == []

        result = foxhound.read("https://news.test/start", run_id="read-1")
        assert result.title == "Article Title"
        assert result.markdown == "Body without injected title.\n"


@pytest.mark.anyio
async def test_async_read_maps_setting_not_applicable_error() -> None:
    """Engine setting_not_applicable refusal maps to SettingNotApplicableError."""
    fake = ScriptedFoxhoundEngine.for_method(
        "crawl.read",
        lambda _params: {
            "error": {
                "code": -32004,
                "message": "`crawl.read` requires `dataset.records` to be enabled",
                "data": {
                    "code": "setting_not_applicable",
                    "retryable": False,
                    "key": "dataset.records",
                    "layer": "run",
                    "fix": "`dataset.records: true`",
                },
            }
        },
    )
    async with async_connect_over(fake) as foxhound:
        with pytest.raises(SettingNotApplicableError):
            await foxhound.read(
                "https://news.test/start", settings={"dataset": {"records": False}}
            )


@pytest.mark.anyio
async def test_async_read_with_passages_frames_and_decodes_passages() -> None:
    """`crawl.read` with `passages=True` frames request and decodes `Passages`."""
    digest = "c" * 64
    extraction_id = "dom_smoothie@0.18|main|retry|rules:1|clean:none"
    fake = ScriptedFoxhoundEngine.for_method(
        "crawl.read",
        lambda _params: {
            "result": {
                "run_id": "read-passages",
                "source_url": "https://news.test/start",
                "final_url": "https://news.test/article",
                "base_url": "https://news.test/article",
                "status": 200,
                "fetched_at": "2026-12-16T00:00:00Z",
                "title": "Article Title",
                "main_content": "found",
                "markdown": "Body text.\n",
                "passages": {
                    "source_sha256": digest,
                    "extraction": {
                        "id": extraction_id,
                        "extractor": "dom_smoothie",
                        "extractor_version": "0.18",
                        "content": "main",
                        "readability": "retry",
                        "rules_version": "1",
                        "main_content_source": "extractor",
                    },
                    "passages": [
                        {
                            "citation": {
                                "source_sha256": digest,
                                "extraction": extraction_id,
                                "start": 0,
                                "end": 10,
                                "unit": "utf8_bytes",
                                "excerpt": "Body text.",
                            },
                            "kind": "paragraph",
                            "heading_path": ["Article Title"],
                            "excerpt": "Body text.",
                        }
                    ],
                    "unavailable_ranges": [],
                    "chunks": [],
                },
                "seed": {
                    "kind": "added",
                    "id": "req-1",
                    "url": "https://news.test/start",
                },
            }
        },
    )
    async with async_connect_over(fake) as foxhound:
        result = await foxhound.read(
            "https://news.test/start",
            formats=FormatsRequest(passages=Asked(True)),
        )

    assert len(fake.call_params) == 1
    assert fake.call_params[0]["formats"] == {"passages": True}
    assert result.passages is not None
    assert result.passages.source_sha256 == digest
    assert result.passages.passages[0].excerpt == "Body text."


@pytest.mark.anyio
async def test_async_read_with_expanded_table_grid_frames_and_decodes_grid() -> None:
    """`crawl.read` with `tables.expand_grid` frames options and decodes `TableGrid`."""
    fake = ScriptedFoxhoundEngine.for_method(
        "crawl.read",
        lambda _params: {
            "result": {
                "run_id": "read-tables",
                "source_url": "https://prices.test/eu",
                "final_url": "https://prices.test/eu",
                "base_url": "https://prices.test/eu",
                "status": 200,
                "fetched_at": "2026-12-16T00:00:00Z",
                "title": "EU Prices",
                "main_content": "found",
                "tables": [
                    {
                        "caption": "EU Prices",
                        "header_rows": [["Country", "Price"]],
                        "body_rows": [["France", "100 EUR"]],
                        "table_index": 0,
                        "grid": {
                            "status": "expanded",
                            "grid": {
                                "row_count": 2,
                                "col_count": 2,
                                "sections": [
                                    {"kind": "head", "start_row": 0, "row_count": 1},
                                    {"kind": "body", "start_row": 1, "row_count": 1},
                                ],
                                "cells": [],
                                "rows": [],
                            },
                        },
                    }
                ],
                "seed": {
                    "kind": "added",
                    "id": "req-1",
                    "url": "https://prices.test/eu",
                },
            }
        },
    )
    async with async_connect_over(fake) as foxhound:
        result = await foxhound.read(
            "https://prices.test/eu",
            formats=FormatsRequest(
                tables=TablesFormat(
                    TablesOptions(
                        expand_grid=True,
                        max_area=1024,
                        overflow_policy=GridOverflowPolicy.refuse,
                    )
                )
            ),
        )

    assert len(fake.call_params) == 1
    assert fake.call_params[0]["formats"] == {
        "tables": {
            "expand_grid": True,
            "max_area": 1024,
            "overflow_policy": "refuse",
        }
    }
    assert result.tables is not None
    assert result.tables[0].table_index == 0
    assert result.tables[0].grid is not None
    assert isinstance(result.tables[0].grid.root, TableGridOutcome1)
    assert result.tables[0].grid.root.grid.row_count == 2
