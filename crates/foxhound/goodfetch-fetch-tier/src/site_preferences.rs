//! What a site's preferences say of a request (ADRs 0016, 0045, 0086,
//! 0090 and 0093): the one judge every request of a crawl's Run asks, a
//! crawl request's own document, a sitemap's fetch, a handler page's
//! navigation and a redirect hop alike ([`Request`]). [`SitePreferences`]
//! holds the Run's settings for them, read once as its crawl starts (ADR
//! 0138).
//!
//! - **robots.txt** ([`SitePreferences::read_robots_txt`]) is read from
//!   the copy the Run reads (the one its user's runs share, on a crawl's
//!   Run), fetched on the transport the caller passes when the copy has
//!   none to use, and only while something uses it
//!   ([`SitePreferences::reads_robots_txt`]): its rules while
//!   `site_preferences.respect_robots_txt` is on, its `Content-Signal`
//!   lines while the AI-use signals are honoured, and, for a crawl
//!   request's document, whether it disallows it while
//!   `site_preferences.mark_robots_txt_ignored` marks the Records taken
//!   against it. The groups for `goodfetch-foxhound` and for
//!   `site_preferences.robots_txt_user_agent` apply, merged, else `*`'s
//!   (ADR 0090).
//! - **Before a request is sent** ([`SitePreferences::judged`]), it is
//!   refused with `robots_txt` when the rules disallow it or robots.txt
//!   could not be read with no earlier copy, with `crawl_delay` when the
//!   Crawl-delay is above `site_preferences.max_crawl_delay`, and with
//!   `use_signals` when the `Content-Signal` lines or `TDMRep`'s well-known
//!   file refuse the Run's `site_preferences.purpose`. A sitemap's fetch is
//!   judged by robots.txt's rules alone: it reads URLs, no content a
//!   Purpose would use.
//! - **Once its document arrived** ([`SitePreferences::document_judged`]),
//!   it is refused with `use_signals` when the AI-use signals its response
//!   and markup carry, or the RSL license they name, refuse the Purpose.
//!
//! Each AI-use signal file is fetched once for the Run ([`SignalFiles`]).
//! When a request may start after the robots.txt it read is its caller's
//! pacing; [`Reading::start_after`] is the part every caller shares.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::politeness::Politeness;
use goodfetch_engine::response_limits::{LimitExceeded, Limits};
use goodfetch_engine::robots_txt::{
    self, Answer, ContentSignalValue, Copies, Fetch, Fetched, Judgment, OwnCopies, Rule, Withheld,
};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::settings::Resolved;
use goodfetch_page::robots_txt::{ProductToken, applicable_groups, groups_for_token};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::settings::{
    SITE_PREFERENCES_MARK_ROBOTS_TXT_IGNORED, SITE_PREFERENCES_MAX_CRAWL_DELAY,
    SITE_PREFERENCES_RESPECT_ROBOTS_TXT, SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT,
};
use goodfetch_protocol::page::SitePreference;
use goodfetch_protocol::site_preferences::{
    SITE_PREFERENCES_PURPOSE, SITE_PREFERENCES_RESPECT_USE_SIGNALS,
};
use tokio::sync::oneshot;
use url::Url;

use crate::use_signals::{
    ParsedRsl, Purpose, SignalFiles, TdmRepOutcome, TdmReservation, UseSignals,
    content_signals_refusing, rsl_location, tdmrep_location,
};

/// What a request is, as a site's preferences judge it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// A crawl request's own document: its Records are marked when
    /// robots.txt disallows it and the crawl fetched it anyway.
    CrawlRequest,
    /// A sitemap's fetch, judged by robots.txt's rules alone.
    Sitemap,
    /// A handler page's navigation, `page.request` or service worker's
    /// navigation request, or a hop of a crawl request's redirect chain.
    Navigation,
}

/// What a site's preferences refuse a request for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusedBy {
    /// robots.txt's rules disallow it.
    RobotsTxt,
    /// robots.txt could not be read, with no earlier copy to apply: RFC
    /// 9309 §2.3.1.4 has a crawler assume complete disallow, and a crawl
    /// request retries it as a failed fetch of its own.
    UnreachableRobotsTxt,
    /// robots.txt asks for a Crawl-delay above
    /// `site_preferences.max_crawl_delay`.
    CrawlDelay,
    /// An AI-use signal refuses the Run's Purpose.
    UseSignals,
}

impl RefusedBy {
    /// The reason a crawl request it refuses ends `skipped` with.
    pub fn skip_reason(self) -> SkipReason {
        skip_reason(self.site_preference())
    }

