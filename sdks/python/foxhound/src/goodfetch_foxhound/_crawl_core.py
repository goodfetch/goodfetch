"""Pure wire-payload builders shared by async and sync crawl contexts (ADR 0104).

Keeps Hook ending payload formatting in one typed place so async and sync Hook
context classes never duplicate wire-dictionary construction.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from goodfetch_foxhound.generated.open_values import BlockCause


def block_ending_wire(
    cause: BlockCause, message: str | None = None
) -> dict[str, object]:
    """Builds the wire payload for an `after_response` Hook's `block` ending."""
    wire: dict[str, object] = {"kind": "block", "cause": cause}
    if message is not None:
        wire["message"] = message
    return wire
