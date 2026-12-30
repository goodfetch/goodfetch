"""Sync host program for `waiters-arm-when-called-and-wait-for-timeout-is-removed`.

Runs the sync `Collie` API on the main thread (attached or daemon) so a
helper thread can raise Ctrl+C's `SIGINT` once the Scripted engine has read
the second `page.wait_for_url` call, proving sync cancellation sends `$/cancel`
and propagates `KeyboardInterrupt` unchanged without raising `CallCancelledError`
(ADRs 0080 and 0081; issue 1299). Writes its observed outcomes as JSON to the
path given in `sys.argv[1]`.
"""

from __future__ import annotations

import json
import logging
import os
import re
import signal
import sys
import threading
import time
import warnings
from datetime import timedelta
from pathlib import Path
from typing import Any, Literal

from collie_interrupted import Heard
from goodfetch_test_support import scripted_engine_client_methods

READ_DEADLINE_SECONDS = 60.0
"""How long the interrupting thread waits for the engine to read the wait call."""

CANCELLED_WAIT_URL_COUNT = 2
"""The 1-based `page.wait_for_url` call index cancelled via SIGINT."""


def _interrupt_on_second_wait_for_url(home: Path) -> None:
    """Raises SIGINT once the engine under `home` reads the 2nd `page.wait_for_url`."""
    deadline = time.monotonic() + READ_DEADLINE_SECONDS
    while (
        scripted_engine_client_methods(home).count("page.wait_for_url")
        < CANCELLED_WAIT_URL_COUNT
    ):
        if time.monotonic() > deadline:
            return
        time.sleep(0.01)
    signal.raise_signal(signal.SIGINT)


def main(out: Path, home: Path, engine_arg: str) -> None:
    """Plays the waiters conformance script via sync `Collie` and writes JSON."""
    from goodfetch_collie import CallCancelledError, Collie, Exchange, RemovedError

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
    run = collie.start()
    page = run.new_page()

    methods_before_tombstone = len(scripted_engine_client_methods(home))
    untyped: Any = page
    removed_error: RemovedError | None = None
    try:
        untyped.wait_for_timeout(100)
    except RemovedError as err:
        removed_error = err
    methods_after_tombstone = len(scripted_engine_client_methods(home))
    assert removed_error is not None

    with page.expect_response("**/submit", timeout=timedelta(seconds=5)) as info:
        page.locator("#submit").click()
    submit_exchange = info.value
    assert isinstance(submit_exchange, Exchange)

    request = page.wait_for_request(re.compile(r"items-[0-9]+"))
    finished = page.wait_for_request_finished("**/items-*")
    assert isinstance(finished, Exchange)

    page.wait_for_url("**/done", wait_until="domcontentloaded")
    page.wait_for_load_state("networkidle", timeout=None)
    page_fn_value = page.wait_for_function("() => window.__ready")

    page.locator("#ready").wait_for(state="visible")
    exact_count = page.locator("#row").wait_for_count(1)
    range_count = page.locator("#items li").wait_for_count({"min": 2, "max": 5})
    locator_fn_value = page.locator("#status").wait_for_function(
        "(el) => el.textContent === 'ready'"
    )

    console_msg = page.wait_for_event(
        "console", predicate=lambda msg: msg.text == "ready"
    )

    interrupter = threading.Thread(
        target=_interrupt_on_second_wait_for_url, args=(home,), daemon=True
    )
    interrupter.start()
    program_cancelled = False
    program_cancel_raised_call_cancelled = False
    try:
        page.wait_for_url("**/never")
    except KeyboardInterrupt:
        program_cancelled = True
    except CallCancelledError:
        program_cancel_raised_call_cancelled = True
    interrupter.join(timeout=READ_DEADLINE_SECONDS)

    run.finish()
    collie.close()

    out.write_text(
        json.dumps(
            {
                "removed": {
                    "code": removed_error.code,
                    "group": removed_error.group,
                    "retryable": removed_error.retryable,
                    "fix": removed_error.fix,
                    "sent_delta": methods_after_tombstone - methods_before_tombstone,
                },
                "submit_method": submit_exchange.request.method,
                "submit_status": submit_exchange.response.status,
                "req_url": request.url,
                "finished_status": finished.response.status,
                "page_fn_value": page_fn_value,
                "exact_count": exact_count,
                "range_count": range_count,
                "locator_fn_value": locator_fn_value,
                "console_text": console_msg.text,
                "console_type": console_msg.type,
                "program_cancelled": program_cancelled,
                "program_cancel_raised_call_cancelled": (
                    program_cancel_raised_call_cancelled
                ),
                "warnings": heard.messages,
            }
        ),
        "utf-8",
    )


if __name__ == "__main__":
    signal.signal(signal.SIGINT, signal.default_int_handler)
    main(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
