"""Shared stdlib container-pod orchestration and cgroup/PSS telemetry helper.

Supports out-of-process `AGPL-3.0` HTTP/CDP benchmark scaffolds (spec #4667,
tickets #4672, #4744, ADR 0018, ADR 0025).

Zero third-party dependencies: uses Python's standard library exclusively so
AGPL-3.0 scaffolds keep `lockfile = "stdlib"` and never enter any workspace
lockfile (`Cargo.lock`, `pnpm-lock.yaml`, `uv.lock`).
"""

from __future__ import annotations

import atexit
import http.client
import json
import math
import os
import re
import shutil
import signal
import socket
import subprocess
import threading
import time
from abc import ABC, abstractmethod
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import unquote, urlsplit, urlunsplit

BENCH_POD_RUN_LABEL = "goodfetch.bench.run"
BENCH_POD_NAME_LABEL = "goodfetch.bench.pod"
BENCH_POD_RUN_ENV = "GOODFETCH_BENCH_RUN_LABEL"

_ACTIVE_PODS_LOCK = threading.Lock()
_ACTIVE_PODS: list[tuple[str, str]] = []
_SIGTERM_INSTALLED = False


def _register_active_pod(runtime: str, pod_name: str) -> None:
    key = (runtime, pod_name)
    with _ACTIVE_PODS_LOCK:
        if key not in _ACTIVE_PODS:
            _ACTIVE_PODS.append(key)


def _unregister_active_pod(runtime: str, pod_name: str) -> None:
    key = (runtime, pod_name)
    with _ACTIVE_PODS_LOCK:
        if key in _ACTIVE_PODS:
            _ACTIVE_PODS.remove(key)


def cleanup_active_pods() -> int:
    """Force-remove every active pod registered by this process; return survivors."""
    with _ACTIVE_PODS_LOCK:
        pending = list(reversed(_ACTIVE_PODS))
        _ACTIVE_PODS.clear()
    total_survivors = 0
    for runtime, pod_name in pending:
        try:
            total_survivors += teardown_pod(runtime, pod_name)
        except Exception:
            total_survivors += 1
    return total_survivors


def install_sigterm_handler() -> bool:
    """Install a SIGTERM handler on the main thread to close active pods cleanly."""
    global _SIGTERM_INSTALLED
    if _SIGTERM_INSTALLED:
        return True
    if not hasattr(signal, "SIGTERM"):
        return False
    if threading.current_thread() is not threading.main_thread():
        return False

    def _handle_sigterm(signum: int, _frame: object) -> None:
        cleanup_active_pods()
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, _handle_sigterm)
    _SIGTERM_INSTALLED = True
    return True


atexit.register(cleanup_active_pods)
install_sigterm_handler()


def detect_runtime() -> str:
    """Return the available OCI runtime (`podman` preferred, else `docker`)."""
    for binary in ("podman", "docker"):
        if shutil.which(binary):
            return binary
    raise RuntimeError("no container runtime (`podman` or `docker`) found on PATH")


def pick_free_port() -> int:
    """Allocate an available ephemeral TCP port on loopback `127.0.0.1`."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def wait_tcp_ready(host: str, port: int, timeout_s: float = 30.0) -> None:
    """Poll until a loopback TCP listener accepts connections or raise TimeoutError."""
    deadline = time.monotonic() + timeout_s
    last_err: Exception | None = None
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError as exc:
            last_err = exc
            time.sleep(0.05)
    raise TimeoutError(f"service at {host}:{port} did not become ready: {last_err}")


def wait_http_ready(
    host: str,
    port: int,
    path: str = "/",
    timeout_s: float = 30.0,
    accepted_statuses: tuple[int, ...] = (200, 204, 404),
) -> None:
    """Poll until a loopback HTTP endpoint responds with an accepted status code."""
    deadline = time.monotonic() + timeout_s
    last_err: str = "no response"
    while time.monotonic() < deadline:
        conn: http.client.HTTPConnection | None = None
        try:
            conn = http.client.HTTPConnection(host, port, timeout=1.0)
            conn.request("GET", path)
            resp = conn.getresponse()
            resp.read()
            if resp.status in accepted_statuses:
                return
            last_err = f"HTTP {resp.status}"
        except (OSError, http.client.HTTPException) as exc:
            last_err = str(exc)
        finally:
            if conn is not None:
                conn.close()
        time.sleep(0.05)
    raise TimeoutError(
        f"HTTP service at http://{host}:{port}{path} did not become ready: {last_err}"
    )


def _container_matches_service(container_name: str, service_name: str) -> bool:
    if container_name == service_name:
        return True
    if container_name.endswith(service_name):
        prefix = container_name[: -len(service_name)]
        return prefix.endswith("-") or prefix.endswith("_")
    return False


def _self_cgroup_v2_path() -> str | None:
    try:
        raw = Path("/proc/self/cgroup").read_text(encoding="utf-8")
    except OSError:
        return None
    for line in raw.splitlines():
        if line.startswith("0::"):
            return line[3:].strip()
    return None


def _parse_smaps_rollup(pid: int) -> tuple[int, int, int] | None:
    try:
        raw = Path(f"/proc/{pid}/smaps_rollup").read_text(encoding="utf-8")
    except OSError:
        return None
    pss_kb: int | None = None
    priv_clean_kb = 0
    priv_dirty_kb = 0
    rss_kb = 0
    for line in raw.splitlines():
        parts = line.split()
        if len(parts) < 2:
            continue
        key, val_s = parts[0], parts[1]
        if not val_s.isdigit():
            continue
        val = int(val_s)
        if key == "Pss:":
            pss_kb = val
        elif key == "Private_Clean:":
            priv_clean_kb = val
        elif key == "Private_Dirty:":
            priv_dirty_kb = val
        elif key == "Rss:":
            rss_kb = val
    if pss_kb is None:
        return None
    return (pss_kb * 1024, (priv_clean_kb + priv_dirty_kb) * 1024, rss_kb * 1024)


def ram_gb_seconds(pss_bytes: int, elapsed_seconds: float) -> float:
    """Integrate simultaneous PSS in the host collector's decimal GB·s."""
    if not math.isfinite(elapsed_seconds) or elapsed_seconds <= 0:
        return 0.0
    return pss_bytes * elapsed_seconds / 1_000_000_000


