"""Daemon groups from the client (ADR 0055; issue 1358).

Plays the `daemon-group-client` client conformance case three ways
(asyncio, Trio and sync) against the Scripted engine in WebSocket mode.
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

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
from goodfetch_test_support import ClientCaseRecord, TestEnv, Way, three_ways
from goodfetch_test_support.tools import Tool

if TYPE_CHECKING:
    import subprocess

RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc"
TOKEN = "test-group-token"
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


def _hello_reply(instance: str) -> dict[str, object]:
    return {
        "protocol_version": PROTOCOL_VERSION,
        "product": "collie",
        "product_version": PRODUCT_VERSION,
        "engine_instance": instance,
    }


def _run_moved_error(owner: str, advertise_url: str) -> dict[str, object]:
    return {
        "code": -32006,
        "message": f"Run `{RUN_ID}` moved to Group member `{owner}`.",
        "data": {
            "code": "run_moved",
            "group": "unavailable",
            "retryable": True,
            "run_id": RUN_ID,
            "owner": owner,
            "advertise_url": advertise_url,
        },
    }


def _lead_unreachable_error() -> dict[str, object]:
    return {
        "code": -32006,
        "message": "The Daemon group's Lead Daemon cannot be reached.",
        "data": {
            "code": "lead_unreachable",
            "group": "unavailable",
            "retryable": True,
        },
    }


def _start_ws_scripted(
    test_env: TestEnv, name: str, script: dict[str, object]
) -> tuple[str, subprocess.Popen[bytes]]:
    path = test_env.folder / name
    path.write_text(json.dumps(script), encoding="utf-8")
    engine = test_env.tools.path(Tool.SCRIPTED_ENGINE)
    process = test_env.start(
        [
            engine,
            "--script",
            path,
            "--mode",
            "websocket",
            "--subprotocol",
            WEBSOCKET_SUBPROTOCOL,
        ],
        env=test_env.env,
    )
    assert process.stdout is not None
    line = process.stdout.readline().decode("utf-8").strip()
    parsed = json.loads(line)
    address = parsed["address"]
    assert isinstance(address, str)
    return f"ws://{address}", process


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
    url_b1, proc_b1 = _start_ws_scripted(
        test_env,
        "member-b1.json",
        {
            "description": "Member B1 serves redirected run.progress with warning.",
            "steps": [
                {"expect": {"method": "hello", "params": _hello_expected()}},
                {"reply": {"result": _hello_reply("member-b1")}},
                {"expect": {"method": "run.progress", "params": {"run_id": RUN_ID}}},
                {
                    "reply": {
                        "result": {
                            "run_id": RUN_ID,
                            "position": 1,
                            "at": "2026-11-29T12:00:00Z",
                            "lifecycle": "running",
                            "writer": "live",
                            "epoch": 1,
                            "pauses": [],
                            "warning": {
                                "code": "lead_unreachable",
                                "message": "Lead Daemon cannot be reached.",
                            },
                            "last": True,
                        }
                    }
                },
            ],
        },
    )

    url_b2, proc_b2 = _start_ws_scripted(
        test_env,
        "member-b2.json",
        {
            "description": "Group member B2 answers a second run_moved redirect.",
            "steps": [
                {"expect": {"method": "hello", "params": _hello_expected()}},
                {"reply": {"result": _hello_reply("member-b2")}},
                {"expect": {"method": "run.progress", "params": {"run_id": RUN_ID}}},
                {"reply": {"error": _run_moved_error("member-c", "ws://127.0.0.1:1")}},
            ],
        },
    )

    url_a, proc_a = _start_ws_scripted(
        test_env,
        "member-a.json",
        {
            "description": (
                "Member A pins group_member, redirects run_moved, and raises "
                "lead_unreachable."
            ),
            "steps": [
                {"expect": {"method": "hello", "params": _hello_expected()}},
                {"reply": {"result": _hello_reply("member-a")}},
                {
                    "expect": {
                        "method": "run.start",
                        "params": {"group_member": "member-a"},
                    }
                },
                {
                    "reply": {
                        "result": {
                            "run_id": RUN_ID,
                            "started_as": "new",
                            "lifecycle": "running",
                            "needs": "collie",
                        }
                    }
                },
                {"expect": {"method": "run.progress", "params": {"run_id": RUN_ID}}},
                {"reply": {"error": _run_moved_error("member-b", url_b1)}},
                {"expect": {"method": "run.progress", "params": {"run_id": RUN_ID}}},
                {"reply": {"error": _run_moved_error("member-b", url_b2)}},
                {
                    "expect": {
                        "method": "run.start",
                        "params": {"group_member": "member-a"},
                    }
                },
                {"reply": {"error": _lead_unreachable_error()}},
                {"expect": {"method": "run.abort", "params": {"run_id": RUN_ID}}},
                {
                    "reply": {
                        "result": {
                            "run_id": RUN_ID,
                            "lifecycle": "stopped",
                            "verdict": "verified",
                            "completeness": "complete",
                            "started_at": "2026-11-29T12:00:00Z",
                            "ended_at": "2026-11-29T12:00:01Z",
                            "usage": {
                                "model": {
                                    "calls": 0,
                                    "tokens": 0,
                                    "input_tokens": 0,
                                    "cache_read_tokens": 0,
                                    "cache_write_tokens": 0,
                                    "output_tokens": 0,
                                    "reasoning_tokens": 0,
                                    "price": None,
                                },
                                "browser_time": 0,
                                "proxy_bytes": 0,
                                "requests": 0,
                            },
                        }
                    }
                },
            ],
        },
    )

    if way is Way.SYNC:
        _play_sync(url_a, dict(test_env.env), client_case)
    else:
        await _play_async(url_a, dict(test_env.env), client_case)

    code_b1 = await anyio.to_thread.run_sync(proc_b1.wait, 10)
    code_b2 = await anyio.to_thread.run_sync(proc_b2.wait, 10)
    code_a = await anyio.to_thread.run_sync(proc_a.wait, 10)
    with client_case.check("all three Scripted Group members played through cleanly"):
        assert code_b1 == 0
        assert code_b2 == 0
        assert code_a == 0
