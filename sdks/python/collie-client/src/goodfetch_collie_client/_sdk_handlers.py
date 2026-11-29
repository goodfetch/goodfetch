"""SDK handlers for Collie's Plugin kinds (ADRs 0033, 0104 and 0132).

Serves incoming Plugin-kind requests from the engine to the Connection's
registered handlers: async handlers run in tasks spawned in the Connection's
task group (cancelled on `$/cancel` and when the Connection closes), and sync
handlers run on worker threads via
`anyio.to_thread.run_sync(..., abandon_on_cancel=True)` (never on the private
loop thread, discarding any late answer on `$/cancel`). A `GoodfetchError`
raised by a handler keeps its code; any other exception becomes the kind's
`<kind>_handler_failed` naming the handler and carrying type, message and
stack. Each handler runs under the incoming request's `_meta` Trace context.
"""

from __future__ import annotations

import traceback
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import TYPE_CHECKING, cast

import anyio.to_thread
from pydantic import BaseModel

from goodfetch_collie_client._trace_context import (
    TraceContext,
    extract,
    with_trace_context,
)
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    ProgramError,
    UnavailableError,
)
from goodfetch_collie_client.generated.plugins import (
    SDK_HANDLER_SPECS,
    SdkHandlerSpec,
)
from goodfetch_collie_client.goodfetch_error import (
    BaseGoodfetchError,
    ErrorClass,
    GoodfetchError,
)
from goodfetch_collie_client.listeners import spawner

if TYPE_CHECKING:
    from goodfetch_collie_client._rpc import ServedRequest

_AsyncGenericHandler = Callable[[BaseModel], Awaitable[BaseModel | None]]
_SyncGenericHandler = Callable[[BaseModel], BaseModel | None]


def _extract_map(
    handler_options: Mapping[str, object], option: str
) -> dict[str, object] | None:
    raw = handler_options.get(option)
    if not isinstance(raw, Mapping) or not raw:
        return None
    mapping = cast("Mapping[object, object]", raw)
    return {str(name): fn for name, fn in mapping.items()}


def declared_handlers(
    handler_options: Mapping[str, object],
    specs: Sequence[SdkHandlerSpec] = SDK_HANDLER_SPECS,
) -> dict[str, list[str]] | None:
    """The `hello.handlers` map declaring registered SDK handler names by kind."""
    declared: dict[str, list[str]] = {}
    for spec in specs:
        registered = _extract_map(handler_options, spec.option)
        if registered:
            declared[spec.kind] = list(registered)
    return declared or None


def serve_async_handlers(
    handler_options: Mapping[str, object],
    specs: Sequence[SdkHandlerSpec] = SDK_HANDLER_SPECS,
    error_classes: Mapping[str, ErrorClass] = ERROR_CLASSES,
) -> dict[str, Callable[[ServedRequest], None]] | None:
    """Builds `ClientConnection.serve` callbacks for all registered async handlers."""
    served: dict[str, Callable[[ServedRequest], None]] = {}
    for spec in specs:
        registered = _extract_map(handler_options, spec.option)
        if registered:
            typed = cast("dict[str, _AsyncGenericHandler]", registered)
            served[spec.wire_method] = _serve_async_kind(spec, typed, error_classes)
    return served or None


def serve_sync_handlers(
    handler_options: Mapping[str, object],
    specs: Sequence[SdkHandlerSpec] = SDK_HANDLER_SPECS,
    error_classes: Mapping[str, ErrorClass] = ERROR_CLASSES,
) -> dict[str, Callable[[ServedRequest], None]] | None:
    """Builds `ClientConnection.serve` callbacks for all registered sync handlers.

    Each call runs on a worker thread with `abandon_on_cancel=True`, never on
    the private loop thread, so a `$/cancel` from the engine immediately stops
    waiting and discards any late answer (ADR 0104).
    """
    served: dict[str, Callable[[ServedRequest], None]] = {}
    for spec in specs:
        registered = _extract_map(handler_options, spec.option)
        if registered:
            typed = cast("dict[str, _SyncGenericHandler]", registered)
            served[spec.wire_method] = _serve_sync_kind(spec, typed, error_classes)
    return served or None


def _serve_async_kind(
    spec: SdkHandlerSpec,
    registered: dict[str, _AsyncGenericHandler],
    error_classes: Mapping[str, ErrorClass],
) -> Callable[[ServedRequest], None]:
    def handle(request: ServedRequest) -> None:
        meta = extract(request.params)

        async def work() -> dict[str, object]:
            params = result_of(spec.params_type, request.params)
            handler_name = str(getattr(params, "handler", None) or "")
            handler = registered.get(handler_name)
            if handler is None:
                raise _kind_unavailable(spec, handler_name, params, error_classes)
            with with_trace_context(meta):
                try:
                    answer = await handler(params)
                except GoodfetchError:
                    raise
                except Exception as error:
                    raise _kind_handler_failed(
                        spec, handler_name, params, error, error_classes
                    ) from error
            return _encode_answer(spec, answer)

        spawn = spawner()
        spawn(lambda: request.serve(work))

    return handle