def _parse_proc_stat(pid: int, ticks_per_sec: float) -> tuple[float, float, int] | None:
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return None
    return process_cpu_sample(raw, ticks_per_sec)


def process_cpu_sample(
    raw: str, ticks_per_sec: float
) -> tuple[float, float, int] | None:
    """Read own ticks and start time. Children have separate process identities."""
    if not math.isfinite(ticks_per_sec) or ticks_per_sec <= 0:
        return None
    rparen = raw.rfind(")")
    if rparen < 0:
        return None
    fields = raw[rparen + 1 :].split()
    if len(fields) <= 19:
        return None
    try:
        utime = int(fields[11])
        stime = int(fields[12])
        starttime = int(fields[19])
    except ValueError:
        return None
    if min(utime, stime, starttime) < 0:
        return None
    return (utime / ticks_per_sec, stime / ticks_per_sec, starttime)


def _parse_cgroup_cpu_stat(cg_dir: Path) -> tuple[float, float] | None:
    try:
        raw = (cg_dir / "cpu.stat").read_text(encoding="utf-8")
    except OSError:
        return None
    user_usec: int | None = None
    sys_usec: int | None = None
    for line in raw.splitlines():
        parts = line.split()
        if len(parts) < 2 or not parts[1].isdigit():
            continue
        if parts[0] == "user_usec":
            user_usec = int(parts[1])
        elif parts[0] == "system_usec":
            sys_usec = int(parts[1])
    if user_usec is None or sys_usec is None:
        return None
    return (user_usec / 1_000_000.0, sys_usec / 1_000_000.0)


def _collect_container_pids(
    state_pid: int,
    cgroup_path: str | None,
) -> tuple[set[int], Path | None]:
    pids: set[int] = set()
    self_cg = _self_cgroup_v2_path()
    if cgroup_path:
        trimmed = cgroup_path.strip()
        if (
            trimmed
            and trimmed != "/"
            and self_cg
            and not Path(self_cg).is_relative_to(trimmed)
            and not Path(trimmed).is_relative_to(self_cg)
        ):
            cg_dir = Path("/sys/fs/cgroup") / trimmed.lstrip("/")
            try:
                # cpu.stat includes descendants, so memory must cover those too.
                for procs_file in cg_dir.rglob("cgroup.procs"):
                    raw = procs_file.read_text(encoding="utf-8")
                    pids.update(int(s) for s in raw.splitlines() if s.isdigit())
                if state_pid in pids and os.getpid() not in pids:
                    return (pids, cg_dir)
            except OSError:
                pass
            pids.clear()

    if state_pid <= 0:
        return (pids, None)
    pids.add(state_pid)

    try:
        host_ns = os.readlink("/proc/self/ns/pid")
        container_ns = os.readlink(f"/proc/{state_pid}/ns/pid")
    except OSError:
        host_ns = ""
        container_ns = ""

    if host_ns and container_ns and host_ns != container_ns:
        try:
            for entry in os.listdir("/proc"):
                if not entry.isdigit():
                    continue
                try:
                    if os.readlink(f"/proc/{entry}/ns/pid") == container_ns:
                        pids.add(int(entry))
                except OSError:
                    continue
        except OSError:
            return (pids, None)

    stack = list(pids)
    while stack:
        pid = stack.pop()
        task_root = Path(f"/proc/{pid}/task")
        try:
            tasks = list(task_root.iterdir())
        except OSError:
            continue
        for task in tasks:
            try:
                children = (task / "children").read_text(encoding="utf-8").split()
            except OSError:
                continue
            for token in children:
                if token.isdigit():
                    child_pid = int(token)
                    if child_pid not in pids:
                        pids.add(child_pid)
                        stack.append(child_pid)

    return (pids, None)


