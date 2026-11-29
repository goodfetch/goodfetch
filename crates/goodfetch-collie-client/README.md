# goodfetch-collie-client

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This crate is the Rust Collie client package that both Products' SDKs build on, with no executable (ADR 0095).

A program installs a Product's crate (`goodfetch-collie` or `goodfetch-foxhound`). Only a library serving both Products installs `goodfetch-collie-client` directly.

```sh
cargo add goodfetch-collie-client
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
assert!(!report.run_id.is_empty());
# Ok::<(), goodfetch_collie::Error>(())
# })?;
# Ok(())
# }
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).
