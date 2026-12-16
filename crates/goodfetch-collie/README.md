# goodfetch-collie

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This crate is Collie's Rust SDK and its executable.

```sh
cargo add goodfetch-collie
```

```rust
use goodfetch_collie::{Collie, ConnectOptions};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let home = tempfile::tempdir()?;
# let options = ConnectOptions::default()
#     .environment([("GOODFETCH_HOME".into(), home.path().into())].into());
# goodfetch_runtime::current_thread().enable_all().build()?.block_on(async {
let report = Collie::scope(options, async |collie| {
    collie.start().await?.finish().await
})
.await?;
println!("{} ended {:?}", report.run_id, report.lifecycle);
# Ok::<(), goodfetch_collie::Error>(())
# })?;
# Ok(())
# }
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Prerequisites

Building the crate from source needs, on the build machine:

- CMake
- make
- a C and C++ compiler
- libclang
- git

A build without one of them fails. On Debian or Ubuntu, beside the C
compiler that Rust links with:

```sh
apt install cmake make g++ libclang-dev git
```

## The Rust SDK

```sh
cargo add goodfetch-collie
```

A connection is the Product: `Collie::connect` starts Collie's engine in
your program's own process, and `Collie::scope` opens a connection, lends it
to a body and closes it after. Its handles are cheap clones that are `Send`,
`Sync` and `'static`, and its futures run on any executor. A program that
does not use async calls the same names under `goodfetch_collie::blocking`.

A connection, and every Run, Session or page under it, belongs to the
process that opened it: a child created by `fork` that uses one gets
`connection_forked` before anything reaches the parent's engine, and
connects on its own (ADR 0078).

The engine runs in a process group of its own and the crate installs no
signal handler, so a terminal's Ctrl+C reaches only your program, whose
default ends it at once, as SIGTERM's does, running no destructor and
before the Run can checkpoint. Close the Run on SIGINT and SIGTERM, then
the connection: wait for the signal beside the work, with
`tokio::signal::ctrl_c()` and `tokio::signal::unix::signal` for SIGTERM or
your own handler, then call `run.close()` and `collie.close()`. The engine
then stops the Run with a Checkpoint, and the next start under its Run ID
resumes from it (ADRs 0078 and 0093). A call cut short because the engine
ended fails with `engine_exited`, whose details hold the engine's
`exit_code`, the `signal` that ended it and `stderr_tail`, the last 64 KiB
of its stderr.

### Calls in flight, timeouts, and backpressure

After `hello`, a Connection paces calls to the engine's
`max_calls_in_flight` cap, queuing excess calls in admission order until
earlier answers free a place:

- **Queued wait deadlines (`waited_for`):** An explicit `.timeout(d)` (or
  a positive integer `timeout` in `RawCall::params`) bounds queued wait
  and subtracts queued time from the wire `timeout` on first dispatch
  (floored at 1 ms). Left at default on a typed operation with a wire
  timeout setting, queued wait is bounded by the setting resolved in
  `hello.timeouts` (preserving its layer and origin in `Error::limit`);
  `.no_timeout()` disables both queued and wire timeouts. A call whose
  deadline passes before dispatch is never sent and fails with
  `deadline_exceeded` whose `waited_for` is `calls_in_flight` (or `hello`
  while reconnecting to an Exposed Daemon).
- **Run-lifetime opener separation (`timeout.run`):** Run-opening
  operations (`run.start`, `recipe.start`, `catalog_run.start`,
  `crawl.start`) pass `timeout` through as `timeout.run` (the Run's
  lifetime) rather than treating it as a queued-call wait deadline.
- **`connection_overloaded` vs `too_many_calls`:** `connection_overloaded`
  is raised locally by the Client unsent when the Connection's own
  `connection.max_pending_calls` or `connection.max_queued_write_bytes`
  bound is reached. `too_many_calls` is answered by the engine itself if
  a Connection sends past the engine's `max_calls_in_flight` cap (`max`);
  in-flight calls go on in both cases.
- **Event stream queue (`max_listener_queue`):** Each event stream on a
  Connection's Subscription holds at most `max_listener_queue` unread
  events (1,024 by default via `ConnectOptions::max_listener_queue`; 0 is
  refused with `setting_invalid`). A stream left unread past its bound
  delivers the events it held and ends with `listener_events_lost` while
  the Subscription and other streams continue.

### Schemas

A program types data with a schema in its own types (ADR 0082): a type
deriving `JsonSchema`, through the `schemars` this crate re-exports, and
serde's `Serialize` and `Deserialize`, or a JSON Schema written by hand
(`Schema::json`), whose values are `serde_json::Value`. The engine receives
the schema's deserialize side; a sent value must parse back as itself, and
an answer is decoded by the type's own `Deserialize`. Only JSON crosses: a
value that is not JSON (NaN, an infinity, a map key that is not a string)
fails with `SchemaError::NotJson`, naming its path as a JSON Pointer.
A member that answers its operation's whole result answers an `Answer`,
which keeps the fields this SDK does not know, readable through
`Answer::raw`; one that answers a single field of its result, such as
`page.goto`'s `Response`, answers that field alone. An input's builder has
no setter for a field its operation does not take.

Supported range, tested at its floor, which `Cargo.lock` pins. Each names
one major in the SDK's types, so a new major of one is a new Goodfetch
major:

| Library | Versions |
|---|---|
| schemars | 1.2.3 and later 1.x |
| serde | 1.0.229 and later 1.x |
| serde_json | 1.0.154 and later 1.x |

## The executable

The executable is behind the `executable` feature, so that a program
embedding the crate never compiles it:

```sh
cargo install goodfetch-collie --locked --features executable
```

That build compiles V8 from source with its sandbox on, as the release
does, which often takes 30 minutes and needs Python 3 and curl beside the
tools above (ADR 0094). The executable it writes is unsigned: it is your own
build, and no Goodfetch signature covers it.

The release's own archive is signed. `cargo binstall goodfetch-collie`
installs it, without compiling:

```sh
cargo binstall goodfetch-collie
```

cargo-binstall checks only minisign signatures, which Goodfetch does not
make. The archive's signature is its Sigstore attestation, which `gh
attestation verify` checks. Download the archive cargo-binstall installed,
for your version and target, from the GitHub Release, and verify it:

```sh
gh release download v<version> --repo goodfetch/goodfetch --pattern 'goodfetch-collie-<target>.tar.xz'
gh attestation verify goodfetch-collie-<target>.tar.xz --repo goodfetch/goodfetch
```