def observed_image(info: dict[str, Any], service: dict[str, Any]) -> str:
    """Prove the declared pin using the inspected image digest or local ID."""
    digest = str(service["image_digest"])
    if (
        not re.fullmatch(r"sha256:[a-f0-9]{64}", digest)
        or digest == "sha256:" + "0" * 64
        or digest not in (info.get("image_digest"), info.get("image_id"))
    ):
        raise RuntimeError(f"unverified image {digest} on {info.get('name')}")
    return digest


def verify_disjoint_services(workload: list[dict[str, Any]]) -> None:
    """Reject duplicate roots and overlapping CPU charges before any addition."""
    roots = {os.getpid()}
    groups: list[Path] = []
    for service in workload:
        root = int(service["pid"])
        if root <= 1 or root in roots:
            raise RuntimeError(f"invalid or overlapping service PID {root}")
        roots.add(root)
        path = service.get("cgroup_path")
        if path:
            group = Path(path)
            if any(
                group.is_relative_to(other) or other.is_relative_to(group)
                for other in groups
            ):
                raise RuntimeError(f"overlapping service cgroups at {group}")
            groups.append(group)


def inspect_pod_containers(runtime: str, pod_name: str) -> list[dict[str, Any]]:
    """Inspect all containers inside `pod_name` via `podman pod inspect`."""
    proc = subprocess.run(
        [runtime, "pod", "inspect", pod_name, "--format", "{{json .Containers}}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"{runtime} pod inspect {pod_name} failed: {proc.stderr.strip()}"
        )
    entries = json.loads(proc.stdout or "[]")
    if not isinstance(entries, list) or not entries:
        raise RuntimeError(f"empty pod inventory for {pod_name}")
    ids = {str(entry["Id"]) for entry in entries}
    ins = subprocess.run(
        [runtime, "inspect", *sorted(ids), "--format", "json"],
        capture_output=True,
        text=True,
        check=False,
    )
    if ins.returncode != 0:
        raise RuntimeError(f"{runtime} inspect failed: {ins.stderr.strip()}")
    parsed = json.loads(ins.stdout or "[]")
    if {item.get("Id") for item in parsed} != ids or len(parsed) != len(ids):
        raise RuntimeError(f"incomplete inspection of {pod_name}")
    results: list[dict[str, Any]] = []
    for item in parsed:
        state = item.get("State") or {}
        name = str(item["Name"]).lstrip("/")
        is_infra = bool(item.get("IsInfra", name.endswith("-infra")))
        image_id = str(item.get("Image") or "").removeprefix("sha256:")
        results.append(
            {
                "id": str(item["Id"]),
                "name": name,
                "state": str(state.get("Status") or ""),
                "pid": int(state.get("Pid") or 0),
                "cgroup_path": state.get("CgroupPath") or None,
                "is_infra": is_infra,
                "image_digest": item.get("ImageDigest") or None,
                "image_id": f"sha256:{image_id}" if image_id else None,
            }
        )
    return results


def create_pod(runtime: str, pod_name: str, network: str = "host") -> None:
    """Create a rootless pod with the benchmark run label stamped when configured."""
    install_sigterm_handler()
    cmd = [runtime, "pod", "create", "--name", pod_name, f"--network={network}"]
    run_label = os.environ.get(BENCH_POD_RUN_ENV)
    if run_label:
        cmd.extend(["--label", f"{BENCH_POD_RUN_LABEL}={run_label}"])
    _register_active_pod(runtime, pod_name)
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        _unregister_active_pod(runtime, pod_name)
        raise RuntimeError(
            f"{runtime} pod create {pod_name} failed: {proc.stderr.strip()}"
        )


def start_container(
    runtime: str,
    *,
    pod_name: str,
    name: str,
    image: str,
    env: dict[str, str] | None = None,
    command: list[str] | None = None,
    extra_args: list[str] | None = None,
) -> str:
    """Start one detached container inside `pod_name` with benchmark labels."""
    cmd = [
        runtime,
        "run",
        "-d",
        "--rm",
        "--stop-timeout",
        "1",
        "--pod",
        pod_name,
        "--name",
        name,
        "--label",
        f"{BENCH_POD_NAME_LABEL}={pod_name}",
    ]
    run_label = os.environ.get(BENCH_POD_RUN_ENV)
    if run_label:
        cmd.extend(["--label", f"{BENCH_POD_RUN_LABEL}={run_label}"])
    if env:
        for k, v in env.items():
            cmd.extend(["-e", f"{k}={v}"])
    if extra_args:
        cmd.extend(extra_args)
    if hasattr(os, "sched_getaffinity"):
        cpus = sorted(os.sched_getaffinity(0))
        if len(cpus) < (os.cpu_count() or 0):
            cmd.extend(["--cpuset-cpus", ",".join(map(str, cpus))])
    cmd.append(image)
    if command:
        cmd.extend(command)
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"{runtime} run {name} failed: {proc.stderr.strip()}")
    return proc.stdout.strip()