    /// The reason a handler's navigation it refuses is refused with
    /// (`site_preferences_refused`).
    pub fn site_preference(self) -> SitePreference {
        match self {
            Self::RobotsTxt | Self::UnreachableRobotsTxt => SitePreference::RobotsTxt,
            Self::CrawlDelay => SitePreference::CrawlDelay,
            Self::UseSignals => SitePreference::UseSignals,
        }
    }
}

/// The reason a crawl request ends `skipped` with when a site preference
/// `preference` refused it: at its own document, at a redirect hop, or at
/// a navigation its handler let a `site_preferences_refused` escape from
/// (ADR 0093).
pub fn skip_reason(preference: SitePreference) -> SkipReason {
    match preference {
        SitePreference::RobotsTxt => SkipReason::RobotsTxt,
        SitePreference::CrawlDelay => SkipReason::CrawlDelay,
        SitePreference::UseSignals => SkipReason::UseSignals,
    }
}

/// A site preference's refusal of a request: what refused it, and what
/// it says of the request.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Refusal {
    /// What refused it.
    pub by: RefusedBy,
    /// What it says of the request.
    pub message: String,
}

/// Why a request is not sent: a preference refused it, what the site
/// declares its preferences in could not be read past a limit, or a required
/// `robots.txt` was absent from a `strict_replay` recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotAllowed {
    /// A preference refused it.
    Refused(Refusal),
    /// A file of its preferences passed a limit: `response_limit_exceeded`.
    PastALimit(LimitExceeded),
    /// A local failure (such as a withheld mandatory proxy Permit or Run
    /// cancellation) stopped a prerequisite fetch before it left: never
    /// recorded as site refusal or domain backoff.
    Withheld(Withheld),
    /// Under `strict_replay`, `robots.txt` was missing from the Response
    /// recording: `response_not_recorded` (#4868).
    NotRecorded(Box<robots_txt::MissingRecorded>),
}

impl From<Refusal> for NotAllowed {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<LimitExceeded> for NotAllowed {
    fn from(limit: LimitExceeded) -> Self {
        Self::PastALimit(limit)
    }
}

/// What a site's preferences let a request do once they allow it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allowed {
    /// The Crawl-delay robots.txt asks for, while its rules are respected:
    /// waited out between starts, at most `site_preferences.max_crawl_delay`.
    pub crawl_delay: Option<Duration>,
    /// Whether robots.txt disallows the crawl request's document, fetched
    /// anyway as the crawl does not respect it, while
    /// `site_preferences.mark_robots_txt_ignored` marks the Records taken
    /// against it (ADR 0138); a robots.txt that could not be read
    /// disallows nothing here.
    pub ignored: bool,
}

/// Where a crawl's Run reads robots.txt (ADRs 0086 and 0098): its own
/// copies, one fetch per origin while it lives, until its crawl shares the
/// copy its user's runs share ([`RobotsTxtCopies::share`]), and that copy
/// from then on. Built once as the crawl starts, in its
/// [`RunHandOver`](crate::RunHandOver).
#[derive(Debug)]
pub struct RobotsTxtCopies {
    own: OwnCopies,
    shared: OnceLock<Arc<dyn Copies>>,
    clock: Clock,
}

impl RobotsTxtCopies {
    /// The copies the Run of `run` reads, `own` until its crawl shares
    /// one.
    pub fn of(run: &RunIdentity, own: &OwnCopies) -> Self {
        Self {
            own: own.clone(),
            shared: OnceLock::new(),
            clock: run.clock(),
        }
    }

    /// Reads robots.txt from the copies `copies` makes from now on, in
    /// place of the Run's own: a crawl's Run reads the copy shared across
    /// the user's runs (ADR 0086). The first call makes them; a later one
    /// changes nothing and makes none.
    pub fn share(&self, copies: impl FnOnce() -> Arc<dyn Copies>) {
        self.shared.get_or_init(copies);
    }

    /// The copies read now.
    fn read(&self) -> &dyn Copies {
        match self.shared.get() {
            Some(shared) => shared.as_ref(),
            None => &self.own,
        }
    }
}

/// The robots.txt a request read: where it is, the copy that applies, and
/// when the response of the fetch made for this request arrived, if one
/// was.
#[derive(Clone, Debug)]
pub struct Reading {
    location: Url,
    copy: Arc<Fetched>,
    fetched: Option<SystemTime>,
}

impl Reading {
    /// Where the robots.txt is.
    pub fn location(&self) -> &Url {
        &self.location
    }

    /// The copy that applies.
    pub fn copy(&self) -> &Fetched {
        &self.copy
    }

    /// The copy that applies, as the Run's copies share it: another read
    /// of the same copy answers the same allocation, a copy fetched again
    /// another ([`goodfetch_frontier::CrawlDelays`] records each once).
    pub fn shared_copy(&self) -> &Arc<Fetched> {
        &self.copy
    }

