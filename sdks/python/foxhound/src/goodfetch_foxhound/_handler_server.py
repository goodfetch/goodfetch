"""Internal JSON-RPC server wiring for Foxhound's registered SDK handlers."""

from __future__ import annotations

import base64
import traceback
from typing import TYPE_CHECKING, Any, TypeVar

import anyio.to_thread
from goodfetch_collie_client._trace_context import (
    TraceContext,
    with_trace_context,
)
from goodfetch_collie_client._trace_context import (
    extract as extract_trace_context,
)
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_collie_client.listeners import spawner

from goodfetch_foxhound.generated.errors import (
    FetchBackendUnavailableError,
    FetchHandlerFailedError,
    SinkHandlerFailedError,
    SinkUnavailableError,
)
from goodfetch_foxhound.generated.models import (
    FetchRequestParams,
    SinkPluginDeliverParams,
    SinkPluginFinishParams,
    SinkPluginProbeParams,
    WriteMode,
)
from goodfetch_foxhound.handlers import (
    AsyncFetchBackendHandler,
    AsyncSinkHandler,
    BackendRequest,
    BackendResponse,
    FetchBackendHandler,
    SinkDelivery,
    SinkHandler,
)

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie_client._rpc import ServedRequest

_TFetch = TypeVar("_TFetch")
_TSink = TypeVar("_TSink")


def merge_declared_handlers(
    collie_declared: Mapping[str, list[str]] | None,
    foxhound_declared: Mapping[str, list[str]] | None,
) -> dict[str, list[str]] | None:
    """Combines Collie Plugin-kind handlers with Foxhound's `fetch`/`sink` handlers."""
    merged: dict[str, list[str]] = {}
    if collie_declared:
        merged.update(collie_declared)
    if foxhound_declared:
        merged.update(foxhound_declared)
    return merged or None


def merge_served_handlers(
    collie_served: Mapping[str, Callable[[ServedRequest], None]] | None,
    foxhound_served: Mapping[str, Callable[[ServedRequest], None]] | None,
) -> dict[str, Callable[[ServedRequest], None]] | None:
    """Combines Collie and Foxhound `ClientConnection.serve` handler maps."""
    merged: dict[str, Callable[[ServedRequest], None]] = {}
    if collie_served:
        merged.update(collie_served)
    if foxhound_served:
        merged.update(foxhound_served)
    return merged or None


def declared_foxhound_handlers(
    fetch_backends: Mapping[str, object] | None,
    sinks: Mapping[str, object] | None,
) -> dict[str, list[str]] | None:
    """Builds the `hello.handlers` map for registered Foxhound SDK handlers."""
    declared: dict[str, list[str]] = {}
    if fetch_backends:
        declared["fetch"] = list(fetch_backends)
    if sinks:
        declared["sink"] = list(sinks)
    return declared or None


def _parse_backend_request(raw: object) -> tuple[str, BackendRequest]:
    params = result_of(FetchRequestParams, raw)
    handler_name = params.handler or ""
    headers = (
        {header.name: header.value for header in params.headers}
        if params.headers
        else {}
    )
    body = base64.b64decode(params.body.root) if params.body is not None else None
    return handler_name, BackendRequest(
        url=params.url,
        method=params.method,
        headers=headers,
        body=body,
        proxy=params.proxy,
    )


def _encode_backend_response(response: BackendResponse) -> dict[str, Any]:
    return {
        "status": response.status,
        "headers": [
            {"name": name, "value": value} for name, value in response.headers.items()
        ],
        "body": base64.b64encode(response.body).decode("ascii"),
    }


def _parse_sink_delivery(raw: object) -> tuple[str, SinkDelivery]:
    params = result_of(SinkPluginDeliverParams, raw)
    handler_name = params.handler or ""
    return handler_name, SinkDelivery(
        delivery_id=params.delivery_id,
        run_epoch=params.run_epoch,
        dataset=params.dataset,
        write_mode=params.write_mode,
        key=params.key,
        records=params.records,
    )


