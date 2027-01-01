"""Internal runtime bridge for first-party Product SDKs (`collie`, `foxhound`).

Named with a leading underscore so `xtask sdk-exports` never exposes it as
public API (STYLE.md). Re-exports the internal runtime primitives that
`goodfetch_collie` and `goodfetch_foxhound` need without scattering deep
imports across private modules of `goodfetch_collie_client`.
"""

from __future__ import annotations

from goodfetch_collie_client._edit_distance import edit_distance
from goodfetch_collie_client._file_saving import save_file, save_folder
from goodfetch_collie_client._followed import PagedReading
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._internal import (
    register_async_model_crawl_run_opener,
    register_sync_model_crawl_run_opener,
)
from goodfetch_collie_client._lifecycle import Connecting, open_sync
from goodfetch_collie_client._relink import ReadItems, ResumableStream, ResumedStream
from goodfetch_collie_client._rpc import ServedRequest
from goodfetch_collie_client._sdk_handlers import (
    declared_handlers,
    serve_async_handlers,
    serve_sync_handlers,
)
from goodfetch_collie_client._trace_context import (
    TraceContext,
    with_trace_context,
)
from goodfetch_collie_client._trace_context import (
    extract as extract_trace_context,
)
from goodfetch_collie_client.markers import deprecated_setting_warnings
from goodfetch_collie_client.sequence import StreamReading

__all__ = [
    "Connecting",
    "PagedReading",
    "ReadItems",
    "ResumableStream",
    "ResumedStream",
    "ServedRequest",
    "StreamReading",
    "TraceContext",
    "declared_handlers",
    "deprecated_setting_warnings",
    "edit_distance",
    "extract_trace_context",
    "object_members",
    "open_sync",
    "register_async_model_crawl_run_opener",
    "register_sync_model_crawl_run_opener",
    "save_file",
    "save_folder",
    "serve_async_handlers",
    "serve_sync_handlers",
    "with_trace_context",
]
