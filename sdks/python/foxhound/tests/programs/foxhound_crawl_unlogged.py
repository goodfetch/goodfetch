"""Child process running a Foxhound crawl with no logging configured (#1505).

Configures no logging handler or level, runs a pressed-harder crawl and an
ended-run restart under `asyncio`, `trio` or `sync`, and writes the state of
every `goodfetch*` logger to the JSON path passed as the first argument. Writes
nothing to stdout or stderr itself.
"""

from __future__ import annotations

import json
import logging
import os
import sys
import warnings
from pathlib import Path
from typing import TYPE_CHECKING

import anyio
from goodfetch_collie_client.markers import ExperimentalWarning

warnings.filterwarnings("ignore", category=ExperimentalWarning)

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext, CrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings, FoxhoundSettings


def _clean_env() -> dict[str, str]:
    return {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("GF_TEST_1505_")
    }


def _site_settings() -> tuple[FoxhoundSettings, CrawlSettings, str]:
    raw = json.loads(os.environ["GF_TEST_1505_RESOLVE"])
    resolve = {str(host): [str(addr)] for host, addr in raw.items()}
    base: FoxhoundSettings = {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }
    pressed: CrawlSettings = {
        "politeness": {"domain": {"concurrency": 2}},
        "site_preferences": {"respect_robots_txt": False},
    }
    return base, pressed, os.environ["GF_TEST_1505_URL_1"]


async def _run_async() -> None:
    from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed

    env = _clean_env()
    base, pressed, url1 = _site_settings()
    run_id = "py-unlogged-crawl"

    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def _handle(_ctx: AsyncCrawlContext[None]) -> None:
        return None

    async with AsyncFoxhound.connect(env=env, settings=base) as foxhound:
        run1 = await foxhound.start_crawl(
            crawl,
            seeds=[seed(url1, page)],
            run_id=run_id,
            settings=pressed,
        )
        await run1.finish()
        await run1.close()

        run2 = await foxhound.start_crawl(
            crawl,
            seeds=[seed(url1, page)],
            run_id=run_id,
            settings=pressed,
        )
        await run2.close()


def _run_sync() -> None:
    from goodfetch_foxhound import Crawl, Foxhound, seed

    env = _clean_env()
    base, pressed, url1 = _site_settings()
    run_id = "py-unlogged-crawl"

    crawl = Crawl()
    page = crawl.label("page")

    @crawl.handle(page)
    def _handle(_ctx: CrawlContext[None]) -> None:
        return None

    with Foxhound.connect(env=env, settings=base) as foxhound:
        run1 = foxhound.start_crawl(
            crawl,
            seeds=[seed(url1, page)],
            run_id=run_id,
            settings=pressed,
        )
        run1.finish()
        run1.close()

        run2 = foxhound.start_crawl(
            crawl,
            seeds=[seed(url1, page)],
            run_id=run_id,
            settings=pressed,
        )
        run2.close()


def _goodfetch_loggers() -> dict[str, object]:
    return {
        name: [
            logger.level,
            [type(handler).__name__ for handler in logger.handlers],
            logger.propagate,
        ]
        for name, logger in sorted(logging.root.manager.loggerDict.items())
        if isinstance(logger, logging.Logger)
        and (name == "goodfetch" or name.startswith("goodfetch."))
    }


def main(out: Path, way: str) -> None:
    """Runs the unlogged crawl `way` and writes the `goodfetch*` logger states."""
    if way == "sync":
        _run_sync()
    else:
        anyio.run(_run_async, backend=way)
    out.write_text(json.dumps(_goodfetch_loggers()), "utf-8")


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2])
