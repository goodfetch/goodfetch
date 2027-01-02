"""Exercise per-job cleanup and warm shutdown with the standard Python scaffold."""

import os
import runpy
import signal
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path
from typing import Any

adapter = sys.argv.pop(1)
shutdown = sys.argv.pop(1)
target_job = int(sys.argv.pop(1))
warm = "--warm" in sys.argv
with Path(__file__).with_name("starts").open("a", encoding="utf-8") as starts:
    starts.write("warm\n" if warm else "cold\n")

if warm and shutdown in {"child", "error_with_child"}:
    # Start before the first reply. The development launcher can then record
    # the live member before quit, even without a delegated Linux cgroup.
    wait = "import signal; signal.alarm(20); signal.pause()"
    child = subprocess.Popen(
        [sys.executable, "-I", "-S", "-c", wait],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

scaffold = runpy.run_path(adapter)


def _commands() -> Iterator[str]:
    for ordinal, line in enumerate(sys.stdin, start=1):
        if shutdown in {"closed", "closed_error"} and ordinal == target_job:
            # Close the only reader before Done. The next write must fail even
            # if the controller processes that reply before this process exits.
            os.close(0)
            yield line
            raise SystemExit(25 if shutdown == "closed_error" else 0)
        yield line


def _reply(spec: dict[str, Any]) -> dict[str, Any]:
    # A cold process receives one job. Count across all processes so a later
    # dispatch cannot disappear behind a missing report or discarded warmup.
    with Path(__file__).with_name("jobs").open("a+", encoding="utf-8") as jobs:
        jobs.seek(0)
        ordinal = sum(1 for _ in jobs) + 1
        jobs.write("warm\n" if warm else "cold\n")
    if not warm and shutdown == "no_reply" and ordinal == target_job:
        raise SystemExit(23)
    delivered: dict[str, Any] = scaffold["_run_trial"](spec)
    if shutdown == "missing" and ordinal == 1:
        raise SystemExit(0)
    if shutdown == "malformed" and ordinal == 2:
        sys.stdout.write("invalid result\n")
        sys.stdout.flush()
        raise SystemExit(0)
    if ordinal == target_job:
        if shutdown.startswith("negative"):
            delivered.update(ok=False, error="driver declined the completed work")
        if shutdown in {"cleanup", "negative_cleanup", "cleanup_exit"}:
            delivered["teardown_error"] = "job worker exited 17"
        if shutdown in {"negative_null", "success_null"}:
            delivered["teardown_error"] = None
    if "teardown_error" in delivered or shutdown in {
        "closed",
        "closed_error",
        "exit",
        "negative_exit",
    }:
        delivered["delivery_timing"] = {
            "first_result_ms": 1.0,
            "last_consumed_ms": 7.0,
            "close_completed_ms": 8.0,
            "steady_rate_per_sec": 1000.0,
        }
    return delivered


def _quit_driver() -> None:
    if shutdown == "ignore":
        signal.alarm(20)
        signal.pause()
    if shutdown in {"error", "error_with_child"}:
        raise SystemExit(25)


if warm:
    raise SystemExit(
        scaffold["rt"].run_sync_warm_loop(
            _reply, stdin=_commands(), on_before_quit=_quit_driver
        )
    )
status = scaffold["rt"].run_sync_adapter_cli(_reply)
if shutdown in {"exit", "negative_exit", "cleanup_exit"}:
    raise SystemExit(23)
raise SystemExit(status)
