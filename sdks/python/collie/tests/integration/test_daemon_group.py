"""Daemon groups from the client (ADR 0055; issue 1358).

Plays the `daemon-group-client` client conformance case and streaming
`run_moved` redirect three ways (asyncio, Trio and sync) against the
Scripted engine in WebSocket mode using corpus scripts under
`test-support/fixtures/engine-scripts/daemon/`.
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, cast

import anyio.to_thread
import pytest
from goodfetch_collie import (
    AsyncCollie,
    Collie,
    LeadUnreachableError,
    RemoteDaemon,
    RunMovedError,
    UnavailableError,
)
from goodfetch_collie_client.generated.connection import (
    PRODUCT_VERSION,
    PROTOCOL_VERSION,
    WEBSOCKET_SUBPROTOCOL,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support.play_script import CORPUS

if TYPE_CHECKING:
    from pathlib import Path

RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc"
TOKEN = "test-group-token"
PLACEHOLDER_B1 = "ws://127.0.0.1:10001"
PLACEHOLDER_B2 = "ws://127.0.0.1:10002"
COVERS = pytest.mark.covers("story:11-133", "error:run_moved", "error:lead_unreachable")


def _hello_expected() -> dict[str, object]:
    return {
        "protocol_version": PROTOCOL_VERSION,
        "surface": "sdk_python",
        "form": "python",
        "needs": "collie",
        "product_version": PRODUCT_VERSION,
        "log_level": "warn",
        "token": TOKEN,
    }


def _patch_script(
    test_env: TestEnv,
    corpus_rel: str,
    name: str,
    replacements: dict[str, str] | None = None,
) -> Path:
    """Loads a corpus script, substitutes Python's `hello` and dynamic URLs."""
    text = (CORPUS / corpus_rel).read_text(encoding="utf-8")
    if replacements:
        for old, new in replacements.items():
            text = text.replace(old, new)
    parsed = cast("dict[str, object]", json.loads(text))
    steps = cast("list[dict[str, object]]", parsed["steps"])
    for step in steps:
        expect = step.get("expect")
        if isinstance(expect, dict):
            expect_map = cast("dict[str, object]", expect)
            if expect_map.get("method") == "hello":
                expect_map["params"] = _hello_expected()
    path = test_env.folder / name
    path.write_text(json.dumps(parsed), encoding="utf-8")
    return path


def _play_sync(url_a: str, env: dict[str, str], client_case: ClientCaseRecord) -> None:
    with Collie.connect(env=env, engine=RemoteDaemon(url=url_a, token=TOKEN)) as collie:
        run = collie.start(group_member="member-a")
        with client_case.check("group_member pins the Run start on the wire"):
            assert run.id == RUN_ID

        items = list(run.progress())
        with client_case.check(
            "run_moved follows advertise_url once and progress() carries warning"
        ):
            assert len(items) == 1
            progress = items[0]
            assert progress.warning is not None
            assert progress.warning.code == "lead_unreachable"
            assert "Lead Daemon" in progress.warning.message

        with client_case.check("a second run_moved redirect raises RunMovedError"):
            with pytest.raises(RunMovedError) as moved:
                list(run.progress())
            assert isinstance(moved.value, UnavailableError)
            assert moved.value.retryable is True

        with client_case.check(
            "a call needing an unreachable lead raises retryable LeadUnreachableError"
        ):
            with pytest.raises(LeadUnreachableError) as lead_err:
                collie.start(group_member="member-a")
            assert isinstance(lead_err.value, UnavailableError)
            assert lead_err.value.code == "lead_unreachable"
            assert lead_err.value.retryable is True


async def _play_async(
    url_a: str, env: dict[str, str], client_case: ClientCaseRecord
) -> None:
    async with AsyncCollie.connect(
        env=env, engine=RemoteDaemon(url=url_a, token=TOKEN)
    ) as collie:
        run = await collie.start(group_member="member-a")
        with client_case.check("group_member pins the Run start on the wire"):
            assert run.id == RUN_ID

        items = [item async for item in run.progress()]
        with client_case.check(
            "run_moved follows advertise_url once and progress() carries warning"
        ):
            assert len(items) == 1
            progress = items[0]
            assert progress.warning is not None
            assert progress.warning.code == "lead_unreachable"
            assert "Lead Daemon" in progress.warning.message

        with client_case.check("a second run_moved redirect raises RunMovedError"):
            with pytest.raises(RunMovedError) as moved:
                _ = [item async for item in run.progress()]
            assert isinstance(moved.value, UnavailableError)
            assert moved.value.retryable is True

        with client_case.check(
            "a call needing an unreachable lead raises retryable LeadUnreachableError"
        ):
            with pytest.raises(LeadUnreachableError) as lead_err:
                await collie.start(group_member="member-a")
            assert isinstance(lead_err.value, UnavailableError)
            assert lead_err.value.code == "lead_unreachable"
            assert lead_err.value.retryable is True


