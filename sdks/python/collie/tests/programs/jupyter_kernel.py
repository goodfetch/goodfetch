"""Helpers for launching isolated Jupyter kernels in Python SDK tests.

Starting `ipykernel_launcher` over default TCP allocates five ephemeral ports in
the parent, closes them, writes them to the connection file, and spawns the
kernel subprocess to re-bind them with a single attempt each. Under parallel
`pytest-xdist` workers and browser processes, another process can claim one of
those ephemeral ports in the gap, causing `zmq.error.ZMQError: Address already
in use` and `Kernel died before replying to kernel_info`.

On POSIX, using private per-kernel Unix domain sockets (`transport="ipc"`) in a
short temporary directory eliminates the TCP bind TOCTOU race altogether. On
Windows (or when `sun_path` would exceed 96 bytes), TCP startup retries on bind
collisions. In every mode, kernel subprocess stderr is captured to a file and
surfaced on startup or execution failures.
"""

from __future__ import annotations

import contextlib
import sys
import tempfile
from pathlib import Path
from typing import TYPE_CHECKING, Literal

from jupyter_client.manager import KernelManager

if TYPE_CHECKING:
    from collections.abc import Generator, Mapping, Sequence

    from jupyter_client.blocking.client import BlockingKernelClient

MAX_IPC_SOCKET_PATH_BYTES = 96
"""Upper bound on IPC socket path bytes (safely below macOS 104 / Linux 108)."""

TCP_BIND_RETRY_ATTEMPTS = 3
"""Maximum TCP kernel launch attempts when hitting a ZMQ bind collision."""


def _kernel_exit_code(km: KernelManager) -> int | None:
    """Returns the kernel subprocess exit code if a process was spawned."""
    provisioner = km.provisioner
    if provisioner is None:
        return None
    process = getattr(provisioner, "process", None)
    if process is None:
        return None
    poll = getattr(process, "poll", None)
    if callable(poll):
        poll()
    returncode = getattr(process, "returncode", None)
    return returncode if isinstance(returncode, int) else None


def _read_kernel_stderr(stderr_path: Path) -> str:
    """Reads captured kernel subprocess stderr for failure diagnostics."""
    if not stderr_path.exists():
        return ""
    return stderr_path.read_text("utf-8", errors="replace").strip()


def _is_tcp_port_conflict(stderr_text: str) -> bool:
    """Whether kernel stderr reports a ZMQ TCP bind collision."""
    return "Address already in use" in stderr_text or "WSAEADDRINUSE" in stderr_text


def _shutdown_kernel(
    km: KernelManager, kc: BlockingKernelClient | None, *, now: bool
) -> None:
    """Stops kernel client channels and shuts down the kernel manager."""
    try:
        if kc is not None:
            kc.stop_channels()
    finally:
        try:
            km.shutdown_kernel(now=now)
        except Exception:
            km.shutdown_kernel(now=True)


@contextlib.contextmanager
def running_jupyter_kernel(
    kernel_env: Mapping[str, str],
    work_dir: Path,
    *,
    timeout: float = 90.0,
    argv: Sequence[str] | None = None,
    prefer_ipc: bool = True,
) -> Generator[BlockingKernelClient, None, None]:
    """Starts an `ipykernel_launcher` kernel, yielding its ready blocking client.

    Args:
        kernel_env: Environment variables for the kernel subprocess.
        work_dir: Directory where per-attempt kernel stderr logs are written.
        timeout: Seconds to wait for the kernel to answer `kernel_info`.
        argv: Optional kernelspec argv override; defaults to launching
            `ipykernel_launcher` with `sys.executable`.
        prefer_ipc: When true on POSIX and the socket prefix fits within
            `MAX_IPC_SOCKET_PATH_BYTES`, uses `transport="ipc"`.

    Yields:
        A started `BlockingKernelClient` ready to execute cells.

    Raises:
        RuntimeError: The kernel failed to start or become ready; includes the
            transport, subprocess exit code, and captured kernel stderr.
    """
    kernel_argv = (
        list(argv)
        if argv is not None
        else [
            sys.executable,
            "-m",
            "ipykernel_launcher",
            "-f",
            "{connection_file}",
        ]
    )
    env_dict = dict(kernel_env)
    with contextlib.ExitStack() as stack:
        transport: Literal["ipc", "tcp"] = "tcp"
        ipc_prefix: str | None = None
        if prefer_ipc and sys.platform != "win32":
            ipc_dir = stack.enter_context(tempfile.TemporaryDirectory(prefix="gfnb-"))
            candidate = str(Path(ipc_dir) / "k")
            if len(f"{candidate}-99".encode()) <= MAX_IPC_SOCKET_PATH_BYTES:
                transport = "ipc"
                ipc_prefix = candidate

        max_attempts = 1 if transport == "ipc" else TCP_BIND_RETRY_ATTEMPTS
        for attempt in range(max_attempts):
            stderr_path = work_dir / f"jupyter-kernel-{attempt}.stderr"
            km = (
                KernelManager(kernel_name="python3", transport="ipc", ip=ipc_prefix)
                if transport == "ipc" and ipc_prefix is not None
                else KernelManager(kernel_name="python3")
            )
            assert km.kernel_spec is not None
            km.kernel_spec.argv = list(kernel_argv)
            kc: BlockingKernelClient | None = None
            kernel_started = False
            try:
                with stderr_path.open("w+b") as stderr_file:
                    km.start_kernel(env=env_dict, stderr=stderr_file)
                kernel_started = True
                kc = km.client()
                kc.start_channels()
                kc.wait_for_ready(timeout=timeout)
            except Exception as exc:
                exit_code = _kernel_exit_code(km)
                if kernel_started:
                    _shutdown_kernel(km, kc, now=True)
                stderr_text = _read_kernel_stderr(stderr_path)
                if (
                    transport == "tcp"
                    and attempt + 1 < max_attempts
                    and _is_tcp_port_conflict(stderr_text)
                ):
                    continue
                msg = (
                    f"{exc} (transport={transport}, exit_code={exit_code}, "
                    f"kernel stderr:\n{stderr_text or '<empty>'})"
                )
                raise RuntimeError(msg) from exc

            try:
                yield kc
            except Exception as exc:
                stderr_text = _read_kernel_stderr(stderr_path)
                if stderr_text:
                    exc.add_note(f"jupyter kernel stderr:\n{stderr_text}")
                raise
            finally:
                _shutdown_kernel(km, kc, now=False)
            return
