"""Rust-generated wire-format golden vectors.

Reads `crates/goodfetch-protocol/generated/wire_vectors.json`, serialized
directly from `goodfetch-protocol`'s Rust serde types by `xtask codegen`, and
verifies Python's generated models and error decoder parse every shape cleanly.
TypeScript's `wire-vectors.test.ts` is its twin.
"""

from __future__ import annotations

import json
from datetime import UTC, datetime
from typing import Any

import pytest
from goodfetch_collie_client._rpc import error_of_reply
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    InternalError,
    LiveViewViewerLimitError,
    PageError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.events import EVENTS
from goodfetch_collie_client.generated.models import (
    EngineStep,
    Lifecycle,
    PauseOrigin,
    PauseOrigin1,
    PauseOrigin2,
    RunProgress,
    RunWriter,
)
from goodfetch_test_support import WORKSPACE

_VECTORS_PATH = WORKSPACE / "crates/goodfetch-protocol/generated/wire_vectors.json"
_VECTORS: dict[str, Any] = json.loads(_VECTORS_PATH.read_text(encoding="utf-8"))


def test_parses_rust_serialized_error_objects() -> None:
    """Every Rust-serialized `ErrorObject` decodes to its expected error class."""
    setting_invalid = error_of_reply(
        _VECTORS["error_objects"]["setting_invalid_full"], ERROR_CLASSES
    )
    assert isinstance(setting_invalid, SettingInvalidError)
    assert (
        setting_invalid.code,
        setting_invalid.group,
        setting_invalid.retryable,
        setting_invalid.fix,
        setting_invalid.operation,
        setting_invalid.call_id,
        setting_invalid.run_id,
        setting_invalid.target,
        setting_invalid.url,
        setting_invalid.observed,
        setting_invalid.call_log,
    ) == (
        "setting_invalid",
        "program",
        False,
        "Pass a timeout of 1 ms or more.",
        "page.goto",
        "call-7",
        "run-3",
        "page.getByRole('button', { name: 'Buy' })",
        "https://shop.example/cart",
        "a button that is disabled",
        ["waiting for getByRole('button')", "  locator resolved to <button>"],
    )
    assert setting_invalid.limit is not None
    assert setting_invalid.limit.key == "timeout"
    assert setting_invalid.details["reason"] == "below_least"

    parse_error = error_of_reply(
        _VECTORS["error_objects"]["protocol_parse_error"], ERROR_CLASSES
    )
    assert isinstance(parse_error, InternalError)
    assert (parse_error.code, parse_error.group, parse_error.retryable) == (
        "parse_error",
        "internal",
        False,
    )

    unknown_page = error_of_reply(
        _VECTORS["error_objects"]["unknown_future_page_error"], ERROR_CLASSES
    )
    assert isinstance(unknown_page, PageError)
    assert (unknown_page.code, unknown_page.group, unknown_page.retryable) == (
        "a_code_from_a_newer_engine",
        "page",
        True,
    )
    assert unknown_page.details == {"future_field": "kept"}

    assert _VECTORS["error_responses"]["numbered_id"]["jsonrpc"] == "2.0"
    assert _VECTORS["error_responses"]["numbered_id"]["id"] == 7
    assert _VECTORS["error_responses"]["null_id"]["id"] is None


@pytest.mark.parametrize(
    ("name", "expected_step"),
    [
        pytest.param("program", None, id="program"),
        pytest.param(
            "engine_login_recovery",
            EngineStep.login_recovery,
            id="engine_login_recovery",
        ),
        pytest.param(
            "engine_challenge_ladder",
            EngineStep.challenge_ladder,
            id="engine_challenge_ladder",
        ),
        pytest.param("engine_approval", EngineStep.approval, id="engine_approval"),
        pytest.param(
            "engine_browser_offline",
            EngineStep.browser_offline,
            id="engine_browser_offline",
        ),
    ],
)
def test_parses_every_rust_serialized_pause_origin(
    name: str, expected_step: EngineStep | None
) -> None:
    """Every Rust `PauseOrigin` variant validates against the Pydantic union."""
    origin = PauseOrigin.model_validate(_VECTORS["pause_origins"][name])
    if expected_step is None:
        assert isinstance(origin.root, PauseOrigin1)
        assert origin.root.by == "program"
    else:
        assert isinstance(origin.root, PauseOrigin2)
        assert (origin.root.by, origin.root.step) == ("engine", expected_step)


