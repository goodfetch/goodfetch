"""Exercise per-job cleanup and warm shutdown with the standard Python scaffold."""

import runpy
import signal
import subprocess
import sys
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


def _reply(spec: dict[str, Any]) -> dict[str, Any]:
    # A cold process receives one job. Count across all processes so a later
    # dispatch cannot disappear behind a missing report or discarded warmup.
    with Path(__file__).with_name("jobs").open("a+", encoding="utf-8") as jobs:
        jobs.seek(0)
        ordinal = sum(1 for _ in jobs) + 1
        jobs.write("warm\n" if warm else "cold\n")
    delivered: dict[str, Any] = scaffold["_run_trial"](spec)
    if shutdown == "missing" and ordinal == 1:
        raise SystemExit(0)
    if shutdown == "malformed" and ordinal == 2:
        sys.stdout.write("invalid result\n")
        sys.stdout.flush()
        raise SystemExit(0)
    if ordinal != target_job:
        return delivered
    if shutdown in {"negative", "negative_cleanup", "negative_null"}:
        delivered.update(ok=False, error="driver declined the completed work")
    if shutdown in {"cleanup", "negative_cleanup", "negative_null", "success_null"}:
        delivered["teardown_error"] = (
            None if shutdown.endswith("_null") else "job worker exited 17"
        )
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
        scaffold["rt"].run_sync_warm_loop(_reply, on_before_quit=_quit_driver)
    )
raise SystemExit(scaffold["rt"].run_sync_adapter_cli(_reply))
