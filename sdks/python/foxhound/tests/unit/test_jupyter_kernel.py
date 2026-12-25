"""Pure in-process unit tests for `jupyter_kernel.py` helpers."""

from __future__ import annotations

from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from jupyter_kernel import (
    MAX_IPC_SOCKET_PATH_BYTES,
    _is_tcp_port_conflict,  # pyright: ignore[reportPrivateUsage]
    _select_transport,  # pyright: ignore[reportPrivateUsage]
    _shutdown_kernel,  # pyright: ignore[reportPrivateUsage]
    _start_kernel_attempt,  # pyright: ignore[reportPrivateUsage]
)

if TYPE_CHECKING:
    from typing import BinaryIO


class _FakeProcess:
    """Minimal in-process stand-in for `subprocess.Popen`."""

    def __init__(self, returncode: int | None) -> None:
        self.returncode = returncode
        self.polled = False

    def poll(self) -> int | None:
        self.polled = True
        return self.returncode


class _FakeProvisioner:
    """Minimal in-process stand-in for `KernelProvisionerBase`."""

    def __init__(self, returncode: int | None = None) -> None:
        self.process = _FakeProcess(returncode) if returncode is not None else None


class _FakeClient:
    """Minimal in-process stand-in for `BlockingKernelClient`."""

    def __init__(
        self,
        *,
        start_channels_error: BaseException | None = None,
        wait_error: BaseException | None = None,
        stop_error: Exception | None = None,
    ) -> None:
        self.start_channels_calls = 0
        self.wait_calls = 0
        self.stop_calls = 0
        self._start_channels_error = start_channels_error
        self._wait_error = wait_error
        self._stop_error = stop_error

    def start_channels(self) -> None:
        self.start_channels_calls += 1
        if self._start_channels_error is not None:
            raise self._start_channels_error

    def wait_for_ready(self, timeout: float | None = None) -> None:
        del timeout
        self.wait_calls += 1
        if self._wait_error is not None:
            raise self._wait_error

    def stop_channels(self) -> None:
        self.stop_calls += 1
        if self._stop_error is not None:
            raise self._stop_error


class _FakeManager:
    """Minimal in-process stand-in for `KernelManager`."""

    def __init__(
        self,
        *,
        client: _FakeClient | None = None,
        start_error: BaseException | None = None,
        stderr_bytes: bytes = b"",
        exit_code: int | None = None,
        shutdown_errors: list[Exception | None] | None = None,
    ) -> None:
        self.provisioner: object = _FakeProvisioner(exit_code)
        self.shutdown_calls: list[bool] = []
        self._client = client or _FakeClient()
        self._start_error = start_error
        self._stderr_bytes = stderr_bytes
        self._shutdown_errors = list(shutdown_errors or [])

    def start_kernel(self, *, env: dict[str, str], stderr: BinaryIO) -> None:
        del env
        if self._stderr_bytes:
            stderr.write(self._stderr_bytes)
            stderr.flush()
        if self._start_error is not None:
            raise self._start_error

    def client(self) -> _FakeClient:
        return self._client

    def shutdown_kernel(self, now: bool = False, restart: bool = False) -> None:
        del restart
        self.shutdown_calls.append(now)
        if self._shutdown_errors:
            err = self._shutdown_errors.pop(0)
            if err is not None:
                raise err


@pytest.mark.parametrize(
    "stderr_text",
    [
        pytest.param(
            "zmq.error.ZMQError: Address already in use (addr='tcp://127.0.0.1:34607')",
            id="posix-libzmq",
        ),
        pytest.param(
            "zmq.error.ZMQError: Address in use (addr='tcp://127.0.0.1:54321')",
            id="windows-libzmq",
        ),
        pytest.param(
            "OSError: address in use",
            id="windows-ucrt-lowercase",
        ),
        pytest.param(
            "OSError: [WinError 10048] Only one usage of each socket address",
            id="windows-winerror-10048",
        ),
        pytest.param("WSAEADDRINUSE", id="windows-wsaeaddrinuse-upper"),
        pytest.param("wsaeaddrinuse", id="windows-wsaeaddrinuse-lower"),
    ],
)
def test_is_tcp_port_conflict_matches_posix_and_windows_errors(
    stderr_text: str,
) -> None:
    """Matches POSIX and Windows ZMQ/stdlib bind-collision diagnostics."""
    assert _is_tcp_port_conflict(stderr_text) is True


