//! A declared Effect's body whose future is not `Send` (holding an `Rc` across
//! an `.await`) must not compile (ADR 0112).

use std::rc::Rc;

use goodfetch_collie_client::{Effect, Error, Run};

async fn non_send(run: Run) -> Result<(), Error> {
    let _ = run
        .effect("order-1", |_effect: Effect| async {
            let local = Rc::new(1_u32);
            std::future::ready(()).await;
            let _ = *local;
            Ok::<_, Error>(())
        })
        .await?;
    Ok(())
}

fn main() {}
