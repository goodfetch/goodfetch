"""Strict local replay vs explicit remote transfer in Python SDK (#4868)."""

from __future__ import annotations

import base64
import os
import sys
from pathlib import Path

import pytest
from goodfetch_collie_client.connection import prepare_recording_sync
from goodfetch_collie_client.generated.errors import ReplayNotAllowedError
from goodfetch_collie_client.generated.models import Recording, RecordingMode


def test_local_strict_replay_resolves_path_without_ipc_bytes(tmp_path: Path) -> None:
    """Local playback passes the resolved path directly without Base64 bytes."""
    warc = tmp_path / "site.warc"
    warc.write_bytes(b"WARC/1.1\r\n")

    prepared, encoded = prepare_recording_sync(
        Recording(mode=RecordingMode.strict_replay, path="relative.warc"),
        default_empty_replay=False,
        is_remote=False,
    )
    assert prepared is not None
    assert prepared.mode == RecordingMode.strict_replay
    assert Path(prepared.path).is_absolute()
    assert encoded is None

    ordinary, ordinary_bytes = prepare_recording_sync(
        Recording(mode=RecordingMode.replay, path=str(warc)),
        default_empty_replay=False,
        is_remote=False,
    )
    assert ordinary is not None
    assert ordinary.mode == RecordingMode.replay
    assert ordinary_bytes == base64.b64encode(b"WARC/1.1\r\n").decode("ascii")


def test_remote_strict_replay_requires_explicit_allow_remote_transfer(
    tmp_path: Path,
) -> None:
    """Remote connections refuse strict_replay unless allow_remote_transfer=True."""
    warc = tmp_path / "site.warc"
    warc.write_bytes(b"WARC/1.1\r\n")

    with pytest.raises(ReplayNotAllowedError) as raised:
        prepare_recording_sync(
            Recording(mode=RecordingMode.strict_replay, path=str(warc)),
            default_empty_replay=False,
            is_remote=True,
        )
    assert raised.value.code == "replay_not_allowed"
    assert raised.value.details.get("reason") == "remote_transfer_not_allowed"
    assert raised.value.details.get("service") == "remote_engine"

    prepared, encoded = prepare_recording_sync(
        Recording(
            mode=RecordingMode.strict_replay,
            path=str(warc),
            allow_remote_transfer=True,
        ),
        default_empty_replay=False,
        is_remote=True,
    )
    assert prepared is not None
    assert prepared.allow_remote_transfer is True
    assert encoded == base64.b64encode(b"WARC/1.1\r\n").decode("ascii")


def test_local_strict_replay_preserves_symlink_path_with_abspath(
    tmp_path: Path,
) -> None:
    """Relative local strict_replay uses os.path.abspath without resolving symlinks."""
    if sys.platform == "win32":
        pytest.skip("Creating symlinks can require extra Windows privileges")
    real_warc = tmp_path / "real.warc"
    real_warc.write_bytes(b"WARC/1.1\r\n")
    link_warc = tmp_path / "link.warc"
    os.symlink(real_warc, link_warc)

    rel_link = os.path.relpath(link_warc, os.getcwd())
    assert not Path(rel_link).is_absolute()
    prepared, encoded = prepare_recording_sync(
        Recording(mode=RecordingMode.strict_replay, path=rel_link),
        default_empty_replay=False,
        is_remote=False,
    )
    assert prepared is not None
    assert encoded is None
    assert prepared.path == os.path.abspath(rel_link)
    assert prepared.path.endswith("link.warc")