def _list_containers_by_filters(runtime: str, filters: list[str]) -> list[str]:
    seen: set[str] = set()
    ids: list[str] = []
    for filt in filters:
        proc = subprocess.run(
            [runtime, "ps", "-a", "--filter", filt, "--format", "{{.ID}}"],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            continue
        for line in (proc.stdout or "").splitlines():
            cid = line.strip()
            if cid and cid not in seen:
                seen.add(cid)
                ids.append(cid)
    return ids


def teardown_pod(runtime: str, pod_name: str) -> int:
    """Force-remove a pod, its containers, and anonymous volumes; return survivors."""
    _unregister_active_pod(runtime, pod_name)
    if "podman" in os.path.basename(runtime):
        cids = _list_containers_by_filters(runtime, [f"pod={pod_name}"])
        if cids:
            subprocess.run(
                [runtime, "rm", "-f", "--volumes", "-t", "0", *cids],
                capture_output=True,
                text=True,
                check=False,
            )
        subprocess.run(
            [runtime, "pod", "rm", "-f", "-t", "0", pod_name],
            capture_output=True,
            text=True,
            check=False,
        )
        exists = subprocess.run(
            [runtime, "pod", "exists", pod_name],
            capture_output=True,
            text=True,
            check=False,
        )
        remaining = len(_list_containers_by_filters(runtime, [f"pod={pod_name}"]))
        return max(1 if exists.returncode == 0 else 0, remaining)

    docker_filters = [f"label={BENCH_POD_NAME_LABEL}={pod_name}", f"network={pod_name}"]
    cids = _list_containers_by_filters(runtime, docker_filters)
    if cids:
        subprocess.run(
            [runtime, "rm", "-f", "--volumes", *cids],
            capture_output=True,
            text=True,
            check=False,
        )
    subprocess.run(
        [runtime, "network", "rm", pod_name],
        capture_output=True,
        text=True,
        check=False,
    )
    return len(_list_containers_by_filters(runtime, docker_filters))


class PodTelemetryTracker:
    """Sum `sum(PSS)` and monotonic CPU across primary and sidecar containers."""

    def __init__(
        self,
        runtime: str,
        pod_name: str,
        *,
        deployment_shape: str,
        executable: str,
        image_digest: str,
        services: list[dict[str, Any]],
        effective_options: dict[str, str] | None = None,
        unavailable_hosted_features: list[str] | None = None,
    ) -> None:
        """Attach to an active pod and capture the baseline telemetry snapshot."""
        self.runtime = runtime
        self.pod_name = pod_name
        self.deployment_shape = deployment_shape
        self.executable = executable
        self.image_digest = image_digest
        self.services = services
        self.effective_options = dict(effective_options or {})
        self.unavailable_hosted_features = list(unavailable_hosted_features or [])
        self._ticks_per_sec = (
            float(os.sysconf("SC_CLK_TCK")) if hasattr(os, "sysconf") else 100.0
        )
        self._accumulators: dict[str, dict[str, Any]] = {}
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._sampling_failure: Exception | None = None
        self._workload = [
            info
            for info in inspect_pod_containers(runtime, pod_name)
            if not info["is_infra"]
        ]
        verify_disjoint_services(self._workload)
        self._roots: dict[str, tuple[int, int]] = {}
        self._cpus = (
            os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
        )
        if self._cpus is not None:
            self.effective_options["allowed_cpus"] = ",".join(
                map(str, sorted(self._cpus))
            )
        for info in self._workload:
            matches = [
                s
                for s in services
                if _container_matches_service(info["name"], s["name"])
            ]
            if len(matches) != 1 or info["state"] != "running":
                raise RuntimeError(f"unaccounted service {info['name']}")
            service = matches[0]
            info["service"] = service
            info["verified_image"] = observed_image(info, service)
            pid = int(info["pid"])
            stat = _parse_proc_stat(pid, self._ticks_per_sec)
            if stat is None or service["name"] in self._roots:
                raise RuntimeError(f"missing or duplicate service {service['name']}")
            self._roots[service["name"]] = (pid, stat[2])
        for service in services:
            if service.get("required", True) and service["name"] not in self._roots:
                raise RuntimeError(f"missing required service {service['name']}")
        self.effective_options["resource_window"] = "ready-through-final-sample"
        self.reset_window()

    def reset_window(self) -> None:
        """Reset monotonic baselines for the next warm trial."""
        self.stop_sampling()
        self._accumulators.clear()
        self._peak_total_pss = 0
        self._ram_gb_seconds = 0.0
        self._memory_samples = 0
        self._last_sample_ts = time.monotonic()
        self._sampling_failure = None
        self._sample_internal(is_baseline=True)

    def start_sampling(self, *, warm: bool) -> None:
        """Sample local kernel counters on the host's cadence, off the HTTP path."""
        if self._thread is not None:
            raise RuntimeError("pod sampler already active")
        interval = 0.015 if warm else 0.025
        self._stop.clear()

        def run() -> None:
            try:
                while not self._stop.wait(interval):
                    self._sample_internal(is_baseline=False)
            except Exception as exc:
                self._sampling_failure = exc

        self._thread = threading.Thread(target=run, daemon=True)
        self._thread.start()

    def stop_sampling(self) -> None:
        """Join the collector before resetting its state or destroying the pod."""
        if self._thread is not None:
            self._stop.set()
            self._thread.join()
            self._thread = None

    def service_pid(self, name: str) -> int:
        """Return the root PID bound to this service at attachment."""
        return self._roots[name][0]

    def service_processes(self, name: str) -> set[int]:
        """Resolve the current host processes of a single service."""
        info = next(c for c in self._workload if c["service"]["name"] == name)
        pids, _ = _collect_container_pids(info["pid"], info.get("cgroup_path"))
        return pids

    def _sample_internal(self, *, is_baseline: bool) -> int:
        now = time.monotonic()
        dt = max(0.0, now - self._last_sample_ts) if not is_baseline else 0.0
        self._last_sample_ts = now

        simultaneous_pss = 0
        accounted_pids = {os.getpid()}
        for info in self._workload:
            service = info["service"]
            svc_name = service["name"]
            pids, cg_dir = _collect_container_pids(
                int(info["pid"]), info.get("cgroup_path")
            )
            if not accounted_pids.isdisjoint(pids):
                raise RuntimeError(f"overlapping process tree for {svc_name}")
            accounted_pids.update(pids)
            c_pss = 0
            c_uss = 0
            proc_cpu: dict[tuple[int, int], tuple[float, float]] = {}
            for pid in pids:
                mem = _parse_smaps_rollup(pid)
                if mem is not None:
                    c_pss += mem[0]
                    c_uss += mem[1]
                st = _parse_proc_stat(pid, self._ticks_per_sec)
                if st is not None:
                    proc_cpu[(pid, st[2])] = (st[0], st[1])
                    if self._cpus is not None:
                        try:
                            if not os.sched_getaffinity(pid) <= self._cpus:
                                raise RuntimeError(
                                    f"unbounded CPU affinity: {svc_name}"
                                )
                        except ProcessLookupError:
                            # A child can exit between /proc/stat and the CPU check.
                            continue

            if self._roots[svc_name] not in proc_cpu:
                raise RuntimeError(f"service process exited or changed for {svc_name}")
            simultaneous_pss += c_pss
            cpu_source = "proc-pid-namespace"
            cg_cpu = _parse_cgroup_cpu_stat(cg_dir) if cg_dir is not None else None
            if cg_cpu is not None:
                cpu_source = "dedicated-cgroup-v2"

            acc = self._accumulators.get(svc_name)
            if acc is None:
                acc = {
                    "name": svc_name,
                    "role": service["role"],
                    "executable": service["executable"],
                    "image_digest": info["verified_image"],
                    "peak_sum_pss_bytes": 0,
                    "peak_sum_uss_bytes": 0,
                    "seen_pids": set(),
                    "cpu_source": cpu_source,
                    "cgroup_baseline": cg_cpu if is_baseline else (0.0, 0.0),
                    "cgroup_latest": cg_cpu or (0.0, 0.0),
                    "proc_baseline": dict(proc_cpu) if is_baseline else {},
                    "proc_high_water": dict(proc_cpu),
                }
                self._accumulators[svc_name] = acc

            acc["peak_sum_pss_bytes"] = max(acc["peak_sum_pss_bytes"], c_pss)
            acc["peak_sum_uss_bytes"] = max(acc["peak_sum_uss_bytes"], c_uss)
            acc["seen_pids"].update(proc_cpu)
            if acc["cpu_source"] != cpu_source:
                raise RuntimeError(f"CPU accounting source changed for {svc_name}")
            if cg_cpu is not None:
                acc["cgroup_latest"] = (
                    max(acc["cgroup_latest"][0], cg_cpu[0]),
                    max(acc["cgroup_latest"][1], cg_cpu[1]),
                )
            else:
                hw = acc["proc_high_water"]
                for key, (u_s, s_s) in proc_cpu.items():
                    prev_u, prev_s = hw.get(key, (0.0, 0.0))
                    hw[key] = (max(prev_u, u_s), max(prev_s, s_s))

        self._peak_total_pss = max(self._peak_total_pss, simultaneous_pss)
        self._memory_samples += 1
        self._ram_gb_seconds += ram_gb_seconds(simultaneous_pss, dt)
        return simultaneous_pss

    def snapshot_evidence(self, *, surviving_containers: int = 0) -> dict[str, Any]:
        """Take a final sample and emit a `ContainerPodEvidence`-compatible dict."""
        self.stop_sampling()
        if self._sampling_failure is not None:
            raise RuntimeError("pod sampling failed") from self._sampling_failure
        self._sample_internal(is_baseline=False)
        per_container: dict[str, dict[str, Any]] = {}
        total_u = 0.0
        total_s = 0.0
        total_pids: set[tuple[int, int]] = set()

        for svc_name, acc in sorted(self._accumulators.items()):
            if acc["cpu_source"] == "dedicated-cgroup-v2" and acc["cgroup_baseline"]:
                bu, bs = acc["cgroup_baseline"]
                lu, ls = acc["cgroup_latest"]
                u_delta = max(0.0, lu - bu)
                s_delta = max(0.0, ls - bs)
            else:
                u_delta = 0.0
                s_delta = 0.0
                base = acc["proc_baseline"]
                for key, (hu, hs) in acc["proc_high_water"].items():
                    bu, bs = base.get(key, (0.0, 0.0))
                    u_delta += max(0.0, hu - bu)
                    s_delta += max(0.0, hs - bs)
            total_u += u_delta
            total_s += s_delta
            total_pids.update(acc["seen_pids"])
            per_container[svc_name] = {
                "name": acc["name"],
                "role": acc["role"],
                "executable": acc["executable"],
                "image_digest": acc["image_digest"],
                "peak_sum_pss_bytes": int(acc["peak_sum_pss_bytes"]),
                "peak_sum_uss_bytes": int(acc["peak_sum_uss_bytes"]),
                "cpu_user_seconds": u_delta,
                "cpu_system_seconds": s_delta,
                "cpu_total_seconds": u_delta + s_delta,
                "processes_observed": len(acc["seen_pids"]),
                "cpu_source": acc["cpu_source"],
            }

        return {
            "deployment_shape": self.deployment_shape,
            "pod_name": self.pod_name,
            "executable": self.executable,
            "image_digest": self.image_digest,
            "effective_options": self.effective_options,
            "unavailable_hosted_features": self.unavailable_hosted_features,
            "accounted_containers": sorted(per_container.keys()),
            "omitted_children": [],
            "missing_required_services": [],
            "per_container": per_container,
            "total_peak_sum_pss_bytes": int(self._peak_total_pss),
            "total_ram_gb_seconds": self._ram_gb_seconds,
            "total_cpu_user_seconds": total_u,
            "total_cpu_system_seconds": total_s,
            "total_cpu_total_seconds": total_u + total_s,
            "total_processes_observed": len(total_pids),
            "memory_samples": self._memory_samples,
            "surviving_containers": surviving_containers,
        }


class _ProxyHandler(BaseHTTPRequestHandler, ABC):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True
    _upstream: http.client.HTTPConnection | None = None
    _target: tuple[str, int, str] | None = None

    def log_message(self, format: str, *args: object) -> None:
        del format, args

    def finish(self) -> None:
        if self._upstream is not None:
            self._upstream.close()
        super().finish()

    def _relay(
        self,
        pg_host: str,
        pg_port: int,
        host: str,
        path: str,
        reverse: LocalReverseProxy | None = None,
    ) -> None:
        # Keep one upstream connection per downstream client and origin.
        # A warm trial may replace the Proving ground on the same proxy.
        target = (pg_host, pg_port, host)
        if self._upstream is None or target != self._target:
            if self._upstream is not None:
                self._upstream.close()
            self._upstream = http.client.HTTPConnection(pg_host, pg_port, timeout=30)
            self._target = target
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length > 0 else None
        headers = {
            k: v
            for k, v in self.headers.items()
            if k.lower() not in ("proxy-connection", "connection", "keep-alive", "host")
        }
        headers["Host"] = host
        self._upstream.request(self.command, path, body=body, headers=headers)
        response = self._upstream.getresponse()
        payload = response.read()
        if reverse is not None and self.command == "GET":
            reverse.record_response(host, path, response.status, payload)
        self.send_response(response.status, response.reason)
        for key, value in response.getheaders():
            low = key.lower()
            if low in ("transfer-encoding", "connection", "content-length"):
                continue
            if low == "location" and reverse is not None:
                location = urlsplit(value)
                if location.scheme in ("http", "https") and location.netloc:
                    value = reverse.wrap_url(value)
                elif value.startswith("/"):
                    value = f"{reverse.HOST_PREFIX}{host}{value}"
            self.send_header(key, value)
        size = response.getheader("Content-Length") if self.command == "HEAD" else None
        self.send_header("Content-Length", size or str(len(payload)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(payload)

    @abstractmethod
    def _forward(self) -> None:
        """Resolve this request through the selected local proxy."""

    def do_GET(self) -> None:
        self._forward()

    def do_HEAD(self) -> None:
        self._forward()

    def do_POST(self) -> None:
        self._forward()


class LocalForwardProxy:
    """In-process loopback HTTP forward proxy routing Proving ground hosts."""

    def __init__(self, pg_host: str, pg_port: int) -> None:
        """Start a loopback forward proxy targeting `(pg_host, pg_port)`."""
        self._target_lock = threading.Lock()
        self._pg_host = pg_host
        self._pg_port = pg_port
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), self._make_handler())
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(
            target=self._server.serve_forever, args=(0.01,), daemon=True
        )
        self._thread.start()

    def set_target(self, pg_host: str, pg_port: int) -> None:
        """Update the Proving ground target address dynamically (for warm sessions)."""
        with self._target_lock:
            self._pg_host = pg_host
            self._pg_port = pg_port

    def _get_target(self) -> tuple[str, int]:
        with self._target_lock:
            return (self._pg_host, self._pg_port)

    @property
    def url(self) -> str:
        """Loopback proxy URL (`http://127.0.0.1:<port>`)."""
        return f"http://127.0.0.1:{self.port}"

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        proxy_self = self

        class _ForwardHandler(_ProxyHandler):
            def _forward(self) -> None:
                pg_host, pg_port = proxy_self._get_target()
                parsed = urlsplit(self.path)
                path = parsed.path or "/"
                if parsed.query:
                    path = f"{path}?{parsed.query}"
                host = (
                    parsed.netloc or self.headers.get("Host") or f"{pg_host}:{pg_port}"
                )
                self._relay(pg_host, pg_port, host, path)

        return _ForwardHandler

    def close(self) -> None:
        """Stop the local forward proxy thread cleanly."""
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2.0)


