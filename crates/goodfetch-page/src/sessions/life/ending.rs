//! Page end reasons mapped onto the ADR 0128 `lifecycle` page events.

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::ClosedValue;
use goodfetch_protocol::page::BrowserExit;
use goodfetch_protocol::settings::SettingLimit;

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
