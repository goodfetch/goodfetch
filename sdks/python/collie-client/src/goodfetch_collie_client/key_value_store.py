"""A Run's Key-value store (ADR 0103): `run.key_value_store`.

JSON values, and bytes with their content type, by key, kept in the Run's
run state, so a Run resumed by its ID, here or on another machine, finds
them. A `None` from `get` always means an absent key, since `set` takes no
top-level null: an untyped caller's `None` fails in the engine with
`value_invalid`, naming `delete`. One method never answers two types (S2):
`get` on bytes fails with `value_invalid`, and `get_bytes` on JSON. A value
may be typed by a schema in the program's own types (ADR 0082): `set` sends
the form the schema parses back, and `get` answers what it parses. Only
JSON crosses: `set` refuses a value that is not JSON before sending
anything, naming its path.

Its committed keys are listed by `keys(prefix=…)`, an iterator (ADR 0081)
read with `async for`, or `for` in the sync API, in the order of their
Unicode scalar values. The call takes no writer lock and goes when `keys`
is called. A crawl's handler reaches its attempt's own store,
`ctx.run.key_value_store`, whose calls name the attempt, so its writes are
staged with it. TypeScript's `key-value-store.ts` is its twin.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any, Protocol, TypeAlias, TypeVar, cast, overload

from goodfetch_collie_client._key_value_store_core import (
    DELETE,
    GET,
    GET_BYTES,
    KEYS,
    SET,
    SET_BYTES,
    StoreCalls,
    StoredBytes,
    bytes_of,
    existed,
    key_of,
    on_wire,
    read_back,
)
from goodfetch_collie_client._key_value_store_core import (
    KEY as KEY,
)
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.json_values import JSONValue
from goodfetch_collie_client.markers import warn_entry

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

    from pydantic import BaseModel
    from typing_extensions import TypeForm

    from goodfetch_collie_client.generated.models import KeyValueStoreAttempt, RunId
    from goodfetch_collie_client.schema import JSONSchema
    from goodfetch_collie_client.sequence import AsyncSequence, Sequence

__all__ = [
    "AsyncKeyValueStore",
    "AsyncKeyValueStoreView",
    "KeyValueStore",
    "KeyValueStoreView",
    "StoredBytes",
]

T = TypeVar("T")

StoredValue: TypeAlias = (
    list[JSONValue] | dict[str, JSONValue] | str | bool | int | float
)
"""What the store keeps: any JSON value but a top-level null. A nested null is kept."""


class AsyncStoreHost(Protocol):
    """What an async Run's store reaches its engine through: the Run's host."""

    @property
    def id(self) -> RunId:
        """The Run each of its calls names."""
        ...

    async def call(self, operation: str, params: BaseModel) -> object:
        """Sends one call and returns its result, as `AsyncHandleHost.call` does."""
        ...

    def read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], str | None],
    ) -> AsyncSequence[str]:
        """Sends the Sequence `operation`, read with `async for`."""
        ...


class StoreHost(Protocol):
    """What a sync Run's store reaches its engine through: the Run's host."""

    @property
    def id(self) -> RunId:
        """The Run each of its calls names."""
        ...

    def call(self, operation: str, params: BaseModel) -> object:
        """Sends one call and returns its result, as `HandleHost.call` does."""
        ...

    def read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], str | None],
    ) -> Sequence[str]:
        """Sends the Sequence `operation`, read with `for`."""
        ...


class AsyncKeyValueStore:
    """A Run's Key-value store, in the async API. A program never constructs one.

    A key is 1 to 512 Unicode scalar values with no control character;
    another fails with `value_invalid`, naming it. Through a crawl handler's
    `ctx.run.key_value_store` a write is staged with the attempt; through the
    program's own Run value it commits at once, whatever the attempt becomes.
    """

    def __init__(
        self, host: AsyncStoreHost, attempt: KeyValueStoreAttempt | None = None
    ) -> None:
        """Takes its Run's host and, in a handler, the attempt its calls name."""
        self._host = host
        self._calls = StoreCalls(host.id, attempt)

    @overload
    async def get(self, key: str) -> JSONValue: ...
    @overload
    async def get(self, key: str, schema: JSONSchema) -> JSONValue: ...
    @overload
    async def get(self, key: str, schema: TypeForm[T]) -> T | None: ...
    async def get(
        self, key: str, schema: JSONSchema | TypeForm[T] | None = None
    ) -> JSONValue | T:
        """The JSON value stored for `key`, or `None` when the key is absent.

        Answers the JSON value a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding bytes fails with
        `value_invalid`, naming `getBytes`. Takes no writer lock, so it reads a Run no
        program holds without resuming it. Through a crawl attempt (`attempt`), it
        reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).

        Given a schema, it answers the value as that schema parses it, and a
        stored value the schema rejects fails with `value_invalid`, naming the
        first issue's path.
        """
        warn_entry(GET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        result = await self._host.call(GET, self._calls.key_params(key))
        return cast("JSONValue | T", read_back(key, result, schema))

    @overload
    async def set(self, key: str, value: StoredValue | BaseModel) -> None: ...
    @overload
    async def set(self, key: str, value: StoredValue, schema: JSONSchema) -> None: ...
    @overload
    async def set(self, key: str, value: T, schema: TypeForm[T]) -> None: ...
    async def set(
        self,
        key: str,
        value: object,
        schema: JSONSchema | TypeForm[Any] | None = None,
    ) -> None:
        """Commits `value`, any JSON but `None` or a Pydantic model, for `key`.

        Commits a JSON value for a key in a live Run's Key-value store, replacing the
        one it held: the last commit wins. A null value fails with `value_invalid`;
        remove a key with `delete`. Through a crawl attempt (`attempt`), the write is
        staged with the attempt and commits or is discarded with it; once the attempt
        ended, it fails with `attempt_ended`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Given a schema, `value` is stored in the form the schema parses back; a
        Pydantic model is stored by its own type without one. A value that is
        not JSON (`float("nan")`, a `Decimal`, a tuple) or that the schema
        rejects fails with `value_invalid`, naming its path, and nothing is sent.
        """
        warn_entry(SET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        stored = on_wire(key, value, schema)
        await self._host.call(SET, self._calls.set_params(key, stored))

    async def get_bytes(self, key: str) -> StoredBytes | None:
        """The bytes stored for `key`, or `None` when the key is absent.

        Answers the bytes and content type a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding JSON fails with
        `value_invalid`, naming `get`. Takes no writer lock. Through a crawl attempt
        (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return bytes_of(await self._host.call(GET_BYTES, self._calls.key_params(key)))

    async def set_bytes(self, key: str, content: bytes, content_type: str) -> None:
        """Commits `content`, of `content_type`, for `key`.

        Commits bytes with their content type for a key in a live Run's Key-value
        store, replacing what it held: the last commit wins. Bytes over 1 MiB are kept
        as a file in the Run's folder, which its Checkpoints carry.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(SET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params = self._calls.set_bytes_params(key, content, content_type)
        await self._host.call(SET_BYTES, params)

    async def delete(self, key: str) -> bool:
        """Removes `key`, answering whether it existed.

        Removes a key from a live Run's Key-value store and answers whether it existed.
        Through a crawl attempt (`attempt`), the removal is staged with the attempt, and
        whether the key existed counts what the attempt staged.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(DELETE, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return existed(await self._host.call(DELETE, self._calls.key_params(key)))

    def keys(self, *, prefix: str | None = None) -> AsyncSequence[str]:
        """The committed keys that start with `prefix`, every key when left out.

        Sends the committed keys of a Run's Key-value store that start with
        `prefix`, in the order of their Unicode scalar values, in `$/key`
        notifications, one per credit granted with `$/credit`, then answers how many
        it sent. Takes no writer lock.

        Experimental: outside semver until it is promoted (ADR 0030).

        The call is sent at once and read with `async for`; leaving the loop,
        `aclose()`, `close()` or releasing the iterator cancels it.

        Raises:
            ClosedError: The Run is closed.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        warn_entry(KEYS, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return self._host.read(KEYS, self._calls.keys_params(prefix), key_of)


class KeyValueStore:
    """A Run's Key-value store, in the sync API. A program never constructs one.

    A key is 1 to 512 Unicode scalar values with no control character;
    another fails with `value_invalid`, naming it. Through a crawl handler's
    `ctx.run.key_value_store` a write is staged with the attempt; through the
    program's own Run value it commits at once, whatever the attempt becomes.
    """

    def __init__(
        self, host: StoreHost, attempt: KeyValueStoreAttempt | None = None
    ) -> None:
        """Takes its Run's host and, in a handler, the attempt its calls name."""
        self._host = host
        self._calls = StoreCalls(host.id, attempt)

    @overload
    def get(self, key: str) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: JSONSchema) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: TypeForm[T]) -> T | None: ...
    def get(
        self, key: str, schema: JSONSchema | TypeForm[T] | None = None
    ) -> JSONValue | T:
        """The JSON value stored for `key`, or `None` when the key is absent.

        Answers the JSON value a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding bytes fails with
        `value_invalid`, naming `getBytes`. Takes no writer lock, so it reads a Run no
        program holds without resuming it. Through a crawl attempt (`attempt`), it
        reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).

        Given a schema, it answers the value as that schema parses it, and a
        stored value the schema rejects fails with `value_invalid`, naming the
        first issue's path.
        """
        warn_entry(GET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        result = self._host.call(GET, self._calls.key_params(key))
        return cast("JSONValue | T", read_back(key, result, schema))

    @overload
    def set(self, key: str, value: StoredValue | BaseModel) -> None: ...
    @overload
    def set(self, key: str, value: StoredValue, schema: JSONSchema) -> None: ...
    @overload
    def set(self, key: str, value: T, schema: TypeForm[T]) -> None: ...
    def set(
        self,
        key: str,
        value: object,
        schema: JSONSchema | TypeForm[Any] | None = None,
    ) -> None:
        """Commits `value`, any JSON but `None` or a Pydantic model, for `key`.

        Commits a JSON value for a key in a live Run's Key-value store, replacing the
        one it held: the last commit wins. A null value fails with `value_invalid`;
        remove a key with `delete`. Through a crawl attempt (`attempt`), the write is
        staged with the attempt and commits or is discarded with it; once the attempt
        ended, it fails with `attempt_ended`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Given a schema, `value` is stored in the form the schema parses back; a
        Pydantic model is stored by its own type without one. A value that is
        not JSON (`float("nan")`, a `Decimal`, a tuple) or that the schema
        rejects fails with `value_invalid`, naming its path, and nothing is sent.
        """
        warn_entry(SET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        stored = on_wire(key, value, schema)
        self._host.call(SET, self._calls.set_params(key, stored))

    def get_bytes(self, key: str) -> StoredBytes | None:
        """The bytes stored for `key`, or `None` when the key is absent.

        Answers the bytes and content type a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding JSON fails with
        `value_invalid`, naming `get`. Takes no writer lock. Through a crawl attempt
        (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return bytes_of(self._host.call(GET_BYTES, self._calls.key_params(key)))

    def set_bytes(self, key: str, content: bytes, content_type: str) -> None:
        """Commits `content`, of `content_type`, for `key`.

        Commits bytes with their content type for a key in a live Run's Key-value
        store, replacing what it held: the last commit wins. Bytes over 1 MiB are kept
        as a file in the Run's folder, which its Checkpoints carry.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(SET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params = self._calls.set_bytes_params(key, content, content_type)
        self._host.call(SET_BYTES, params)

    def delete(self, key: str) -> bool:
        """Removes `key`, answering whether it existed.

        Removes a key from a live Run's Key-value store and answers whether it existed.
        Through a crawl attempt (`attempt`), the removal is staged with the attempt, and
        whether the key existed counts what the attempt staged.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(DELETE, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return existed(self._host.call(DELETE, self._calls.key_params(key)))

    def keys(self, *, prefix: str | None = None) -> Sequence[str]:
        """The committed keys that start with `prefix`, every key when left out.

        Sends the committed keys of a Run's Key-value store that start with
        `prefix`, in the order of their Unicode scalar values, in `$/key`
        notifications, one per credit granted with `$/credit`, then answers how many
        it sent. Takes no writer lock.

        Experimental: outside semver until it is promoted (ADR 0030).

        The call is sent at once and read with `for`; `close()`, leaving a
        `with` block or releasing the iterator cancels it.

        Raises:
            ClosedError: The Run is closed.
        """
        warn_entry(KEYS, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return self._host.read(KEYS, self._calls.keys_params(prefix), key_of)


class AsyncKeyValueStoreView:
    """Read-only view of a Run's Key-value store in the async API (ADRs 0102, 0103).

    Reached through `AsyncRunView.key_value_store`: reads `get`, `get_bytes`
    and `keys` without taking a writer lock.
    """

    def __init__(self, host: AsyncStoreHost) -> None:
        """Takes the read-only Run host this view queries."""
        self._host = host
        self._calls = StoreCalls(host.id, None)

    @overload
    async def get(self, key: str) -> JSONValue: ...
    @overload
    async def get(self, key: str, schema: JSONSchema) -> JSONValue: ...
    @overload
    async def get(self, key: str, schema: TypeForm[T]) -> T | None: ...
    async def get(
        self, key: str, schema: JSONSchema | TypeForm[T] | None = None
    ) -> JSONValue | T:
        """The JSON value stored for `key`, or `None` when the key is absent.

        Answers the JSON value a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding bytes fails
        with `value_invalid`, naming `getBytes`. Takes no writer lock, so it
        reads a Run no program holds without resuming it. Through a crawl
        attempt (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        result = await self._host.call(GET, self._calls.key_params(key))
        return cast("JSONValue | T", read_back(key, result, schema))

    async def get_bytes(self, key: str) -> StoredBytes | None:
        """The bytes stored for `key`, or `None` when the key is absent.

        Answers the bytes and content type a Run's Key-value store holds for a
        key, as committed, or null when the key is absent. A key holding JSON
        fails with `value_invalid`, naming `get`. Takes no writer lock. Through
        a crawl attempt (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return bytes_of(await self._host.call(GET_BYTES, self._calls.key_params(key)))

    def keys(self, *, prefix: str | None = None) -> AsyncSequence[str]:
        """The committed keys that start with `prefix`, every key when left out.

        Sends the committed keys of a Run's Key-value store that start with
        `prefix`, in the order of their Unicode scalar values, in `$/key`
        notifications, one per credit granted with `$/credit`, then answers how
        many it sent. Takes no writer lock.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return _read_view_keys(self._host, self._calls, prefix)


class KeyValueStoreView:
    """A read-only view of a Run's Key-value store in the sync API (ADRs 0102 and 0103).

    Reached through `RunView.key_value_store`: reads `get`, `get_bytes` and
    `keys` without taking a writer lock.
    """

    def __init__(self, host: StoreHost) -> None:
        """Takes the read-only Run host this view queries."""
        self._host = host
        self._calls = StoreCalls(host.id, None)

    @overload
    def get(self, key: str) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: JSONSchema) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: TypeForm[T]) -> T | None: ...
    def get(
        self, key: str, schema: JSONSchema | TypeForm[T] | None = None
    ) -> JSONValue | T:
        """The JSON value stored for `key`, or `None` when the key is absent.

        Answers the JSON value a Run's Key-value store holds for a key, as
        committed, or null when the key is absent. A key holding bytes fails
        with `value_invalid`, naming `getBytes`. Takes no writer lock, so it
        reads a Run no program holds without resuming it. Through a crawl
        attempt (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        result = self._host.call(GET, self._calls.key_params(key))
        return cast("JSONValue | T", read_back(key, result, schema))

    def get_bytes(self, key: str) -> StoredBytes | None:
        """The bytes stored for `key`, or `None` when the key is absent.

        Answers the bytes and content type a Run's Key-value store holds for a
        key, as committed, or null when the key is absent. A key holding JSON
        fails with `value_invalid`, naming `get`. Takes no writer lock. Through
        a crawl attempt (`attempt`), it reads what the attempt staged first.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(GET_BYTES, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return bytes_of(self._host.call(GET_BYTES, self._calls.key_params(key)))

    def keys(self, *, prefix: str | None = None) -> Sequence[str]:
        """The committed keys that start with `prefix`, every key when left out.

        Sends the committed keys of a Run's Key-value store that start with
        `prefix`, in the order of their Unicode scalar values, in `$/key`
        notifications, one per credit granted with `$/credit`, then answers how
        many it sent. Takes no writer lock.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return _read_view_keys(self._host, self._calls, prefix)


@overload
def _read_view_keys(
    host: AsyncStoreHost, calls: StoreCalls, prefix: str | None
) -> AsyncSequence[str]: ...
@overload
def _read_view_keys(
    host: StoreHost, calls: StoreCalls, prefix: str | None
) -> Sequence[str]: ...
def _read_view_keys(
    host: AsyncStoreHost | StoreHost, calls: StoreCalls, prefix: str | None
) -> AsyncSequence[str] | Sequence[str]:
    warn_entry(KEYS, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS, extra_frames=1)
    return host.read(KEYS, calls.keys_params(prefix), key_of)
