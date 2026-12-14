"""Pure wire-encoding and param-building helpers for Key-value stores (ADR 0103).

Shared by both `AsyncKeyValueStore` and `KeyValueStore` so neither twin
duplicates parameter construction, notification decoding, or schema codecs.
Imports of `generated.models` stay deferred inside functions.
"""

from __future__ import annotations

import base64
import json
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, cast

from pydantic import BaseModel

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import ValueInvalidError
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.json_values import JSONValue, non_json
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.schema import (
    SchemaCodec,
    SchemaRejectedError,
    ValueNotJSONError,
    schema_codec,
)

if TYPE_CHECKING:
    from typing_extensions import TypeForm

    from goodfetch_collie_client.generated.models import (
        KeyValueStoreAttempt,
        KeyValueStoreKeyParams,
        KeyValueStoreSetBytesParams,
        KeyValueStoreSetParams,
        RunId,
    )

GET = "key_value_store.get"
"""The operation `get` sends."""

SET = "key_value_store.set"
"""The operation `set` sends."""

GET_BYTES = "key_value_store.get_bytes"
"""The operation `get_bytes` sends."""

SET_BYTES = "key_value_store.set_bytes"
"""The operation `set_bytes` sends."""

DELETE = "key_value_store.delete"
"""The operation `delete` sends."""

KEYS = "key_value_store.keys"
"""The operation `keys` sends."""

KEY = "$/key"
"""The notification that carries one of its keys."""


@dataclass(frozen=True)
class StoredBytes:
    """Bytes a Key-value store keeps, with their content type."""

    content: bytes
    """The bytes."""
    content_type: str
    """Their content type, such as `image/png`."""


@dataclass(frozen=True)
class StoreCalls:
    """The params of a store's calls, shared by its async and sync APIs."""

    run_id: RunId
    """The Run whose store it is."""
    attempt: KeyValueStoreAttempt | None
    """The crawl attempt its handler's calls name; `None` for the program's Run."""

    def key_params(self, key: str) -> KeyValueStoreKeyParams:
        """What `get`, `get_bytes` and `delete` send for `key`."""
        from goodfetch_collie_client.generated.models import KeyValueStoreKeyParams

        return KeyValueStoreKeyParams.model_construct(None, **self._on(key))

    def set_params(self, key: str, value: JSONValue) -> KeyValueStoreSetParams:
        """What `set` sends for `key`."""
        from goodfetch_collie_client.generated.models import KeyValueStoreSetParams

        return KeyValueStoreSetParams.model_construct(
            None, **self._on(key), value=value
        )

    def set_bytes_params(
        self, key: str, content: bytes, content_type: str
    ) -> KeyValueStoreSetBytesParams:
        """What `set_bytes` sends for `key`."""
        from goodfetch_collie_client.generated.models import (
            KeyValueStoreContent,
            KeyValueStoreSetBytesParams,
        )

        return KeyValueStoreSetBytesParams.model_construct(
            None,
            **self._on(key),
            content=KeyValueStoreContent(base64.b64encode(content).decode("ascii")),
            content_type=content_type,
        )

    def keys_params(self, prefix: str | None) -> dict[str, object]:
        """What `keys` sends: its prefix, left out when `None`, and no attempt."""
        params: dict[str, object] = {"run_id": self.run_id.root}
        if prefix is not None:
            params["prefix"] = prefix
        return params

    def _on(self, key: str) -> dict[str, Any]:
        """The fields naming the Run, `key`, and the attempt when there is one."""
        on = {} if self.attempt is None else {"attempt": self.attempt}
        return {"run_id": self.run_id, "key": key, **on}


