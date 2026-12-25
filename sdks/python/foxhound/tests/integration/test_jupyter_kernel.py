"""Integration tests for the shared Jupyter kernel launcher (`jupyter_kernel.py`)."""

from __future__ import annotations

import os
import sys
from typing import TYPE_CHECKING, cast

import pytest
from jupyter_client.connect import LocalPortCache
from jupyter_kernel import running_jupyter_kernel

if TYPE_CHECKING:
    from pathlib import Path


def _isolated_kernel_env(work_dir: Path) -> dict[str, str]:
    jupyter_dir = work_dir / "jupyter"
    ipython_dir = work_dir / "ipython"
    jupyter_dir.mkdir(parents=True, exist_ok=True)
    ipython_dir.mkdir(parents=True, exist_ok=True)
    return {
        **os.environ,
        "JUPYTER_RUNTIME_DIR": str(jupyter_dir / "runtime"),
        "JUPYTER_DATA_DIR": str(jupyter_dir / "data"),
        "JUPYTER_CONFIG_DIR": str(jupyter_dir / "config"),
        "IPYTHONDIR": str(ipython_dir),
    }


def test_running_jupyter_kernel_executes_cell_cleanly(tmp_path: Path) -> None:
    """Starts a real `ipykernel_launcher` (IPC on POSIX) and runs one cell."""
    kernel_env = _isolated_kernel_env(tmp_path)
    with running_jupyter_kernel(kernel_env, tmp_path, timeout=30.0) as kc:
        msg_id = kc.execute("print('kernel-ok')", store_history=False)
        outputs: list[str] = []
        while True:
            msg = kc.get_iopub_msg(timeout=15.0)
            parent = cast("dict[str, object]", msg.get("parent_header") or {})
            if parent.get("msg_id") != msg_id:
                continue
            msg_type = msg.get("msg_type")
            content = cast("dict[str, object]", msg.get("content") or {})
            if msg_type == "stream" and content.get("name") == "stdout":
                outputs.append(str(content.get("text") or ""))
            elif msg_type == "status" and content.get("execution_state") == "idle":
                break
        reply = kc.get_shell_msg(timeout=15.0)
        reply_content = cast("dict[str, object]", reply.get("content") or {})
        assert reply_content.get("status") == "ok"
        assert "".join(outputs) == "kernel-ok\n"


def test_running_jupyter_kernel_surfaces_stderr_and_exit_code_on_crash(
    tmp_path: Path,
) -> None:
    """A kernel that dies during startup surfaces its stderr and exit code."""
    kernel_env = _isolated_kernel_env(tmp_path)
    crash_script = (
        "import sys; sys.stderr.write('simulated kernel startup boom\\n'); sys.exit(42)"
    )
    with pytest.raises(RuntimeError) as exc_info:
        with running_jupyter_kernel(
            kernel_env,
            tmp_path,
            timeout=15.0,
            argv=[sys.executable, "-c", crash_script, "{connection_file}"],
        ):
            pass

    message = str(exc_info.value)
    assert "simulated kernel startup boom" in message
    assert "exit_code=42" in message


@pytest.mark.parametrize(
    "conflict_line",
    [
        pytest.param(
            "zmq.error.ZMQError: Address already in use (addr='tcp://127.0.0.1:1')",
            id="posix-address-already-in-use",
        ),
        pytest.param(
            "zmq.error.ZMQError: Address in use (addr='tcp://127.0.0.1:54321')",
            id="windows-address-in-use",
        ),
    ],
)
def test_running_jupyter_kernel_retries_tcp_bind_collision(
    tmp_path: Path, conflict_line: str
) -> None:
    """TCP startup retries on POSIX and Windows ZMQ bind-collision stderr."""
    kernel_env = _isolated_kernel_env(tmp_path)
    marker = tmp_path / "attempt-1-seen"
    wrapper = tmp_path / "flaky_kernel.py"
    conflict_payload = f"{conflict_line}\n"
    wrapper.write_text(
        "\n".join(
            [
                "import runpy, sys",
                "from pathlib import Path",
                f"marker = Path({str(marker)!r})",
                "if not marker.exists():",
                "    marker.write_text('1', encoding='utf-8')",
                f"    sys.stderr.write({conflict_payload!r})",
                "    sys.exit(1)",
                "sys.argv = ['ipykernel_launcher', *sys.argv[1:]]",
                "runpy.run_module('ipykernel_launcher', run_name='__main__')",
            ]
        ),
        encoding="utf-8",
    )
    with running_jupyter_kernel(
        kernel_env,
        tmp_path,
        timeout=30.0,
        argv=[sys.executable, str(wrapper), "-f", "{connection_file}"],
        prefer_ipc=False,
    ) as kc:
        msg_id = kc.execute("1 + 1", store_history=False)
        while True:
            reply = kc.get_shell_msg(timeout=15.0)
            parent = cast("dict[str, object]", reply.get("parent_header") or {})
            if parent.get("msg_id") == msg_id:
                content = cast("dict[str, object]", reply.get("content") or {})
                assert content.get("status") == "ok"
                break

    assert marker.exists()


def test_running_jupyter_kernel_cleans_up_ports_on_partial_start_failure(
    tmp_path: Path,
) -> None:
    """A launch failure after `pre_start_kernel` returns cached ports cleanly."""
    kernel_env = _isolated_kernel_env(tmp_path)
    port_cache = LocalPortCache.instance()
    ports_before = set(port_cache.currently_used_ports)
    missing_binary = tmp_path / "nonexistent-kernel-binary"

    with pytest.raises(RuntimeError) as exc_info:
        with running_jupyter_kernel(
            kernel_env,
            tmp_path,
            timeout=15.0,
            argv=[str(missing_binary), "-f", "{connection_file}"],
            prefer_ipc=False,
        ):
            pass

    assert isinstance(exc_info.value.__cause__, FileNotFoundError)
    assert "exit_code=None" in str(exc_info.value)
    assert set(port_cache.currently_used_ports) == ports_before
