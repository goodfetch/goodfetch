"""Foxhound Python SDK logging and stdout silence (ADR 0078; #1505).

Verifies that a crawl run with a custom `logging` handler on `goodfetch`
delivers library records, re-emitted engine stderr, resume/ended-run logs and
pressed-harder `weakened` warnings while stdout and stderr stay empty; that
with no logging configured `goodfetch` keeps only its `NullHandler` and prints
nothing; and that the effective level of `goodfetch.engine` read at `connect()`
filters the engine's logs.
"""

from __future__ import annotations

import json
import logging
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_collie_client.host_logging import (
    CLIENT_LOGGER,
    ENGINE_LOGGER,
    RUN_LOGGER,
)
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings, FoxhoundSettings
    from goodfetch_test_support import ProvingGround, TestEnv

PROGRAMS = Path(__file__).resolve().parent.parent / "programs"
PROGRAM_DEADLINE_SECONDS = 60


@pytest.fixture
def product() -> ToolProduct:
    """The test runs Foxhound's executable."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """The Proving ground seed for this test."""
    return 1505


def _site_settings(proving_ground: ProvingGround) -> FoxhoundSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


@pytest.mark.covers("story:11-1122")
@pytest.mark.parametrize("way", ["asyncio", "trio", "sync"])
def test_crawl_delivers_library_stderr_resume_ended_weakened_empty_stdout(
    way: str,
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """Custom handler receives all records while child stdout and stderr stay empty."""
    url1 = proving_ground.url("sitemap-seed.test", "/books/1")
    url2 = proving_ground.url("sitemap-seed.test", "/books/2")
    out = test_env.folder / f"py-crawl-logged-{way}.json"

    child_env = {
        **env,
        "GF_TEST_1505_RESOLVE": json.dumps(proving_ground.resolve),
        "GF_TEST_1505_URL_1": url1,
        "GF_TEST_1505_URL_2": url2,
    }
    program = subprocess.run(
        [sys.executable, str(PROGRAMS / "foxhound_crawl_logged.py"), str(out), way],
        capture_output=True,
        cwd=test_env.folder,
        env=child_env,
        timeout=PROGRAM_DEADLINE_SECONDS,
        check=False,
    )

    assert {
        "exit": program.returncode,
        "stdout": program.stdout.decode(errors="replace"),
        "stderr": program.stderr.decode(errors="replace"),
    } == {"exit": 0, "stdout": "", "stderr": ""}

    records: list[dict[str, object]] = json.loads(out.read_text("utf-8"))

    # Library connect record on goodfetch.client at INFO.
    assert any(
        r["logger"] == CLIENT_LOGGER and r["level"] == logging.INFO for r in records
    ), records

    # Resume at INFO and ended-run at WARNING on goodfetch.client.run.
    assert any(
        r["logger"] == RUN_LOGGER
        and r["level"] == logging.INFO
        and r["run_id"] == "py-logs-crawl"
        and r["started_as"] == "resumed"
        for r in records
    ), records
    assert any(
        r["logger"] == RUN_LOGGER
        and r["level"] == logging.WARNING
        and r["run_id"] == "py-logs-crawl"
        and r["started_as"] == "ended"
        for r in records
    ), records

    # Pressed-harder weakened warnings on goodfetch.engine.controls at WARNING.
    for key in (
        "politeness.domain.concurrency",
        "site_preferences.respect_robots_txt",
    ):
        assert any(
            r["logger"] == "goodfetch.engine.controls"
            and r["level"] == logging.WARNING
            and r["source"] == "engine"
            and key in str(r["message"])
            for r in records
        ), (key, records)

    # Re-emitted Attached engine stderr on goodfetch.client at WARNING.
    assert any(
        r["logger"] == CLIENT_LOGGER
        and r["level"] == logging.WARNING
        and r["source"] == "engine stderr"
        for r in records
    ), records


@pytest.mark.covers("story:11-1122")
@pytest.mark.parametrize("way", ["asyncio", "trio", "sync"])
def test_unlogged_crawl_keeps_null_handler_and_writes_nothing(
    way: str,
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """With no logging configured, `goodfetch` keeps `NullHandler` and prints none."""
    url1 = proving_ground.url("sitemap-seed.test", "/books/1")
    out = test_env.folder / f"py-crawl-unlogged-{way}.json"

    child_env = {
        **env,
        "GF_TEST_1505_RESOLVE": json.dumps(proving_ground.resolve),
        "GF_TEST_1505_URL_1": url1,
    }
    program = subprocess.run(
        [sys.executable, str(PROGRAMS / "foxhound_crawl_unlogged.py"), str(out), way],
        capture_output=True,
        cwd=test_env.folder,
        env=child_env,
        timeout=PROGRAM_DEADLINE_SECONDS,
        check=False,
    )

    assert {
        "exit": program.returncode,
        "stdout": program.stdout.decode(errors="replace"),
        "stderr": program.stderr.decode(errors="replace"),
    } == {"exit": 0, "stdout": "", "stderr": ""}

    loggers: dict[str, object] = json.loads(out.read_text("utf-8"))
    assert loggers.pop("goodfetch") == [logging.NOTSET, ["NullHandler"], True]
    assert loggers == {name: [logging.NOTSET, [], True] for name in loggers}


@pytest.mark.covers("story:11-1122")
@pytest.mark.anyio
async def test_connect_log_level_filters_engine_logs(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The effective level of `goodfetch.engine` at `connect()` filters engine logs."""
    url = proving_ground.url("sitemap-seed.test", "/books/1")
    base = _site_settings(proving_ground)
    pressed: CrawlSettings = {"politeness": {"domain": {"concurrency": 2}}}

    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def _handle(_ctx: AsyncCrawlContext[None]) -> None:
        return None

    # 1. At ERROR, engine WARN (weakened) and INFO logs are filtered out.
    caplog.clear()
    caplog.set_level(logging.ERROR, logger=ENGINE_LOGGER)
    async with AsyncFoxhound.connect(env=env, settings=base) as foxhound:
        run = await foxhound.start_crawl(
            crawl,
            seeds=[seed(url, page)],
            run_id="py-level-error",
            settings=pressed,
        )
        await run.finish()
        await run.close()

    assert [
        r
        for r in caplog.records
        if getattr(r, "source", None) == "engine" and r.levelno < logging.ERROR
    ] == []

    # 2. At WARNING, engine WARN (weakened) arrives while INFO/DEBUG stay filtered out.
    caplog.clear()
    caplog.set_level(logging.WARNING, logger=ENGINE_LOGGER)
    async with AsyncFoxhound.connect(env=env, settings=base) as foxhound:
        run = await foxhound.start_crawl(
            crawl,
            seeds=[seed(url, page)],
            run_id="py-level-warn",
            settings=pressed,
        )
        await run.finish()
        await run.close()

    engine_records = [
        r for r in caplog.records if getattr(r, "source", None) == "engine"
    ]
    assert any(
        r.name == "goodfetch.engine.controls"
        and r.levelno == logging.WARNING
        and "politeness.domain.concurrency" in r.getMessage()
        for r in engine_records
    ), engine_records
    assert [r for r in engine_records if r.levelno < logging.WARNING] == []
