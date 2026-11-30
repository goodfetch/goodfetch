"""Notebooks, pre-fork servers and event-loop mismatches (spec #611, issue #1506).

Proves three Foxhound host-integration guarantees against Foxhound's executable
and the Proving ground's `catalog` family (ADRs 0078, 0081; P05):

1. A real Jupyter kernel (`ipykernel`) awaits `AsyncFoxhound.start_crawl(...).finish()`
   in one cell on the kernel's own running asyncio loop, and runs the sync
   `Foxhound` in another cell inside the same running loop on its private
   thread without touching or patching the kernel's loop (`story:11-1124`).
2. An `AsyncFoxhound`, `AsyncCrawlRun` or `AsyncCrawlRunView` used from another
   event loop (`asyncio` or `trio`) or a thread with no loop fails at once with
   `event_loop_mismatch` (`ProgramError`) whose `fix` names the sync `Foxhound`,
   leaving the parent connection and Run intact; the sync `Foxhound` and its
   `CrawlRun` work from any thread, including threads running event loops
   (`story:11-1125`).
3. A forked child process that uses its parent's `AsyncFoxhound`, `Foxhound`,
   `CrawlRun` or `CrawlRunView` fails at once with `connection_forked`
   (`ProgramError`) whose `fix` says to connect in the child process, while
   connecting on its own in the child succeeds against Foxhound's executable
   and the parent's connection and Run finish cleanly (`story:11-1125`).
"""

from __future__ import annotations

import json
import os
import select
import signal
import sys
import threading
import warnings
from concurrent.futures import ThreadPoolExecutor
from datetime import timedelta
from typing import TYPE_CHECKING, Protocol, cast

import anyio
import anyio.to_thread
import pytest
from foxhound_catalog import LISTING_FIELDS
from goodfetch_collie_client.generated.errors import (
    EventLoopMismatchError,
)
from goodfetch_collie_client.generated.models import PageField
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncFoxhound,
    Crawl,
    Foxhound,
    seed,
)
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import judge_task
from goodfetch_test_support.ways import ASYNC_BACKENDS
from jupyter_client.manager import KernelManager

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping, Sequence

    from goodfetch_collie_client.generated.models import PageRead
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_foxhound import AsyncCrawlContext, CrawlContext, CrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround, TestEnv

PRODUCT_FIELDS: dict[str, PageField] = {
    "id": PageField.model_validate(
        {
            "locator": {"kind": "css", "selector": "article.product"},
            "attribute": "data-id",
        }
    ),
    "name": PageField.model_validate(
        {"locator": {"kind": "css", "selector": "article.product h1.name"}}
    ),
    "price": PageField.model_validate(
        {
            "locator": {"kind": "css", "selector": "article.product span.price"},
            "attribute": "data-price",
        }
    ),
}
"""Fields read from a `catalog/2` single-product page."""


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    """HTTP-tier settings resolving the Proving ground hosts with zero delay."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
        "politeness": {"domain": {"delay": timedelta(0), "concurrency": 2}},
    }


FORK_FIX = "connect in the child process"
"""What `connection_forked`'s fix says to do, in its own words."""

OTHER_LOOP_DEADLINE_SECONDS = 15.0
"""How long a cross-loop or cross-thread check may take before failing."""

CHILD_DEADLINE_SECONDS = 60.0
"""How long a forked child process may take before being killed."""

KERNEL_TIMEOUT_SECONDS = 90.0
"""How long a Jupyter kernel cell execution may take."""