    /// When the response of the fetch this request made arrived; `None`
    /// when it read a copy another request had fetched. A delay counts
    /// from that arrival, the earliest moment the request is known to have
    /// reached the site, never from the fetch's send (ADR 0086).
    pub fn fetched(&self) -> Option<SystemTime> {
        self.fetched
    }

    /// When a request of `key` that read this robots.txt starts, `spacing`
    /// its delay between starts, taken for every run sharing `politeness`
    /// at once ([`goodfetch_frontier::start_after_robots_txt`]): while the
    /// fetch of it, this request's or the one whose copy it read, is less
    /// than `spacing` before, `spacing` after that fetch's response arrived
    /// and after the last start any sharing run took, so the site never
    /// receives it sooner than that after the robots.txt request. Without
    /// a Politeness, or when its file fails, `spacing` after this request's
    /// own fetch. [`AfterRobotsTxt::Kept`] when its admission kept the
    /// delay, or with no spacing.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a transaction already queued.
    pub async fn start_after(
        &self,
        politeness: Option<&Politeness>,
        run: &RunIdentity,
        key: &str,
        spacing: Duration,
    ) -> AfterRobotsTxt {
        if spacing.is_zero() {
            return AfterRobotsTxt::Kept;
        }
        let own = || self.fetched.map(|fetched| fetched + spacing);
        let start = match politeness {
            Some(politeness) => goodfetch_frontier::start_after_robots_txt(
                politeness,
                key,
                self.location.as_str(),
                self.fetched,
                spacing,
                run.clock().wall(),
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, run_id = %run.id(), "a start after its robots.txt was not taken");
                own()
            }),
            None => own(),
        };
        start.map_or(AfterRobotsTxt::Kept, AfterRobotsTxt::At)
    }
}

/// When a request starts after the robots.txt it read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterRobotsTxt {
    /// At this moment.
    At(SystemTime),
    /// As its admission spaced it: the robots.txt fetch is far enough
    /// behind.
    Kept,
}

/// The most unavailable robots.txt locations remembered per Run to avoid
/// repeating Provenance entries for the same origin (STYLE.md: a collection
/// that grows with load is bounded).
const MAX_RECORDED_UNAVAILABLE: usize = 256;

/// The most origins whose robots.txt `Content-Usage:` copy is kept in memory
/// per Run in LRU order (STYLE.md: a collection that grows with load is
/// bounded).
const MAX_ROBOTS_CONTENT_USAGE: usize = 64;

/// Bounded LRU cache of already-read robots.txt copies whose applicable groups
/// declare `Content-Usage:` rules, plus whether any entry has been evicted.
#[derive(Default)]
struct RobotsContentUsageCache {
    /// Keyed by robots.txt location URL in LRU order (at most
    /// [`MAX_ROBOTS_CONTENT_USAGE`] entries).
    entries: VecDeque<(String, Arc<Fetched>)>,
    /// Set once an origin with `Content-Usage:` rules is evicted from
    /// `entries`, so [`SitePreferences::document_judged`] falls back to
    /// [`RobotsTxtCopies`] on a cache miss instead of failing open.
    evicted: bool,
}

/// Unmarks an origin's in-progress `unavailable` Provenance record if the
/// [`SitePreferences::read_robots_txt`] future is dropped before
/// `trace.provenance` finishes (STYLE.md / ADR 0148: uses `lock_on_drop` so
/// unwinding never aborts).
struct UnavailableRecordGuard<'a> {
    recorded: &'a crate::sync::Mutex<VecDeque<String>>,
    location: Option<&'a str>,
}

impl UnavailableRecordGuard<'_> {
    /// Disarms the guard once `trace.provenance` has completed, keeping the
    /// origin marked for the Run.
    fn disarm(mut self) {
        self.location = None;
    }
}

impl Drop for UnavailableRecordGuard<'_> {
    fn drop(&mut self) {
        if let Some(location) = self.location
            && let Some(mut recorded) = self.recorded.lock_on_drop()
        {
            recorded.retain(|seen| seen != location);
        }
    }
}

