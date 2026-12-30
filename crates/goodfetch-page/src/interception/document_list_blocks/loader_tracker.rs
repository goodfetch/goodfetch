//! Bounded main-frame `networkId -> loaderId` association and retired-loader
//! tracking for [`super::DocumentListBlocks`] (#1065).
//!
//! Tombstones `request_loaders` entries for cancelled, superseded, pre-reset,
//! or departing loaders so delayed `record()` calls cannot leak onto
//! `FreshInitial`, still-committed documents (including same-URL reloads), or
//! subsequent `chrome-error://chromewebdata/` commits that reuse the cancelled
//! `loaderId`.

use std::collections::VecDeque;
use std::sync::Arc;

/// Maximum main-frame subrequest `networkId -> loaderId` associations retained
/// per page inside [`super::DocumentListBlocks`] (STYLE.md: every buffer is
/// bounded).
const MAX_REQUEST_LOADERS: usize = 256;

/// Bounded history of retired main-frame loader IDs retained to reject late
/// requests from departing, superseded, or cancelled navigations (STYLE.md:
/// every buffer is bounded).
const MAX_RETIRED_LOADERS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RequestLoader {
    Active(Arc<str>),
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResolvedLoader<'a> {
    Active(&'a str),
    Cancelled,
}

/// Bounded main-frame `networkId -> loaderId` associations, interned last
/// loader, and retired loader history.
#[derive(Default)]
pub(super) struct LoaderTracker {
    request_loaders: VecDeque<(String, RequestLoader)>,
    last_loader: Option<Arc<str>>,
    retired_loaders: VecDeque<String>,
}

impl LoaderTracker {
    pub(super) fn is_retired(&self, loader_id: &str) -> bool {
        self.retired_loaders
            .iter()
            .any(|retired| retired == loader_id)
    }

    pub(super) fn is_cancelled_request(&self, network_id: &str) -> bool {
        self.request_loaders
            .iter()
            .rev()
            .find(|(id, _)| id == network_id)
            .is_some_and(|(_, loader)| matches!(loader, RequestLoader::Cancelled))
    }

    pub(super) fn lookup(&self, network_id: &str) -> Option<ResolvedLoader<'_>> {
        self.request_loaders
            .iter()
            .rev()
            .find(|(id, _)| id == network_id)
            .map(|(_, loader)| match loader {
                RequestLoader::Active(loader_id) => ResolvedLoader::Active(loader_id.as_ref()),
                RequestLoader::Cancelled => ResolvedLoader::Cancelled,
            })
    }

    pub(super) fn observe(&mut self, network_id: String, loader_id: &str) {
        let existing_idx = self
            .request_loaders
            .iter()
            .rposition(|(id, _)| id == &network_id);
        if existing_idx
            .is_some_and(|idx| matches!(self.request_loaders[idx].1, RequestLoader::Cancelled))
        {
            return;
        }
        let next_loader = if self.is_retired(loader_id) {
            RequestLoader::Cancelled
        } else {
            RequestLoader::Active(self.intern_loader(loader_id))
        };
        if let Some(idx) = existing_idx {
            self.request_loaders[idx].1 = next_loader;
            return;
        }
        if self.request_loaders.len() >= MAX_REQUEST_LOADERS {
            self.request_loaders.pop_front();
        }
        self.request_loaders.push_back((network_id, next_loader));
    }

    pub(super) fn retire(&mut self, loader_id: String) {
        if loader_id.is_empty() {
            return;
        }
        for (_, loader) in &mut self.request_loaders {
            if matches!(loader, RequestLoader::Active(active) if active.as_ref() == loader_id) {
                *loader = RequestLoader::Cancelled;
            }
        }
        if self.is_retired(&loader_id) {
            return;
        }
        if self.retired_loaders.len() >= MAX_RETIRED_LOADERS {
            self.retired_loaders.pop_front();
        }
        self.retired_loaders.push_back(loader_id);
    }

    pub(super) fn unretire(&mut self, loader_id: &str) {
        self.retired_loaders.retain(|id| id != loader_id);
    }

    pub(super) fn cancel_all_requests(&mut self) {
        for (_, loader) in &mut self.request_loaders {
            *loader = RequestLoader::Cancelled;
        }
        self.last_loader = None;
    }

    fn intern_loader(&mut self, loader_id: &str) -> Arc<str> {
        if let Some(last) = &self.last_loader
            && last.as_ref() == loader_id
        {
            return Arc::clone(last);
        }
        let interned: Arc<str> = Arc::from(loader_id);
        self.last_loader = Some(Arc::clone(&interned));
        interned
    }
}