def detect_non_loopback_ipv4() -> str:
    """Return a local non-loopback IPv4 interface address on this host.

    Used by container scaffolds whose unmodified upstream SSRF guard rejects
    `127.0.0.0/8` even when `WEBCLAW_ALLOW_CIDRS` is set (`webclaw-server`).
    """
    udp_err: OSError | None = None
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            sock.connect(("192.0.2.1", 80))
            candidate = str(sock.getsockname()[0])
            if candidate and not candidate.startswith("127."):
                return candidate
    except OSError as exc:
        udp_err = exc
    proc = subprocess.run(
        ["hostname", "-I"],
        capture_output=True,
        text=True,
        check=False,
    )
    for token in proc.stdout.split():
        if "." in token and not token.startswith("127."):
            return token
    raise RuntimeError(
        f"unable to determine a non-loopback host IPv4 address (udp probe: {udp_err})"
    )


class LocalReverseProxy:
    """Host-local reverse proxy translating `/__gf_host/<netloc>/...` to Proving ground.

    Restricts client connections strictly to the host itself (`bind_ip` or
    `127.0.0.1`) so unmodified upstream containers with strict loopback SSRF
    guards (`webclaw-server`) can reach the local Proving ground without
    exposing any external listener.
    """

    HOST_PREFIX = "/__gf_host/"

    def __init__(
        self,
        pg_host: str,
        pg_port: int,
        bind_ip: str | None = None,
        default_host: str | None = None,
    ) -> None:
        """Start the host-local reverse proxy targeting `(pg_host, pg_port)`."""
        self._target_lock = threading.Lock()
        self._pg_host = pg_host
        self._pg_port = pg_port
        self._default_host = default_host
        self._responses: dict[tuple[str, str], tuple[int, bytes]] = {}
        self.bind_ip = bind_ip or detect_non_loopback_ipv4()
        self._allowed_clients = {self.bind_ip, "127.0.0.1"}
        self._server = ThreadingHTTPServer((self.bind_ip, 0), self._make_handler())
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(
            target=self._server.serve_forever, args=(0.01,), daemon=True
        )
        self._thread.start()

    def set_target(
        self,
        pg_host: str,
        pg_port: int,
        *,
        default_host: str | None = None,
    ) -> None:
        """Update the Proving ground target address dynamically (for warm sessions)."""
        with self._target_lock:
            self._pg_host = pg_host
            self._pg_port = pg_port
            self._default_host = default_host
            self._responses.clear()

    def record_response(
        self, host: str, path: str, status: int, payload: bytes
    ) -> None:
        """Keep the original response until its serial client consumes it."""
        with self._target_lock:
            self._responses[(host, path)] = status, payload

    def take_response(self, url: str) -> tuple[int, bytes]:
        """Consume the exact response or report unknown status without a re-fetch."""
        parsed = urlsplit(url)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"
        with self._target_lock:
            return self._responses.pop((parsed.netloc, path), (0, b""))

    def _get_target(self) -> tuple[str, int, str | None]:
        with self._target_lock:
            return (self._pg_host, self._pg_port, self._default_host)

    @property
    def origin(self) -> str:
        """Reverse proxy origin (`http://<bind_ip>:<port>`)."""
        return f"http://{self.bind_ip}:{self.port}"

    def wrap_direct_url(self, target_url: str) -> str:
        """Rewrite scheme/netloc to the reverse proxy, keeping root-relative paths."""
        parsed = urlsplit(target_url)
        return urlunsplit(
            (
                "http",
                f"{self.bind_ip}:{self.port}",
                parsed.path or "/",
                parsed.query,
                "",
            )
        )

    def wrap_url(self, target_url: str) -> str:
        """Encode `target_url` into a reverse-proxy URL preserving its `Host` header."""
        parsed = urlsplit(target_url)
        path = parsed.path or "/"
        proxied_path = f"{self.HOST_PREFIX}{parsed.netloc}{path}"
        return urlunsplit(
            ("http", f"{self.bind_ip}:{self.port}", proxied_path, parsed.query, "")
        )

    def unwrap_url(
        self, proxied_url: str, *, fallback_scheme: str, fallback_netloc: str
    ) -> str:
        """Restore a canonical Proving ground URL from a reverse-proxy URL."""
        parsed = urlsplit(proxied_url)
        if parsed.netloc == f"{self.bind_ip}:{self.port}" and parsed.path.startswith(
            self.HOST_PREFIX
        ):
            rest = parsed.path[len(self.HOST_PREFIX) :]
            if "/" in rest:
                host_part, real_path = rest.split("/", 1)
                real_path = "/" + real_path
            else:
                host_part, real_path = rest, "/"
            netloc = unquote(host_part) or fallback_netloc
            return urlunsplit((fallback_scheme, netloc, real_path, parsed.query, ""))
        if parsed.netloc == f"{self.bind_ip}:{self.port}":
            return urlunsplit(
                (fallback_scheme, fallback_netloc, parsed.path or "/", parsed.query, "")
            )
        return proxied_url

    def _make_handler(self) -> type[BaseHTTPRequestHandler]:
        proxy_self = self

        class _ReverseHandler(_ProxyHandler):
            def _forward(self) -> None:
                if self.client_address[0] not in proxy_self._allowed_clients:
                    self.send_response(403, "Forbidden")
                    self.send_header("Content-Length", "0")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    return
                pg_host, pg_port, default_host = proxy_self._get_target()
                parsed = urlsplit(self.path)
                req_path = parsed.path or "/"
                host_header = default_host or f"{pg_host}:{pg_port}"
                if req_path.startswith(proxy_self.HOST_PREFIX):
                    rest = req_path[len(proxy_self.HOST_PREFIX) :]
                    if "/" in rest:
                        host_part, real_path = rest.split("/", 1)
                        req_path = "/" + real_path
                    else:
                        host_part, req_path = rest, "/"
                    decoded_host = unquote(host_part)
                    if decoded_host:
                        host_header = decoded_host
                target_path = (
                    req_path if not parsed.query else f"{req_path}?{parsed.query}"
                )
                self._relay(pg_host, pg_port, host_header, target_path, proxy_self)

        return _ReverseHandler

    def close(self) -> None:
        """Stop the host-local reverse proxy thread cleanly."""
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2.0)
