"""Child process running a Foxhound crawl with a custom logging handler (#1505).

Configures a custom `logging.Handler` on the `goodfetch` logger without writing
to stdout or stderr, runs a crawl with pressed-harder settings, stop+resume and
ended-run restart under `asyncio`, `trio` or `sync`, and writes the captured
records to the JSON path passed as the first argument.
"""

from __future__ import annotations

import json
import logging
import os
import sys
import threading
import warnings
from pathlib import Path
from typing import TYPE_CHECKING

import anyio
from goodfetch_foxhound import ExperimentalWarning

warnings.filterwarnings("ignore", category=ExperimentalWarning)

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext, CrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings, FoxhoundSettings


class _CapturingHandler(logging.Handler):
    """Collects every log record under `goodfetch` as plain JSON-safe dicts."""

    def __init__(self) -> None:
        super().__init__()
        self.records: list[dict[str, object]] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(
            {
                "logger": record.name,
                "level": record.levelno,
                "message": record.getMessage(),
                "source": getattr(record, "source", None),
                "target": getattr(record, "target", None),
                "run_id": getattr(record, "run_id", None),
                "started_as": getattr(record, "started_as", None),
            }
        )


def _clean_env() -> dict[str, str]:
    return {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("GF_TEST_1505_")
    }


def _site_settings() -> tuple[FoxhoundSettings, CrawlSettings, str, str]:
    raw = json.loads(os.environ["GF_TEST_1505_RESOLVE"])
    resolve = {str(host): [str(addr)] for host, addr in raw.items()}
    base: FoxhoundSettings = {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }
    pressed: CrawlSettings = {
        "crawl": {"handler": {"concurrency": 1}},
        "politeness": {"domain": {"concurrency": 2}},
        "site_preferences": {"respect_robots_txt": False},
    }
    return (
        base,
        pressed,
        os.environ["GF_TEST_1505_URL_1"],
        os.environ["GF_TEST_1505_URL_2"],
    )


async def _run_async() -> None:
    from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed

    env = _clean_env()
    base, pressed, url1, url2 = _site_settings()
    run_id = "py-logs-crawl"

    async with AsyncFoxhound.connect(env=env, settings=base) as foxhound:
        entered = anyio.Event()
        release = anyio.Event()

        crawl1 = AsyncCrawl()
        first1 = crawl1.label("first")
        second1 = crawl1.label("second")

        @crawl1.handle(first1)
        async def _handle_first1(ctx: AsyncCrawlContext[None]) -> None:
            await ctx.enqueue(url2, second1)
            entered.set()
            await release.wait()

        @crawl1.handle(second1)
        async def _handle_second1(_ctx: AsyncCrawlContext[None]) -> None:
            await anyio.sleep_forever()

        run1 = await foxhound.start_crawl(
            crawl1,
            seeds=[seed(url1, first1)],
            run_id=run_id,
            settings=pressed,
        )
        await entered.wait()

        stopped_box: list[str] = []

        async def _do_stop() -> None:
            stopped = await run1.stop()
            stopped_box.append(str(stopped.lifecycle))

        async with anyio.create_task_group() as group:
            group.start_soon(_do_stop)
            await anyio.lowlevel.checkpoint()
            await run1.key_value_store.get("__stop_barrier")
            release.set()
        if stopped_box != ["stopped"]:
            msg = f"expected stopped lifecycle, got {stopped_box}"
            raise RuntimeError(msg)
        await run1.close()

        crawl2 = AsyncCrawl()
        first2 = crawl2.label("first")
        second2 = crawl2.label("second")

        @crawl2.handle(first2)
        async def _handle_first2(_ctx: AsyncCrawlContext[None]) -> None:
            return None

        @crawl2.handle(second2)
        async def _handle_second2(_ctx: AsyncCrawlContext[None]) -> None:
            return None

        run2 = await foxhound.start_crawl(
            crawl2,
            seeds=[seed(url1, first2)],
            run_id=run_id,
            settings=pressed,
        )
        if run2.started_as != "resumed":
            msg = f"expected resumed start, got {run2.started_as}"
            raise RuntimeError(msg)
        finished = await run2.finish()
        if finished.lifecycle != "finished":
            msg = f"expected finished lifecycle, got {finished.lifecycle}"
            raise RuntimeError(msg)
        await run2.close()

        run3 = await foxhound.start_crawl(
            crawl2,
            seeds=[seed(url1, first2)],
            run_id=run_id,
            settings=pressed,
        )
        if run3.started_as != "ended":
            msg = f"expected ended start, got {run3.started_as}"
            raise RuntimeError(msg)
        await run3.close()


def _run_sync() -> None:
    from goodfetch_foxhound import Crawl, Foxhound, seed

    env = _clean_env()
    base, pressed, url1, _url2 = _site_settings()
    run_id = "py-logs-crawl"
    keep_alive_pressed: CrawlSettings = {
        **pressed,
        "crawl": {"handler": {"concurrency": 1}, "keep_alive": True},
    }

    with Foxhound.connect(env=env, settings=base) as foxhound:
        entered = threading.Event()

        crawl1 = Crawl()
        first1 = crawl1.label("first")

        @crawl1.handle(first1)
        def _handle_first1(_ctx: CrawlContext[None]) -> None:
            entered.set()

        run1 = foxhound.start_crawl(
            crawl1,
            seeds=[seed(url1, first1)],
            run_id=run_id,
            settings=keep_alive_pressed,
        )
        if not entered.wait(timeout=10.0):
            msg = "timed out waiting for sync crawl handler to enter"
            raise TimeoutError(msg)
        stopped = run1.stop()
        if stopped.lifecycle != "stopped":
            msg = f"expected stopped lifecycle, got {stopped.lifecycle}"
            raise RuntimeError(msg)
        run1.close()

        crawl2 = Crawl()
        first2 = crawl2.label("first")

        @crawl2.handle(first2)
        def _handle_first2(_ctx: CrawlContext[None]) -> None:
            return None

        run2 = foxhound.start_crawl(
            crawl2,
            seeds=[seed(url1, first2)],
            run_id=run_id,
            settings=pressed,
        )
        if run2.started_as != "resumed":
            msg = f"expected resumed start, got {run2.started_as}"
            raise RuntimeError(msg)
        finished = run2.finish()
        if finished.lifecycle != "finished":
            msg = f"expected finished lifecycle, got {finished.lifecycle}"
            raise RuntimeError(msg)
        run2.close()

        run3 = foxhound.start_crawl(
            crawl2,
            seeds=[seed(url1, first2)],
            run_id=run_id,
            settings=pressed,
        )
        if run3.started_as != "ended":
            msg = f"expected ended start, got {run3.started_as}"
            raise RuntimeError(msg)
        run3.close()


def main(out: Path, way: str) -> None:
    """Attaches a custom handler to `goodfetch`, runs the crawl, and writes records."""
    handler = _CapturingHandler()
    logger = logging.getLogger("goodfetch")
    logger.setLevel(logging.INFO)
    logger.propagate = False
    logger.addHandler(handler)

    if way == "sync":
        _run_sync()
    else:
        anyio.run(_run_async, backend=way)

    out.write_text(json.dumps(handler.records), "utf-8")


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])