@pytest.fixture
def product() -> ToolProduct:
    """Run Foxhound's executable."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """Deterministic Proving ground seed for notebook and pre-fork tests."""
    return 1506


def _extract_product(read: PageRead) -> JSONObject:
    return {
        "id": str(read.values.get("id") or ""),
        "name": str(read.values.get("name") or ""),
        "price": str(read.values.get("price") or ""),
    }


def _from_another_loop(backend: str, call: Callable[[], Awaitable[object]]) -> object:
    """Runs `call` in a fresh `backend` event loop on its own thread."""

    async def awaited() -> object:
        with anyio.fail_after(OTHER_LOOP_DEADLINE_SECONDS):
            return await call()

    return anyio.run(awaited, backend=backend)


def _from_plain_thread(call: Callable[[], object]) -> object:
    """Runs `call` on a plain OS thread with no event loop."""
    with ThreadPoolExecutor(max_workers=1) as pool:
        return pool.submit(call).result(timeout=OTHER_LOOP_DEADLINE_SECONDS)


async def _assert_mismatch_from_other_loops(
    call: Callable[[], Awaitable[object]],
) -> None:
    """Asserts `call` fails at once with `event_loop_mismatch` from every other loop."""
    for backend in ASYNC_BACKENDS:
        with pytest.raises(EventLoopMismatchError) as raised:
            await anyio.to_thread.run_sync(_from_another_loop, backend, call)
        err = raised.value
        assert (err.code, err.group, err.retryable) == (
            "event_loop_mismatch",
            "program",
            False,
        )
        assert "`Foxhound`" in (err.fix or ""), err.fix


def _assert_sync_method_mismatch(call: Callable[[], object]) -> None:
    """Asserts a sync-returning async-object method fails from a plain thread."""
    with pytest.raises(EventLoopMismatchError) as raised:
        _from_plain_thread(call)
    err = raised.value
    assert (err.code, err.group, err.retryable) == (
        "event_loop_mismatch",
        "program",
        False,
    )
    assert "`Foxhound`" in (err.fix or ""), err.fix


@pytest.mark.covers("story:11-1125")
@pytest.mark.anyio
async def test_async_foxhound_event_loop_mismatch_and_sync_across_threads(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Async Foxhound values fail `event_loop_mismatch`; sync works from any thread."""
    product_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")
    fast_settings = _site_settings(proving_ground)
    entered = anyio.Event()
    release = anyio.Event()

    crawl = AsyncCrawl()
    product_label = crawl.label("product")
    products = crawl.dataset("products", key=["id"])

    @crawl.handle(product_label)
    async def _handle(context: AsyncCrawlContext[None]) -> None:
        entered.set()
        await release.wait()
        read = await context.page.read(PRODUCT_FIELDS)
        await context.push(products, _extract_product(read))

    del _handle

    async with await AsyncFoxhound.connect(env=env) as foxhound:
        async with await foxhound.start_crawl(
            crawl,
            seeds=[seed(product_url, product_label)],
            settings=fast_settings,
        ) as run:
            with anyio.fail_after(15):
                await entered.wait()
            view = await foxhound.open_crawl_run(run.id)

            # Every async entry point fails at once from another asyncio or Trio loop.
            await _assert_mismatch_from_other_loops(
                lambda: foxhound.start_crawl(
                    crawl,
                    seeds=[seed(product_url, product_label)],
                    settings=fast_settings,
                )
            )
            await _assert_mismatch_from_other_loops(run.finish)
            await _assert_mismatch_from_other_loops(run.close)
            await _assert_mismatch_from_other_loops(
                lambda: foxhound.open_crawl_run(run.id)
            )
            await _assert_mismatch_from_other_loops(view.report)
            await _assert_mismatch_from_other_loops(view.close)
            await _assert_mismatch_from_other_loops(foxhound.close)

            # Sequence-opening methods also fail at once from another thread/loop.
            await anyio.to_thread.run_sync(
                _assert_sync_method_mismatch, lambda: run.records(products)
            )
            await anyio.to_thread.run_sync(_assert_sync_method_mismatch, run.outcomes)
            await anyio.to_thread.run_sync(_assert_sync_method_mismatch, run.progress)
            await anyio.to_thread.run_sync(_assert_sync_method_mismatch, view.progress)

            # The opening loop's connection, Run and view stay unharmed and finish.
            release.set()
            report = await run.finish()
            async with run.records(products) as stream:
                recs = [record.value async for record in stream]
            await view.close()

    assert report.lifecycle == "finished"
    answer = await anyio.to_thread.run_sync(
        judge_task, proving_ground, "catalog/2", recs
    )
    assert answer.outcome == "verified", answer

    # Sync `Foxhound` runs on its private thread: calls from threads running
    # asyncio and Trio event loops all succeed.
    sync_crawl = Crawl()
    sync_label = sync_crawl.label("product")
    sync_products = sync_crawl.dataset("products", key=["id"])

    @sync_crawl.handle(sync_label)
    def _handle_sync(context: CrawlContext[None]) -> None:
        read = context.page.read(PRODUCT_FIELDS)
        context.push(sync_products, _extract_product(read))

    del _handle_sync

    def _run_sync_across_loops() -> Sequence[object]:
        with Foxhound.connect(env=env) as sync_fh:

            async def start_inside_loop() -> CrawlRun:
                return sync_fh.start_crawl(
                    sync_crawl,
                    seeds=[seed(product_url, sync_label)],
                    settings=fast_settings,
                )

            sync_run = cast(
                "CrawlRun", _from_another_loop("asyncio", start_inside_loop)
            )

            async def finish_inside_trio() -> tuple[object, Sequence[object]]:
                with sync_run:
                    rep = sync_run.finish()
                    with sync_run.records(sync_products) as stream:
                        items = [r.value for r in stream]
                return rep, items

            rep, items = cast(
                "tuple[object, Sequence[object]]",
                _from_another_loop("trio", finish_inside_trio),
            )
            assert getattr(rep, "lifecycle", None) == "finished"
            return items

    sync_recs = await anyio.to_thread.run_sync(_run_sync_across_loops)
    sync_answer = await anyio.to_thread.run_sync(
        judge_task, proving_ground, "catalog/2", sync_recs
    )
    assert sync_answer.outcome == "verified", sync_answer


