//! What the delivery driver does with what the end of a batch moved of the
//! crawl's pending requests (#2169): the rules the Frontier learned there
//! merged some and gave others back.

use super::{Driver, wall_ms};
use crate::run_state::StateError;
use crate::run_state::teacher::Moved;

impl Driver {
    /// Takes what the end of a batch `moved` of the crawl's pending requests
    /// (#2169): withdraws merged requests, keeps newly pending requests,
    /// updates tally, refills affected queues via
    /// [`RunState::apply_taught_moves`], shows updated counts, and journals
    /// queue changes.
    pub(super) async fn merged(&mut self, moved: Moved) -> Result<(), StateError> {
        self.state
            .apply_taught_moves(
                moved,
                wall_ms(self.run.identity()),
                !self.run.is_let_finish(),
            )
            .await?;
        self.show_counted([]).await;
        self.journal().await;
        Ok(())
    }
}
