//! The browser pool's rules (ADRs 0040 and 0143, SA-09), pure: which of a
//! Run's browsers a Session goes to, and when a browser is recycled. A Session
//! shares the first browser of its Run with room for one more browser
//! context, never one being recycled or one that holds a Session of a
//! per-process Fingerprint method, and gets a new browser otherwise; a
//! browser is recycled past `governor.browser.memory_cap` at any time, once
//! it served `governor.browser.recycle_pages` requests when set, or past
//! `governor.browser.memory_growth` percent of its warm-up size once it has
//! served `governor.browser.warm_up_pages` requests since its open pages last
//! reached a new high-water mark and a governor sample begun afterward has
//! settled its warm-up baseline. At most `governor.browser.recycle_at_once`
//! browsers drain for growth or pages at once; `memory_cap` never waits. A
//! browser holding a page under a person or a raw CDP attach is recycled only
//! once that page is released.

use std::num::NonZeroU64;
use std::time::Duration;

use goodfetch_engine::settings::{Resolved, get_or_default};
use goodfetch_protocol::governor::{
    BROWSER_CONTEXTS_PER_PROCESS, BROWSER_MEMORY_CAP, BROWSER_MEMORY_GROWTH,
    BROWSER_RECYCLE_AT_ONCE, BROWSER_RECYCLE_IDLE, BROWSER_RECYCLE_PAGES, BROWSER_WARM_UP_PAGES,
};

use crate::cdp::launch::{LaunchMode, Window};

/// What bounds a Run's browsers, from its settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    /// `governor.browser.contexts_per_process`.
    pub(crate) contexts_per_process: u64,
    /// `governor.browser.recycle_pages`, when set.
    pub(crate) pages: Option<NonZeroU64>,
    /// `governor.browser.recycle_idle`.
    pub(crate) idle: Duration,
    /// `governor.browser.memory_cap`, when set.
    pub(crate) memory_cap: Option<u64>,
    /// `governor.browser.warm_up_pages`.
    pub(crate) warm_up_pages: NonZeroU64,
    /// `governor.browser.memory_growth` (percent of warm-up size), when set.
    pub(crate) memory_growth: Option<u64>,
    /// `governor.browser.recycle_at_once`, when set.
    pub(crate) recycle_at_once: Option<NonZeroU64>,
}

impl Limits {
    /// The limits the Run's settings give, each key's catalog default when
    /// the Run has none.
    pub(crate) fn of(settings: Option<&Resolved>) -> Self {
        Self {
            contexts_per_process: get_or_default(settings, &BROWSER_CONTEXTS_PER_PROCESS),
            pages: get_or_default(settings, &BROWSER_RECYCLE_PAGES),
            idle: get_or_default(settings, &BROWSER_RECYCLE_IDLE),
            memory_cap: get_or_default(settings, &BROWSER_MEMORY_CAP),
            warm_up_pages: get_or_default(settings, &BROWSER_WARM_UP_PAGES),
            memory_growth: get_or_default(settings, &BROWSER_MEMORY_GROWTH),
            recycle_at_once: get_or_default(settings, &BROWSER_RECYCLE_AT_ONCE),
        }
    }
}

/// Where a browser is in establishing its warm-up memory baseline (ADR 0143).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WarmUp {
    /// Still serving `governor.browser.warm_up_pages` requests since the
    /// open-page high-water mark last rose.
    #[default]
    Counting,
    /// Served `warm_up_pages` requests at the current high-water mark and
    /// waiting for one governor sample begun strictly after `after_sample` to
    /// measure the post-warm-up footprint and settle the baseline.
    AwaitingSample { after_sample: u64 },
    /// Post-warm-up baseline has been measured and folded into `warm_up`;
    /// later samples are judged against `governor.browser.memory_growth`.
    Settled,
}

/// What the pool knows of one browser's request and memory history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Use {
    /// How many requests it served.
    served: u64,
    /// The highest number of open pages it has held at once.
    high_water: usize,
    /// Requests served since `high_water` last rose.
    since_high_water: u64,
    /// Where this browser is in settling its warm-up memory baseline.
    warm_up_state: WarmUp,
    /// The memory it and its processes last used, when measured.
    footprint: Option<u64>,
    /// The highest memory read during warm-up, when measured.
    warm_up: Option<u64>,
}

impl Use {
    /// How many requests the browser has served.
    pub(crate) fn served(&self) -> u64 {
        self.served
    }

    /// The memory it and its processes last used, when measured.
    pub(crate) fn footprint(&self) -> Option<u64> {
        self.footprint
    }

    /// The highest memory read during warm-up, when measured.
    pub(crate) fn warm_up(&self) -> Option<u64> {
        self.warm_up
    }

    /// Records one request served while `open_pages` pages are open in the
    /// browser, with `samples_begun` browser footprint samples already begun
    /// by the governor; a new high of open pages resets the warm-up window.
    pub(crate) fn record_request(
        &mut self,
        open_pages: usize,
        samples_begun: u64,
        limits: &Limits,
    ) {
        self.served = self.served.saturating_add(1);
        if open_pages > self.high_water {
            self.high_water = open_pages;
            self.since_high_water = 0;
            self.warm_up_state = WarmUp::Counting;
        } else {
            self.since_high_water = self.since_high_water.saturating_add(1);
            if self.warm_up_state == WarmUp::Counting
                && self.since_high_water >= limits.warm_up_pages.get()
            {
                self.warm_up_state = WarmUp::AwaitingSample {
                    after_sample: samples_begun,
                };
            }
        }
    }

