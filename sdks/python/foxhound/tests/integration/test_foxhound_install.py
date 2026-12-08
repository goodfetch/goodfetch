"""Packed-wheel install checks for `goodfetch-foxhound` (issue 3647).

Covers `goodfetch-foxhound` standalone installs and coexistence with
`goodfetch-collie` (ADRs 0069, 0090, 0094, 0095). Builds real
`goodfetch-collie-client` (pure `py3-none-any`) and platform
`goodfetch-collie` / `goodfetch-foxhound` (`py3-none-<platform>`) wheels
carrying the commit's real executables, packs the runtime dependency closure
from the active environment for offline resolution, and installs them into
fresh virtual environments in a `café` path with both `uv` and `pip` through
`goodfetch_test_support.install.install_wheel` (`--no-index --find-links`).
"""

from __future__ import annotations

import base64
import email
import hashlib
import json
import os
import shlex
import shutil
import stat
import subprocess
import sys
import zipfile
from importlib.metadata import Distribution, distribution
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support.install import Installer, System, install_wheel
from goodfetch_test_support.tools import Tool
from packaging.requirements import Requirement
from packaging.tags import sys_tags
from packaging.utils import canonicalize_name

if TYPE_CHECKING:
    from email.message import Message

    from goodfetch_test_support import TestEnv

REPO_ROOT = Path(__file__).resolve().parents[5]
"""Repository root, where `sdks/python/` lives."""

SDKS_PYTHON = REPO_ROOT / "sdks" / "python"
"""Directory holding `collie-client`, `collie`, and `foxhound` Python SDKs."""

BUILD_DEADLINE_SECONDS = 120.0
"""How long building one wheel offline may take."""

_HOST_OS_ENV_VARS = (
    "SystemRoot",
    "SYSTEMROOT",
    "ComSpec",
    "PATHEXT",
    "WINDIR",
    "TEMP",
    "TMP",
)


def _attached_env_lines(goodfetch_home: Path) -> list[str]:
    """Script lines building an attached-engine env with host OS vars preserved."""
    allowed = sorted({name.lower() for name in _HOST_OS_ENV_VARS})
    return [
        f"_allowed_os_vars = set({allowed!r})",
        "env = {k: v for k, v in os.environ.items() if k.lower() in _allowed_os_vars}",
        f"env['GOODFETCH_HOME'] = {str(goodfetch_home)!r}",
    ]


def _sha256_record(data: bytes) -> str:
    digest = (
        base64.urlsafe_b64encode(hashlib.sha256(data).digest())
        .rstrip(b"=")
        .decode("ascii")
    )
    return f"sha256={digest},{len(data)}"


def _host_platform_tag() -> str:
    """Returns a non-`any` platform tag accepted by `uv` and `pip` on this host."""
    for tag in sys_tags():
        if tag.platform != "any":
            return tag.platform
    message = "no platform wheel tag found for the running Python"
    raise RuntimeError(message)


def _build_pure_wheel(test_env: TestEnv, package_dir: Path, out_dir: Path) -> Path:
    """Builds a workspace SDK package's wheel offline with `uv build`."""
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


