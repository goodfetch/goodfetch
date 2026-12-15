"""SDK handlers Client conformance tests (ADRs 0033, 0081, 0102, 0104; #3401).

Played three ways (asyncio, Trio and sync `Collie`), attached and as a Daemon,
against the Scripted engine. TypeScript's `sdk-handlers-conformance.test.ts`
is its twin.
"""

from __future__ import annotations

import threading
from dataclasses import dataclass
from typing import TYPE_CHECKING

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    DetachUnsupportedError,
    ExtractContentParams,
    ExtractContentResult,
    GoodfetchError,
    NotificationSendParams,
    PlanReplayTarget,
    ProxyAcquireParams,
    ProxyAcquireResult,
    SettingInvalidError,
    ValueInvalidError,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie import EngineChoice

COVERS = pytest.mark.covers("story:11-57", "story:11-131")


@dataclass(frozen=True, slots=True)
class Played:
    """What the case's calls answered."""

    refused_connect: GoodfetchError
    detached_err: GoodfetchError
    resume_err: GoodfetchError
    handled_urls: list[str]
    delivered: list[str]
    handler_threads: list[int]
    caller_thread: int


async def _play(
    way: Way,
    refused_env: Mapping[str, str],
    main_env: Mapping[str, str],
    *,
    engine: EngineChoice = "auto",
) -> Played:
    caller_thread = threading.get_ident()
    handled_urls: list[str] = []
    delivered: list[str] = []
    handler_threads: list[int] = []
    prefix = "handled:"

    def sync_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return ExtractContentResult(
            title="", text=params.html, markdown="", metadata={}
        )

    async def async_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return sync_dummy(params)

    refused_connect = await failure(
        open_collie(
            way,
            refused_env,
            engine=engine,
            async_extractors={"alpha": async_dummy, "beta": async_dummy},
            sync_extractors={"alpha": sync_dummy, "beta": sync_dummy},
        )
    )

    def sync_extractor(params: ExtractContentParams) -> ExtractContentResult:
        handler_threads.append(threading.get_ident())
        handled_urls.append(params.url)
        if "gf-err" in params.url:
            raise ValueInvalidError("bad html", details={"value": "html"})
        return ExtractContentResult(
            title="SDK",
            text=f"{prefix}{params.html}",
            markdown=f"# {params.html}",
            metadata={"source": "sdk"},
        )

    async def async_extractor(params: ExtractContentParams) -> ExtractContentResult:
        return sync_extractor(params)

    def sync_proxy(params: ProxyAcquireParams) -> ProxyAcquireResult:
        assert params.session_id == "sess-1"
        assert params.domain == "example.test"
        return ProxyAcquireResult(
            server="http://proxy.test:8080",
            username="u1",
            password="p1",
        )

    async def async_proxy(params: ProxyAcquireParams) -> ProxyAcquireResult:
        return sync_proxy(params)

    def sync_notification(params: NotificationSendParams) -> None:
        delivered.append(f"{params.event_id}:{params.text}")

    async def async_notification(params: NotificationSendParams) -> None:
        sync_notification(params)

    collie = await open_collie(
        way,
        main_env,
        engine=engine,
        async_extractors={"custom": async_extractor},
        sync_extractors={"custom": sync_extractor},
        async_proxy_providers={"corp": async_proxy},
        sync_proxy_providers={"corp": sync_proxy},
        async_notification_channels={"ops": async_notification},
        sync_notification_channels={"ops": sync_notification},
    )
    detached_err = await failure(collie.start_recipe("demo", detached=True))
    resume_err = await failure(collie.start(run_id="resume-missing-handler"))
    run = await collie.start()
    await collie.explain_settings()
    await run.finish()
    await collie.close()
    return Played(
        refused_connect=refused_connect,
        detached_err=detached_err,
        resume_err=resume_err,
        handled_urls=handled_urls,
        delivered=delivered,
        handler_threads=handler_threads,
        caller_thread=caller_thread,
    )


