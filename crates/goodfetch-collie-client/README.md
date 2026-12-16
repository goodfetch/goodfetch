# goodfetch-collie-client

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This crate is the Rust Collie client package that both Products' SDKs build on, with no executable (ADR 0095).

A program installs a Product's crate (`goodfetch-collie` or `goodfetch-foxhound`). Only a library serving both Products installs `goodfetch-collie-client` directly.

```sh
cargo add goodfetch-collie-client
```

```rust
use goodfetch_collie::{Collie, ConnectOptions};
use goodfetch_collie_client::{Connection, Error};

async fn finish_run(connection: &impl Connection) -> Result<String, Error> {
    let report = connection.start().await?.finish().await?;
    Ok(report.run_id.as_str().to_owned())
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let home = tempfile::tempdir()?;
# let options = ConnectOptions::default()
#     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
# goodfetch_runtime::current_thread().enable_all().build()?.block_on(async {
let run_id = Collie::scope(options, async |collie| finish_run(collie).await).await?;
assert!(!run_id.is_empty());
# Ok::<(), Error>(())
# })?;
# Ok(())
# }
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Calls in flight, timeouts, and backpressure

After `hello`, a Connection sends at most the engine's `max_calls_in_flight` calls at once and queues further calls in admission order until earlier answers free a place.

- **Queued wait deadlines (`waited_for`):** An explicit `.timeout(d)` (or a positive integer `timeout` in `RawCall::params`) bounds a call while it waits in the queue and subtracts the queued wait from the wire `timeout` on first dispatch (floored at 1 ms). When left at default on a typed operation with a wire timeout setting, the Connection bounds queued wait by the matching setting from `hello.timeouts` (preserving its layer and origin in `Error::limit`); `.no_timeout()` disables both the queued wait deadline and the wire `timeout`. A call whose deadline passes before dispatch is never sent and fails with `deadline_exceeded` whose `waited_for` is `calls_in_flight` (or `hello` while reconnecting to an Exposed Daemon).
- **Run-lifetime opener separation (`timeout.run`):** Run-opening operations (`run.start`, `recipe.start`, `catalog_run.start`, `crawl.start`) carry `timeout` as `timeout.run` (the Run's lifetime), never as a queued-call wait deadline, so queuing never expires or rewrites it.
- **`connection_overloaded` vs `too_many_calls`:** `connection_overloaded` is raised locally by the Client before sending when the Connection reaches its own `connection.max_pending_calls` (`pending_calls`) or `connection.max_queued_write_bytes` (`queued_write_bytes`) bound. `too_many_calls` is answered by the engine itself when a Connection exceeds the engine's `max_calls_in_flight` cap (`max`); earlier calls continue in both cases.
- **Event stream queue (`max_listener_queue`):** Each event stream on the Connection's Subscription holds at most `max_listener_queue` unread events (1,024 by default; 0 is refused with `setting_invalid`). A lagging stream loses only its own further events and, after delivering those already buffered, ends with `listener_events_lost` while other streams continue.