def _build_platform_wheel(
    test_env: TestEnv,
    *,
    folder: str,
    import_name: str,
    executable_name: str,
    binary_source: Path,
    out_dir: Path,
) -> Path:
    """Builds a `py3-none-<platform>` wheel carrying `binary_source` under `bin/`."""
    pure = _build_pure_wheel(test_env, SDKS_PYTHON / folder, out_dir / "pure")
    platform_tag = _host_platform_tag()
    stem_parts = pure.stem.split("-")
    dist_name, version = stem_parts[0], stem_parts[1]
    platform_wheel = out_dir / f"{dist_name}-{version}-py3-none-{platform_tag}.whl"

    suffix = ".exe" if sys.platform == "win32" else ""
    bin_rel = f"{import_name}/bin/{executable_name}{suffix}"
    if sys.platform == "win32":
        bin_bytes = binary_source.read_bytes()
    else:
        # On POSIX, wrap the real commit binary with `/bin/sh` so tests do not
        # zip and unpack multi-hundred-megabyte debug binaries per run while
        # still executing the real binary directly on every invocation.
        wrapper = f'#!/bin/sh\nexec {shlex.quote(str(binary_source))} "$@"\n'
        bin_bytes = wrapper.encode()

    records: list[str] = []
    dist_info = f"{dist_name}-{version}.dist-info"
    wheel_meta_rel = f"{dist_info}/WHEEL"
    record_rel = f"{dist_info}/RECORD"

    with (
        zipfile.ZipFile(pure, "r") as src,
        zipfile.ZipFile(platform_wheel, "w", compression=zipfile.ZIP_STORED) as dst,
    ):
        for info in src.infolist():
            if info.filename in {wheel_meta_rel, record_rel}:
                continue
            data = src.read(info.filename)
            dst.writestr(info, data)
            records.append(f"{info.filename},{_sha256_record(data)}")

        bin_info = zipfile.ZipInfo(bin_rel)
        bin_info.external_attr = (stat.S_IFREG | 0o755) << 16
        dst.writestr(bin_info, bin_bytes)
        records.append(f"{bin_rel},{_sha256_record(bin_bytes)}")

        wheel_meta = (
            "Wheel-Version: 1.0\n"
            "Generator: goodfetch-install-test\n"
            "Root-Is-Purelib: false\n"
            f"Tag: py3-none-{platform_tag}\n"
        ).encode()
        dst.writestr(wheel_meta_rel, wheel_meta)
        records.append(f"{wheel_meta_rel},{_sha256_record(wheel_meta)}")

        records.append(f"{record_rel},,")
        dst.writestr(record_rel, ("\n".join(records) + "\n").encode())

    return platform_wheel


def _repack_distribution(dist: Distribution, out_dir: Path) -> Path:
    """Repacks an installed third-party distribution into a `.whl`."""
    name_norm = canonicalize_name(dist.metadata["Name"]).replace("-", "_")
    version = dist.version
    wheel_text = dist.read_text("WHEEL") or ""
    tags = [
        line.split(":", 1)[1].strip()
        for line in wheel_text.splitlines()
        if line.startswith("Tag:")
    ]
    tag = tags[0] if tags else "py3-none-any"
    wheel_path = out_dir / f"{name_norm}-{version}-{tag}.whl"

    root = Path(str(dist.locate_file(""))).resolve()
    records: list[str] = []
    record_rel: str | None = None

    with zipfile.ZipFile(wheel_path, "w", compression=zipfile.ZIP_STORED) as archive:
        for file in dist.files or ():
            rel = file.as_posix()
            if "__pycache__" in file.parts or rel.endswith(".pyc"):
                continue
            if rel.endswith(".dist-info/RECORD"):
                record_rel = rel
                continue
            source = Path(str(dist.locate_file(file))).resolve()
            if not source.is_file() or not source.is_relative_to(root):
                continue
            data = source.read_bytes()
            mode = stat.S_IMODE(source.stat().st_mode)
            info = zipfile.ZipInfo(rel)
            info.external_attr = (stat.S_IFREG | mode) << 16
            archive.writestr(info, data)
            records.append(f"{rel},{_sha256_record(data)}")

        if record_rel is None:
            record_rel = f"{name_norm}-{version}.dist-info/RECORD"
        records.append(f"{record_rel},,")
        archive.writestr(record_rel, ("\n".join(records) + "\n").encode())

    return wheel_path


def _runtime_dependency_wheels(out_dir: Path) -> list[Path]:
    """Repacks transitive third-party runtime deps of `goodfetch-collie-client`."""
    out_dir.mkdir(parents=True, exist_ok=True)
    found: dict[str, Distribution] = {}
    pending = ["goodfetch-collie-client"]
    while pending:
        key = canonicalize_name(pending.pop())
        if key in found:
            continue
        dist = distribution(key)
        found[key] = dist
        for text in dist.requires or ():
            requirement = Requirement(text)
            if requirement.marker is None or requirement.marker.evaluate({"extra": ""}):
                pending.append(requirement.name)
    return [
        _repack_distribution(dist, out_dir)
        for key, dist in sorted(found.items())
        if key != "goodfetch-collie-client"
    ]


def _wheel_metadata(wheel: Path) -> Message:
    with zipfile.ZipFile(wheel) as archive:
        [metadata] = [
            name
            for name in archive.namelist()
            if name.count("/") == 1 and name.endswith(".dist-info/METADATA")
        ]
        return email.message_from_bytes(archive.read(metadata))


