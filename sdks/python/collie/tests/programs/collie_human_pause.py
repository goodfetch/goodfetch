"""Sync host program for the `human-pause-and-endings` conformance case.

Runs the sync `Collie` API on the main thread (attached or daemon) so a
helper thread can raise Ctrl+C's `SIGINT` once the Scripted engine has read
the fifth `page.pause` call, proving sync cancellation sends `$/cancel` and
propagates `KeyboardInterrupt` unchanged without raising `CallCancelledError`
(ADRs 0080, 0081, 0092 and 0113; issue 1313). Writes its observed outcomes as
JSON to the path given in `sys.argv[1]`.
"""

from __future__ import annotations

import json
import logging
import os
import signal
import sys
import threading
import time
import warnings
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Literal

from collie_interrupted import Heard
from goodfetch_test_support import scripted_engine_client_methods

if TYPE_CHECKING:
    from collections.abc import Callable

READ_DEADLINE_SECONDS = 60.0
"""How long the interrupting thread waits for the engine to read the pause call."""

CANCELLED_PAUSE_COUNT = 5
"""The 1-based `page.pause` call index that the program cancels via SIGINT."""


def _interrupt_on_fifth_pause(home: Path) -> None:
    """Raises SIGINT once the engine under `home` reads the 5th `page.pause`."""
    deadline = time.monotonic() + READ_DEADLINE_SECONDS
    while (
        scripted_engine_client_methods(home).count("page.pause") < CANCELLED_PAUSE_COUNT
    ):
        if time.monotonic() > deadline:
            return
        time.sleep(0.01)
    signal.raise_signal(signal.SIGINT)


def _capture_error(call: Callable[[], object]) -> object:
    """Runs `call` expecting an exception and returns it."""
    try:
        call()
    except Exception as error:
        return error
    message = "expected call to fail"
    raise AssertionError(message)


def main(out: Path, home: Path, engine_arg: str) -> None:
    """Plays `human-pause-and-endings` via sync `Collie` and writes JSON to `out`."""
    from goodfetch_collie import (
        CallCancelledDetails,
        CallCancelledError,
        Collie,
        DeadlineExceededDetails,
        DeadlineExceededError,
        HumanPauseDeclinedDetails,
        HumanPauseDeclinedError,
        HumanPauseResult,
        RefusedError,
        SettingInvalidError,
        UnavailableError,
        WaitedFor,
    )

    engine: Literal["auto", "daemon"]
    if engine_arg == "auto":
        engine = "auto"
    elif engine_arg == "daemon":
        engine = "daemon"
    else:
        message = f"unsupported engine choice: {engine_arg!r}"
        raise ValueError(message)

    heard = Heard()
    logging.getLogger("goodfetch").addHandler(heard)
    warnings.simplefilter("ignore")

    collie = Collie.connect(env=dict(os.environ), engine=engine)
    run = collie.start(
        settings={
            "timeout": {
                "action": timedelta(seconds=1),
                "human_pause": timedelta(seconds=5),
            }
        }
    )
    page = run.new_page()

    zero_timeout = _capture_error(lambda: page.pause(timeout=timedelta(0)))

    by_person = page.pause(
        reason="Complete MFA in the browser",
        until="**/dashboard**",
        timeout=timedelta(seconds=30),
    )
    title = page.evaluate("() => document.title")
    page.locator("#continue").click()

    by_condition = page.pause(
        until=page.get_by_role("button", name="Continue").first,
        timeout=None,
    )

    declined = _capture_error(lambda: page.pause(reason="Approve payment transfer"))
    timed_out = _capture_error(lambda: page.pause(reason="Wait for operator review"))

    interrupter = threading.Thread(
        target=_interrupt_on_fifth_pause, args=(home,), daemon=True
    )
    interrupter.start()
    program_cancelled = False
    program_cancel_raised_call_cancelled = False
    try:
        page.pause(reason="Wait for check the program cancels")
    except KeyboardInterrupt:
        program_cancelled = True
    except CallCancelledError:
        program_cancel_raised_call_cancelled = True
    interrupter.join(timeout=READ_DEADLINE_SECONDS)

    page_closed = _capture_error(lambda: page.pause(reason="Complete login"))
    page2 = run.new_page()
    browser_quit = _capture_error(lambda: page2.pause(reason="Complete verification"))

    run.finish()
    collie.close()

    assert isinstance(zero_timeout, SettingInvalidError)
    assert zero_timeout.limit is not None
    assert isinstance(by_person, HumanPauseResult)
    assert isinstance(by_person.waited, timedelta)
    assert isinstance(by_condition, HumanPauseResult)
    assert isinstance(by_condition.waited, timedelta)
    assert isinstance(declined, HumanPauseDeclinedError)
    assert isinstance(declined, RefusedError)
    assert isinstance(declined.typed_details, HumanPauseDeclinedDetails)
    assert isinstance(timed_out, DeadlineExceededError)
    assert timed_out.limit is not None
    parsed_deadline = DeadlineExceededDetails.model_validate(timed_out.details)
    assert parsed_deadline.waited_for == WaitedFor("answer")

    def serialize_browser_cancel(err: object) -> dict[str, object]:
        assert isinstance(err, CallCancelledError)
        assert isinstance(err, UnavailableError)
        assert not isinstance(err, HumanPauseDeclinedError)
        assert isinstance(err.typed_details, CallCancelledDetails)
        return {
            "code": err.code,
            "group": err.group,
            "retryable": err.retryable,
            "by": err.typed_details.by,
            "closed": err.typed_details.closed,
            "person": err.typed_details.person,
        }

    out.write_text(
        json.dumps(
            {
                "zero_timeout": {
                    "code": zero_timeout.code,
                    "limit": [
                        zero_timeout.limit.key,
                        zero_timeout.limit.value,
                        str(zero_timeout.limit.layer),
                        str(zero_timeout.limit.origin),
                    ],
                    "fix": zero_timeout.fix,
                },
                "by_person": {
                    "resolved_by": str(by_person.resolved_by),
                    "person": by_person.person,
                    "waited_ms": int(by_person.waited / timedelta(milliseconds=1)),
                    "waited_is_timedelta": type(by_person.waited) is timedelta,
                    "title": title,
                },
                "by_condition": {
                    "resolved_by": str(by_condition.resolved_by),
                    "person": by_condition.person,
                    "waited_ms": int(by_condition.waited / timedelta(milliseconds=1)),
                    "waited_is_timedelta": type(by_condition.waited) is timedelta,
                },
                "declined": {
                    "code": declined.code,
                    "group": declined.group,
                    "retryable": declined.retryable,
                    "person": declined.typed_details.person,
                    "note": declined.typed_details.note,
                },
                "timed_out": {
                    "code": timed_out.code,
                    "group": timed_out.group,
                    "retryable": timed_out.retryable,
                    "limit": [
                        timed_out.limit.key,
                        timed_out.limit.value,
                        str(timed_out.limit.layer),
                    ],
                    "details": timed_out.details,
                    "elapsed": parsed_deadline.elapsed,
                    "waited_for": parsed_deadline.waited_for.root,
                },
                "program_cancelled": program_cancelled,
                "program_cancel_raised_call_cancelled": (
                    program_cancel_raised_call_cancelled
                ),
                "page_closed": serialize_browser_cancel(page_closed),
                "browser_quit": serialize_browser_cancel(browser_quit),
                "warnings": heard.messages,
            }
        ),
        "utf-8",
    )


if __name__ == "__main__":
    signal.signal(signal.SIGINT, signal.default_int_handler)
    main(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