def _fetch_handler_failed(
    handler_name: str, url: str, error: Exception
) -> FetchHandlerFailedError:
    exception_type = type(error).__name__
    exception_message = str(error)
    stack = "".join(traceback.format_exception(error))
    return FetchHandlerFailedError(
        f"Fetch backend SDK handler `{handler_name}` failed with "
        f"{exception_type}: {exception_message}",
        details={
            "backend": handler_name,
            "handler": handler_name,
            "url": url,
            "exception_type": exception_type,
            "exception_message": exception_message,
            "exception_stack": stack,
        },
    )


def _sink_handler_failed(
    handler_name: str, delivery_id: str, error: Exception
) -> SinkHandlerFailedError:
    exception_type = type(error).__name__
    exception_message = str(error)
    stack = "".join(traceback.format_exception(error))
    return SinkHandlerFailedError(
        f"Sink SDK handler `{handler_name}` failed with "
        f"{exception_type}: {exception_message}",
        details={
            "sink": handler_name,
            "delivery_id": delivery_id,
            "handler": handler_name,
            "exception_type": exception_type,
            "exception_message": exception_message,
            "exception_stack": stack,
        },
    )


def _serve_sink_probe(
    sinks: Mapping[str, object],
) -> Callable[[ServedRequest], None]:
    names = set(sinks)

    def handle(request: ServedRequest) -> None:
        async def work() -> dict[str, object]:
            params = result_of(SinkPluginProbeParams, request.params)
            handler_name = params.handler or ""
            if handler_name not in names:
                raise SinkUnavailableError(
                    f"no Sink SDK handler named `{handler_name}` is registered "
                    "on this Connection",
                    details={"sink": handler_name},
                )
            guarantee_class = (
                "at_least_once" if params.write_mode == WriteMode.append else "keyed"
            )
            return {"guarantee_class": guarantee_class, "delivered": {}}

        spawner()(lambda: request.serve(work))

    return handle


def _serve_sink_finish(
    sinks: Mapping[str, object],
) -> Callable[[ServedRequest], None]:
    names = set(sinks)

    def handle(request: ServedRequest) -> None:
        async def work() -> dict[str, object]:
            params = result_of(SinkPluginFinishParams, request.params)
            handler_name = params.handler or ""
            if handler_name not in names:
                raise SinkUnavailableError(
                    f"no Sink SDK handler named `{handler_name}` is registered "
                    "on this Connection",
                    details={"sink": handler_name},
                )
            return {"delivered": True}

        spawner()(lambda: request.serve(work))

    return handle


def _serve_foxhound_handlers(
    fetch_backends: Mapping[str, _TFetch] | None,
    sinks: Mapping[str, _TSink] | None,
    invoke_fetch: Callable[
        [_TFetch, str, BackendRequest, TraceContext | None],
        Awaitable[BackendResponse],
    ],
    invoke_sink: Callable[
        [_TSink, str, SinkDelivery, TraceContext | None],
        Awaitable[None],
    ],
) -> dict[str, Callable[[ServedRequest], None]] | None:
    served: dict[str, Callable[[ServedRequest], None]] = {}
    if fetch_backends:
        registered_fetch = dict(fetch_backends)

        def handle_fetch(request: ServedRequest) -> None:
            meta = extract_trace_context(request.params)

            async def work() -> dict[str, Any]:
                handler_name, req = _parse_backend_request(request.params)
                handler = registered_fetch.get(handler_name)
                if handler is None:
                    raise FetchBackendUnavailableError(
                        f"no Fetch backend SDK handler named `{handler_name}` "
                        "is registered on this Connection",
                        details={"backend": handler_name},
                    )
                response = await invoke_fetch(handler, handler_name, req, meta)
                return _encode_backend_response(response)

            spawner()(lambda: request.serve(work))

        served["fetch.request"] = handle_fetch

    if sinks:
        registered_sinks = dict(sinks)

        def handle_deliver(request: ServedRequest) -> None:
            meta = extract_trace_context(request.params)

            async def work() -> dict[str, Any]:
                handler_name, delivery = _parse_sink_delivery(request.params)
                handler = registered_sinks.get(handler_name)
                if handler is None:
                    raise SinkUnavailableError(
                        f"no Sink SDK handler named `{handler_name}` is registered "
                        "on this Connection",
                        details={"sink": handler_name},
                    )
                await invoke_sink(handler, handler_name, delivery, meta)
                return {"delivered": True, "rejected": []}

            spawner()(lambda: request.serve(work))

        served["sink.probe"] = _serve_sink_probe(registered_sinks)
        served["sink.deliver"] = handle_deliver
        served["sink.finish"] = _serve_sink_finish(registered_sinks)

    return served or None


