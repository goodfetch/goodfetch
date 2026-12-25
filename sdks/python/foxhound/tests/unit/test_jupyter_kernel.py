"""Unit tests for the shared Jupyter kernel test launcher (`jupyter_kernel.py`)."""

from __future__ import annotations

import os
import sys
from typing import TYPE_CHECKING, cast

import pytest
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


def test_running_jupyter_kernel_retries_tcp_bind_collision(tmp_path: Path) -> None:
    """TCP startup retries when the first attempt hits `Address already in use`."""
    kernel_env = _isolated_kernel_env(tmp_path)
    marker = tmp_path / "attempt-1-seen"
    wrapper = tmp_path / "flaky_kernel.py"
    wrapper.write_text(
        "\n".join(
            [
                "import runpy, sys",
                "from pathlib import Path",
                f"marker = Path({str(marker)!r})",
                "if not marker.exists():",
                "    marker.write_text('1', encoding='utf-8')",
                "    sys.stderr.write(",
                "        \"zmq.error.ZMQError: Address already in use (addr='tcp://127.0.0.1:1')\\n\"",
                "    )",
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
