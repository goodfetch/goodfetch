"""J-164 on the `sdk-python` surface (ADRs 0063, 0069, 0105 and 0122; issue 1072).

"Archive a crawl as WARC and replay it as a recording": runs a catalog crawl
with `warc.enabled` turned on so Foxhound writes a WARC 1.1 archive, then runs
the same crawl offline with the written WARC file as its Response recording in
`replay` mode, asserting identical committed Records, oracle verification on
both runs, zero requests to the Proving ground during replay, and zero misses
in the replay report.
"""

from __future__ import annotations

import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Recording, RecordingMode
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, CrawlExtraction
from goodfetch_foxhound.generated.models import RequestSeed
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from collections.abc import Mapping, Sequence

    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import CrawlRunReport
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

TASK = "catalog/1"


def _live_crawl_settings(proving_ground: ProvingGround) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {"handler": {"concurrency": 1}},
        "warc": {"enabled": True},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _replay_crawl_settings() -> CrawlSettings:
    return {
        "fetch": {"tier": "http"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {"handler": {"concurrency": 1}},
        "warc": {"enabled": False},
        "network": {"resolve": {}},
    }


def _catalog_extraction() -> CrawlExtraction:
    return CrawlExtraction.model_validate(
        {
            "formats": {"markdown": True},
            "follow": "scope",
            "fields": {
                "id": {"locator": {"kind": "css", "selector": "article.product .id"}},
                "name": {
                    "locator": {"kind": "css", "selector": "article.product .name"}
                },
                "price": {
                    "locator": {"kind": "css", "selector": "article.product .price"},
                    "attribute": "data-price",
                },
            },
        }
    )


def _canonical_records(records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    normalized = [
        {key: value for key, value in record.items() if key != "fetched_at"}
        for record in records
    ]
    return sorted(normalized, key=lambda record: str(record.get("url", "")))


def _extract_products(records: list[dict[str, Any]]) -> list[dict[str, str]]:
    out: list[dict[str, str]] = []
    for record in records:
        item_id = record.get("id")
        name = record.get("name")
        price = record.get("price")
        if (
            isinstance(item_id, str)
            and isinstance(name, str)
            and isinstance(price, str)
        ):
            out.append({"id": item_id, "name": name, "price": price})
    return out


def _find_warc_file(warc_dir: Path) -> str:
    files = sorted(
        entry
        for entry in warc_dir.iterdir()
        if entry.name.endswith((".warc.gz", ".warc"))
    )
    assert files, f"expected a WARC file in {warc_dir}"
    return str(files[0])


@pytest.mark.covers("story:6-302")
@journey("J-164", "sdk-python")
async def test_j164(run: JourneyRun) -> None:
    """J-164 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-164 has a Proving ground"
    home = run.env.get("GOODFETCH_HOME")
    assert home is not None, "GOODFETCH_HOME must be set"

    warc_dir = run.test_env.folder / "warc-out"
    warc_dir.mkdir(parents=True, exist_ok=True)
    config_path = Path(home) / "0.0" / "configuration.toml"
    config_path.parent.mkdir(parents=True, exist_ok=True)
    with config_path.open("a", encoding="utf-8") as handle:
        handle.write(f"\nwarc.folder = '{warc_dir}'\n")

    schema_crawl = AsyncCrawl()
    pages = schema_crawl.dataset("pages")
    extraction = _catalog_extraction()

    async def request_count() -> int:
        observations = await anyio.to_thread.run_sync(proving_ground.observations)
        requests = cast("Sequence[Mapping[str, object]]", observations["requests"])
        return len(requests)

    foxhound: AsyncFoxhound | None = None
    first_run: AsyncCrawlRun | None = None
    replay_run: AsyncCrawlRun | None = None
    first_records: list[dict[str, Any]] = []
    replay_records: list[dict[str, Any]] = []
    replay_report: CrawlRunReport | None = None
    warc_file = ""
    requests_after_first = 0
    requests_after_replay = 0

    try:
        start = await anyio.to_thread.run_sync(proving_ground.start_url, TASK)
        foxhound = await AsyncFoxhound.connect(env=run.env)
        client = foxhound

        async def archive_crawl() -> None:
            nonlocal first_run, first_records, warc_file, requests_after_first
            first_run = await client.start_crawl(
                extraction,
                run_id="warc-archive",
                seeds=[RequestSeed(url=start, label="page")],
                settings=_live_crawl_settings(proving_ground),
            )
            await first_run.finish()
            first_records = [
                cast("dict[str, Any]", record.value)
                async for record in first_run.records(pages)
            ]
            warc_file = _find_warc_file(warc_dir)
            requests_after_first = await request_count()

        await run.step(
            "Run a crawl of the catalog with `warc.enabled` turned on so "
            "Foxhound writes a WARC 1.1 file of its responses",
            archive_crawl,
        )

        async def replay_crawl() -> None:
            nonlocal replay_run, replay_report, replay_records, requests_after_replay
            replay_run = await client.start_crawl(
                extraction,
                run_id="warc-replay",
                seeds=[RequestSeed(url=start, label="page")],
                settings=_replay_crawl_settings(),
                recording=Recording(mode=RecordingMode.replay, path=warc_file),
            )
            replay_report = await replay_run.finish()
            replay_records = [
                cast("dict[str, Any]", record.value)
                async for record in replay_run.records(pages)
            ]
            requests_after_replay = await request_count()

        await run.step(
            "Run the same crawl again offline with the written WARC file as "
            "its Response recording in replay mode",
            replay_crawl,
        )

        await run.expect_task(
            "The oracle verifies the catalog Records committed by the first crawl",
            {
                "status": "success",
                "records": _extract_products(first_records),
            },
        )

        await run.expect_task(
            "The oracle verifies the catalog Records committed by the replayed crawl",
            {
                "status": "success",
                "records": _extract_products(replay_records),
            },
        )

        async def check_replay() -> None:
            assert requests_after_first > 0
            assert requests_after_replay == requests_after_first
            assert len(first_records) > 0
            assert _canonical_records(replay_records) == _canonical_records(
                first_records
            )
            assert replay_report is not None
            assert replay_report.recording is not None
            assert replay_report.recording.mode == "replay"
            assert replay_report.recording.responses_used > 0
            assert (replay_report.recording.misses or []) == []

        await run.check(
            "The replayed crawl commits the exact same Records as the first "
            "crawl, sends the Proving ground no request, and lists no miss in "
            "its Run report",
            check_replay,
        )
    finally:
        if replay_run is not None:
            await replay_run.close()
        if first_run is not None:
            await first_run.close()
        if foxhound is not None:
            await foxhound.close()
