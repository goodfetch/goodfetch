"""Internal JSON-RPC server wiring for Foxhound's registered SDK handlers."""

from __future__ import annotations

import base64
import traceback
from collections.abc import Callable, Mapping
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
from goodfetch_collie_client._trace_context import (
    TraceContext,
    with_trace_context,
)
from goodfetch_collie_client._trace_context import (
    extract as extract_trace_context,
)
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_collie_client.listeners import spawner

from goodfetch_foxhound.generated.errors import (
    FetchBackendUnavailableError,
    FetchHandlerFailedError,
    SinkHandlerFailedError,
    SinkUnavailableError,
)
from goodfetch_foxhound.generated.models import SinkPluginRecord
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
    from goodfetch_collie_client._rpc import ServedRequest


def _as_fields(raw: object) -> Mapping[str, Any]:
    if isinstance(raw, Mapping):
        return cast("Mapping[str, Any]", raw)
    return {}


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
    fields = _as_fields(raw)
    handler_name = str(fields.get("handler", ""))
    url = str(fields.get("url", ""))
    method = str(fields.get("method", "GET"))
    raw_proxy: object = fields.get("proxy")
    proxy = raw_proxy if isinstance(raw_proxy, str) else None
    headers: dict[str, str] = {}
    raw_headers: object = fields.get("headers")
    if isinstance(raw_headers, list):
        for entry in cast("list[object]", raw_headers):
            if isinstance(entry, Mapping):
                entry_map = cast("Mapping[str, Any]", entry)
                name: object = entry_map.get("name")
                value: object = entry_map.get("value")
                if isinstance(name, str) and isinstance(value, str):
                    headers[name] = value
    raw_body: object = fields.get("body")
    body = base64.b64decode(raw_body) if isinstance(raw_body, str) else None
    return handler_name, BackendRequest(
        url=url, method=method, headers=headers, body=body, proxy=proxy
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
    fields = _as_fields(raw)
    handler_name = str(fields.get("handler", ""))
    delivery_id = str(fields.get("delivery_id", ""))
    raw_epoch: object = fields.get("run_epoch", 0)
    run_epoch = raw_epoch if isinstance(raw_epoch, int) else 0
    dataset = str(fields.get("dataset", ""))
    raw_records: object = fields.get("records")
    records = (
        [
            SinkPluginRecord.model_validate(item)
            for item in cast("list[object]", raw_records)
            if isinstance(item, Mapping)
        ]
        if isinstance(raw_records, list)
        else []
    )
    return handler_name, SinkDelivery(
        delivery_id=delivery_id,
        run_epoch=run_epoch,
        dataset=dataset,
        records=records,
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
            fields = _as_fields(request.params)
            handler_name = str(fields.get("handler", ""))
            if handler_name not in names:
                raise SinkUnavailableError(
                    f"no Sink SDK handler named `{handler_name}` is registered "
                    "on this Connection",
                    details={"sink": handler_name},
                )
            write_mode = str(fields.get("write_mode", "append"))
            guarantee_class = "at_least_once" if write_mode == "append" else "keyed"
            return {"guarantee_class": guarantee_class, "delivered": {}}

        spawner()(lambda: request.serve(work))

    return handle


def _serve_sink_finish(
    sinks: Mapping[str, object],
) -> Callable[[ServedRequest], None]:
    names = set(sinks)

    def handle(request: ServedRequest) -> None:
        async def work() -> dict[str, object]:
            fields = _as_fields(request.params)
            handler_name = str(fields.get("handler", ""))
            if handler_name not in names:
                raise SinkUnavailableError(
                    f"no Sink SDK handler named `{handler_name}` is registered "
                    "on this Connection",
                    details={"sink": handler_name},
                )
            return {"finalized": True}

        spawner()(lambda: request.serve(work))

    return handle


def serve_async_foxhound_handlers(
    fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None,
    sinks: Mapping[str, AsyncSinkHandler] | None,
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
                with with_trace_context(meta):
                    try:
                        response = await handler(req)
                    except GoodfetchError:
                        raise
                    except Exception as error:
                        raise _fetch_handler_failed(
                            handler_name, req.url, error
                        ) from error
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
                        f"no Sink SDK handler named `{handler_name}` "
                        "is registered on this Connection",
                        details={"sink": handler_name},
                    )
                with with_trace_context(meta):
                    try:
                        await handler(delivery)
                    except GoodfetchError:
                        raise
                    except Exception as error:
                        raise _sink_handler_failed(
                            handler_name, delivery.delivery_id, error
                        ) from error
                return {"delivered": True, "rejected": []}

            spawner()(lambda: request.serve(work))

        served["sink.probe"] = _serve_sink_probe(registered_sinks)
        served["sink.deliver"] = handle_deliver
        served["sink.finish"] = _serve_sink_finish(registered_sinks)

    return served or None


def _invoke_sync_fetch(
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


def _invoke_sync_sink(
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


def serve_sync_foxhound_handlers(
    fetch_backends: Mapping[str, FetchBackendHandler] | None,
    sinks: Mapping[str, SinkHandler] | None,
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
                response = await anyio.to_thread.run_sync(
                    _invoke_sync_fetch,
                    handler,
                    handler_name,
                    req,
                    meta,
                    abandon_on_cancel=True,
                )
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
                        f"no Sink SDK handler named `{handler_name}` "
                        "is registered on this Connection",
                        details={"sink": handler_name},
                    )
                await anyio.to_thread.run_sync(
                    _invoke_sync_sink,
                    handler,
                    handler_name,
                    delivery,
                    meta,
                    abandon_on_cancel=True,
                )
                return {"delivered": True, "rejected": []}

            spawner()(lambda: request.serve(work))

        served["sink.probe"] = _serve_sink_probe(registered_sinks)
        served["sink.deliver"] = handle_deliver
        served["sink.finish"] = _serve_sink_finish(registered_sinks)

    return served or None
