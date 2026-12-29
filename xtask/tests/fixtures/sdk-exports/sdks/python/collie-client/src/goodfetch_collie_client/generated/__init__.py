"""What `xtask codegen` writes."""

from __future__ import annotations

from typing import TYPE_CHECKING, Final

if TYPE_CHECKING:
    from . import (
        handles as handles,
        models as models,
    )

_SUBMODULES: Final[frozenset[str]] = frozenset({
    "handles",
    "models",
})

