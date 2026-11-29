"""J-115 on the `sdk-python` surface (ADRs 0008, 0026, 0103 and 0104; issue 1140).

"Crawl through my program's own Fetch backend and deliver to my program's own
Sink, each Record delivered once under a retried delivery".
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal

import anyio
import pytest
from goodfetch_collie_client.generated.errors import SettingInvalidError
from goodfetch_collie_client.generated.models import Lifecycle
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    BackendRequest,
    BackendResponse,
    SinkDelivery,
    seed,
)
from goodfetch_foxhound.generated.models import WriteMode
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.models import SettingsExplanation
    from goodfetch_foxhound.generated.models import CrawlRunReport
    from goodfetch_foxhound.generated.settings import CrawlSettings, SinksEntry


def _read_plugin_calls(home: str, run_id: str) -> list[dict[str, Any]]:
    trace_paths = list(Path(home).glob(f"*/runs/{run_id}/trace/plugin-calls.jsonl"))
    assert len(trace_paths) == 1, trace_paths
    return [
        json.loads(line)
        for line in trace_paths[0].read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


HOST = "own-site.test"
FETCH_NAME = "own-http"
SINK_NAME = "own-sink"


def _crawl_settings(sink_type: Literal["sqlite"] | None = None) -> CrawlSettings:
    sink_entry: SinksEntry = {"datasets": ["items"]}
    if sink_type is not None:
        sink_entry["type"] = sink_type
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: ["127.0.0.1"]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
        "sinks": {SINK_NAME: sink_entry},
    }


@pytest.mark.covers("story:7-209", "story:7-216")
@journey("J-115", "sdk-python")
async def test_j115(run: JourneyRun) -> None:
    """J-115 on `sdk-python`."""
    fetched_urls: list[str] = []
    attempts: list[SinkDelivery] = []
    deduped: dict[str, dict[str, Any]] = {}
    fail_first = True
    retry_landed = anyio.Event()

    async def fetch_backend(request: BackendRequest) -> BackendResponse:
        fetched_urls.append(request.url)
        html = f"<html><body><h1>Title for {request.url}</h1></body></html>"
        return BackendResponse(
            status=200,
            headers={"content-type": "text/html; charset=utf-8"},
            body=html.encode("utf-8"),
        )

    async def sink_handler(delivery: SinkDelivery) -> None:
        nonlocal fail_first
        attempts.append(delivery)
        if fail_first:
            fail_first = False
            raise RuntimeError("simulated first delivery failure")
        for record in delivery.records:
            if record.delivery_id not in deduped:
                deduped[record.delivery_id] = dict(record.value)
        retry_landed.set()

    crawl = AsyncCrawl()
    page = crawl.label("page")
    items = crawl.dataset("items")

    @crawl.handle(page)
    async def handle_page(context: AsyncCrawlContext[None]) -> None:
        sku = context.request.url.rsplit("/", maxsplit=1)[-1]
        if sku == "2":
            with anyio.fail_after(20):
                await retry_landed.wait()
        item: dict[str, Any] = {
            "sku": sku,
            "title": f"Item from {context.request.url}",
        }
        await context.push(items, item)

    foxhound: AsyncFoxhound | None = None
    explanation: SettingsExplanation | None = None
    typed_start_code: str | None = None
    report: CrawlRunReport | None = None

    try:

        async def connect_and_explain_step() -> None:
            nonlocal foxhound, explanation
            foxhound = await AsyncFoxhound.connect(
                env=run.env,
                project=None,
                fetch_backends={FETCH_NAME: fetch_backend},
                sinks={SINK_NAME: sink_handler},
            )
            explanation = await foxhound.explain_settings(["fetch.backend"])

        await run.step(
            "Connect to Foxhound registering one Fetch backend and one Sink "
            "by name, and call `explainSettings()`",
            connect_and_explain_step,
        )

        async def typed_sink_refusal_step() -> None:
            nonlocal typed_start_code
            assert foxhound is not None
            try:
                await foxhound.start_crawl(
                    crawl,
                    seeds=[seed(f"http://{HOST}/item/0", page)],
                    settings=_crawl_settings("sqlite"),
                )
            except SettingInvalidError as error:
                typed_start_code = error.code

        await run.step(
            "Attempt to start a crawl with `sinks.<name>.type` set beside "
            "the registered Sink",
            typed_sink_refusal_step,
        )

        async def run_crawl_step() -> None:
            nonlocal report
            assert foxhound is not None
            crawl_run = await foxhound.start_crawl(
                crawl,
                seeds=[
                    seed(f"http://{HOST}/item/1", page),
                    seed(f"http://{HOST}/item/2", page),
                ],
                settings=_crawl_settings(),
            )
            report = await crawl_run.finish()

        await run.step(
            "Run a crawl through the program's own Fetch backend delivering "
            "Records to its own Sink, failing the first delivery attempt so "
            "the engine retries with the same delivery ID and run epoch",
            run_crawl_step,
        )
    finally:
        if foxhound is not None:
            await foxhound.close()

    async def check_explain() -> None:
        assert explanation is not None
        matches = [
            entry for entry in explanation.settings if entry.key == "fetch.backend"
        ]
        assert len(matches) == 1, explanation
        assert matches[0].value == FETCH_NAME
        assert str(matches[0].origin) == "registered"
        assert str(matches[0].layer) == "run"

    await run.check(
        "`explainSettings()` reports `fetch.backend` set to the lone "
        "registered Fetch backend with origin `registered`",
        check_explain,
    )

    async def check_typed_refusal() -> None:
        assert typed_start_code == "setting_invalid"

    await run.check(
        "Setting `sinks.<name>.type` beside the registered Sink fails the "
        "Run's start with `setting_invalid`",
        check_typed_refusal,
    )

    async def check_retried_delivery() -> None:
        assert report is not None
        assert report.lifecycle == Lifecycle.finished
        assert len(fetched_urls) == 2, fetched_urls
        assert len(attempts) >= 2, attempts
        assert attempts[0].delivery_id == attempts[1].delivery_id
        assert attempts[0].run_epoch == attempts[1].run_epoch
        assert attempts[0].run_epoch >= 1
        assert attempts[0].dataset == "items"
        assert attempts[0].write_mode == WriteMode.append
        assert attempts[0].key is None

        finish_calls = _read_plugin_calls(run.env["GOODFETCH_HOME"], report.run_id.root)
        sink_finish = [c for c in finish_calls if c.get("method") == "sink.finish"]
        assert len(sink_finish) >= 1, finish_calls
        assert all(c.get("failed") is None for c in sink_finish), sink_finish

        skus = sorted(str(value["sku"]) for value in deduped.values())
        assert skus == ["1", "2"], deduped
        assert len(deduped) == 2

    await run.check(
        "The retried delivery carries the identical delivery ID and run "
        "epoch, and deduplicating by delivery ID lands each Record exactly "
        "once",
        check_retried_delivery,
    )
