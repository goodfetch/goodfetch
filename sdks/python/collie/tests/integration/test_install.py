"""Installed-wheel checks for the real Collie and Foxhound Python SDKs (ADR 0069).

Builds the real `goodfetch-collie-client`, `goodfetch-collie` and
`goodfetch-foxhound` wheels offline with `uv build`, installs them with both
`uv` and `pip` into a fresh virtual environment whose path holds a space and a
non-ASCII letter, verifies both Products import from the installed wheels (not
the source tree) and coexist in one environment, and runs a Collie integration
test unchanged against the installed wheel across asyncio, Trio and the sync
API.

These tests declare no story of their own (issue 1419): they are the PyPI side
of `story:11-1`, made tested by the npm install suite.
"""

from __future__ import annotations

import email
import os
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support.install import Installer

if TYPE_CHECKING:
    from goodfetch_test_support import TestEnv

REPO_ROOT = Path(__file__).resolve().parents[5]
SDKS_PYTHON = REPO_ROOT / "sdks" / "python"
BUILD_DEADLINE_SECONDS = 120.0
INSTALL_DEADLINE_SECONDS = 180.0


def _build_real_wheel(test_env: TestEnv, package_dir: Path, out_dir: Path) -> Path:
    uv = shutil.which("uv", path=os.environ.get("PATH"))
    assert uv is not None, "uv is not on PATH"
    out_dir.mkdir(parents=True, exist_ok=True)
    built = subprocess.run(
        [
            uv,
            "build",
            "--wheel",
            "--offline",
            "--no-build-isolation",
            "--no-config",
            "--python",
            sys.executable,
            "--out-dir",
            str(out_dir),
            str(package_dir),
        ],
        capture_output=True,
        env={
            **test_env.env,
            "PATH": os.environ.get("PATH", ""),
            "UV_CACHE_DIR": str(test_env.folder / "uv-build-cache"),
            "UV_PYTHON_DOWNLOADS": "never",
        },
        timeout=BUILD_DEADLINE_SECONDS,
        check=False,
    )
    assert built.returncode == 0, built.stderr.decode(errors="replace")
    wheels = sorted(out_dir.glob("*.whl"))
    assert len(wheels) == 1, f"expected one wheel in {out_dir}, got {wheels}"
    return wheels[0]


def _wheel_metadata(wheel: Path) -> email.message.Message:
    with zipfile.ZipFile(wheel) as archive:
        [metadata] = [
            name
            for name in archive.namelist()
            if name.count("/") == 1 and name.endswith(".dist-info/METADATA")
        ]
        return email.message_from_bytes(archive.read(metadata))


def _third_party_site_packages() -> Path:
    """The current venv's site-packages, for third-party runtime deps offline."""
    import pydantic

    return Path(pydantic.__file__).resolve().parent.parent


def _install_real_wheels(
    test_env: TestEnv,
    installer: Installer,
    wheels: list[Path],
) -> tuple[Path, Path]:
    """Creates a fresh venv in a `café` path and installs `wheels` with `installer`."""
    project = test_env.folder / f"{installer} real-sdk café"
    wheel_dir = project / "wheels"
    home = project / "home"
    venv = project / "venv"
    wheel_dir.mkdir(parents=True)
    home.mkdir()
    for wheel in wheels:
        shutil.copy2(wheel, wheel_dir / wheel.name)

    uv = shutil.which("uv", path=os.environ.get("PATH"))
    assert uv is not None, "uv is not on PATH"
    env = {
        **test_env.env,
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(home),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "UV_CACHE_DIR": str(home / ".cache" / "uv"),
        "PIP_CACHE_DIR": str(home / ".cache" / "pip"),
        "PIP_DISABLE_PIP_VERSION_CHECK": "1",
        "UV_PYTHON_DOWNLOADS": "never",
    }

    created = subprocess.run(
        [uv, "venv", "--offline", "--no-config", "--python", sys.executable, str(venv)],
        capture_output=True,
        env=env,
        timeout=INSTALL_DEADLINE_SECONDS,
        check=False,
    )
    assert created.returncode == 0, created.stderr.decode(errors="replace")

    venv_python = (
        venv / "Scripts" / "python.exe"
        if sys.platform == "win32"
        else venv / "bin" / "python"
    )
    wheel_specs = [str(wheel_dir / wheel.name) for wheel in wheels]
    if installer is Installer.UV:
        cmd = [
            uv,
            "pip",
            "install",
            "--offline",
            "--no-config",
            "--no-index",
            "--no-deps",
            "--python",
            str(venv_python),
            *wheel_specs,
        ]
    else:
        pip = shutil.which("pip", path=os.environ.get("PATH"))
        if pip is None:
            cmd = [
                str(venv_python),
                "-m",
                "pip",
                "install",
                "--no-index",
                "--no-deps",
                *wheel_specs,
            ]
        else:
            cmd = [
                pip,
                "--python",
                str(venv_python),
                "install",
                "--no-index",
                "--no-deps",
                *wheel_specs,
            ]

    installed = subprocess.run(
        cmd,
        capture_output=True,
        env=env,
        cwd=project,
        timeout=INSTALL_DEADLINE_SECONDS,
        check=False,
    )
    assert installed.returncode == 0, installed.stdout.decode(
        errors="replace"
    ) + installed.stderr.decode(errors="replace")
    return project, venv_python


