"""J-165 on the `sdk-python` surface (ADRs 0063, 0069, 0105 and 0122).

Spec #582, ticket #1072: "Archive a crawl as WARC and replay it as a recording".
"""

from __future__ import annotations

import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
from goodfetch_collie_client.generated.models import (
    Lifecycle,
    PageField,
    Recording,
    RecordingMode,
)
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    Dataset,
    seed,
)
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

LIVE_RUN_ID = "warc-archive-live"
REPLAY_RUN_ID = "warc-archive-replay"


class ArchivedRecord(BaseModel):
    """One extracted record archived during the live crawl and replayed."""

    source: str
    id: str
    text: str


def _live_settings_for(proving_ground: ProvingGround) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {
            "handler": {"concurrency": 1},
            "retry": {"max": 0},
        },
        "warc": {"enabled": True, "content": "all", "compression": "gzip"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _replay_settings() -> CrawlSettings:
    # Clear `network.resolve` written by `@journey(..., browser=True)`'s
    # user configuration on replay per ADR 0105 (`replays_url`), matching J-046.
    return {
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {
            "handler": {"concurrency": 1},
            "retry": {"max": 0},
        },
        "warc": {"enabled": False},
        "network": {"resolve": {}},
    }


def _string_list(values: dict[str, Any], field: str) -> list[str]:
    raw: object = values.get(field)
    if not isinstance(raw, list):
        return []
    entries = cast("list[object]", raw)
    return [entry for entry in entries if isinstance(entry, str)]


def _find_single_warc(home: str, run_id: str) -> Path:
    warc_dir = Path(home) / "0.0" / "runs" / run_id / "warc"
    files = sorted(
        path for path in warc_dir.iterdir() if path.name.endswith((".warc.gz", ".warc"))
    )
    assert len(files) == 1, f"expected 1 WARC file in {warc_dir}, found {len(files)}"
    return files[0]


def _canonical(records: list[ArchivedRecord]) -> list[tuple[str, str, str]]:
    return sorted((r.source, r.id, r.text) for r in records)


async def _handle_page(
    context: AsyncCrawlContext[None],
    items: Dataset[ArchivedRecord],
) -> None:
    url = context.request.url
    if context.request.label == "browser":
        read = await context.page.read(
            {
                "heading": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "h1"}}
                )
            }
        )
        heading = read.values.get("heading")
        assert isinstance(heading, str) and heading, "browser page has no heading"
        await context.push(items, ArchivedRecord(source=url, id=url, text=heading))
        return
    read = await context.page.read(
        {
            "items": PageField.model_validate(
                {
                    "list": {
                        "locator": {"kind": "css", "selector": "li.product, li.item"}
                    }
                }
            )
        }
    )
    texts = _string_list(read.values, "items")
    if not texts:
        msg = "static page has no items"
        raise RuntimeError(msg)
    for index, text in enumerate(texts):
        await context.push(
            items, ArchivedRecord(source=url, id=f"{url}#{index}", text=text)
        )


@journey("J-165", "sdk-python", browser=True)
async def test_j165(run: JourneyRun) -> None:
    """J-165 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-165 has a Proving ground"

    crawl = AsyncCrawl()
    static_label = crawl.label("static", settings={"fetch": {"tier": "http"}})
    browser_label = crawl.label("browser", settings={"fetch": {"tier": "browser"}})
    items = crawl.dataset("items", schema=ArchivedRecord)

    async def shared_handler(context: AsyncCrawlContext[None]) -> None:
        await _handle_page(context, items)

    for label in (static_label, browser_label):
        crawl.handle(label)(shared_handler)

    static_url = proving_ground.url("catalog.test", "/catalog/1")
    browser_url = proving_ground.url("tiers.test", "/pictured/1")
    seeds = [seed(static_url, static_label), seed(browser_url, browser_label)]

    foxhound: AsyncFoxhound | None = None
    live_run: AsyncCrawlRun | None = None
    replay_run: AsyncCrawlRun | None = None
    live_lifecycle: Lifecycle | None = None
    replay_lifecycle: Lifecycle | None = None
    live_records: list[ArchivedRecord] = []
    replay_records: list[ArchivedRecord] = []
    warc_path: Path | None = None
    before_replay = 0
    after_replay = 0

    try:

        async def run_live() -> None:
            nonlocal foxhound, live_run, live_lifecycle, live_records
            nonlocal warc_path, before_replay
            home = run.env.get("GOODFETCH_HOME")
            assert home is not None, "GOODFETCH_HOME must be set"
            foxhound = await AsyncFoxhound.connect(env=run.env)
            live_run = await foxhound.start_crawl(
                crawl,
                run_id=LIVE_RUN_ID,
                seeds=seeds,
                settings=_live_settings_for(proving_ground),
            )
            report = await live_run.finish()
            live_lifecycle = report.lifecycle
            live_records = [record.value async for record in live_run.records(items)]
            warc_path = _find_single_warc(home, LIVE_RUN_ID)
            raw_obs = await anyio.to_thread.run_sync(proving_ground.observations)
            raw_requests = cast("list[dict[str, object]]", raw_obs.get("requests", []))
            before_replay = len(raw_requests)

        await run.step(
            "Run a crawl against Proving ground pages with `warc.enabled` set to "
            "true and collect its committed Records and written WARC file",
            run_live,
        )

        async def run_replay() -> None:
            nonlocal replay_run, replay_lifecycle, replay_records, after_replay
            assert foxhound is not None
            assert warc_path is not None
            replay_run = await foxhound.start_crawl(
                crawl,
                run_id=REPLAY_RUN_ID,
                seeds=seeds,
                settings=_replay_settings(),
                recording=Recording(mode=RecordingMode.replay, path=str(warc_path)),
            )
            report = await replay_run.finish()
            replay_lifecycle = report.lifecycle
            replay_records = [
                record.value async for record in replay_run.records(items)
            ]
            raw_obs = await anyio.to_thread.run_sync(proving_ground.observations)
            raw_requests = cast("list[dict[str, object]]", raw_obs.get("requests", []))
            after_replay = len(raw_requests)

        await run.step(
            "Run the same crawl again with that WARC file as its Response "
            "recording in `replay` mode and collect its committed Records and "
            "the Proving ground's observed requests",
            run_replay,
        )

        async def check_records() -> None:
            assert live_lifecycle == Lifecycle.finished
            assert replay_lifecycle == Lifecycle.finished
            assert any(r.source == static_url for r in live_records)
            assert any(r.source == browser_url for r in live_records)
            assert _canonical(replay_records) == _canonical(live_records)

        await run.check(
            "Both the live crawl and the replayed crawl finish and commit the "
            "exact same Records",
            check_records,
        )

        async def check_zero_requests() -> None:
            assert before_replay > 0
            assert after_replay == before_replay

        await run.check(
            "The Proving ground received requests during the live crawl and zero "
            "requests during replay",
            check_zero_requests,
        )
    finally:
        if replay_run is not None:
            await replay_run.close()
        if live_run is not None:
            await live_run.close()
        if foxhound is not None:
            await foxhound.close()