def prepare_keys_params(calls: StoreCalls, prefix: str | None) -> dict[str, object]:
    """Emits the `keys` stability warning and builds its wire parameters."""
    warn_entry(KEYS, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    return calls.keys_params(prefix)


def key_of(method: str, params: object) -> str | None:
    """The key a `$/key` notification carries; `None` for another notification."""
    if method != KEY:
        return None
    members = object_members(params)
    key = None if members is None else members.get("key")
    return key if isinstance(key, str) else None


def on_wire(key: str, value: object, schema: object) -> JSONValue:
    """`value` as `set` sends it for `key`: encoded by `schema`, or its own model.

    Raises:
        ValueInvalidError: It holds something that is not JSON, or its schema
            would not parse its JSON back.
        SchemaValidatorFailedError: A validator raised something other than a
            rejection.
    """
    codec: SchemaCodec[Any] | None = None
    if schema is not None:
        codec = schema_codec(cast("TypeForm[Any]", schema))
    elif isinstance(value, BaseModel):
        codec = schema_codec(type(value))
    if codec is None:
        refused = non_json(value)
        if refused is not None:
            raise _not_json(key, ValueNotJSONError(refused))
        return cast("JSONValue", value)
    try:
        return codec.encode(value)
    except ValueNotJSONError as refused_value:
        raise _not_json(key, refused_value) from None
    except SchemaRejectedError as rejected:
        raise _rejected(
            key, "given", rejected, "Give a value the schema accepts."
        ) from None


def read_back(key: str, result: object, schema: object) -> object:
    """What `get` answers for `key`: its value, parsed by `schema` when one is given.

    Raises:
        ValueInvalidError: The schema rejects the stored value.
        SchemaValidatorFailedError: A validator raised something other than a
            rejection.
    """
    from goodfetch_collie_client.generated.models import KeyValueStoreValue

    stored = cast("JSONValue", result_of(KeyValueStoreValue, result).value)
    if schema is None or stored is None:
        return stored
    codec: SchemaCodec[object] = schema_codec(cast("TypeForm[object]", schema))
    try:
        return codec.decode(stored)
    except SchemaRejectedError as rejected:
        raise _rejected(
            key,
            "stored",
            rejected,
            "Read it with the schema it was stored under, or without one, and "
            "store it again in the new shape.",
        ) from None


def bytes_of(result: object) -> StoredBytes | None:
    """What `get_bytes` answers: the key's bytes, or `None` when it is absent."""
    from goodfetch_collie_client.generated.models import KeyValueStoreBytesValue

    stored = result_of(KeyValueStoreBytesValue, result).bytes
    if stored is None:
        return None
    return StoredBytes(base64.b64decode(stored.content.root), stored.content_type)


def existed(result: object) -> bool:
    """What `delete` answers: whether the key existed."""
    from goodfetch_collie_client.generated.models import KeyValueStoreDeleted

    return result_of(KeyValueStoreDeleted, result).existed


def _not_json(key: str, refused: ValueNotJSONError) -> ValueInvalidError:
    """`value_invalid` for the value of `key` that is not JSON."""
    return _refused(
        f"The Key-value store refused the value of {_quoted(key)}: {refused}.",
        key,
        reason="value_not_json",
        path=refused.path,
        fix="Encode it as JSON first: a `str`, an `int`, a finite `float`, a `bool`, "
        "`None`, a `list` or a `dict` with `str` keys, or give the schema that "
        "encodes it.",
    )


def _rejected(
    key: str, side: str, rejected: SchemaRejectedError, fix: str
) -> ValueInvalidError:
    """`value_invalid` for the value of `key` its schema rejected, on `side`."""
    return _refused(
        f"The schema rejected the value {side} for {_quoted(key)}: {rejected}.",
        key,
        reason="value_schema",
        path=rejected.issues[0].path if rejected.issues else "",
        fix=fix,
    )


def _refused(
    message: str, key: str, *, reason: str, path: str, fix: str
) -> ValueInvalidError:
    return ValueInvalidError(
        message,
        fix=fix,
        details={"key": key, "refused": "value", "reason": reason, "path": path},
    )


def _quoted(key: str) -> str:
    return json.dumps(key, ensure_ascii=False)