def _seen_fork_error(error: BaseException | None) -> list[object] | None:
    if error is None:
        return None
    if not isinstance(error, GoodfetchError):
        return [type(error).__name__, str(error)]
    return [
        type(error).__name__,
        error.code,
        error.group,
        error.retryable,
        FORK_FIX in (error.fix or "").lower(),
    ]


def _forked_report(work: Callable[[], dict[str, object]]) -> dict[str, object]:
    """Runs `work` in a forked child and returns its JSON report."""
    reading, writing = os.pipe()
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)
        pid = os.fork()
    if pid == 0:
        os.close(reading)
        try:
            report: object = work()
        except BaseException as error:
            report = {"child_failed": repr(error)}
        os.write(writing, json.dumps(report).encode("utf-8"))
        os._exit(0)
    os.close(writing)
    data = b""
    try:
        while True:
            ready, _, _ = select.select([reading], [], [], CHILD_DEADLINE_SECONDS)
            if not ready:
                os.kill(pid, signal.SIGKILL)
                msg = "forked child did not report within its deadline"
                raise TimeoutError(msg)
            chunk = os.read(reading, 65536)
            if not chunk:
                break
            data += chunk
    finally:
        os.close(reading)
        os.waitpid(pid, 0)
    return cast("dict[str, object]", json.loads(data.decode("utf-8")))