/// The Run's settings for a site's preferences, read once as its crawl
/// starts, and the AI-use signal files it fetched, each once for all its
/// requests.
pub struct SitePreferences {
    /// `site_preferences.respect_robots_txt`.
    respect_robots_txt: bool,
    /// `site_preferences.mark_robots_txt_ignored`.
    mark_robots_txt_ignored: bool,
    /// `site_preferences.max_crawl_delay`, the longest Crawl-delay waited
    /// out.
    max_crawl_delay: Duration,
    /// `site_preferences.robots_txt_user_agent`, when it is a product
    /// token: a value that is none names no group.
    operator: Option<ProductToken>,
    /// The Purpose `site_preferences.purpose` declares, while
    /// `site_preferences.respect_use_signals` is on and it is not
    /// `search`, which is no declaration (ADR 0086).
    purpose: Option<Purpose>,
    signal_files: SignalFiles,
    /// `network.max_json_depth`, for the signal files read as JSON.
    limits: Limits,
    /// Robots.txt locations whose unavailable outcome this Run has already
    /// recorded in its Provenance, bounded by [`MAX_RECORDED_UNAVAILABLE`].
    unavailable_recorded: crate::sync::Mutex<VecDeque<String>>,
    /// Already-read robots.txt copies whose applicable groups declare
    /// `Content-Usage:` rules, keyed by robots.txt location URL in LRU order
    /// (bounded by [`MAX_ROBOTS_CONTENT_USAGE`]) so [`Self::document_judged`]
    /// combines them with HTTP `Content-Usage` without re-reading the
    /// Politeness store (ADR 0140 `E6`), falling back to [`RobotsTxtCopies`]
    /// if an entry was evicted.
    robots_content_usage: crate::sync::Mutex<RobotsContentUsageCache>,
}

impl SitePreferences {
    /// The preferences a crawl under `settings` honours.
    pub fn of(settings: &Resolved) -> Self {
        let purpose = settings
            .get::<bool>(&SITE_PREFERENCES_RESPECT_USE_SIGNALS)
            .then(|| Purpose::named(settings.get(&SITE_PREFERENCES_PURPOSE)))
            .flatten()
            .filter(|purpose| *purpose != Purpose::Search);
        Self {
            respect_robots_txt: settings.get(&SITE_PREFERENCES_RESPECT_ROBOTS_TXT),
            mark_robots_txt_ignored: settings.get(&SITE_PREFERENCES_MARK_ROBOTS_TXT_IGNORED),
            max_crawl_delay: settings.get(&SITE_PREFERENCES_MAX_CRAWL_DELAY),
            operator: settings
                .get::<Option<&str>>(&SITE_PREFERENCES_ROBOTS_TXT_USER_AGENT)
                .and_then(|token| ProductToken::new(token).ok()),
            purpose,
            signal_files: SignalFiles::default(),
            limits: Limits::of(settings),
            unavailable_recorded: crate::sync::Mutex::new(VecDeque::new()),
            robots_content_usage: crate::sync::Mutex::new(RobotsContentUsageCache::default()),
        }
    }

