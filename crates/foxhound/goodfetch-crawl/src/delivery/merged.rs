//! What the delivery loop does with what the end of a batch moved of the
//! crawl's pending requests (#2169): the rules the Frontier learned there
//! merged some and gave others back.

use super::{journal, show_counted, wall_ms};
use crate::crawl_run::CrawlRun;
use crate::progress::SharedInFlight;
use crate::run_state::teacher::Moved;
use crate::run_state::{RunState, StateError};

/// Takes what the end of a batch `moved` of the crawl's pending requests
/// (#2169): withdraws merged requests, keeps newly pending requests, updates
/// tally, refills affected queues via [`RunState::apply_taught_moves`], shows
/// updated counts, and journals queue changes.
pub(super) async fn merged(
    run: &CrawlRun,
    state: &mut RunState,
    in_flight: &SharedInFlight,
    moved: Moved,
) -> Result<(), StateError> {
    state
        .apply_taught_moves(moved, wall_ms(run.identity()), !run.is_let_finish())
        .await?;
    show_counted(run, state, in_flight, []).await;
    journal(run, state).await;
    Ok(())
}
