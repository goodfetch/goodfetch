//! A redirect chain's end judged on a reader beside a batching writer: its
//! identities are held as pending visits until the writer's job visits
//! them, so no admission or other chain takes them meanwhile.

use super::key::Identities;
use crate::unwritten;

/// What a redirect chain's end found, judged on a reader.
#[derive(Debug)]
pub enum Reached {
    /// Another request was admitted for, or reached, its key: the request
    /// ends `skipped` with `duplicate`.
    Duplicate,
    /// The request goes on: its key is held as pending, until the visit
    /// job made of it (`VisitedStore::visit_pending`) runs.
    Follow(PendingVisit),
}

/// A chain's end, held as visited beside the run file until its visit job
/// runs or is dropped unrun.
pub struct PendingVisit {
    pub(super) pending: unwritten::Pending,
    pub(super) crawl_request: String,
    pub(super) identities: Identities<'static>,
}

impl std::fmt::Debug for PendingVisit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingVisit")
            .field("crawl_request", &self.crawl_request)
            .finish_non_exhaustive()
    }
}