def _build_release_wheels(
    test_env: TestEnv,
) -> tuple[Path, Path, Path, list[Path]]:
    """Builds client, Collie, Foxhound, and runtime dependency wheels in `test_env`."""
    root = test_env.folder / "built-wheels"
    client = _build_pure_wheel(test_env, SDKS_PYTHON / "collie-client", root / "client")
    collie = _build_platform_wheel(
        test_env,
        folder="collie",
        import_name="goodfetch_collie",
        executable_name="goodfetch-collie",
        binary_source=test_env.tools.path(Tool.COLLIE),
        out_dir=root / "collie",
    )
    foxhound = _build_platform_wheel(
        test_env,
        folder="foxhound",
        import_name="goodfetch_foxhound",
        executable_name="goodfetch-foxhound",
        binary_source=test_env.tools.path(Tool.FOXHOUND),
        out_dir=root / "foxhound",
    )
    deps = _runtime_dependency_wheels(root / "deps")
    return client, collie, foxhound, deps


with_every_installer = pytest.mark.parametrize("installer", list(Installer), ids=str)


def test_foxhound_platform_wheel_metadata_and_contents(test_env: TestEnv) -> None:
    """Foxhound's wheel pins `goodfetch-collie-client` and bundles its binary."""
    _, _, foxhound_whl, _ = _build_release_wheels(test_env)
    metadata = _wheel_metadata(foxhound_whl)
    version = metadata["Version"]
    assert version is not None
    requires = metadata.get_all("Requires-Dist") or []
    assert f"goodfetch-collie-client=={version}" in requires

    suffix = ".exe" if sys.platform == "win32" else ""
    expected_bin = f"goodfetch_foxhound/bin/goodfetch-foxhound{suffix}"
    with zipfile.ZipFile(foxhound_whl) as archive:
        names = set(archive.namelist())
        assert "goodfetch_foxhound/py.typed" in names
        assert expected_bin in names
        [record_name] = [n for n in names if n.endswith(".dist-info/RECORD")]
        for line in archive.read(record_name).decode().splitlines():
            if not line:
                continue
            member, digest_spec, size_str = line.split(",")
            if member == record_name:
                assert digest_spec == ""
                assert size_str == ""
                continue
            data = archive.read(member)
            assert f"{digest_spec},{size_str}" == _sha256_record(data), member


@with_every_installer
def test_foxhound_wheel_installs_into_fresh_env_and_runs_executable(
    test_env: TestEnv,
    installer: Installer,
) -> None:
    """`goodfetch-foxhound` installs with `uv`/`pip`, runs its bin, and connects."""
    client_whl, _, foxhound_whl, dep_wheels = _build_release_wheels(test_env)

    environment = install_wheel(
        test_env,
        [client_whl, foxhound_whl, *dep_wheels],
        installer=installer,
        system=System.HOST,
    )

    assert environment.folder.name == f"{installer} host café"
    assert environment.install.exit == 0, (
        environment.install.stdout + environment.install.stderr
    )

    goodfetch_home = test_env.folder / f"home-{installer}"
    goodfetch_home.mkdir()
    suffix = ".exe" if sys.platform == "win32" else ""
    probe_script = "\n".join(
        [
            "import asyncio, json, os, pathlib, subprocess",
            "import goodfetch_collie_client, goodfetch_foxhound",
            "from goodfetch_foxhound import AsyncFoxhound, Foxhound",
            f"venv_root = pathlib.Path({str(environment.folder / 'venv')!r}).resolve()",
            "for mod in (goodfetch_collie_client, goodfetch_foxhound):",
            "    origin = pathlib.Path(mod.__file__).resolve()",
            "    assert venv_root in origin.parents, origin",
            "pkg_dir = pathlib.Path(goodfetch_foxhound.__file__).resolve().parent",
            f"exe = pkg_dir / 'bin' / 'goodfetch-foxhound{suffix}'",
            "ver = subprocess.run(",
            "    [str(exe), '--version'], capture_output=True, text=True, check=False",
            ")",
            "assert ver.returncode == 0, ver.stderr",
            "assert ver.stdout.startswith('goodfetch-foxhound '), ver.stdout",
            *_attached_env_lines(goodfetch_home),
            "with Foxhound.connect(engine='attached', env=env) as foxhound:",
            "    sync_product = foxhound.engine.product",
            "    explained = foxhound.explain_settings()",
            "    assert isinstance(explained.files, list)",
            "async def run_async() -> str:",
            "    async with AsyncFoxhound.connect(engine='attached', env=env) as af:",
            "        return str(af.engine.product)",
            "async_product = asyncio.run(run_async())",
            "out = {",
            "    'version': ver.stdout.strip(),",
            "    'sync': str(sync_product),",
            "    'async': async_product,",
            "}",
            "print(json.dumps(out))",
        ]
    )

    result = environment.run("python", "-c", probe_script)
    assert result.exit == 0, result.stdout + result.stderr
    payload = json.loads(result.stdout)
    assert payload["version"].startswith("goodfetch-foxhound ")
    assert payload["sync"] == "foxhound"
    assert payload["async"] == "foxhound"