def test_parses_rust_serialized_run_progress_and_human_pauses() -> None:
    """`RunProgress` parses Rust timestamps, `HumanPause`, and flattened fields."""
    live = result_of(EVENTS["run.progress"], _VECTORS["run_progress"]["paused_live"])
    assert isinstance(live, RunProgress)
    assert live.run_id.root == "run-golden-1"
    assert live.position == 3
    assert live.at == datetime(2026, 11, 19, 8, 30, 0, 123000, tzinfo=UTC)
    assert live.checkpoint_at == datetime(2026, 11, 19, 8, 25, 0, tzinfo=UTC)
    assert live.writer == RunWriter.live
    assert live.lifecycle == Lifecycle.running
    assert live.last is False
    assert live.model_extra == {"queued": 4}
    assert len(live.pauses) == 2

    first, second = live.pauses
    assert isinstance(first.raised_by.root, PauseOrigin1)
    assert first.since == datetime(2026, 11, 19, 8, 28, 0, tzinfo=UTC)
    assert first.deadline == datetime(2026, 11, 19, 8, 40, 0, tzinfo=UTC)

    assert isinstance(second.raised_by.root, PauseOrigin2)
    assert second.raised_by.root.step == EngineStep.challenge_ladder
    assert second.since == datetime(2026, 11, 19, 8, 29, 0, tzinfo=UTC)
    assert second.deadline is None

    stopped = result_of(
        EVENTS["run.progress"], _VECTORS["run_progress"]["stopped_absent"]
    )
    assert isinstance(stopped, RunProgress)
    assert stopped.writer == RunWriter.none
    assert stopped.lifecycle == Lifecycle.stopped
    assert stopped.last is True
    assert stopped.checkpoint_at is None
    assert stopped.pauses == []
    assert stopped.stop_reason is not None
    assert stopped.stop_reason.root.kind == "timeout"


def test_parses_rust_serialized_live_view_error_and_discriminants() -> None:
    """`LiveViewEngineMessage.error` nests a standard wire `ErrorObject`."""
    engine_error = _VECTORS["live_view_engine_messages"]["error"]
    assert engine_error["kind"] == "error"

    parsed = error_of_reply(engine_error["error"], ERROR_CLASSES)
    assert isinstance(parsed, LiveViewViewerLimitError)
    assert (parsed.code, parsed.retryable) == ("live_view_viewer_limit", True)
    assert parsed.limit is not None
    assert parsed.limit.key == "live_view.max_viewers"

    assert _VECTORS["live_view_engine_messages"]["opened"]["kind"] == "opened"
    assert _VECTORS["live_view_engine_messages"]["tabs"]["kind"] == "tabs"
    assert _VECTORS["live_view_engine_messages"]["pause"]["kind"] == "pause"
    assert _VECTORS["live_view_engine_messages"]["redirect"]["kind"] == "redirect"
    assert _VECTORS["live_view_engine_messages"]["ended"]["kind"] == "ended"

    assert _VECTORS["live_view_viewer_messages"]["open"]["kind"] == "open"
    assert _VECTORS["live_view_viewer_messages"]["control_take"]["kind"] == "control"
    assert _VECTORS["live_view_viewer_messages"]["pause_done"]["kind"] == "pause"
    assert _VECTORS["live_view_viewer_messages"]["pause_decline"]["kind"] == "pause"
