"""Run inputs shared by direct reads, batches and crawls."""

from __future__ import annotations

import inspect
import os
import warnings
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, cast

from goodfetch_collie_client._runtime import deprecated_setting_warnings
from goodfetch_collie_client.generated.models import (
    RecordingMode,
    RunFinishParams,
    RunInstance,
    RunStopParams,
)
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.limits import limit_list
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    from collections.abc import Iterable, Mapping
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import Recording, RunId
    from goodfetch_collie_client.limits import Limits
    from pydantic import BaseModel

    from goodfetch_foxhound.generated.settings import CrawlSettings


FINISH_TIMEOUT_SETTING = "timeout.run"
STOP_TIMEOUT_SETTING = "timeout.close"


def wire_model(model: BaseModel) -> dict[str, object]:
    """`model` as the wire spells it, a field left unset left out."""
    return model.model_dump(
        mode="json", by_alias=True, exclude_unset=True, warnings=False
    )


def finish_params(
    run_id: RunId, timeout: timedelta | NotGiven | None
) -> RunFinishParams:
    """The Run lifetime bounds finish unless the caller supplied a timeout."""
    params = RunFinishParams(run_id=run_id)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, FINISH_TIMEOUT_SETTING)
    return params


def stop_params(
    run_id: RunId,
    timeout: timedelta | NotGiven | None,
    *,
    expected_instance: str | NotGiven | None = not_given,
) -> RunStopParams:
    """Stop has a close deadline and an optional expected Run instance."""
    params = RunStopParams(run_id=run_id)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, STOP_TIMEOUT_SETTING)
    if not isinstance(expected_instance, NotGiven):
        params.expected_instance = (
            None if expected_instance is None else RunInstance(expected_instance)
        )
    return params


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


def _warn_deprecated_settings(
    settings: Mapping[str, object] | None,
    caller_site: CallerSite | None,
) -> None:
    """Keep Python's __main__ filter working across the PrivateLoop thread hop."""
    for message in deprecated_setting_warnings(settings, FOXHOUND_DEPRECATED_SETTINGS):
        if caller_site is None:
            caller_site = capture_caller_site()
        if caller_site is not None:
            warnings.warn_explicit(
                message,
                DeprecationWarning,
                caller_site.filename,
                caller_site.lineno,
                module=caller_site.module,
                registry=caller_site.registry,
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