def _serve_sync_kind(
    spec: SdkHandlerSpec,
    registered: dict[str, _SyncGenericHandler],
    error_classes: Mapping[str, ErrorClass],
) -> Callable[[ServedRequest], None]:
    def handle(request: ServedRequest) -> None:
        meta = extract(request.params)

        async def work() -> dict[str, object]:
            params = result_of(spec.params_type, request.params)
            handler_name = str(getattr(params, "handler", None) or "")
            handler = registered.get(handler_name)
            if handler is None:
                raise _kind_unavailable(spec, handler_name, params, error_classes)
            answer = await anyio.to_thread.run_sync(
                _invoke_sync,
                spec,
                handler,
                handler_name,
                params,
                meta,
                error_classes,
                abandon_on_cancel=True,
            )
            return _encode_answer(spec, answer)

        spawn = spawner()
        spawn(lambda: request.serve(work))

    return handle


def _invoke_sync(
    spec: SdkHandlerSpec,
    handler: _SyncGenericHandler,
    handler_name: str,
    params: BaseModel,
    meta: TraceContext | None,
    error_classes: Mapping[str, ErrorClass],
) -> BaseModel | None:
    """Runs a sync SDK handler under `meta`'s Trace context on a worker thread."""
    with with_trace_context(meta):
        try:
            return handler(params)
        except GoodfetchError:
            raise
        except Exception as error:
            raise _kind_handler_failed(
                spec, handler_name, params, error, error_classes
            ) from error


def _encode_answer(spec: SdkHandlerSpec, answer: BaseModel | None) -> dict[str, object]:
    if spec.none_means_delivered and answer is None:
        return {"delivered": True}
    if answer is None:
        return {}
    return answer.model_dump(mode="json", by_alias=True, exclude_none=True)


def _unavailable_details(
    kind: str,
    handler_name: str,
    params: BaseModel,
) -> dict[str, object]:
    if kind == "extract":
        return {"extractor": handler_name}
    if kind == "notification":
        return {"channel": handler_name}
    if kind == "secret":
        return {
            "placeholder": "",
            "reference": str(getattr(params, "reference", "") or ""),
            "provider": handler_name,
            "failure": "provider_failed",
            "fix": (
                f"Register a `secret` SDK handler named `{handler_name}` on connect()."
            ),
        }
    if kind == "proxy":
        return {
            "provider": handler_name,
            "proxy": "",
            "failure": "unrecognized",
        }
    if kind == "browser":
        return {"backend": handler_name}
    if kind == "model":
        return {"reason": "unreachable"}
    if kind in ("decision", "search"):
        return {"provider": handler_name}
    if kind == "challenge":
        return {"solver": handler_name}
    if kind == "code":
        return {"source": handler_name}
    return {"handler": handler_name}


def _kind_unavailable(
    spec: SdkHandlerSpec,
    handler_name: str,
    params: BaseModel,
    error_classes: Mapping[str, ErrorClass],
) -> BaseGoodfetchError:
    message = (
        f"no `{spec.kind}` SDK handler named `{handler_name}` is registered "
        "on this Connection"
    )
    details = _unavailable_details(spec.kind, handler_name, params)
    error_cls = error_classes.get(spec.unavailable_code)
    if error_cls is not None:
        return error_cls(message, details=details)
    return UnavailableError(
        message,
        code=spec.unavailable_code,
        group="unavailable",
        retryable=True,
        details=details,
    )


def _kind_handler_failed(
    spec: SdkHandlerSpec,
    handler_name: str,
    params: BaseModel,
    error: Exception,
    error_classes: Mapping[str, ErrorClass],
) -> BaseGoodfetchError:
    """Wraps a handler's own exception in `<kind>_handler_failed` (ADR 0104)."""
    exc_type = type(error).__name__
    exc_message = str(error)
    exc_stack = traceback.format_exc()
    details: dict[str, object] = {
        "handler": handler_name,
        "exception_type": exc_type,
        "exception_message": exc_message,
        "exception_stack": exc_stack,
    }
    if spec.kind == "extract":
        details["extractor"] = handler_name
        details["url"] = str(getattr(params, "url", ""))
    elif spec.kind == "notification":
        details["channel"] = handler_name
        details["event_id"] = str(getattr(params, "event_id", ""))
    message = (
        f"`{spec.kind}` SDK handler `{handler_name}` failed with "
        f"{exc_type}: {exc_message}"
    )
    error_cls = error_classes.get(spec.handler_failed_code)
    if error_cls is not None:
        return error_cls(message, details=details)
    return ProgramError(
        message,
        code=spec.handler_failed_code,
        group="program",
        retryable=False,
        details=details,
    )
