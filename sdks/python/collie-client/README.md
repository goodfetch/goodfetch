# goodfetch-collie-client

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This is the Python Collie client package, which both Products' SDKs share (ADR 0095). It has no executable.

A program installs a Product's package (`goodfetch-collie` or `goodfetch-foxhound`). Only a library serving both Products installs `goodfetch-collie-client` directly.

```sh
uv add goodfetch-collie-client
```

```python
from goodfetch_collie import Collie
from goodfetch_collie_client.connection_type import Connection


def finish_run(connection: Connection) -> None:
    run = connection.start()
    run.finish()


with Collie.connect() as collie:
    finish_run(collie)
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Schemas

A program types data with a schema in its own types (ADR 0082): a Pydantic model class, any other type Pydantic's `TypeAdapter` accepts (`list[Book]`, a dataclass, a `TypedDict`), or a JSON Schema written by hand (`JSONSchema`), whose values are `JSONValue` and `JSONObject`. The engine receives the schema's validation side; a sent value is encoded by alias, a `Decimal` as an exact string and without computed fields, and must parse back as itself; an answer is decoded by the schema's own parse. The schema types the values a program sends and receives, a `Literal`, an `Annotated` or a union included. Results keep the fields this SDK does not know, and inputs refuse them. Only JSON crosses: a value that is not JSON (`NaN`, an object only pickle could carry, a key that is not a string) raises from the call that sent it, naming its path as a JSON Pointer.

Supported range, tested at its floor, which `uv.lock` pins:

| Library | Versions |
|---|---|
| Pydantic | 2.14.1 and later 2.x |

## Calls in flight, queued deadlines and admission

`hello`'s result sets how many calls may be in flight at once (`max_calls_in_flight`, uncapped when omitted, including after reconnect) and the resolved `timeout.*` settings (`timeouts`) (ADR 0038). Calls past the cap wait in a FIFO queue and are sent in order as answers free places.

- **Explicit `timeout`:** counts from when the call was made. If it passes while queued or held during reconnect, the call fails unsent with `DeadlineExceededError` (`deadline_exceeded`, `details["waited_for"]` set to `"calls_in_flight"` or `"hello"`). When sent in time, its wire `timeout` is reduced by the time spent queued (floored at `1 ms`), and a permitted reconnect resend keeps that first wire timeout.
- **Resolved `hello.timeouts`:** an omitted `timeout` on a typed operation uses the resolved setting from `hello.timeouts` (preserving its `layer` and `origin`) to bound queued wait only, leaving `timeout` omitted on the wire when sent in time and starting a fresh hold wait on reconnect. Passing `timeout=None` disables the wait timeout; `0` or invalid values pass through for the engine's `setting_invalid`. Run-lifetime openers (`run.start`, `recipe.start`, `catalog_run.start`, `crawl.start`) keep `timeout` as the Run's lifetime rather than a queued call wait (ADR 0080).
- **Cancellation:** cancelling a call while queued or waiting to acquire the write lock (including a sync `KeyboardInterrupt`) drops it unsent with no `$/cancel`; cancelling a sent call sends `$/cancel` and keeps its in-flight place until answered.
- **Local admission bounds and listener queues:** `connection.max_pending_calls` (`10_000` by default) and `connection.max_queued_write_bytes` (`64 MiB` by default, always permitting a single message when zero bytes are unwritten) fail fast unsent with `ConnectionOverloadedError` (`connection_overloaded`), distinct from the engine's `TooManyCallsError` (`too_many_calls`); neither is automatically retried. Published-event listeners are bounded by `max_listener_queue` (`1_024` by default): a slow listener that overflows its queue is removed with `ListenerEventsLostError` (`listener_events_lost`), logged at error on `goodfetch.client`, while other calls and listeners continue (ADR 0081).
