"""Helpers for launching isolated Jupyter kernels in Python SDK tests.

Starting `ipykernel_launcher` over default TCP allocates five ephemeral ports in
the parent, closes them, writes them to the connection file, and spawns the
kernel subprocess to re-bind them with a single attempt each. Under parallel
`pytest-xdist` workers and browser processes, another process can claim one of
those ephemeral ports in the gap, causing `zmq.error.ZMQError: Address already
in use` (POSIX) or `Address in use` / `[WinError 10048]` (Windows) and
`Kernel died before replying to kernel_info`.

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
from typing import TYPE_CHECKING, Literal, Protocol, TypeVar

from jupyter_client.manager import KernelManager

if TYPE_CHECKING:
    from collections.abc import Generator, Mapping, Sequence
    from typing import BinaryIO

    from jupyter_client.blocking.client import BlockingKernelClient

MAX_IPC_SOCKET_PATH_BYTES = 96
"""Upper bound on IPC socket path bytes (safely below macOS 104 / Linux 108)."""

TCP_BIND_RETRY_ATTEMPTS = 3
"""Maximum TCP kernel launch attempts when hitting a ZMQ bind collision."""

_TCP_PORT_CONFLICT_MARKERS: tuple[str, ...] = (
    "address already in use",
    "address in use",
    "wsaeaddrinuse",
    "winerror 10048",
)


class _StoppableClient(Protocol):
    """Subset of `BlockingKernelClient` needed for teardown."""

    def stop_channels(self) -> None:
        """Stops all running client channels."""
        ...


class _KernelClientLike(_StoppableClient, Protocol):
    """Subset of `BlockingKernelClient` used during kernel startup and teardown."""

    def start_channels(self) -> None:
        """Starts the client channels."""
        ...

    def wait_for_ready(self, timeout: float | None = None) -> object:
        """Waits until the kernel answers `kernel_info`."""
        ...


_ClientT_co = TypeVar("_ClientT_co", bound=_KernelClientLike, covariant=True)


class _ShutdownManager(Protocol):
    """Subset of `KernelManager` needed for teardown."""

    def shutdown_kernel(self, now: bool = False, restart: bool = False) -> object:
        """Shuts down the kernel process and cleans up manager resources."""
        ...


class _KernelManagerLike(_ShutdownManager, Protocol[_ClientT_co]):
    """Subset of `KernelManager` used during kernel startup and teardown."""

    @property
    def provisioner(self) -> object:
        """Returns the kernel provisioner when initialized."""
        ...

    def start_kernel(self, *, env: dict[str, str], stderr: BinaryIO) -> object:
        """Starts the kernel subprocess."""
        ...

    def client(self) -> _ClientT_co:
        """Creates a blocking client for this kernel manager."""
        ...


def _select_transport(
    ipc_dir: Path | None,
    *,
    prefer_ipc: bool,
    platform: str = sys.platform,
) -> tuple[Literal["ipc", "tcp"], str | None]:
    """Selects IPC when requested on POSIX and its socket prefix fits `sun_path`."""
    if not prefer_ipc or platform == "win32" or ipc_dir is None:
        return ("tcp", None)
    candidate = str(ipc_dir / "k")
    if len(f"{candidate}-99".encode()) <= MAX_IPC_SOCKET_PATH_BYTES:
        return ("ipc", candidate)
    return ("tcp", None)


def _kernel_exit_code(km: _KernelManagerLike[_KernelClientLike]) -> int | None:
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
    lowered = stderr_text.lower()
    return any(marker in lowered for marker in _TCP_PORT_CONFLICT_MARKERS)


def _shutdown_kernel(
    km: _ShutdownManager, kc: _StoppableClient | None, *, now: bool
) -> None:
    """Stops kernel client channels and shuts down the kernel manager."""
    try:
        if kc is not None:
            kc.stop_channels()
    finally:
        if now:
            km.shutdown_kernel(now=True)
        else:
            try:
                km.shutdown_kernel(now=False)
            except Exception:
                km.shutdown_kernel(now=True)


def _start_kernel_attempt(
    km: _KernelManagerLike[_ClientT_co],
    env_dict: dict[str, str],
    stderr_path: Path,
    *,
    timeout: float,
    transport: Literal["ipc", "tcp"],
    can_retry: bool,
) -> _ClientT_co | None:
    """Starts one kernel attempt, tearing down unconditionally on failure or abort.

    Returns the ready client, or `None` when a retryable TCP bind collision
    occurred and another attempt remains.
    """
    kc: _ClientT_co | None = None
    try:
        with stderr_path.open("w+b") as stderr_file:
            km.start_kernel(env=env_dict, stderr=stderr_file)
        kc = km.client()
        kc.start_channels()
        kc.wait_for_ready(timeout=timeout)
    except BaseException as exc:
        exit_code: int | None = None
        teardown_error: Exception | None = None
        try:
            if isinstance(exc, Exception):
                exit_code = _kernel_exit_code(km)
        finally:
            try:
                _shutdown_kernel(km, kc, now=True)
            except Exception as teardown_exc:
                teardown_error = teardown_exc
        if not isinstance(exc, Exception):
            if teardown_error is not None:
                exc.add_note(
                    f"jupyter kernel teardown error during abort: {teardown_error!r}"
                )
            raise
        stderr_text = _read_kernel_stderr(stderr_path)
        if can_retry and transport == "tcp" and _is_tcp_port_conflict(stderr_text):
            return None
        msg = (
            f"{exc} (transport={transport}, exit_code={exit_code}, "
            f"kernel stderr:\n{stderr_text or '<empty>'})"
        )
        error = RuntimeError(msg)
        if teardown_error is not None:
            error.add_note(
                f"jupyter kernel teardown error during startup failure: "
                f"{teardown_error!r}"
            )
        raise error from exc
    return kc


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
        ipc_dir: Path | None = None
        if prefer_ipc and sys.platform != "win32":
            ipc_dir = Path(
                stack.enter_context(tempfile.TemporaryDirectory(prefix="gfnb-"))
            )
        transport, ipc_prefix = _select_transport(
            ipc_dir, prefer_ipc=prefer_ipc, platform=sys.platform
        )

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
            kc = _start_kernel_attempt(
                km,
                env_dict,
                stderr_path,
                timeout=timeout,
                transport=transport,
                can_retry=attempt + 1 < max_attempts,
            )
            if kc is None:
                continue

            body_exc: BaseException | None = None
            try:
                yield kc
            except BaseException as exc:
                body_exc = exc
                if isinstance(exc, Exception):
                    stderr_text = _read_kernel_stderr(stderr_path)
                    if stderr_text:
                        exc.add_note(f"jupyter kernel stderr:\n{stderr_text}")
                raise
            finally:
                if body_exc is None:
                    _shutdown_kernel(km, kc, now=False)
                else:
                    try:
                        _shutdown_kernel(km, kc, now=False)
                    except Exception as teardown_exc:
                        body_exc.add_note(
                            f"jupyter kernel teardown error: {teardown_exc!r}"
                        )
            return