@with_every_installer
def test_both_products_wheels_install_into_one_env_and_run_both_executables(
    test_env: TestEnv,
    installer: Installer,
) -> None:
    """One `uv`/`pip` env holds both Products and runs both executables."""
    client_whl, collie_whl, foxhound_whl, dep_wheels = _build_release_wheels(test_env)

    environment = install_wheel(
        test_env,
        [client_whl, collie_whl, foxhound_whl, *dep_wheels],
        installer=installer,
        system=System.HOST,
    )

    assert environment.folder.name == f"{installer} host café"
    assert environment.install.exit == 0, (
        environment.install.stdout + environment.install.stderr
    )

    goodfetch_home = test_env.folder / f"dual-home-{installer}"
    goodfetch_home.mkdir()
    suffix = ".exe" if sys.platform == "win32" else ""
    probe_script = "\n".join(
        [
            "import json, os, pathlib, subprocess",
            "import goodfetch_collie, goodfetch_foxhound",
            "from goodfetch_collie import Collie",
            "from goodfetch_foxhound import Foxhound",
            f"venv_root = pathlib.Path({str(environment.folder / 'venv')!r}).resolve()",
            "for mod in (goodfetch_collie, goodfetch_foxhound):",
            "    origin = pathlib.Path(mod.__file__).resolve()",
            "    assert venv_root in origin.parents, origin",
            "collie_dir = pathlib.Path(goodfetch_collie.__file__).resolve().parent",
            "foxhound_dir = pathlib.Path(goodfetch_foxhound.__file__).resolve().parent",
            f"collie_exe = collie_dir / 'bin' / 'goodfetch-collie{suffix}'",
            f"foxhound_exe = foxhound_dir / 'bin' / 'goodfetch-foxhound{suffix}'",
            "collie_ver = subprocess.run(",
            "    [str(collie_exe), '--version'],",
            "    capture_output=True,",
            "    text=True,",
            "    check=False,",
            ")",
            "foxhound_ver = subprocess.run(",
            "    [str(foxhound_exe), '--version'],",
            "    capture_output=True,",
            "    text=True,",
            "    check=False,",
            ")",
            "assert collie_ver.returncode == 0, collie_ver.stderr",
            "assert foxhound_ver.returncode == 0, foxhound_ver.stderr",
            *_attached_env_lines(goodfetch_home),
            "with Collie.connect(engine='attached', env=env) as collie:",
            "    collie_product = str(collie.engine.product)",
            "with Foxhound.connect(engine='attached', env=env) as foxhound:",
            "    foxhound_product = str(foxhound.engine.product)",
            "print(json.dumps({",
            "    'collie_version': collie_ver.stdout.strip(),",
            "    'foxhound_version': foxhound_ver.stdout.strip(),",
            "    'collie_product': collie_product,",
            "    'foxhound_product': foxhound_product,",
            "}))",
        ]
    )

    result = environment.run("python", "-c", probe_script)
    assert result.exit == 0, result.stdout + result.stderr
    payload = json.loads(result.stdout)
    assert payload["collie_version"].startswith("goodfetch-collie ")
    assert payload["foxhound_version"].startswith("goodfetch-foxhound ")
    assert payload["collie_product"] == "collie"
    assert payload["foxhound_product"] == "foxhound"


@with_every_installer
def test_foxhound_wheel_missing_pinned_client_fails_install(
    test_env: TestEnv,
    installer: Installer,
) -> None:
    """Offline install fails when `goodfetch-collie-client` is absent."""
    _, _, foxhound_whl, dep_wheels = _build_release_wheels(test_env)

    environment = install_wheel(
        test_env,
        [foxhound_whl, *dep_wheels],
        installer=installer,
        system=System.HOST,
    )

    assert environment.install.exit != 0
    assert "goodfetch-collie-client" in (
        environment.install.stdout + environment.install.stderr
    )