def _check_played(
    way: Way,
    client_case: ClientCaseRecord,
    answered: Played,
    caplog: pytest.LogCaptureFixture,
) -> None:
    with client_case.check(
        "connect() refuses ambiguous SDK handlers with setting_invalid "
        "naming content.extractor"
    ):
        assert isinstance(answered.refused_connect, SettingInvalidError)
        assert answered.refused_connect.code == "setting_invalid"
        assert answered.refused_connect.details.get("key") == "content.extractor"
    with client_case.check(
        "detached start on a Run using a registered SDK handler fails with "
        "detach_unsupported naming content.extractor"
    ):
        assert isinstance(answered.detached_err, DetachUnsupportedError)
        assert answered.detached_err.code == "detach_unsupported"
        assert answered.detached_err.details.get("key") == "content.extractor"
        assert answered.detached_err.fix is not None
        assert "content.extractor" in answered.detached_err.fix
    with client_case.check(
        "resuming a Run whose SDK handler is no longer registered fails with "
        "setting_invalid before work"
    ):
        assert isinstance(answered.resume_err, SettingInvalidError)
        assert answered.resume_err.code == "setting_invalid"
    with client_case.check(
        "handlers run where the program runs across kinds and preserve GoodfetchError"
    ):
        assert answered.handled_urls == [
            "https://example.test/ok",
            "https://example.test/gf-err",
        ]
        assert answered.delivered == ["evt-1:Run failed"]
        assert answered.handler_threads
        if way is Way.SYNC:
            assert all(
                tid != answered.caller_thread for tid in answered.handler_threads
            )
        else:
            assert all(
                tid == answered.caller_thread for tid in answered.handler_threads
            )
        assert engine_warnings(caplog) == []


@COVERS
@pytest.mark.client_case(
    id="sdk-handlers-registration-dispatch-and-detach", mode="attached"
)
@three_ways
async def test_sdk_handlers_conformance_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Plays SDK handler registration, detach refusal and dispatch attached."""
    refused_env = scripted_engine_env(
        test_env,
        product,
        "sdk-python/run/sdk-handlers-hello-refused.json",
        test_env.folder / "refused",
    )
    main_env = scripted_engine_env(
        test_env,
        product,
        "sdk-python/run/sdk-handlers.json",
        test_env.folder / "main",
    )
    answered = await _play(way, refused_env, main_env)
    _check_played(way, client_case, answered, caplog)


@COVERS
@pytest.mark.client_case(
    id="sdk-handlers-registration-dispatch-and-detach", mode="daemon"
)
@three_ways
async def test_sdk_handlers_conformance_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Plays SDK handler registration, detach refusal and dispatch on a Daemon."""
    caller_thread = threading.get_ident()
    handled_urls: list[str] = []
    delivered: list[str] = []
    handler_threads: list[int] = []

    def sync_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return ExtractContentResult(
            title="", text=params.html, markdown="", metadata={}
        )

    async def async_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return sync_dummy(params)

    refused_daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/sdk-handlers-hello-refused-from-a-daemon.json",
        "socket",
    )
    refused_connect = await failure(
        open_collie(
            way,
            test_env.env,
            engine="daemon",
            async_extractors={"alpha": async_dummy, "beta": async_dummy},
            sync_extractors={"alpha": sync_dummy, "beta": sync_dummy},
        )
    )
    assert await exit_code(refused_daemon.wait) == 0

    def sync_extractor(params: ExtractContentParams) -> ExtractContentResult:
        handler_threads.append(threading.get_ident())
        handled_urls.append(params.url)
        if "gf-err" in params.url:
            raise ValueInvalidError("bad html", details={"value": "html"})
        return ExtractContentResult(
            title="SDK",
            text=f"handled:{params.html}",
            markdown=f"# {params.html}",
            metadata={"source": "sdk"},
        )

    async def async_extractor(params: ExtractContentParams) -> ExtractContentResult:
        return sync_extractor(params)

    def sync_proxy(params: ProxyAcquireParams) -> ProxyAcquireResult:
        assert params.session_id == "sess-1"
        assert params.domain == "example.test"
        return ProxyAcquireResult(
            server="http://proxy.test:8080",
            username="u1",
            password="p1",
        )

    async def async_proxy(params: ProxyAcquireParams) -> ProxyAcquireResult:
        return sync_proxy(params)

    def sync_notification(params: NotificationSendParams) -> None:
        delivered.append(f"{params.event_id}:{params.text}")

    async def async_notification(params: NotificationSendParams) -> None:
        sync_notification(params)

    main_daemon = start_scripted_daemon(
        test_env, "sdk-python/run/sdk-handlers-from-a-daemon.json", "socket"
    )
    collie = await open_collie(
        way,
        test_env.env,
        engine="daemon",
        async_extractors={"custom": async_extractor},
        sync_extractors={"custom": sync_extractor},
        async_proxy_providers={"corp": async_proxy},
        sync_proxy_providers={"corp": sync_proxy},
        async_notification_channels={"ops": async_notification},
        sync_notification_channels={"ops": sync_notification},
    )
    detached_err = await failure(collie.start_recipe("demo", detached=True))
    resume_err = await failure(collie.start(run_id="resume-missing-handler"))
    run = await collie.start()
    await collie.explain_settings()
    await run.finish()
    await collie.close()
    assert await exit_code(main_daemon.wait) == 0

    answered = Played(
        refused_connect=refused_connect,
        detached_err=detached_err,
        resume_err=resume_err,
        handled_urls=handled_urls,
        delivered=delivered,
        handler_threads=handler_threads,
        caller_thread=caller_thread,
    )
    _check_played(way, client_case, answered, caplog)


