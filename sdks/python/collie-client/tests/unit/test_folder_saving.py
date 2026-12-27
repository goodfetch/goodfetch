"""Whole-folder saving from streamed `GFSE` bundles against the real filesystem.

Stages every file inside a hidden sibling `.<name>.<random>.partial/` folder,
switches into place as a unit, preserves external symlink and hardlink targets
of prior output, refuses bad paths/bundles/truncation/abort before switch,
reports post-switch `0o300` parent `EACCES` as nonretryable
`FileWriteFailedError` with `replaced=True` and `durability="uncertain"`, and
accepts `/dev/null` unsupported dir-sync `EINVAL` as a documented control
(ADR 0116; spec #4758, #4867). TypeScript's `folder-saving.test.ts` is its
twin.
"""

from __future__ import annotations

import os
import struct
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from goodfetch_collie_client._file_saving import FolderSaving, sync_folder
from goodfetch_collie_client.generated.errors import (
    FileWriteFailedError,
    PathNotWritableError,
)
from goodfetch_collie_client.generated.models import WriteDurability, WriteSide

if TYPE_CHECKING:
    from collections.abc import Awaitable, Sequence

pytestmark = pytest.mark.anyio

RUNS_AS_ROOT = hasattr(os, "getuid") and os.getuid() == 0
_BUNDLE_MAGIC = b"GFSE\x00\x01"


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Runs async tests under both asyncio and Trio (ADR 0081)."""
    return str(request.param)


def encode_bundle(entries: Sequence[tuple[str, bytes]]) -> bytes:
    """Encodes `(relative_path, body_bytes)` entries into a `GFSE` v1 bundle."""
    parts = [_BUNDLE_MAGIC]
    for rel_path, body in entries:
        path_bytes = rel_path.encode("utf-8")
        parts.append(struct.pack(">I", len(path_bytes)))
        parts.append(path_bytes)
        parts.append(struct.pack(">Q", len(body)))
        parts.append(body)
    parts.append(struct.pack(">I", 0))
    return b"".join(parts)


async def failure(awaitable: Awaitable[object]) -> BaseException:
    """Returns the exception raised by `awaitable`, failing if it succeeds."""
    try:
        await awaitable
    except Exception as error:
        return error
    message = "expected folder save to fail"
    raise AssertionError(message)


def names_in(folder: Path) -> list[str]:
    """Sorted entry names in `folder`, including hidden staging folders."""
    return sorted(entry.name for entry in folder.iterdir())


async def test_stages_gfse_bundle_at_one_byte_chunks_and_switches_into_absent_target(
    tmp_path: Path,
) -> None:
    """1-byte chunk delivery stages nested files and empty entries atomically."""
    target = tmp_path / "nested" / "site"
    bundle = encode_bundle(
        [
            ("index.html", b"<h1>Hello</h1>"),
            ("assets/app.css", b"body{color:black}"),
            ("assets/empty.bin", b""),
        ]
    )

    saving = await FolderSaving.create(target, call="save_as")
    for idx in range(len(bundle)):
        await saving.write(bundle[idx : idx + 1])
    await saving.finish()

    assert names_in(tmp_path / "nested") == ["site"]
    assert (target / "index.html").read_bytes() == b"<h1>Hello</h1>"
    assert (target / "assets" / "app.css").read_bytes() == b"body{color:black}"
    assert (target / "assets" / "empty.bin").read_bytes() == b""


async def test_switches_over_cross_linked_prior_output_preserving_external_targets(
    tmp_path: Path,
) -> None:
    """Replacing prior output leaves external symlink and hardlink targets untouched."""
    if sys.platform == "win32":
        pytest.skip("Creating symlinks can require extra Windows privileges")
    outside = tmp_path / "outside"
    outside.mkdir()
    precious = outside / "precious.txt"
    shared = outside / "shared.txt"
    precious.write_text("keep-me")
    shared.write_text("original-hardlink")

    target = tmp_path / "export"
    target.mkdir()
    os.symlink(outside, target / "linked-dir")
    os.link(shared, target / "shared.txt")
    (target / "index.html").write_text("old-index")

    bundle = encode_bundle(
        [
            ("index.html", b"new-index"),
            ("shared.txt", b"new-shared"),
        ]
    )
    saving = await FolderSaving.create(target, call="save_as")
    await saving.write(bundle)
    await saving.finish()

    assert names_in(tmp_path) == ["export", "outside"]
    assert (target / "index.html").read_text() == "new-index"
    assert (target / "shared.txt").read_text() == "new-shared"
    assert names_in(target) == ["index.html", "shared.txt"]
    assert precious.read_text() == "keep-me"
    assert shared.read_text() == "original-hardlink"


async def test_refuses_symlink_at_destination_before_switch_without_touching_target(
    tmp_path: Path,
) -> None:
    """A symlink destination fails with `path_not_writable` before any write."""
    if sys.platform == "win32":
        pytest.skip("Creating symlinks can require extra Windows privileges")
    real_dir = tmp_path / "real-dir"
    real_dir.mkdir()
    (real_dir / "index.html").write_text("real-content")
    link_dest = tmp_path / "link-dest"
    os.symlink(real_dir, link_dest)

    error = await failure(FolderSaving.create(link_dest, call="save_as"))

    assert isinstance(error, PathNotWritableError)
    assert error.code == "path_not_writable"
    assert error.details["reason"] == "not_a_directory"
    assert error.details["path"] == str(link_dest)
    assert link_dest.is_symlink()
    assert (real_dir / "index.html").read_text() == "real-content"


async def test_refuses_bad_paths_truncation_invalid_bundles_and_abort_before_switch(
    tmp_path: Path,
) -> None:
    """Pre-switch bad paths, bad bundles, truncation, and abort keep prior output."""
    file_target = tmp_path / "plain-file"
    file_target.write_text("existing-file")
    file_err = await failure(FolderSaving.create(file_target, call="save_as"))
    assert isinstance(file_err, PathNotWritableError)
    assert file_err.code == "path_not_writable"
    assert file_err.details["reason"] == "not_a_directory"
    assert file_err.details["path"] == str(file_target)
    assert file_target.read_text() == "existing-file"

    traversal_err = await failure(
        FolderSaving.create(f"{tmp_path}/../escape-dir", call="save_as")
    )
    assert isinstance(traversal_err, PathNotWritableError)
    assert traversal_err.details["reason"] == "invalid_filename"

    existing = tmp_path / "existing"
    existing.mkdir()
    (existing / "index.html").write_text("prior-v1")

    bad_entry = await FolderSaving.create(existing, call="save_as")
    bad_entry_err = await failure(
        bad_entry.write(encode_bundle([("../escape.html", b"bad")]))
    )
    assert isinstance(bad_entry_err, PathNotWritableError)
    assert bad_entry_err.details["reason"] == "invalid_filename"
    assert (existing / "index.html").read_text() == "prior-v1"

    backslash_entry = await FolderSaving.create(existing, call="save_as")
    backslash_err = await failure(
        backslash_entry.write(encode_bundle([(r"assets\escape.html", b"bad")]))
    )
    assert isinstance(backslash_err, PathNotWritableError)
    assert backslash_err.details["reason"] == "invalid_filename"
    assert (existing / "index.html").read_text() == "prior-v1"

    bad_magic = await FolderSaving.create(existing, call="save_as")
    magic_err = await failure(bad_magic.write(b"NOTGFSE!"))
    assert isinstance(magic_err, FileWriteFailedError)
    assert (existing / "index.html").read_text() == "prior-v1"

    full_bundle = encode_bundle([("index.html", b"v2")])
    trunc = await FolderSaving.create(existing, call="save_as")
    await trunc.write(full_bundle[:-2])
    trunc_err = await failure(trunc.finish())
    assert isinstance(trunc_err, FileWriteFailedError)
    assert (existing / "index.html").read_text() == "prior-v1"

    aborted = await FolderSaving.create(existing, call="save_as")
    await aborted.write(full_bundle)
    assert any(name.endswith(".partial") for name in names_in(tmp_path))
    await aborted.abort()
    assert (existing / "index.html").read_text() == "prior-v1"
    assert [name for name in names_in(tmp_path) if name.endswith(".partial")] == []


async def test_reports_nonretryable_file_write_failed_on_0o300_parent_eacces(
    tmp_path: Path,
) -> None:
    """Post-switch `0o300` parent `EACCES` sets replaced=True, durability=uncertain."""
    if RUNS_AS_ROOT or sys.platform == "win32":
        pytest.skip("Simulating EACCES with chmod needs a non-root POSIX user")
    write_only = tmp_path / "write-only"
    write_only.mkdir()
    target = write_only / "export"
    target.mkdir()
    (target / "index.html").write_text("v1-old")
    write_only.chmod(0o300)

    try:
        bundle = encode_bundle([("index.html", b"v2-new")])
        saving = await FolderSaving.create(target, call="save_as")
        await saving.write(bundle)
        caught = await failure(saving.finish())

        assert isinstance(caught, FileWriteFailedError)
        assert not isinstance(caught, PathNotWritableError)
        assert (caught.code, caught.retryable) == ("file_write_failed", False)
        assert caught.details == {
            "reason": "permission_denied",
            "os_code": "EACCES",
            "path": str(target),
            "side": "program",
            "replaced": True,
            "durability": "uncertain",
        }
        assert caught.typed_details is not None
        assert caught.typed_details.reason == "permission_denied"
        assert caught.typed_details.os_code == "EACCES"
        assert caught.typed_details.path == str(target)
        assert caught.typed_details.side == WriteSide.program
        assert caught.typed_details.replaced is True
        assert caught.typed_details.durability == WriteDurability.uncertain
        # Publication already happened: no rollback, new content stays on disk.
        assert (target / "index.html").read_text() == "v2-new"
    finally:
        write_only.chmod(0o700)

    assert names_in(write_only) == ["export"]


def test_accepts_dev_null_unsupported_sync_as_documented_control() -> None:
    """Documented control: `/dev/null` unsupported dir-sync `EINVAL` succeeds."""
    if sys.platform == "win32":
        pytest.skip("This control needs /dev/null and POSIX directory sync")
    sync_folder(Path("/dev/null"))