@pytest.mark.covers("story:11-1125")
@pytest.mark.parametrize("mode", ["async", "sync"])
def test_forked_child_fails_connection_forked_and_connects_on_its_own(
    mode: str,
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """A forked child fails `connection_forked` on parent values, connects its own."""
    if not hasattr(os, "fork"):
        pytest.skip("Windows has no fork: no child process inherits a Connection")

    product_url = proving_ground.start_url("catalog/2")
    fast_settings = _site_settings(proving_ground)
    child_home = test_env.folder / f"child-home-{mode}"
    child_home.mkdir(parents=True, exist_ok=True)
    child_env = {**env, "GOODFETCH_HOME": str(child_home)}
    expected_forked = [
        "ConnectionForkedError",
        "connection_forked",
        "program",
        False,
        True,
    ]

    if mode == "async":

        async def _run_async() -> tuple[dict[str, object], Sequence[object]]:
            entered = anyio.Event()
            release = anyio.Event()
            crawl = AsyncCrawl()
            product_label = crawl.label("product")
            products = crawl.dataset("products", key=["id"])

            @crawl.handle(product_label)
            async def _handle(context: AsyncCrawlContext[None]) -> None:
                entered.set()
                await release.wait()
                read = await context.page.read(PRODUCT_FIELDS)
                await context.push(products, _extract_product(read))

            del _handle

            async with await AsyncFoxhound.connect(env=env) as foxhound:
                async with await foxhound.start_crawl(
                    crawl,
                    seeds=[seed(product_url, product_label)],
                    settings=fast_settings,
                ) as run:
                    with anyio.fail_after(15):
                        await entered.wait()
                    view = await foxhound.open_crawl_run(run.id)

                    def _child_work() -> dict[str, object]:
                        async def _probe() -> dict[str, object]:
                            async def _outcome(
                                fn: Callable[[], Awaitable[object]],
                            ) -> list[object] | None:
                                try:
                                    await fn()
                                except Exception as err:
                                    return _seen_fork_error(err)
                                return None

                            def _sync_outcome(
                                fn: Callable[[], object],
                            ) -> list[object] | None:
                                try:
                                    fn()
                                except Exception as err:
                                    return _seen_fork_error(err)
                                return None

                            out: dict[str, object] = {
                                "start_crawl": await _outcome(
                                    lambda: foxhound.start_crawl(
                                        crawl,
                                        seeds=[seed(product_url, product_label)],
                                        settings=fast_settings,
                                    )
                                ),
                                "run_finish": await _outcome(run.finish),
                                "run_records": _sync_outcome(
                                    lambda: run.records(products)
                                ),
                                "run_close": await _outcome(run.close),
                                "open_crawl_run": await _outcome(
                                    lambda: foxhound.open_crawl_run(run.id)
                                ),
                                "view_close": await _outcome(view.close),
                                "close": await _outcome(foxhound.close),
                            }

                            # Child connects on its own and completes a crawl cleanly.
                            own_crawl = AsyncCrawl()
                            own_label = own_crawl.label("product")
                            own_products = own_crawl.dataset("products", key=["id"])

                            @own_crawl.handle(own_label)
                            async def _own_handle(
                                ctx: AsyncCrawlContext[None],
                            ) -> None:
                                r = await ctx.page.read(PRODUCT_FIELDS)
                                await ctx.push(own_products, _extract_product(r))

                            del _own_handle

                            async with await AsyncFoxhound.connect(
                                env=child_env
                            ) as own:
                                async with await own.start_crawl(
                                    own_crawl,
                                    seeds=[seed(product_url, own_label)],
                                    settings=fast_settings,
                                ) as own_run:
                                    own_report = await own_run.finish()
                                    async with own_run.records(own_products) as stream:
                                        own_recs = [rec.value async for rec in stream]
                            out["own_lifecycle"] = own_report.lifecycle
                            out["own_records"] = own_recs
                            return out

                        return anyio.run(_probe, backend="asyncio")

                    seen = await anyio.to_thread.run_sync(_forked_report, _child_work)
                    release.set()
                    parent_report = await run.finish()
                    async with run.records(products) as stream:
                        parent_recs = [rec.value async for rec in stream]
                    await view.close()
            assert parent_report.lifecycle == "finished"
            return seen, parent_recs

        seen, parent_recs = anyio.run(_run_async, backend="asyncio")
    else:
        entered_t = threading.Event()
        release_t = threading.Event()
        sync_crawl = Crawl()
        sync_label = sync_crawl.label("product")
        sync_products = sync_crawl.dataset("products", key=["id"])

        @sync_crawl.handle(sync_label)
        def _handle_sync(context: CrawlContext[None]) -> None:
            entered_t.set()
            release_t.wait(timeout=30.0)
            read = context.page.read(PRODUCT_FIELDS)
            context.push(sync_products, _extract_product(read))

        del _handle_sync

        with Foxhound.connect(env=env) as sync_fh:
            with sync_fh.start_crawl(
                sync_crawl,
                seeds=[seed(product_url, sync_label)],
                settings=fast_settings,
            ) as sync_run:
                assert entered_t.wait(timeout=15.0)
                sync_view = sync_fh.open_crawl_run(sync_run.id)

                def _child_sync() -> dict[str, object]:
                    def _outcome(fn: Callable[[], object]) -> list[object] | None:
                        try:
                            fn()
                        except Exception as err:
                            return _seen_fork_error(err)
                        return None

                    out: dict[str, object] = {
                        "start_crawl": _outcome(
                            lambda: sync_fh.start_crawl(
                                sync_crawl,
                                seeds=[seed(product_url, sync_label)],
                                settings=fast_settings,
                            )
                        ),
                        "run_finish": _outcome(sync_run.finish),
                        "run_records": _outcome(
                            lambda: sync_run.records(sync_products)
                        ),
                        "run_close": _outcome(sync_run.close),
                        "open_crawl_run": _outcome(
                            lambda: sync_fh.open_crawl_run(sync_run.id)
                        ),
                        "view_close": _outcome(sync_view.close),
                        "close": _outcome(sync_fh.close),
                    }

                    own_crawl = Crawl()
                    own_label = own_crawl.label("product")
                    own_products = own_crawl.dataset("products", key=["id"])

                    @own_crawl.handle(own_label)
                    def _own_handle(ctx: CrawlContext[None]) -> None:
                        r = ctx.page.read(PRODUCT_FIELDS)
                        ctx.push(own_products, _extract_product(r))

                    del _own_handle

                    with Foxhound.connect(env=child_env) as own:
                        with own.start_crawl(
                            own_crawl,
                            seeds=[seed(product_url, own_label)],
                            settings=fast_settings,
                        ) as own_run:
                            own_report = own_run.finish()
                            with own_run.records(own_products) as stream:
                                own_recs = [rec.value for rec in stream]
                    out["own_lifecycle"] = own_report.lifecycle
                    out["own_records"] = own_recs
                    return out

                seen = _forked_report(_child_sync)
                release_t.set()
                parent_report = sync_run.finish()
                with sync_run.records(sync_products) as stream:
                    parent_recs = [rec.value for rec in stream]
                sync_view.close()
        assert parent_report.lifecycle == "finished"

    for key in (
        "start_crawl",
        "run_finish",
        "run_records",
        "run_close",
        "open_crawl_run",
        "view_close",
        "close",
    ):
        assert seen.get(key) == expected_forked, f"{key}: {seen}"
    assert seen.get("own_lifecycle") == "finished", seen
    child_answer = judge_task(
        proving_ground, "catalog/2", cast("list[object]", seen["own_records"])
    )
    assert child_answer.outcome == "verified", child_answer
    parent_answer = judge_task(proving_ground, "catalog/2", parent_recs)
    assert parent_answer.outcome == "verified", parent_answer


class _KernelClient(Protocol):
    """Minimal subset of `jupyter_client.BlockingKernelClient` used by cell tests."""

    def execute(self, code: str, *, store_history: bool = False) -> str: ...
    def get_shell_msg(self, *, timeout: float = ...) -> dict[str, object]: ...
    def get_iopub_msg(self, *, timeout: float = ...) -> dict[str, object]: ...


def _execute_cell(
    client: _KernelClient, code: str, timeout: float = KERNEL_TIMEOUT_SECONDS
) -> dict[str, object]:
    """Executes one cell on a Jupyter kernel client and asserts `status == 'ok'`."""
    msg_id = client.execute(code, store_history=False)
    errors: list[str] = []
    stdout_chunks: list[str] = []
    while True:
        msg = client.get_iopub_msg(timeout=timeout)
        parent = cast("dict[str, object]", msg.get("parent_header") or {})
        if parent.get("msg_id") != msg_id:
            continue
        msg_type = msg.get("msg_type")
        content = cast("dict[str, object]", msg.get("content") or {})
        if msg_type == "stream" and content.get("name") == "stdout":
            stdout_chunks.append(str(content.get("text") or ""))
        elif msg_type == "error":
            tb = cast("list[str]", content.get("traceback") or [])
            errors.append(
                f"{content.get('ename')}: {content.get('evalue')}\n" + "\n".join(tb)
            )
        elif msg_type == "status" and content.get("execution_state") == "idle":
            break
    reply = client.get_shell_msg(timeout=timeout)
    reply_content = cast("dict[str, object]", reply.get("content") or {})
    assert reply_content.get("status") == "ok", (
        f"Jupyter cell failed: {errors or reply_content}"
    )
    return {"stdout": "".join(stdout_chunks), "reply": reply_content}


@pytest.mark.covers("story:11-1124")
def test_jupyter_kernel_awaits_async_foxhound_and_runs_sync_foxhound_in_cells(
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """A Jupyter kernel awaits AsyncFoxhound in one cell, runs sync in another."""
    listing_url = proving_ground.start_url("catalog/1")
    product_url = proving_ground.start_url("catalog/2")
    resolve_map = {host: [addr] for host, addr in proving_ground.resolve.items()}
    listing_fields_json = {
        name: field.model_dump(mode="json", exclude_none=True)
        for name, field in LISTING_FIELDS.items()
    }
    product_fields_json = {
        name: field.model_dump(mode="json", exclude_none=True)
        for name, field in PRODUCT_FIELDS.items()
    }
    async_out = test_env.folder / "cell-async.json"
    sync_out = test_env.folder / "cell-sync.json"

    jupyter_dir = test_env.folder / "jupyter"
    ipython_dir = test_env.folder / "ipython"
    jupyter_dir.mkdir(parents=True, exist_ok=True)
    ipython_dir.mkdir(parents=True, exist_ok=True)

    kernel_env = {
        **env,
        "JUPYTER_RUNTIME_DIR": str(jupyter_dir / "runtime"),
        "JUPYTER_DATA_DIR": str(jupyter_dir / "data"),
        "JUPYTER_CONFIG_DIR": str(jupyter_dir / "config"),
        "IPYTHONDIR": str(ipython_dir),
    }

    km = KernelManager(kernel_name="python3")
    # Force the kernel to run in the workspace's exact Python interpreter.
    assert km.kernel_spec is not None
    km.kernel_spec.argv = [
        sys.executable,
        "-m",
        "ipykernel_launcher",
        "-f",
        "{connection_file}",
    ]
    km.start_kernel(env=kernel_env)
    kc = km.client()
    kc.start_channels()
    try:
        kc.wait_for_ready(timeout=KERNEL_TIMEOUT_SECONDS)

        # Cell 1: top-level `await` on the Jupyter kernel's own running event loop.
        cell_async = f"""
import asyncio
import json
from datetime import timedelta
from pathlib import Path
from goodfetch_collie_client.generated.models import PageField
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed

loop_before = asyncio.get_running_loop()
env_map = {json.dumps(dict(env))}
resolve_map = {json.dumps(resolve_map)}
listing_fields = {{
    k: PageField.model_validate(v)
    for k, v in {json.dumps(listing_fields_json)}.items()
}}

crawl = AsyncCrawl()
listing = crawl.label("listing")
products = crawl.dataset("products", key=["id"])

@crawl.handle(listing)
async def handle_listing(ctx):
    read = await ctx.page.read(listing_fields)
    rows = zip(
        read.values["ids"],
        read.values["names"],
        read.values["prices"],
        strict=True,
    )
    for id_, name, price in rows:
        record = {{"id": str(id_), "name": str(name), "price": str(price)}}
        await ctx.push(products, record)
    nxt = read.values.get("next")
    if isinstance(nxt, str):
        await ctx.enqueue(nxt, listing)

settings = {{
    "fetch": {{"tier": "http"}},
    "network": {{"resolve": resolve_map}},
    "egress": {{"private_ranges": list(resolve_map)}},
    "politeness": {{"domain": {{"delay": timedelta(0), "concurrency": 2}}}},
}}
async with await AsyncFoxhound.connect(env=env_map) as foxhound:
    async with await foxhound.start_crawl(
        crawl,
        seeds=[seed({json.dumps(listing_url)}, listing)],
        settings=settings,
    ) as run:
        report = await run.finish()
        async with run.records(products) as stream:
            recs = [record.value async for record in stream]

loop_after = asyncio.get_running_loop()
Path({json.dumps(str(async_out))}).write_text(
    json.dumps({{
        "lifecycle": report.lifecycle,
        "same_loop": loop_before is loop_after,
        "records": recs,
    }}),
    encoding="utf-8",
)
"""
        _execute_cell(kc, cell_async)

        # Cell 2: sync `Foxhound` inside the SAME running Jupyter event loop.
        cell_sync = f"""
import asyncio
import json
from datetime import timedelta
from pathlib import Path
from goodfetch_collie_client.generated.models import PageField
from goodfetch_foxhound import Crawl, Foxhound, seed

loop_during_sync = asyncio.get_running_loop()
assert loop_during_sync.is_running()
env_map = {json.dumps(dict(env))}
resolve_map = {json.dumps(resolve_map)}
product_fields = {{
    k: PageField.model_validate(v)
    for k, v in {json.dumps(product_fields_json)}.items()
}}

sync_crawl = Crawl()
product = sync_crawl.label("product")
sync_products = sync_crawl.dataset("products", key=["id"])

@sync_crawl.handle(product)
def handle_product(ctx):
    read = ctx.page.read(product_fields)
    ctx.push(sync_products, {{
        "id": str(read.values.get("id") or ""),
        "name": str(read.values.get("name") or ""),
        "price": str(read.values.get("price") or ""),
    }})

settings = {{
    "fetch": {{"tier": "http"}},
    "network": {{"resolve": resolve_map}},
    "egress": {{"private_ranges": list(resolve_map)}},
    "politeness": {{"domain": {{"delay": timedelta(0), "concurrency": 2}}}},
}}
with Foxhound.connect(env=env_map) as foxhound:
    with foxhound.start_crawl(
        sync_crawl,
        seeds=[seed({json.dumps(product_url)}, product)],
        settings=settings,
    ) as run:
        report = run.finish()
        with run.records(sync_products) as stream:
            recs = [record.value for record in stream]

Path({json.dumps(str(sync_out))}).write_text(
    json.dumps({{
        "lifecycle": report.lifecycle,
        "same_loop": asyncio.get_running_loop() is loop_during_sync,
        "records": recs,
    }}),
    encoding="utf-8",
)
"""
        _execute_cell(kc, cell_sync)
    finally:
        kc.stop_channels()
        km.shutdown_kernel(now=False)

    async_data = cast("dict[str, object]", json.loads(async_out.read_text("utf-8")))
    sync_data = cast("dict[str, object]", json.loads(sync_out.read_text("utf-8")))

    assert async_data["lifecycle"] == "finished"
    assert async_data["same_loop"] is True
    async_recs = cast("list[object]", async_data["records"])
    assert len(async_recs) == 100
    assert judge_task(proving_ground, "catalog/1", async_recs).outcome == "verified"

    assert sync_data["lifecycle"] == "finished"
    assert sync_data["same_loop"] is True
    sync_recs = cast("list[object]", sync_data["records"])
    assert len(sync_recs) == 1
    assert judge_task(proving_ground, "catalog/2", sync_recs).outcome == "verified"
