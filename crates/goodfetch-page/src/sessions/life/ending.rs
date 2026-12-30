//! Page end reasons mapped onto the ADR 0128 `lifecycle` page events.

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::{ClosedValue, ENGINE_PANICKED};
use goodfetch_protocol::governor::PAGE_MEMORY_EXCEEDED;
use goodfetch_protocol::page::BrowserExit;
use goodfetch_protocol::page::events::PAGE_EVENTS_LOST;
use goodfetch_protocol::settings::SettingLimit;
use tokio::sync::watch;

use super::super::lifecycle::PageEvent;

/// How a page ended, as its table's event names it.
#[derive(Clone, Debug)]
pub(crate) enum Ending {
    /// The program closed it or its Session (`Close`): what was closed.
    Closed(ClosedValue),
    /// Its target was destroyed (`TargetDestroyed`).
    Destroyed,
    /// Its renderer crashed (`RendererCrash`).
    RendererCrash,
    /// Its browser quit (`BrowserQuit`).
    BrowserQuit,
    /// Its browser crashed (`BrowserCrash`), with how it exited.
    BrowserCrash(Option<BrowserExit>),
    /// The Resource governor ended it (`MemoryExceeded`): it held `memory`
    /// past `limit`, `governor.browser.page_memory_cap`.
    MemoryExceeded {
        /// What it held, in bytes.
        memory: u64,
        /// The cap, with its value and layer.
        limit: SettingLimit,
    },
    /// Its crawl handler's lease ended (`LeaseEnded`): what its lease check
    /// raised for the command it withheld, which its calls in flight raise
    /// too.
    LeaseEnded(CallError),
    /// Its Run stopped (a `Close` the engine makes, S7): what the Run's
    /// stop raises for its calls in flight, the Limit it reached or the
    /// program's close of its Session.
    RunStopped(CallError),
    /// A panic of one of its owner's tasks closed it (a `Close` the engine
    /// makes, ADR 0148): the `engine_panicked` its calls in flight and its
    /// later calls raise.
    Panicked(CallError),
    /// Its reader fell 4,096 events behind (`EventsLost`, ADR 0146): its
    /// calls in flight and its later calls raise `page_events_lost`.
    EventsLost,
}

impl Ending {
    pub(super) fn event(&self) -> PageEvent {
        match self {
            Self::Closed(_) | Self::RunStopped(_) | Self::Panicked(_) => PageEvent::Close,
            Self::EventsLost => PageEvent::EventsLost,
            Self::Destroyed => PageEvent::TargetDestroyed,
            Self::RendererCrash => PageEvent::RendererCrash,
            Self::BrowserQuit => PageEvent::BrowserQuit,
            Self::BrowserCrash(_) => PageEvent::BrowserCrash,
            Self::MemoryExceeded { .. } => PageEvent::MemoryExceeded,
            Self::LeaseEnded(_) => PageEvent::LeaseEnded,
        }
    }
}

/// A call on a page in flight, counted until the value drops.
pub(super) struct InFlight<'a>(&'a watch::Sender<usize>);

impl<'a> InFlight<'a> {
    pub(super) fn new(calls: &'a watch::Sender<usize>) -> Self {
        calls.send_modify(|calls| *calls += 1);
        Self(calls)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|calls| *calls -= 1);
    }
}

/// What [`super::PageLife::admit`] returned for the admitted call.
pub(super) enum Admitted {
    /// A navigation call with its sequence number.
    Navigation(u64),
    /// A Human pause call that moved the page into `Paused`.
    Paused,
    /// Any other admitted call.
    Other,
}

/// What its page's end raises, once `ended` holds it; none when the page's
/// state went first.
pub(super) async fn ending(ended: &mut watch::Receiver<Option<CallError>>) -> Option<CallError> {
    ended
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|raised| raised.clone())
}

/// Whether `ended`, what ended a page that closed, is what its later calls
/// raise in place of `closed`: `page_memory_exceeded`, `engine_panicked` or
/// `page_events_lost`.
pub(super) fn kept_end(ended: &CallError) -> bool {
    [
        PAGE_MEMORY_EXCEEDED.name,
        ENGINE_PANICKED.name,
        PAGE_EVENTS_LOST.name,
    ]
    .contains(&ended.code())
}
