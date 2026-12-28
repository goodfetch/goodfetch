"""Shared Run-input preparation for Foxhound Run-opening entry points (#5128).

Normalizes common Run-level inputs for direct read (`crawl.read`), indexed
batch start (`batch.start`), and crawl start (`crawl.start`): converts
Checkpoint paths uniformly via `os.fspath` (rejecting `bytes` paths cleanly),
preserves ADR 0080's three-state `timeout` semantics, encodes `limits` and
wire `settings`, emits once-per-process deprecated-Settings warnings
attributed to the user's call site before awaiting Response recording
preparation, derives `record_path` when recording mode is `record`, and
attaches the Connection's project settings and `detached` flag.
"""

from __future__ import annotations

import inspect
import os
import warnings
from collections.abc import Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, cast

from goodfetch_collie_client import markers as _collie_markers
from goodfetch_collie_client.generated.models import RecordingMode
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.limits import limit_list
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    from collections.abc import Iterable
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import Recording
    from goodfetch_collie_client.limits import Limits

    from goodfetch_foxhound.generated.settings import CrawlSettings


@dataclass(frozen=True, slots=True)
class CallerSite:
    """Caller frame location captured for warning attribution across thread hops."""

    filename: str
    lineno: int
    module: str
    registry: dict[Any, int] | None


def capture_caller_site() -> CallerSite | None:
    """Captures the nearest frame outside `goodfetch_foxhound` without keeping it."""
    frame = inspect.currentframe()
    caller = None
    try:
        caller = None if frame is None else frame.f_back
        while caller is not None:
            mod = caller.f_globals.get("__name__")
            if not isinstance(mod, str) or (
                mod != "goodfetch_foxhound"
                and not mod.startswith("goodfetch_foxhound.")
            ):
                registry = caller.f_globals.setdefault("__warningregistry__", {})
                return CallerSite(
                    filename=caller.f_code.co_filename,
                    lineno=caller.f_lineno,
                    module=mod if isinstance(mod, str) else "<string>",
                    registry=cast("dict[Any, int]", registry)
                    if isinstance(registry, dict)
                    else None,
                )
            caller = caller.f_back
        return None
    finally:
        del frame
        del caller


def _sets(settings: Mapping[str, object], key: str) -> bool:
    """Whether `settings`, nested by segment, set the dotted `key`."""
    *areas, last = key.split(".")
    level = settings
    for segment in areas:
        inner = level.get(segment)
        if not isinstance(inner, Mapping):
            return False
        level = cast("Mapping[str, object]", inner)
    return last in level


def _warn_deprecated_settings(
    settings: Mapping[str, object] | None,
    caller_site: CallerSite | None,
) -> None:
    """Warns once per process for each deprecated key set, at the caller's line.

    Deduplicates against `goodfetch_collie_client.markers`'s canonical process
    registry (ADR 0099) while attributing explicitly to the user's call site so
    Python's default `__main__` `DeprecationWarning` filter works across both
    multi-frame async helpers and sync `PrivateLoop` thread hops without
    altering `goodfetch_collie_client.markers` (which hardcodes `stacklevel=4`).
    """
    if settings is None:
        return
    # Share ADR 0099 once-per-process dedup with `goodfetch_collie_client.markers`
    # so Collie and Foxhound operations never warn twice for the same setting key.
    lock = _collie_markers._lock  # pyright: ignore[reportPrivateUsage]
    warned = _collie_markers._warned  # pyright: ignore[reportPrivateUsage]
    site: CallerSite | None = caller_site
    site_resolved = caller_site is not None
    for key, text in FOXHOUND_DEPRECATED_SETTINGS.items():
        if not _sets(settings, key):
            continue
        marker_key = ("deprecated setting", key)
        with lock:
            if marker_key in warned:
                continue
            warned.add(marker_key)
        if not site_resolved:
            site = capture_caller_site()
            site_resolved = True
        message = f"The setting `{key}` is deprecated. {text}"
        if site is not None:
            warnings.warn_explicit(
                message,
                DeprecationWarning,
                site.filename,
                site.lineno,
                module=site.module,
                registry=site.registry,
            )
        else:
            warnings.warn(message, DeprecationWarning, stacklevel=2)


def _checkpoint_path(
    checkpoint: str | bytes | os.PathLike[str] | os.PathLike[bytes],
) -> str:
    """Resolves `checkpoint` via `os.fspath`, rejecting `bytes` paths cleanly."""
    resolved = os.fspath(checkpoint)
    if not isinstance(resolved, str):
        message = (
            "checkpoint must resolve to str (str or os.PathLike[str]), "
            f"got {type(resolved).__name__} from {type(checkpoint).__name__}"
        )
        raise TypeError(message)
    return resolved


@dataclass(frozen=True, slots=True)
class PreparedRunInputs:
    """Common Run-level wire fields and derived recording save path."""

    fields: dict[str, Any]
    record_path: str | None


async def async_prepare_run_inputs(
    connection: ClientConnection,
    *,
    run_id: str | None = None,
    checkpoint: str | os.PathLike[str] | None = None,
    tags: Iterable[str] | None = None,
    limits: Limits | None = None,
    timeout: timedelta | NotGiven | None = not_given,
    settings: CrawlSettings | None = None,
    recording: Recording | None = None,
    detached: bool = False,
    caller_site: CallerSite | None = None,
) -> PreparedRunInputs:
    """Normalizes common Run-level inputs synchronously, then prepares recording."""
    fields: dict[str, Any] = {}
    if run_id is not None:
        fields["run_id"] = run_id
    if checkpoint is not None:
        fields["checkpoint"] = _checkpoint_path(checkpoint)
    if tags is not None:
        fields["tags"] = list(tags)
    run_limits = limit_list(limits)
    if run_limits:
        fields["limits"] = run_limits
    if not isinstance(timeout, NotGiven):
        fields["timeout"] = timeout_of(timeout, "timeout.run")
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    _warn_deprecated_settings(settings, caller_site)
    prepared_recording, recording_bytes = await connection.prepare_recording(recording)
    record_path: str | None = None
    if prepared_recording is not None:
        fields["recording"] = prepared_recording
        if prepared_recording.mode == RecordingMode.record:
            record_path = prepared_recording.path
    if recording_bytes is not None:
        fields["recording_bytes"] = recording_bytes
    project = connection.project
    if project is not None:
        fields["project"] = project
    if detached:
        fields["detached"] = True
    return PreparedRunInputs(fields=fields, record_path=record_path)
