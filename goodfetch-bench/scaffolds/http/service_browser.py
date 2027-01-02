"""Observed browser lifetimes for the two containerized browser services."""

from __future__ import annotations

from pathlib import Path
from typing import Any, Literal, Protocol

import runtime as rt

BrowserService = Literal["lightpanda", "playwright-service"]


class _PodProcesses(Protocol):
    def service_processes(self, name: str) -> set[int]: ...

    def service_pid(self, name: str) -> int: ...


def select_browser(
    processes: dict[int, tuple[int, list[bytes]]], service: BrowserService
) -> tuple[int, dict[str, str]]:
    """Distinguish the actual browser from init, worker and utility processes."""
    names = (
        {b"lightpanda"}
        if service == "lightpanda"
        else {b"chrome", b"chromium", b"chrome-headless-shell"}
    )
    browsers = {
        pid
        for pid, (_, argv) in processes.items()
        if argv and argv[0].rsplit(b"/", 1)[-1] in names
    }
    roots = [pid for pid in browsers if processes[pid][0] not in browsers]
    if len(roots) != 1:
        raise RuntimeError(f"unverified {service} browser roots: {roots}")
    pid = roots[0]
    if service == "lightpanda":
        return pid, {
            "state": "incompatible",
            "reason": "Lightpanda has no Chromium renderer sandbox",
        }
    # Absence of the flag alone does not establish a fully sandboxed renderer.
    disabled = b"--no-sandbox" in processes[pid][1]
    return pid, {"state": "disabled" if disabled else "unknown"}


def _processes(pids: set[int]) -> dict[int, tuple[int, list[bytes]]]:
    observed: dict[int, tuple[int, list[bytes]]] = {}
    for pid in pids:
        path = Path("/proc") / str(pid)
        try:
            stat = (path / "stat").read_bytes().rsplit(b")", 1)[-1].split()
            argv = (path / "cmdline").read_bytes().split(b"\0")
            observed[pid] = int(stat[1]), argv
        except (FileNotFoundError, ProcessLookupError):
            continue
    return observed


class ServiceBrowser:
    """Prove reuse by kernel identity across commands on the same pod."""

    def __init__(self, service: BrowserService) -> None:
        """Track the browser independently from its long-lived service."""
        self._service = service
        self._last_instance: str | None = None

    def lifetime(self, tracker: _PodProcesses, spec: dict[str, Any]) -> dict[str, Any]:
        """Read effective process and sandbox state without using request defaults."""
        processes = _processes(tracker.service_processes(self._service))
        pid, sandbox = select_browser(processes, self._service)
        browser = rt.read_process_identity(pid)
        engine = (
            browser
            if self._service == "lightpanda"
            else rt.read_process_identity(tracker.service_pid("firecrawl"))
        )
        instance = _instance_id(browser)
        reused = instance == self._last_instance
        self._last_instance = instance
        lifetime = rt.build_rendered_lifetime(
            spec=spec,
            engine_instance_id=_instance_id(engine),
            browser_instance_id=instance,
            browser_processes=[browser],
            browser_lifetime="reused_across_jobs" if reused else "fresh_per_job",
            sandbox=sandbox,
        )
        lifetime["engine_process"] = engine
        return lifetime


def _instance_id(identity: dict[str, Any]) -> str:
    if "boot_id" not in identity or "start_time_ticks" not in identity:
        raise RuntimeError("unverified container process identity")
    return f"{identity['boot_id']}:{identity['pid']}:{identity['start_time_ticks']}"