    /// Marks `location` as having its unavailable robots.txt recorded in
    /// this Run's Provenance, returning a guard when it was not yet marked.
    /// Dropping the guard before calling [`UnavailableRecordGuard::disarm`]
    /// removes the mark so a cancelled Provenance write is not lost for the
    /// Run.
    fn mark_unavailable_recorded<'a>(
        &'a self,
        location: &'a str,
    ) -> Option<UnavailableRecordGuard<'a>> {
        let mut recorded = self.unavailable_recorded.lock();
        if recorded.iter().any(|seen| seen == location) {
            return None;
        }
        if recorded.len() == MAX_RECORDED_UNAVAILABLE {
            recorded.pop_front();
        }
        recorded.push_back(location.to_owned());
        Some(UnavailableRecordGuard {
            recorded: &self.unavailable_recorded,
            location: Some(location),
        })
    }

    /// Whether robots.txt's rules are respected.
    pub fn respects_robots_txt(&self) -> bool {
        self.respect_robots_txt
    }

    /// Whether `site_preferences.mark_robots_txt_ignored` marks Records taken
    /// against robots.txt while `site_preferences.respect_robots_txt` is off.
    pub fn marks_robots_txt_ignored(&self) -> bool {
        !self.respect_robots_txt && self.mark_robots_txt_ignored
    }

    /// Whether the AI-use signals are judged, against a Purpose: a
    /// document's body is read for its markup's only then.
    pub fn honours_use_signals(&self) -> bool {
        self.purpose.is_some()
    }

    /// Whether `request` reads its origin's robots.txt before it is sent:
    /// only while something uses what it says. Otherwise robots.txt is
    /// neither fetched, read nor stored for it (ADRs 0086 and 0138).
    pub fn reads_robots_txt(&self, request: Request) -> bool {
        match request {
            Request::CrawlRequest => {
                self.respect_robots_txt || self.mark_robots_txt_ignored || self.purpose.is_some()
            }
            Request::Sitemap => self.respect_robots_txt,
            Request::Navigation => self.respect_robots_txt || self.purpose.is_some(),
        }
    }

    /// The robots.txt of `url`'s origin as the Run reads it, from the copy
    /// `copies` reads, `fetch`ed only when the copy has none to use; `None`
    /// for a URL with no robots.txt.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops a fetch it runs (the copy's own) and unmarks
    /// any in-progress `unavailable` Provenance record so it is not lost for
    /// the Run; if dropped after the line was already sent to the trace
    /// writer, a later read of the same origin may record it again.
    pub async fn read_robots_txt<F, Fut>(
        &self,
        copies: &RobotsTxtCopies,
        trace: &RunTrace,
        url: &Url,
        fetch: F,
    ) -> Option<Reading>
    where
        F: FnOnce(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        let location = robots_txt::location(url)?;
        let (arriving, arrived) = oneshot::channel::<SystemTime>();
        let clock = copies.clock;
        let at = location.clone();
        let fetching: Fetch<'_> = Box::pin(async move {
            let answer = fetch(at).await;
            let _ = arriving.send(clock.wall());
            answer
        });
        let copy = copies.read().copy(&location, fetching).await;
        if let Fetched::Unavailable(reason) = copy.as_ref()
            && trace.logs_provenance()
            && let Some(guard) = self.mark_unavailable_recorded(location.as_str())
        {
            let entry = serde_json::json!({
                "action": "robots_txt",
                "robots_txt": location.as_str(),
                "file": "unavailable",
                "reason": reason,
                "allowed": true,
            });
            if let Err(error) = trace.provenance(entry).await {
                tracing::warn!(%error, "a robots.txt entry of the Run trace cannot be written");
            }
            guard.disarm();
        }
        Some(Reading {
            location,
            copy,
            fetched: arrived.await.ok(),
        })
    }

    /// The Crawl-delay the robots.txt `reading` asks of the crawl while
    /// its rules are respected, whether or not it waits it out: the
    /// largest of the groups that apply.
    pub fn crawl_delay_asked(&self, reading: &Reading) -> Option<Duration> {
        if !self.respect_robots_txt {
            return None;
        }
        let Fetched::File(file) = reading.copy() else {
            return None;
        };
        applying_groups(file, self.operator.as_ref())
            .into_iter()
            .filter_map(robots_txt::Group::crawl_delay)
            .max()
    }

    /// What the site's preferences say of `request` to `url` before it is
    /// sent, by the robots.txt it read, `reading`, and, but for a sitemap,
    /// the AI-use signals its host declared: the `Content-Signal` lines of
    /// the groups that apply, then `TDMRep`'s well-known file, fetched once
    /// for the Run with `fetch`.
    ///
    /// # Errors
    ///
    /// [`NotAllowed`] of a request that is not to be sent.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops a fetch it runs, keeping nothing.
    pub async fn judged<F, Fut>(
        &self,
        request: Request,
        url: &Url,
        reading: Option<&Reading>,
        fetch: F,
    ) -> Result<Allowed, NotAllowed>
    where
        F: FnOnce(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        if let Some(reading) = reading
            && let Fetched::NotRecorded(missing) = reading.copy()
        {
            return Err(NotAllowed::NotRecorded(missing.clone()));
        }
        let applying = reading.map_or_else(Applying::nothing, |reading| {
            applying(reading.copy(), self.operator.as_ref(), url)
        });
        let allowed = self.by_robots_txt(request, url, &applying)?;
        if request == Request::Sitemap {
            return Ok(allowed);
        }
        let Some(purpose) = self.purpose else {
            return Ok(allowed);
        };
        let refused = |signal: &str| Refusal {
            by: RefusedBy::UseSignals,
            message: format!(
                "{signal} refuses the run's Purpose for `{url}`, so the request never left."
            ),
        };
        if let Some(signal) = content_signals_refusing(&applying.content_signals, purpose) {
            return Err(refused(signal).into());
        }
        if purpose == Purpose::AiTrain
            && let Some(rule) =
                reading.and_then(|reading| ai_training_group_disallowed(reading.copy(), url))
        {
            return Err(Refusal {
                by: RefusedBy::UseSignals,
                message: format!(
                    "robots.txt's `User-agent: __usage_ai-training` ({rule}) refuses the run's Purpose for `{url}`, so the request never left."
                ),
            }
            .into());
        }
        if let Some(reading) = reading {
            self.remember_robots_content_usage(reading);
        }
        let Some(location) = tdmrep_location(url) else {
            return Ok(allowed);
        };
        // Fetch and parse `/.well-known/tdmrep.json` once per origin here so
        // `network.max_json_depth` failures still fail closed pre-fetch while
        // `tdm-reservation: 1` refusals wait for `document_judged` where
        // page-level `tdm-reservation: 0` (HTTP header or `<meta>`) can
        // override the origin file.
        let _ = self.tdmrep_file(&location, fetch).await?;
        Ok(allowed)
    }

    /// Remembers `reading`'s shared robots.txt copy when any applicable group
    /// declares `Content-Usage:` rules, so [`Self::document_judged`] can combine
    /// them with HTTP `Content-Usage` without re-reading the Politeness store.
    fn remember_robots_content_usage(&self, reading: &Reading) {
        self.remember_robots_content_usage_copy(reading.location().as_str(), reading.shared_copy());
    }

    /// Updates the bounded LRU cache of robots.txt copies declaring
    /// `Content-Usage:` rules for `location`.
    fn remember_robots_content_usage_copy(&self, location: &str, copy: &Arc<Fetched>) {
        let has_usage = match copy.as_ref() {
            Fetched::File(file) => applying_groups(file, self.operator.as_ref())
                .into_iter()
                .any(|group| !group.content_usage().is_empty()),
            _ => false,
        };
        let mut cache = self.robots_content_usage.lock();
        if has_usage {
            if let Some(position) = cache
                .entries
                .iter()
                .position(|(stored, _)| stored == location)
            {
                cache.entries.remove(position);
            } else if cache.entries.len() == MAX_ROBOTS_CONTENT_USAGE {
                cache.entries.pop_front();
                cache.evicted = true;
            }
            cache
                .entries
                .push_back((location.to_owned(), Arc::clone(copy)));
        } else if !cache.entries.is_empty() {
            cache.entries.retain(|(stored, _)| stored != location);
        }
    }

    /// Effective `robots.txt` `Content-Usage:` preferences for `url`, read
    /// from the LRU cache remembered during [`Self::judged`] and falling back
    /// to `robots_txt` (or `fetch` when no shared copies handle was passed) if
    /// an earlier `Content-Usage:` entry was evicted, so LRU eviction never
    /// fails open.
    async fn robots_content_usage_for<F, Fut>(
        &self,
        url: &Url,
        robots_txt: Option<&RobotsTxtCopies>,
        fetch: &mut F,
    ) -> Vec<(String, bool)>
    where
        F: FnMut(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        let Some(location) = robots_txt::location(url) else {
            return Vec::new();
        };
        let cached = {
            let mut cache = self.robots_content_usage.lock();
            if let Some(position) = cache
                .entries
                .iter()
                .position(|(stored, _)| stored == location.as_str())
            {
                let entry = cache
                    .entries
                    .remove(position)
                    .expect("invariant: position came from entries");
                let copy = Arc::clone(&entry.1);
                cache.entries.push_back(entry);
                Ok(copy)
            } else {
                Err(cache.evicted)
            }
        };
        let copy = match cached {
            Ok(copy) => copy,
            Err(false) => return Vec::new(),
            Err(true) => {
                let recovered = match robots_txt {
                    Some(copies) => {
                        let at = location.clone();
                        let fetching: Fetch<'_> = Box::pin(async move { fetch(at).await });
                        copies.read().copy(&location, fetching).await
                    }
                    None => Arc::new(fetch(location.clone()).await.fetched()),
                };
                self.remember_robots_content_usage_copy(location.as_str(), &recovered);
                recovered
            }
        };
        let Fetched::File(file) = copy.as_ref() else {
            return Vec::new();
        };
        robots_txt::content_usage_for(
            applying_groups(file, self.operator.as_ref()),
            &robots_txt::target(url),
        )
    }

    /// Evaluates robots.txt rules in `copy` for `request` to `url` without
    /// fetching additional signal files or mutating Run state.
    ///
    /// # Errors
    ///
    /// Returns [`Refusal`] when `site_preferences.respect_robots_txt` is on and
    /// `copy` disallows `url`, is unreachable, or requests a Crawl-delay above
    /// `site_preferences.max_crawl_delay`.
    pub fn judge_fetched(
        &self,
        request: Request,
        url: &Url,
        copy: &Fetched,
    ) -> Result<Allowed, NotAllowed> {
        let applying = applying(copy, self.operator.as_ref(), url);
        self.by_robots_txt(request, url, &applying)
    }

    /// What robots.txt's rules, as `applying` holds them, say of `request`
    /// to `url`.
    fn by_robots_txt(
        &self,
        request: Request,
        url: &Url,
        applying: &Applying,
    ) -> Result<Allowed, NotAllowed> {
        match &applying.disallowed {
            Some(Disallowed::Withheld(error)) => {
                return Err(NotAllowed::Withheld(error.clone()));
            }
            Some(Disallowed::NotRecorded(missing)) => {
                return Err(NotAllowed::NotRecorded(missing.clone()));
            }
            _ if !self.respect_robots_txt => {
                let ignored = request == Request::CrawlRequest
                    && self.mark_robots_txt_ignored
                    && matches!(applying.disallowed, Some(Disallowed::Rule(_)));
                return Ok(Allowed {
                    crawl_delay: None,
                    ignored,
                });
            }
            Some(Disallowed::Unreachable(reason)) => {
                return Err(Refusal {
                    by: RefusedBy::UnreachableRobotsTxt,
                    message: format!(
                        "The site's robots.txt could not be read ({reason}), and no earlier copy applies, so the request to `{url}` was not sent."
                    ),
                }
                .into());
            }
            Some(Disallowed::Rule(rule)) => {
                return Err(Refusal {
                    by: RefusedBy::RobotsTxt,
                    message: format!(
                        "The site's robots.txt disallows `{url}` to the crawl ({rule}), so the request never left."
                    ),
                }
                .into());
            }
            None => {}
        }
        let crawl_delay = applying.crawl_delay;
        if let Some(asked) = crawl_delay.filter(|asked| *asked > self.max_crawl_delay) {
            return Err(Refusal {
                by: RefusedBy::CrawlDelay,
                message: format!(
                    "The site's robots.txt asks for a Crawl-delay of {} s, more than `site_preferences.max_crawl_delay` waits out ({} s), so the request to `{url}` never left.",
                    asked.as_secs_f64(),
                    self.max_crawl_delay.as_secs_f64()
                ),
            }
            .into());
        }
        Ok(Allowed {
            crawl_delay,
            ignored: false,
        })
    }

    /// What the AI-use signals of a document a request to `url` arrived
    /// with, `signals`, its response's headers and its markup, say of it
    /// while they are honoured: refused when one refuses the Run's
    /// Purpose, or the RSL license they name, fetched once for the Run with
    /// `fetch`, does.
    ///
    /// # Errors
    ///
    /// [`NotAllowed`] of a document whose handler must not read it: either a
    /// [`Refusal`] or a `network.max_json_depth` limit violation when reading
    /// `/.well-known/tdmrep.json`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future drops a fetch it runs, keeping nothing.
    pub async fn document_judged<F, Fut>(
        &self,
        url: &str,
        signals: &UseSignals,
        robots_txt: Option<&RobotsTxtCopies>,
        mut fetch: F,
    ) -> Result<(), NotAllowed>
    where
        F: FnMut(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        let Some(purpose) = self.purpose else {
            return Ok(());
        };
        let refused = |signal: &str| Refusal {
            by: RefusedBy::UseSignals,
            message: format!("{signal} refuses the run's Purpose for {url}"),
        };
        let parsed_url = Url::parse(url).ok();
        let origin_tdm = match (&parsed_url, signals.tdm_reservation_state()) {
            (Some(parsed), TdmReservation::Unset) => {
                if let Some(location) = tdmrep_location(parsed) {
                    match self.tdmrep_file(&location, &mut fetch).await? {
                        Some(table) => table.reservation_for(parsed),
                        None => TdmReservation::Unset,
                    }
                } else {
                    TdmReservation::Unset
                }
            }
            _ => TdmReservation::Unset,
        };
        let robots_usage = match parsed_url.as_ref() {
            Some(parsed) => {
                self.robots_content_usage_for(parsed, robots_txt, &mut fetch)
                    .await
            }
            None => Vec::new(),
        };
        if let Some(signal) = signals.refusing_with(purpose, origin_tdm, &robots_usage) {
            return Err(refused(signal).into());
        }
        let Some(license) = signals.license().and_then(|url| rsl_location(&url)) else {
            return Ok(());
        };
        match self
            .rsl_file(&license, fetch)
            .await
            .and_then(|parsed| parsed.refusing(purpose))
        {
            Some(signal) => Err(refused(signal).into()),
            None => Ok(()),
        }
    }

    /// The parsed `TDMRep` rule table at `location`, fetched and parsed once
    /// for the Run; `Ok(None)` for a fetch that answers no 2xx or malformed
    /// JSON, `Err(LimitExceeded)` when nesting depth exceeds `self.limits`.
    async fn tdmrep_file<F, Fut>(&self, location: &Url, fetch: F) -> TdmRepOutcome
    where
        F: FnOnce(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        self.signal_files
            .tdmrep(location, &self.limits, async {
                match fetch(location.clone()).await {
                    Answer::Response { status, body } if (200..300).contains(&status) => Some(body),
                    _ => None,
                }
            })
            .await
    }

    /// The parsed RSL license list at `location`, fetched and parsed once for
    /// the Run; `None` for a fetch that answers no 2xx or malformed XML.
    async fn rsl_file<F, Fut>(&self, location: &Url, fetch: F) -> Option<ParsedRsl>
    where
        F: FnOnce(Url) -> Fut + Send,
        Fut: Future<Output = Answer> + Send,
    {
        self.signal_files
            .rsl(location, async {
                match fetch(location.clone()).await {
                    Answer::Response { status, body } if (200..300).contains(&status) => Some(body),
                    _ => None,
                }
            })
            .await
    }
}

