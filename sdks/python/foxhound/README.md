# goodfetch-foxhound

Foxhound's Python SDK package (ADR 0095). Area 11 fills it.

The first use in a process of an Experimental member, one outside semver until it is promoted, warns once through `warnings`, as an `ExperimentalWarning`, a `UserWarning` (ADR 0030). A program that accepts its Experimental members hides the warning with a filter on the category this package exports:

```python
import warnings

from goodfetch_foxhound import ExperimentalWarning

warnings.filterwarnings("ignore", category=ExperimentalWarning)
```

## Calls in flight, queued deadlines and admission

`AsyncFoxhound` and `Foxhound` share the Collie client package's FIFO call queue (`hello`'s `max_calls_in_flight`), queued deadline enforcement (`DeadlineExceededError` with `waited_for: "calls_in_flight"` or `"hello"`, explicit `timeout` subtraction with a `1 ms` floor preserved on permitted reconnect resends, and resolved `hello.timeouts` defaults while keeping `crawl.start` and other Run-lifetime openers separate from call waits), local admission bounds (`connection.max_pending_calls` default `10_000`, `connection.max_queued_write_bytes` default `64 MiB` failing fast unsent with `ConnectionOverloadedError`, distinct from `TooManyCallsError`, never auto-retried), and `max_listener_queue` (`1_024` default, isolating slow listeners with `ListenerEventsLostError` logged at error on `goodfetch.client`).