async def _invoke_async_fetch(
    handler: AsyncFetchBackendHandler,
    handler_name: str,
    req: BackendRequest,
    meta: TraceContext | None,
) -> BackendResponse:
    with with_trace_context(meta):
        try:
            return await handler(req)
        except GoodfetchError:
            raise
        except Exception as error:
            raise _fetch_handler_failed(handler_name, req.url, error) from error


async def _invoke_async_sink(
    handler: AsyncSinkHandler,
    handler_name: str,
    delivery: SinkDelivery,
    meta: TraceContext | None,
) -> None:
    with with_trace_context(meta):
        try:
            await handler(delivery)
        except GoodfetchError:
            raise
        except Exception as error:
            raise _sink_handler_failed(
                handler_name, delivery.delivery_id, error
            ) from error


def _call_sync_fetch(
    handler: FetchBackendHandler,
    handler_name: str,
    req: BackendRequest,
    meta: TraceContext | None,
) -> BackendResponse:
    with with_trace_context(meta):
        try:
            return handler(req)
        except GoodfetchError:
            raise
        except Exception as error:
            raise _fetch_handler_failed(handler_name, req.url, error) from error


def _call_sync_sink(
    handler: SinkHandler,
    handler_name: str,
    delivery: SinkDelivery,
    meta: TraceContext | None,
) -> None:
    with with_trace_context(meta):
        try:
            handler(delivery)
        except GoodfetchError:
            raise
        except Exception as error:
            raise _sink_handler_failed(
                handler_name, delivery.delivery_id, error
            ) from error


async def _invoke_sync_fetch(
    handler: FetchBackendHandler,
    handler_name: str,
    req: BackendRequest,
    meta: TraceContext | None,
) -> BackendResponse:
    return await anyio.to_thread.run_sync(
        _call_sync_fetch,
        handler,
        handler_name,
        req,
        meta,
        abandon_on_cancel=True,
    )


async def _invoke_sync_sink(
    handler: SinkHandler,
    handler_name: str,
    delivery: SinkDelivery,
    meta: TraceContext | None,
) -> None:
    await anyio.to_thread.run_sync(
        _call_sync_sink,
        handler,
        handler_name,
        delivery,
        meta,
        abandon_on_cancel=True,
    )


def serve_async_foxhound_handlers(
    fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None,
    sinks: Mapping[str, AsyncSinkHandler] | None,
) -> dict[str, Callable[[ServedRequest], None]] | None:
    """Builds `ClientConnection.serve` callbacks for async Foxhound SDK handlers."""
    return _serve_foxhound_handlers(
        fetch_backends, sinks, _invoke_async_fetch, _invoke_async_sink
    )


def serve_sync_foxhound_handlers(
    fetch_backends: Mapping[str, FetchBackendHandler] | None,
    sinks: Mapping[str, SinkHandler] | None,
) -> dict[str, Callable[[ServedRequest], None]] | None:
    """Builds `ClientConnection.serve` callbacks for sync Foxhound SDK handlers."""
    return _serve_foxhound_handlers(
        fetch_backends, sinks, _invoke_sync_fetch, _invoke_sync_sink
    )