@COVERS
@pytest.mark.client_case(id="daemon-group-client", mode="daemon")
@three_ways
async def test_daemon_group_client_redirects_pins_and_lead_unreachable(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
) -> None:
    """Daemon: `group_member`, `run_moved` follow once, and `lead_unreachable`."""
    daemon_b1 = start_scripted_daemon(
        test_env,
        str(_patch_script(test_env, "daemon/group-member-b1.json", "member-b1.json")),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    daemon_b2 = start_scripted_daemon(
        test_env,
        str(_patch_script(test_env, "daemon/group-member-b2.json", "member-b2.json")),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    daemon_a = start_scripted_daemon(
        test_env,
        str(
            _patch_script(
                test_env,
                "daemon/group-member-a.json",
                "member-a.json",
                {
                    PLACEHOLDER_B1: f"ws://{daemon_b1.address}",
                    PLACEHOLDER_B2: f"ws://{daemon_b2.address}",
                },
            )
        ),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )

    url_a = f"ws://{daemon_a.address}"
    if way is Way.SYNC:
        _play_sync(url_a, dict(test_env.env), client_case)
    else:
        await _play_async(url_a, dict(test_env.env), client_case)

    code_b1 = await anyio.to_thread.run_sync(daemon_b1.wait)
    code_b2 = await anyio.to_thread.run_sync(daemon_b2.wait)
    code_a = await anyio.to_thread.run_sync(daemon_a.wait)
    with client_case.check("all three Scripted Group members played through cleanly"):
        assert code_b1 == 0
        assert code_b2 == 0
        assert code_a == 0


def _play_stream_sync(url_a: str, env: dict[str, str]) -> None:
    with Collie.connect(env=env, engine=RemoteDaemon(url=url_a, token=TOKEN)) as collie:
        run = collie.start()
        assert list(run.key_value_store.keys()) == ["alpha", "beta"]
        with pytest.raises(RunMovedError) as moved:
            list(run.key_value_store.keys())
        assert isinstance(moved.value, UnavailableError)
        assert moved.value.retryable is True


async def _play_stream_async(url_a: str, env: dict[str, str]) -> None:
    async with AsyncCollie.connect(
        env=env, engine=RemoteDaemon(url=url_a, token=TOKEN)
    ) as collie:
        run = await collie.start()
        keys = [key async for key in run.key_value_store.keys()]
        assert keys == ["alpha", "beta"]
        with pytest.raises(RunMovedError) as moved:
            _ = [key async for key in run.key_value_store.keys()]
        assert isinstance(moved.value, UnavailableError)
        assert moved.value.retryable is True


@pytest.mark.covers("story:11-133", "error:run_moved")
@three_ways
async def test_daemon_group_stream_follows_run_moved_once(
    way: Way,
    test_env: TestEnv,
) -> None:
    """Streaming calls follow `run_moved` once with credits and raise on second."""
    daemon_b1 = start_scripted_daemon(
        test_env,
        str(
            _patch_script(
                test_env, "daemon/group-stream-member-b1.json", "stream-b1.json"
            )
        ),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    daemon_b2 = start_scripted_daemon(
        test_env,
        str(
            _patch_script(
                test_env, "daemon/group-stream-member-b2.json", "stream-b2.json"
            )
        ),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    daemon_a = start_scripted_daemon(
        test_env,
        str(
            _patch_script(
                test_env,
                "daemon/group-stream-member-a.json",
                "stream-a.json",
                {
                    PLACEHOLDER_B1: f"ws://{daemon_b1.address}",
                    PLACEHOLDER_B2: f"ws://{daemon_b2.address}",
                },
            )
        ),
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )

    url_a = f"ws://{daemon_a.address}"
    if way is Way.SYNC:
        _play_stream_sync(url_a, dict(test_env.env))
    else:
        await _play_stream_async(url_a, dict(test_env.env))

    assert await anyio.to_thread.run_sync(daemon_b1.wait) == 0
    assert await anyio.to_thread.run_sync(daemon_b2.wait) == 0
    assert await anyio.to_thread.run_sync(daemon_a.wait) == 0