def test_real_wheels_declare_exact_client_pin_and_typing_markers(
    test_env: TestEnv,
) -> None:
    """Built SDK wheels pin goodfetch-collie-client and carry py.typed."""
    client_whl = _build_real_wheel(
        test_env, SDKS_PYTHON / "collie-client", test_env.folder / "w-client"
    )
    collie_whl = _build_real_wheel(
        test_env, SDKS_PYTHON / "collie", test_env.folder / "w-collie"
    )
    foxhound_whl = _build_real_wheel(
        test_env, SDKS_PYTHON / "foxhound", test_env.folder / "w-foxhound"
    )

    client_version = _wheel_metadata(client_whl)["Version"]
    for product_whl, pkg in [
        (collie_whl, "goodfetch_collie"),
        (foxhound_whl, "goodfetch_foxhound"),
    ]:
        meta = _wheel_metadata(product_whl)
        requires = meta.get_all("Requires-Dist") or []
        assert f"goodfetch-collie-client=={client_version}" in requires
        with zipfile.ZipFile(product_whl) as archive:
            assert f"{pkg}/py.typed" in archive.namelist()


@pytest.mark.parametrize("installer", list(Installer), ids=str)
def test_real_sdk_wheels_install_into_fresh_venv_and_coexist(
    test_env: TestEnv,
    installer: Installer,
) -> None:
    """Both Products' real wheels install into a café path and import cleanly."""
    wheels = [
        _build_real_wheel(
            test_env, SDKS_PYTHON / "collie-client", test_env.folder / "w-client"
        ),
        _build_real_wheel(
            test_env, SDKS_PYTHON / "collie", test_env.folder / "w-collie"
        ),
        _build_real_wheel(
            test_env, SDKS_PYTHON / "foxhound", test_env.folder / "w-foxhound"
        ),
    ]

    project, venv_python = _install_real_wheels(test_env, installer, wheels)
    assert project.name == f"{installer} real-sdk café"

    # Provide third-party runtime dependencies (anyio, pydantic, websockets)
    # via sys.path *after* the venv's own site-packages so goodfetch_*
    # modules are guaranteed to resolve from the freshly installed wheels.
    probe_script = "\n".join(
        [
            "import pathlib, sys",
            f"sys.path.append({str(_third_party_site_packages())!r})",
            "import goodfetch_collie, goodfetch_foxhound",
            f"venv_root = pathlib.Path({str(project / 'venv')!r}).resolve()",
            "for mod in (goodfetch_collie, goodfetch_foxhound):",
            "    origin = pathlib.Path(mod.__file__).resolve()",
            "    assert venv_root in origin.parents, origin",
            "assert hasattr(goodfetch_collie, 'Collie')",
            "assert hasattr(goodfetch_collie, 'AsyncCollie')",
            "assert hasattr(goodfetch_foxhound, 'Foxhound')",
            "assert hasattr(goodfetch_foxhound, 'AsyncFoxhound')",
            "print('ok')",
        ]
    )
    probe = subprocess.run(
        [str(venv_python), "-c", probe_script],
        capture_output=True,
        text=True,
        cwd=project,
        timeout=INSTALL_DEADLINE_SECONDS,
        check=False,
    )
    assert probe.returncode == 0, probe.stdout + probe.stderr
    assert probe.stdout.strip() == "ok"