    /// Records a measured footprint from governor `sample`, raising the
    /// warm-up size while warming up and settling the warm-up baseline once a
    /// sample begun after warm-up finished arrives.
    pub(crate) fn record_footprint(&mut self, sample: u64, footprint: u64) {
        self.footprint = Some(footprint);
        match self.warm_up_state {
            WarmUp::Counting => {
                self.warm_up = Some(self.warm_up.map_or(footprint, |prev| prev.max(footprint)));
            }
            WarmUp::AwaitingSample { after_sample } => {
                self.warm_up = Some(self.warm_up.map_or(footprint, |prev| prev.max(footprint)));
                if sample > after_sample {
                    self.warm_up_state = WarmUp::Settled;
                }
            }
            WarmUp::Settled => {}
        }
    }
}

/// Why a browser is recycled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recycle {
    /// It served `governor.browser.recycle_pages` requests.
    Pages,
    /// Its footprint grew past `governor.browser.memory_growth` percent of
    /// its warm-up size after warm-up.
    MemoryGrowth,
    /// Its footprint passed `governor.browser.memory_cap`.
    MemoryCap,
}

impl Recycle {
    /// Its value of `goodfetch.browser.recycled`'s `reason` label.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pages => "pages",
            Self::MemoryGrowth => "memory_growth",
            Self::MemoryCap => "memory_cap",
        }
    }
}

fn may_recycle(draining: u64, limits: &Limits) -> bool {
    limits
        .recycle_at_once
        .is_none_or(|at_once| draining < at_once.get())
}

/// Whether `browser` is recycled for `recycle_pages` alone, with no memory
/// read, while `draining` browsers of its Run are already draining.
pub(crate) fn recycle_pages(
    browser: &Use,
    held: bool,
    draining: u64,
    limits: &Limits,
) -> Option<Recycle> {
    if held || !may_recycle(draining, limits) {
        return None;
    }
    limits
        .pages
        .filter(|pages| browser.served >= pages.get())
        .map(|_| Recycle::Pages)
}

/// Whether `browser` is recycled under `limits` while `draining` browsers of
/// its Run are already draining, and why.
pub(crate) fn recycle(
    browser: &Use,
    held: bool,
    draining: u64,
    limits: &Limits,
) -> Option<Recycle> {
    if held {
        return None;
    }
    if let (Some(cap), Some(footprint)) = (limits.memory_cap, browser.footprint)
        && footprint > cap
    {
        return Some(Recycle::MemoryCap);
    }
    if let Some(why) = recycle_pages(browser, held, draining, limits) {
        return Some(why);
    }
    if !may_recycle(draining, limits) {
        return None;
    }
    if browser.warm_up_state == WarmUp::Settled
        && let (Some(growth), Some(warm_up), Some(footprint)) =
            (limits.memory_growth, browser.warm_up, browser.footprint)
        && u128::from(footprint) * 100 > u128::from(warm_up) * u128::from(growth)
    {
        return Some(Recycle::MemoryGrowth);
    }
    None
}

/// Where a browser of the pool is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// It opens pages.
    Serving,
    /// It is recycled: it closes once none is open, and opens a page only
    /// for a Session a move would race ([`leaves`]).
    Retiring,
    /// It closes.
    Closing,
}

/// The page a Session asks its browser to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opens {
    /// A page a program opens.
    ProgramPage,
    /// A page the engine opens for itself; it `races` when a move of the
    /// Session now could capture its storage before a program's navigation
    /// wrote it.
    EnginePage { races: bool },
}

/// Whether a Session leaves its browser, at `stage` once judged, before it
/// opens the page `opens`. It leaves a recycled browser unless a move would
/// race a program's navigation, when the page opens beside that navigation
/// and the Session's next page moves it; it always leaves one that closes,
/// which takes its context whether it moves or not.
pub(crate) fn leaves(opens: Opens, stage: Stage) -> bool {
    match (stage, opens) {
        (Stage::Serving, _) | (Stage::Retiring, Opens::EnginePage { races: true }) => false,
        (Stage::Retiring, Opens::ProgramPage | Opens::EnginePage { races: false })
        | (Stage::Closing, _) => true,
    }
}

/// Where a Session's browser context goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Into a browser it shares with the Run's other Sessions.
    Shared,
    /// Into a browser of its own, as a per-process Fingerprint method
    /// needs (ADR 0040).
    OwnProcess,
}

/// What the pool knows of one browser when it places a Session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seats {
    /// The browser contexts of Sessions it holds.
    pub(crate) contexts: u64,
    /// Whether it is being recycled.
    pub(crate) retiring: bool,
    /// Whether it is a Session's own process.
    pub(crate) own: bool,
    /// How it shows its pages.
    pub(crate) window: Window,
    /// Whether it launched with `standard` or `stealth` switches (#4621).
    pub(crate) mode: LaunchMode,
}

/// Session placement criteria matched against pooled browsers by [`place`].
#[derive(Clone, Copy)]
pub(crate) struct PlacementQuery {
    pub(crate) placement: Placement,
    pub(crate) window: Window,
    pub(crate) mode: LaunchMode,
}

/// The browser, among `browsers` by their number in order, a Session goes
/// to under `query.placement`, showing its pages as `query.window` says and
/// matching `query.mode` (`standard` vs `stealth` launch switches); `None`
/// when it needs a new one.
pub(crate) fn place(
    browsers: impl IntoIterator<Item = (u64, Seats)>,
    query: PlacementQuery,
    limits: &Limits,
) -> Option<u64> {
    let PlacementQuery {
        placement,
        window,
        mode,
    } = query;
    if placement == Placement::OwnProcess {
        return None;
    }
    let room = limits.contexts_per_process.max(1);
    browsers
        .into_iter()
        .find(|(_, seats)| {
            !seats.retiring
                && !seats.own
                && seats.window == window
                && seats.mode == mode
                && seats.contexts < room
        })
        .map(|(number, _)| number)
}

#[cfg(test)]
mod tests;