@pytest.mark.parametrize(
    "stderr_text",
    [
        pytest.param("", id="empty"),
        pytest.param("simulated kernel startup boom", id="generic-crash"),
        pytest.param("Permission denied", id="permission-denied"),
        pytest.param(
            "ModuleNotFoundError: No module named 'ipykernel_launcher'",
            id="missing-module",
        ),
    ],
)
def test_is_tcp_port_conflict_rejects_unrelated_errors(stderr_text: str) -> None:
    """Non-bind-collision kernel failures do not trigger TCP retries."""
    assert _is_tcp_port_conflict(stderr_text) is False


def test_select_transport_respects_ipc_socket_path_byte_bound() -> None:
    """IPC is selected up to `MAX_IPC_SOCKET_PATH_BYTES` and falls back past it."""
    # `str(ipc_dir / "k") + "-99"` adds `/k-99` (5 bytes) to a dir path.
    sample = Path("/a")
    suffix_bytes = len(f"{sample / 'k'}-99".encode()) - len(str(sample).encode())
    exact_dir = Path("/" + "a" * (MAX_IPC_SOCKET_PATH_BYTES - suffix_bytes - 1))
    too_long_dir = Path("/" + "a" * (MAX_IPC_SOCKET_PATH_BYTES - suffix_bytes))

    assert len(f"{exact_dir / 'k'}-99".encode()) == MAX_IPC_SOCKET_PATH_BYTES
    assert len(f"{too_long_dir / 'k'}-99".encode()) == MAX_IPC_SOCKET_PATH_BYTES + 1

    assert _select_transport(exact_dir, prefer_ipc=True, platform="linux") == (
        "ipc",
        str(exact_dir / "k"),
    )
    assert _select_transport(too_long_dir, prefer_ipc=True, platform="linux") == (
        "tcp",
        None,
    )
    # Multi-byte UTF-8 path shorter in characters but longer than 96 UTF-8 bytes.
    utf8_dir = Path("/" + "é" * (MAX_IPC_SOCKET_PATH_BYTES // 2))
    assert len(str(utf8_dir)) < MAX_IPC_SOCKET_PATH_BYTES
    assert _select_transport(utf8_dir, prefer_ipc=True, platform="darwin") == (
        "tcp",
        None,
    )
    assert _select_transport(exact_dir, prefer_ipc=True, platform="win32") == (
        "tcp",
        None,
    )
    assert _select_transport(exact_dir, prefer_ipc=False, platform="linux") == (
        "tcp",
        None,
    )


def test_shutdown_kernel_does_not_repeat_forced_shutdown_on_failure() -> None:
    """`now=True` calls `shutdown_kernel(now=True)` once even when it raises."""
    kc = _FakeClient()
    km = _FakeManager(shutdown_errors=[RuntimeError("forced shutdown failed")])

    with pytest.raises(RuntimeError, match="forced shutdown failed"):
        _shutdown_kernel(km, kc, now=True)

    assert kc.stop_calls == 1
    assert km.shutdown_calls == [True]


def test_shutdown_kernel_falls_back_to_forced_only_when_graceful_fails() -> None:
    """`now=False` falls back to `now=True` once when graceful shutdown raises."""
    kc = _FakeClient()
    km = _FakeManager(shutdown_errors=[RuntimeError("graceful failed"), None])

    _shutdown_kernel(km, kc, now=False)

    assert kc.stop_calls == 1
    assert km.shutdown_calls == [False, True]


def test_shutdown_kernel_still_shuts_down_manager_when_stop_channels_raises() -> None:
    """A `stop_channels()` error does not skip `km.shutdown_kernel()`."""
    kc = _FakeClient(stop_error=RuntimeError("stop_channels boom"))
    km = _FakeManager()

    with pytest.raises(RuntimeError, match="stop_channels boom"):
        _shutdown_kernel(km, kc, now=True)

    assert kc.stop_calls == 1
    assert km.shutdown_calls == [True]


@pytest.mark.parametrize("stage", ["start_kernel", "start_channels", "wait_for_ready"])
def test_start_kernel_attempt_tears_down_and_reraises_base_exception(
    tmp_path: Path, stage: str
) -> None:
    """`KeyboardInterrupt` during any startup stage tears down and propagates."""
    stderr_path = tmp_path / "attempt.stderr"
    kc = _FakeClient(
        start_channels_error=(
            KeyboardInterrupt("cancelled in start_channels")
            if stage == "start_channels"
            else None
        ),
        wait_error=(
            KeyboardInterrupt("cancelled in wait_for_ready")
            if stage == "wait_for_ready"
            else None
        ),
    )
    km = _FakeManager(
        client=kc,
        start_error=(
            KeyboardInterrupt("cancelled in start_kernel")
            if stage == "start_kernel"
            else None
        ),
        shutdown_errors=[OSError("secondary teardown boom")],
    )

    with pytest.raises(KeyboardInterrupt, match=f"cancelled in {stage}") as exc_info:
        _start_kernel_attempt(
            km,
            {},
            stderr_path,
            timeout=5.0,
            transport="tcp",
            can_retry=True,
        )

    assert km.shutdown_calls == [True]
    assert kc.stop_calls == (0 if stage == "start_kernel" else 1)
    assert any("secondary teardown boom" in note for note in exc_info.value.__notes__)


def test_start_kernel_attempt_tears_down_on_partial_start_failure_without_masking(
    tmp_path: Path,
) -> None:
    """Partial `start_kernel()` error tears down and preserves primary error."""
    stderr_path = tmp_path / "attempt.stderr"
    km = _FakeManager(
        start_error=FileNotFoundError("no such binary"),
        stderr_bytes=b"pre-launch stderr line\n",
        exit_code=127,
        shutdown_errors=[RuntimeError("cleanup_resources boom")],
    )

    with pytest.raises(RuntimeError) as exc_info:
        _start_kernel_attempt(
            km,
            {},
            stderr_path,
            timeout=5.0,
            transport="tcp",
            can_retry=False,
        )

    assert km.shutdown_calls == [True]
    assert isinstance(exc_info.value.__cause__, FileNotFoundError)
    message = str(exc_info.value)
    assert "no such binary" in message
    assert "exit_code=127" in message
    assert "pre-launch stderr line" in message
    assert any("cleanup_resources boom" in note for note in exc_info.value.__notes__)


@pytest.mark.parametrize(
    "stderr_bytes",
    [
        pytest.param(
            b"zmq.error.ZMQError: Address in use (addr='tcp://127.0.0.1:54321')\n",
            id="windows-address-in-use",
        ),
        pytest.param(
            b"OSError: [WinError 10048] Only one usage of each socket address\n",
            id="windows-winerror-10048",
        ),
    ],
)
def test_start_kernel_attempt_signals_retry_on_windows_bind_collision(
    tmp_path: Path, stderr_bytes: bytes
) -> None:
    """Windows TCP bind collision returns `None` for retry even if teardown fails."""
    stderr_path = tmp_path / "attempt.stderr"
    kc = _FakeClient(wait_error=RuntimeError("Kernel died before replying"))
    km = _FakeManager(
        client=kc,
        stderr_bytes=stderr_bytes,
        exit_code=1,
        shutdown_errors=[OSError("already dead")],
    )

    result = _start_kernel_attempt(
        km,
        {},
        stderr_path,
        timeout=5.0,
        transport="tcp",
        can_retry=True,
    )

    assert result is None
    assert kc.stop_calls == 1
    assert km.shutdown_calls == [True]
