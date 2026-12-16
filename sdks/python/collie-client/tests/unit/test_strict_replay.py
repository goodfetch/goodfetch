"""Strict local replay vs explicit remote transfer in Python SDK (#4868)."""

from __future__ import annotations

import base64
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