/// Why robots.txt disallows a URL.
#[derive(Debug)]
enum Disallowed {
    /// This rule of its file.
    Rule(String),
    /// It could not be read, for this reason.
    Unreachable(String),
    /// Its fetch was withheld unsent by a local failure.
    Withheld(Withheld),
    /// Under `strict_replay`, `robots.txt` was missing from the recording.
    NotRecorded(Box<robots_txt::MissingRecorded>),
}

/// What applies of a host's robots.txt to a URL.
struct Applying {
    /// Whether it disallows the URL, and why.
    disallowed: Option<Disallowed>,
    /// The largest Crawl-delay of the groups that apply.
    crawl_delay: Option<Duration>,
    /// The `Content-Signal` lines of the groups that apply, in file order.
    content_signals: Vec<(String, ContentSignalValue)>,
}

impl Applying {
    /// Nothing: no rule disallows the URL, no Crawl-delay is asked and no
    /// Content Signal declared.
    fn nothing() -> Self {
        Self {
            disallowed: None,
            crawl_delay: None,
            content_signals: Vec::new(),
        }
    }
}

/// What applies of `fetched` to `url` for a crawl whose operator token is
/// `operator` (ADRs 0086 and 0090).
fn applying(fetched: &Fetched, operator: Option<&ProductToken>, url: &Url) -> Applying {
    match fetched {
        Fetched::NotFound(_) | Fetched::Unavailable(_) => Applying::nothing(),
        Fetched::Unreachable(reason) => Applying {
            disallowed: Some(Disallowed::Unreachable(reason.clone())),
            ..Applying::nothing()
        },
        Fetched::Withheld(error) => Applying {
            disallowed: Some(Disallowed::Withheld(error.clone())),
            ..Applying::nothing()
        },
        Fetched::NotRecorded(missing) => Applying {
            disallowed: Some(Disallowed::NotRecorded(missing.clone())),
            ..Applying::nothing()
        },
        Fetched::File(file) => {
            let applying = applying_groups(file, operator);
            let rules: Vec<&Rule> = applying.iter().flat_map(|group| group.rules()).collect();
            let crawl_delay = applying
                .iter()
                .filter_map(|group| group.crawl_delay())
                .max();
            let disallowed = match robots_txt::judge(rules, &robots_txt::target(url)) {
                Judgment::Disallowed(rule) => Some(Disallowed::Rule(rule.to_string())),
                Judgment::Allowed(_) => None,
            };
            Applying {
                disallowed,
                crawl_delay,
                content_signals: signals_of(applying),
            }
        }
    }
}

