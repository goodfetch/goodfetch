//! A declared Effect's body receives `Effect` by value, never by reference
//! (`&Effect`) (ADR 0112).

use goodfetch_collie_client::{Effect, Error, Run};

async fn borrowed(run: Run) -> Result<(), Error> {
    let _ = run
        .effect("order-1", |_effect: &Effect| async { Ok::<_, Error>(()) })
        .await?;
    Ok(())
}

fn main() {}
