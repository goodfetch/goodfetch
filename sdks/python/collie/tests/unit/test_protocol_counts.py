"""Counted protocol scenarios for the Python SDK (ADR 0071; issue 1415).

Snapshots of requests sent, answers and events received, and their UTF-8 byte
lengths after the shared redactions (`snapshot-filters.json`) on the Scripted
engine in the Quick suite.
"""

from __future__ import annotations

import pytest
from goodfetch_collie.testing import async_connect_over
from goodfetch_collie_client.generated.models import FormatsRequest
from goodfetch_test_support import Finished, play_script, protocol_counts
from inline_snapshot import snapshot


@pytest.mark.covers("story:11-12")
@pytest.mark.anyio
async def test_connect_and_close_protocol_counts() -> None:
    """Connect and close: hello, one read (`explain_settings`), close()."""
    played = play_script("sdk-python/counted/connect-and-close.json")
    collie = await async_connect_over(played.transport)
    explanation = await collie.explain_settings(keys=["timeout.wait"])
    await collie.close()

    assert explanation.settings[0].key == "timeout.wait"
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": ["hello", "config.explain"],
            "answers": 2,
            "events": 0,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 263, "received": 547},
        }
    )


@pytest.mark.covers("story:11-12")
@pytest.mark.anyio
async def test_drive_a_page_protocol_counts() -> None:
    """Drive a page: open a Run, Session and page, goto, read text, finish()."""
    played = play_script("sdk-python/counted/drive-a-page.json")
    collie = await async_connect_over(played.transport)
    run = await collie.start()
    session = await run.new_session()
    page = await session.new_page()
    response = await page.goto("https://2.catalog.test/products/P-1")
    formats = await page.formats(FormatsRequest.model_validate({"text": True}))
    report = await run.finish()
    await collie.close()

    assert response is not None
    assert response.status == 200
    assert formats.text == "Sample Product"
    assert report.lifecycle == "finished"
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": [
                "hello",
                "run.start",
                "run.new_session",
                "session.new_page",
                "page.goto",
                "page.formats",
                "run.finish",
            ],
            "answers": 7,
            "events": 0,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 699, "received": 1166},
        }
    )