@pytest.mark.covers("story:11-131")
@three_ways
async def test_detached_refused_on_attached_engine(
    way: Way, env: Mapping[str, str]
) -> None:
    """`detached` on an Attached engine raises `detach_unsupported` naming daemon."""
    collie = await open_collie(way, env, engine="attached")
    replay = PlanReplayTarget(plan="plans/checkout.json")
    detached_recipe = await failure(collie.start_recipe("shop-prices", detached=True))
    detached_catalog = await failure(collie.start_catalog_run(replay, detached=True))
    await collie.close()
    for err in (detached_recipe, detached_catalog):
        assert isinstance(err, DetachUnsupportedError)
        assert err.code == "detach_unsupported"
        assert err.details.get("key") == "engine"
        assert err.fix is not None
        assert "engine: daemon" in err.fix


@pytest.mark.covers("story:11-131")
@pytest.mark.parametrize("with_daemon", [True])
@three_ways
async def test_detached_refused_on_daemon_with_registered_sdk_handler(
    way: Way, env: Mapping[str, str]
) -> None:
    """`detached` on a Daemon Run using a registered SDK handler names its key."""

    def sync_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return ExtractContentResult(
            title="", text=params.html, markdown="", metadata={}
        )

    async def async_dummy(params: ExtractContentParams) -> ExtractContentResult:
        return sync_dummy(params)

    with_handler = await open_collie(
        way,
        env,
        engine="daemon",
        async_extractors={"custom": async_dummy},
        sync_extractors={"custom": sync_dummy},
    )
    detached_with_handler = await failure(
        with_handler.start_recipe("shop-prices", detached=True)
    )
    detached_overridden = await failure(
        with_handler.start_recipe(
            "shop-prices",
            detached=True,
            settings={"content": {"extractor": "dom_smoothie"}},
        )
    )
    await with_handler.close()
    assert isinstance(detached_with_handler, DetachUnsupportedError)
    assert detached_with_handler.code == "detach_unsupported"
    assert detached_with_handler.details.get("key") == "content.extractor"
    assert detached_with_handler.fix is not None
    assert "content.extractor" in detached_with_handler.fix
    assert detached_overridden.code == "run_target_unbuilt"


@pytest.mark.covers("story:8-91")
@three_ways
async def test_registered_proxy_provider_becomes_proxy_provider_with_registered_origin(
    way: Way, env: Mapping[str, str]
) -> None:
    """`proxy_providers` on `connect()` sets `proxy.provider` (`registered`)."""

    def sync_proxy(_params: ProxyAcquireParams) -> ProxyAcquireResult:
        return ProxyAcquireResult(server="http://proxy.test:8080")

    async def async_proxy(params: ProxyAcquireParams) -> ProxyAcquireResult:
        return sync_proxy(params)

    ambiguous = await failure(
        open_collie(
            way,
            env,
            engine="attached",
            async_proxy_providers={"east": async_proxy, "west": async_proxy},
            sync_proxy_providers={"east": sync_proxy, "west": sync_proxy},
        )
    )
    assert isinstance(ambiguous, SettingInvalidError)
    assert ambiguous.code == "setting_invalid"
    assert ambiguous.details.get("key") == "proxy.provider"
    assert ambiguous.fix is not None
    assert "proxy.provider" in ambiguous.fix

    collie = await open_collie(
        way,
        env,
        engine="attached",
        async_proxy_providers={"corp": async_proxy},
        sync_proxy_providers={"corp": sync_proxy},
    )
    try:
        conn_explained = await collie.explain_settings(["proxy.provider"])
        assert len(conn_explained.settings) == 1
        conn_row = conn_explained.settings[0]
        assert conn_row.key == "proxy.provider"
        assert conn_row.value == "corp"
        assert conn_row.layer == "run"
        assert conn_row.origin == "registered"

        run = await collie.start()
        run_explained = await run.explain_settings(["proxy.provider"])
        assert len(run_explained.settings) == 1
        run_row = run_explained.settings[0]
        assert run_row.key == "proxy.provider"
        assert run_row.value == "corp"
        assert run_row.layer == "run"
        assert run_row.origin == "registered"
        await run.finish()
    finally:
        await collie.close()
