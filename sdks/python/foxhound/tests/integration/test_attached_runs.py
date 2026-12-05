"""Runs that keep handlers in the program stay attached (spec #611, issue #1498).

Proves against a real Foxhound Daemon and Attached engine (ADRs 0078, 0102, 0104):
1. A code-free crawl (`CrawlExtraction`) started with `detached=True` on a Daemon
   outlives closing its handle and its Connection.
2. Starting a code-free crawl with `detached=True` on an Attached engine fails
   `DetachUnsupportedError` (`detach_unsupported`) naming `engine: daemon`.
3. A detached start on a Daemon with a Hook in code, a handler (no extraction or
   declaration), a registered `fetch_backends` handler (chosen by `registered`),
   or a registered `sinks` handler (chosen by `settings`) fails with
   `DetachUnsupportedError` whose `fix` names the choosing key.
"""

from __future__ import annotations

import contextlib
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio.to_thread
import pytest
from collie_calls import exit_code
from goodfetch_collie_client.generated.errors import DetachUnsupportedError
from goodfetch_foxhound import AsyncFoxhound, BackendResponse, seed
from goodfetch_foxhound.generated.models import CrawlDeclaration, CrawlExtraction
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_foxhound.handlers import BackendRequest, SinkDelivery
    from goodfetch_test_support import ProvingGround, TestEnv


FAST_SETTINGS: CrawlSettings = {
    "politeness": {"domain": {"delay": timedelta(0)}},
    "site_preferences": {"respect_robots_txt": False},
}


async def _dummy_fetch(_request: BackendRequest) -> BackendResponse:
    return BackendResponse(status=200, headers={}, body=b"")


async def _dummy_sink(_delivery: SinkDelivery) -> None:
    return None


@pytest.fixture
def product() -> ToolProduct:
    """Foxhound product binary for attached-run integration tests."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """Deterministic Proving ground seed for attached-run integration tests."""
    return 1498


@pytest.mark.covers("story:11-1084")
@pytest.mark.anyio
async def test_code_free_crawl_detaches_and_attached_runs_refuse_detach_naming_key(
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """Code-free crawls detach on a Daemon; handlers, Hooks and SDK handlers refuse."""
    product_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")
    foxhound_bin = str(test_env.tools.path(ToolProduct.FOXHOUND.tool))
    extraction = CrawlExtraction.model_validate(
        {"formats": {"markdown": True}, "follow": "none"}
    )

    # 1. Attached engine refuses detached code-free crawl naming `engine: daemon`.
    async with AsyncFoxhound.connect(env=env, engine="attached") as attached:
        with pytest.raises(DetachUnsupportedError) as attached_exc:
            await attached.start_crawl(
                extraction,
                seeds=[seed(product_url, "page")],
                detached=True,
                settings=FAST_SETTINGS,
            )
        assert attached_exc.value.code == "detach_unsupported"
        assert attached_exc.value.details.get("key") == "engine"
        assert "engine: daemon" in (attached_exc.value.fix or "")

    # 2. Daemon: code-free detaches; Hooks, handlers, and SDK handlers refuse.
    daemon_client: AsyncFoxhound | None = None
    with_fetch: AsyncFoxhound | None = None
    with_sink: AsyncFoxhound | None = None
    observer: AsyncFoxhound | None = None
    daemon_attempted = False
    stop_code: int | None = None
    try:
        daemon_attempted = True
        daemon_client = await AsyncFoxhound.connect(env=env, engine="daemon")
        observer = await AsyncFoxhound.connect(env=env, engine="daemon")

        detached_id = "py-attached-runs-code-free"
        detached_run = await daemon_client.start_crawl(
            extraction,
            seeds=[seed(product_url, "page")],
            run_id=detached_id,
            detached=True,
            settings={**FAST_SETTINGS, "crawl": {"keep_alive": True}},
        )
        await detached_run.close()

        # 2a. Hook in code refuses naming `hooks`.
        with pytest.raises(DetachUnsupportedError) as hook_exc:
            await daemon_client.call(
                "crawl.start",
                {
                    "seeds": [{"url": product_url, "label": "page"}],
                    "extraction": {"formats": {"markdown": True}, "follow": "none"},
                    "hooks": [{"name": "inspect", "stage": "before_request"}],
                    "detached": True,
                },
            )
        assert hook_exc.value.details.get("key") == "hooks"
        assert "hooks" in (hook_exc.value.fix or "")

        # 2b. Handler crawl (no extraction/declaration) refuses naming `extraction`.
        with pytest.raises(DetachUnsupportedError) as handler_exc:
            await daemon_client.call(
                "crawl.start",
                {
                    "seeds": [{"url": product_url, "label": "page"}],
                    "labels": {"page": {}},
                    "detached": True,
                },
            )
        assert handler_exc.value.details.get("key") == "extraction"
        assert "extraction" in (handler_exc.value.fix or "")

        # 2c. Registered `fetch_backends` (via `registered`) refuses naming
        # `fetch.backend`.
        with_fetch = await AsyncFoxhound.connect(
            env=env,
            engine="daemon",
            fetch_backends={"own-http": _dummy_fetch},
        )
        with pytest.raises(DetachUnsupportedError) as fetch_exc:
            await with_fetch.start_crawl(
                extraction,
                seeds=[seed(product_url, "page")],
                detached=True,
                settings=FAST_SETTINGS,
            )
        assert fetch_exc.value.details.get("key") == "fetch.backend"
        assert "fetch.backend" in (fetch_exc.value.fix or "")

        # 2d. Registered `sinks` chosen by declaration settings refuses naming
        # `sinks.own-sink`.
        with_sink = await AsyncFoxhound.connect(
            env=env,
            engine="daemon",
            sinks={"own-sink": _dummy_sink},
        )
        decl_with_sink = CrawlDeclaration.model_validate(
            {
                "labels": [{"name": "page"}],
                "datasets": [{"name": "pages"}],
                "settings": {
                    "sinks": {
                        "own-sink": {"datasets": ["pages"], "mode": "append"},
                    }
                },
            }
        )
        with pytest.raises(DetachUnsupportedError) as sink_exc:
            await with_sink.start_crawl(
                decl_with_sink,
                seeds=[seed(product_url, "page")],
                detached=True,
                settings=FAST_SETTINGS,
            )
        assert sink_exc.value.details.get("key") == "sinks.own-sink"
        assert "sinks.own-sink" in (sink_exc.value.fix or "")

        # Close starter connection; detached code-free crawl finishes cleanly.
        await daemon_client.close()
        finished = cast(
            "dict[str, object]",
            await observer.call("run.finish", {"run_id": detached_id}),
        )
        assert finished["lifecycle"] == "finished"
    finally:
        for client in (with_sink, with_fetch, daemon_client, observer):
            if client is not None:
                with contextlib.suppress(Exception):
                    await client.close()
        if daemon_attempted:
            with contextlib.suppress(Exception):
                stop = test_env.start([foxhound_bin, "daemon", "stop"], env=env)
                stop_code = await exit_code(lambda: stop.wait(30))
    assert stop_code == 0
