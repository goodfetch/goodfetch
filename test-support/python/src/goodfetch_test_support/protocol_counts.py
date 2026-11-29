"""A play's protocol counts and redacted wire bytes (ADR 0071).

Python twin of TypeScript's `protocolCountsWithBytes`: counts what the Client
sent and what the engine sent by kind, plus UTF-8 byte totals after applying
the shared snapshot redactions (`snapshot-filters.json`).
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from typing import TYPE_CHECKING, TypedDict, cast

from goodfetch_test_support.play_script import Played, PlayedMessage
from goodfetch_test_support.snapshot import redact

if TYPE_CHECKING:
    import os
    from collections.abc import Sequence


class ProtocolBytes(TypedDict):
    """UTF-8 byte totals after the shared snapshot redactions, by direction."""

    sent: int
    received: int


class ProtocolCounts(TypedDict):
    """What each side of a play sent, by kind and redacted byte total."""

    requests: list[str]
    answers: int
    events: int
    served: list[str]
    replies: int
    bytes: ProtocolBytes


def protocol_counts(
    messages: Sequence[Played],
    *,
    folder: str | os.PathLike[str] | None = None,
    product_version: str | None = None,
    commit: str | None = None,
) -> ProtocolCounts:
    """Count messages by kind and UTF-8 bytes after the shared redactions."""
    requests: list[str] = []
    answers = 0
    events = 0
    served: list[str] = []
    replies = 0
    sent_bytes = 0
    received_bytes = 0

    for played in messages:
        if isinstance(played, PlayedMessage):
            message: object = played.message
            serialized = json.dumps(message, separators=(",", ":"), ensure_ascii=False)
            if isinstance(message, Mapping):
                mapping = cast("Mapping[str, object]", message)
                method_value = mapping.get("method")
                method = method_value if isinstance(method_value, str) else None
                if played.from_ == "client":
                    if method is None:
                        replies += 1
                    else:
                        requests.append(method)
                elif method is None:
                    answers += 1
                elif "id" in mapping:
                    served.append(method)
                else:
                    events += 1
        else:
            serialized = played.raw

        redacted = redact(
            serialized,
            folder=folder,
            product_version=product_version,
            commit=commit,
        )
        length = len(redacted.encode("utf-8"))
        if played.from_ == "client":
            sent_bytes += length
        else:
            received_bytes += length

    return {
        "requests": requests,
        "answers": answers,
        "events": events,
        "served": served,
        "replies": replies,
        "bytes": {
            "sent": sent_bytes,
            "received": received_bytes,
        },
    }