/// The `Content-Signal` lines of `groups`, in file order.
fn signals_of(mut groups: Vec<&robots_txt::Group>) -> Vec<(String, ContentSignalValue)> {
    groups.sort_by_key(|group| group.line());
    groups
        .into_iter()
        .flat_map(|group| group.content_signals().iter().cloned())
        .collect()
}

/// The RFC 9309 product token Bing and publishers use to scope AI-training
/// opt-out rules (`User-agent: __usage_ai-training`, ahead of 2027-02-01).
static USAGE_AI_TRAINING_TOKEN: LazyLock<ProductToken> = LazyLock::new(|| {
    ProductToken::new("__usage_ai-training")
        .expect("invariant: `__usage_ai-training` is a valid RFC 9309 product token")
});

/// The disallowing rule from any `User-agent: __usage_ai-training` group in
/// `fetched` that disallows `url`, read from the already-parsed copy without
/// falling back to `*`.
fn ai_training_group_disallowed(fetched: &Fetched, url: &Url) -> Option<String> {
    let Fetched::File(file) = fetched else {
        return None;
    };
    let groups = groups_for_token(
        file.groups(),
        robots_txt::Group::user_agents,
        &USAGE_AI_TRAINING_TOKEN,
    );
    if groups.is_empty() {
        return None;
    }
    let rules = groups.into_iter().flat_map(robots_txt::Group::rules);
    match robots_txt::judge(rules, &robots_txt::target(url)) {
        Judgment::Disallowed(rule) => Some(rule.to_string()),
        Judgment::Allowed(_) => None,
    }
}

/// The groups of `file` that apply to a crawl whose operator token is
/// `operator` (ADRs 0086 and 0090).
fn applying_groups<'a>(
    file: &'a robots_txt::RobotsTxt,
    operator: Option<&ProductToken>,
) -> Vec<&'a robots_txt::Group> {
    applicable_groups(file.groups(), robots_txt::Group::user_agents, operator)
}

#[cfg(test)]
mod tests;
