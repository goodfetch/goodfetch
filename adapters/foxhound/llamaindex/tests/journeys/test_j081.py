"""J-081 on the `adapter-llamaindex` surface (ADRs 0070 and 0095; issue 1523).

"Load a Dataset lazily into LlamaIndex": runs a live crawl with `keep_alive`,
reads lazily through real `FoxhoundReader(BaseReader)` (in the isolated
`adapters/foxhound/llamaindex` uv environment) breaking after 2 `Document`s
(`follow=False`) plus Scripted-engine `$/cancel` proof, reads all committed
exact match against the oracle and all 6 provenance keys, and follows a live
Run (`follow=True`) deterministically with zero real sleeps.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

HOST = "shop.test"
RUN_ID = "j081-llamaindex"
PACKAGE_DIR = Path(__file__).resolve().parents[2]
RUNNER_PATH = PACKAGE_DIR / "tests" / "_runner.py"


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    ip = proving_ground.resolve[HOST]
    return {
        "crawl": {"keep_alive": True},
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: [ip]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
    }


def _invoke_runner(
    command: str,
    payload: dict[str, Any],
    run_env: Mapping[str, str],
) -> dict[str, Any]:
    env_python = (
        PACKAGE_DIR
        / ".venv"
        / ("Scripts" if sys.platform == "win32" else "bin")
        / ("python.exe" if sys.platform == "win32" else "python")
    )
    cmd = (
        [str(env_python), str(RUNNER_PATH), command]
        if env_python.is_file()
        else [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--directory",
            str(PACKAGE_DIR),
            "python",
            str(RUNNER_PATH),
            command,
        ]
    )
    env = {
        **dict(run_env),
        "PATH": os.environ.get("PATH", ""),
    }
    env.pop("VIRTUAL_ENV", None)
    completed = subprocess.run(
        cmd,
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=90,
        env=env,
        check=False,
    )
    assert completed.returncode == 0, (
        f"llamaindex runner `{command}` failed (exit {completed.returncode}):\n"
        f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
    )
    lines = [line for line in completed.stdout.splitlines() if line.strip()]
    assert lines, f"llamaindex runner `{command}` returned empty stdout"
    result: dict[str, Any] = json.loads(lines[-1])
    assert result["ok"] is True
    return result


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@journey("J-081", "adapter-llamaindex")
async def test_j081(run: JourneyRun) -> None:
    """J-081: Load a Dataset lazily into LlamaIndex via `FoxhoundReader`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-081 requires a Proving ground"

    urls = [proving_ground.url(HOST, f"/{n}") for n in range(1, 5)]

    crawl = AsyncCrawl()
    item_label = crawl.label("item")
    catalog_ds = crawl.dataset("catalog")

    @crawl.handle(item_label)
    async def handle_item(context: AsyncCrawlContext[None]) -> None:
        slug = context.request.url.rsplit("/", 1)[-1]
        item: dict[str, Any] = {"body": f"Catalog page {slug}", "slug": slug}
        await context.push(catalog_ds, item)

    foxhound = await AsyncFoxhound.connect(env=run.env)
    crawl_run: Any = None
    lazy_numbers: list[int] = []
    lazy_script_ok = False
    full_docs: list[dict[str, Any]] = []
    followed_numbers: list[int] = []

    try:

        async def step_start_crawl() -> None:
            nonlocal crawl_run
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=[
                    seed(urls[0], item_label),
                    seed(urls[1], item_label),
                    seed(urls[2], item_label),
                ],
                settings=_site_settings(proving_ground),
            )
            async with crawl_run.records(catalog_ds) as stream:
                async for rec in stream:
                    if rec.number >= 3:
                        break

        await run.step(
            "Start a Foxhound crawl over the Proving ground's catalog pages, "
            "committing multiple Records into the `catalog` Dataset",
            step_start_crawl,
        )

        async def step_lazy_two() -> None:
            nonlocal lazy_script_ok
            outcome = await anyio.to_thread.run_sync(
                _invoke_runner,
                "j081-lazy-two",
                {"run_id": RUN_ID},
                run.env,
            )
            lazy_numbers.extend(cast("list[int]", outcome["lazy_numbers"]))
            lazy_script_ok = bool(outcome["lazy_script_ok"])

        await run.step(
            "Consume two Documents lazily from `FoxhoundDatasetLoader` "
            "(TypeScript and Python) and `FoxhoundReader` (Python) with "
            "`follow = false` and verify that the underlying stream stops after "
            "two Documents without reading the rest",
            step_lazy_two,
        )

        async def step_full_read() -> None:
            outcome = await anyio.to_thread.run_sync(
                _invoke_runner,
                "j081-full-read",
                {"run_id": RUN_ID},
                run.env,
            )
            full_docs.extend(cast("list[dict[str, Any]]", outcome["docs"]))

        await run.step(
            "Read the full `catalog` Dataset through each loader with "
            "`contentField` and `metadataFields` set, verifying every Document "
            "carries `run_id`, `dataset`, `number`, `url`, `request_id`, "
            "`committed_at`, and the requested metadata fields, matching the oracle",
            step_full_read,
        )

        async def step_follow_live() -> None:
            async def run_follower() -> None:
                outcome = await anyio.to_thread.run_sync(
                    _invoke_runner,
                    "j081-follow",
                    {"run_id": RUN_ID, "stop_at": 4},
                    run.env,
                )
                followed_numbers.extend(cast("list[int]", outcome["followed_numbers"]))

            async def push_and_finish() -> None:
                await crawl_run.add_seed(seed(urls[3], item_label))
                async with crawl_run.records(catalog_ds) as stream:
                    async for rec in stream:
                        if rec.number >= 4:
                            break
                report = await crawl_run.finish()
                assert report.lifecycle == Lifecycle.finished

            async with anyio.create_task_group() as tg:
                tg.start_soon(run_follower)
                tg.start_soon(push_and_finish)

        await run.step(
            "Start a live crawl with `crawl.keep_alive`, open a concurrent reader "
            "with `follow = true` while the crawl is still live (proving no writer "
            "lock is taken), commit additional Records, finish the Run, and verify "
            "the reader yields the newly committed Records and ends with the Run",
            step_follow_live,
        )

        async def expect_lazy_cancellation() -> None:
            assert lazy_numbers == [1, 2]
            assert lazy_script_ok is True

        await run.check(
            "Consuming two Documents from each loader reads only two Records from "
            "the stream and closes it cleanly",
            expect_lazy_cancellation,
        )

        async def expect_provenance_match() -> None:
            assert len(full_docs) == 3
            for idx, doc in enumerate(full_docs, start=1):
                meta = cast("dict[str, Any]", doc["metadata"])
                assert doc["text"] == f"Catalog page {meta['slug']}"
                assert meta["run_id"] == RUN_ID
                assert meta["dataset"] == "catalog"
                assert meta["number"] == idx
                assert str(meta["url"]).startswith(f"http://{HOST}:")
                assert isinstance(meta["request_id"], str) and meta["request_id"]
                assert isinstance(meta["committed_at"], str) and meta["committed_at"]
                assert doc["id"] == f"{RUN_ID}:catalog:{idx}"

        await run.check(
            "Every loaded Document carries the requested `pageContent`/`text` and "
            "metadata (`run_id`, `dataset`, `number`, `url`, `request_id`, "
            "`committed_at`, plus requested `metadataFields`)",
            expect_provenance_match,
        )

        async def expect_live_follow() -> None:
            assert followed_numbers == [1, 2, 3, 4]

        await run.check(
            "With `follow = true`, each loader reads concurrently without a writer "
            "lock, yields Records committed while the Run is live, and terminates "
            "cleanly when the Run ends",
            expect_live_follow,
        )
    finally:
        if crawl_run is not None:
            await crawl_run.close()
        await foxhound.close()
