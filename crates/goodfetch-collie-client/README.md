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
