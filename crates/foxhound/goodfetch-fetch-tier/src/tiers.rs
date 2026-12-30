//! The tiers that serve a crawl request (spec #579; ADRs 0020, 0087 and
//! 0093), and the crate's one composition value, [`FetchTiers`]: the seam
//! Foxhound's composition sets on Collie's pages, and the tiers its crawl
//! serves requests with. On the `http` tier, [`HttpTier`] fetches a
//! request's document over reqwest through the fetch driver, and
//! [`FetchTiers::serve`] opens a page served from it, which the handler
//! reads through `page.formats` and whose other calls the `calls` module
//! serves, escalates or refuses; on the `browser` tier,
//! [`FetchTiers::browser`] opens Collie's own page for the handler. The
//! tier each request takes is the `choice` module's; a forced tier not
//! built yet refuses the crawl's start.
//!
//! A served page's document is read in the encoding ADR 0119's order finds
//! (the `charset` module); the links a locator matches in it are read for
//! `enqueueLinks` with that encoding, in which their queries are
//! percent-encoded (ADR 0120). Its request's Label takes only the types its
//! `crawl.content_types` lists (the `content_types` module): another ends
//! the request `skipped` with `content_type`, its body unread, and an
//! accepted type that is no HTML or XHTML opens a page holding no
//! document, which the Frontier learns nothing from and the Page check
//! does not judge. Each page keeps its request's own response, whose body
//! `response.body` reads.
//!
//! Size: the crate's one composition value ([`FetchTiers`]) and its
//! [`HandlerPages`]/[`RunOfCall`] seam implementations; HTTP transport
//! construction (`http_tier`), provenance and hop helpers (`provenance`),
//! document decoding/analysis (`decoding`), served-page/attempt tables
//! (`served`), served-call dispatch (`calls`), browser interception
//! (`reading`), and sitemap/syndication fetches (`source`) live in their
//! own submodules.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::home::Home;
use goodfetch_engine::run::StrictHttpConflict;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{
    Answered, CallContext, CallError, GuardAnswer, ParsedUrl, ReadParams, RunOfCall, named,
};
use goodfetch_extractor::fields::Found;
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::page_value::{
    BeforeNavigate, BrowserPages, BrowserSampleFacts, CosmeticSelectors, DiscoveredByClicking,
    HandlerPages, Observer, OwnFetch, PageOpening, PageValue, PooledSession, ProgramPages, Reader,
    ServedDocument,
};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::foxhound::crawl::{CRAWL_CONTENT_TYPES, CRAWL_START, CrawlRequest};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_BACKEND, FETCH_ENCODING, FETCH_HEDGE_ENABLED, FETCH_LIGHT_BROWSER, FETCH_TIER,
    FETCH_TIER_RACE, FetchTier,
};
use goodfetch_protocol::foxhound::frontier::{CRAWL_REQUEST_LINKS, HttpBody};
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::read::PageField;
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, ResponseRedirect, SessionId,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SESSION_SOURCE, SETTING_INVALID,
    SETTING_NOT_APPLICABLE, SettingInvalidDetails, SettingNotApplicableDetails, SettingsLayer,
};
use url::Url;

use crate::backend;
use crate::cached;
use crate::canonical::canonical;
use crate::chain::{Followed, ReadingRuntime, Stop, Unfollowed, follow_reading};
use crate::choice::{LabelSettings, RunTier, TierChoice, Unserved, unsendable, unserved};
use crate::content_types::{Accepts, ContentTypes};
use crate::discovered_api::Plan;
use crate::document;
use crate::driver::{FetchFailure, Fetched, Hop, OwnDocument, Transport};
use crate::expected_page::{self, Verdict};
use crate::gate::{Admitted, ChainGate, EndedLease, Gate, HandOver, Lease};
use crate::redundant::{OfRun, Requester};
use crate::transports::LocalSource;

pub(crate) mod calls;
mod decoding;
mod http_auth;
mod http_tier;
mod locator;
mod plugin_doc;
mod provenance;
mod reading;
mod selected_doc;
mod served;
mod source;
#[cfg(test)]
mod tests;

pub use decoding::{FieldsFound, Judged, Lesson, PAGE_CHECK_CALL, PageFacts, Signed};
pub use http_tier::{BuiltError, HttpTier};
pub use provenance::{
    Chosen, Race, RaceEnd, TierRecord, record_race, record_tier, tier_provenance,
};
pub use served::{AttemptPages, HandOverScope, LinksUnread, ServedLinks, TableCounts};
pub use source::{SourceFetched, SourceHeaders, SourceKind, WebSubSubscribeError};

use decoding::{Classified, Decoding, Opened, OpenedReading, ReadAhead};
use http_tier::proxied;
use provenance::{
    SecretHop, blocked, chosen_extractor, classifies_blocks, forced, mark, prepare_serve_hop,
    refuse_redirect_max, unaccepted_content_type,
};
use served::{
    BorrowedAttemptKey, OwnOpening, Served, ServedPage, light_session_id, page_reuse_enabled,
    release_options,
};

/// Attempt context carried into [`FetchTiers::open_served`].
struct OpenServedContext<'a> {
    hand_over: &'a Arc<HandOver>,
    forced: Option<&'static Encoding>,
    ahead: ReadAhead,
    deferred_cache: cached::DeferredStores,
}

/// Shared inputs for fetching each hop of [`FetchTiers::serve`].
struct ServeHop<'a> {
    run: &'a Arc<BrowserRun>,
    tier: &'a HttpTier,
    hand_over: &'a Arc<HandOver>,
    requester: &'a Requester<'a>,
    serve_transport: &'a Arc<dyn Transport>,
    http_auth: Option<&'a http_auth::HttpAuth>,
    auth_transport: Option<&'a Arc<dyn Transport>>,
    clock: &'a Clock,
    own: OwnDocument<'a>,
}

impl ServeHop<'_> {
    async fn fetch(
        &self,
        mut hop: Hop,
        lead: bool,
        secret_hop: Option<(SecretHop, bool)>,
    ) -> Result<Fetched, FetchFailure> {
        let fetched = if let Some((secret, drop_authorization)) = secret_hop {
            secret
                .fetch(
                    drop_authorization,
                    self.tier,
                    &mut hop,
                    self.clock,
                    self.own,
                )
                .await?
        } else if let (Some(auth), Some(auth_transport)) = (self.http_auth, self.auth_transport)
            && auth.covers(&hop.url)
        {
            self.tier
                .fetch_own_hop(auth_transport.as_ref(), &hop, self.clock, self.own)
                .await?
        } else if lead {
            self.tier
                .fetch_lead_hop(
                    self.serve_transport.as_ref(),
                    OfRun {
                        identity: &self.run.identity,
                        trace: &self.run.trace,
                        charging: &self.run.charging,
                        governor: &self.run.governor,
                        pending_bytes: &self.hand_over.of_run.pending_bytes,
                    },
                    (&hop, Some(self.own)),
                    self.requester,
                )
                .await?
        } else {
            self.tier
                .fetch_own_hop(self.serve_transport.as_ref(), &hop, self.clock, self.own)
                .await?
        };
        let (Some(auth), Some(auth_transport)) = (self.http_auth, self.auth_transport) else {
            return Ok(fetched);
        };
        auth.retry_if_challenged(self.run, self.tier, &hop, fetched, |wire_hop| async move {
            self.hand_over.lease.check().map_err(|ended| {
                FetchFailure::from(self.hand_over.lease.withheld(ended, CRAWL_START.name))
            })?;
            self.hand_over
                .sent(wire_hop.url.as_str(), false)
                .await
                .map_err(FetchFailure::from)?;
            self.tier
                .fetch_own_hop(auth_transport.as_ref(), &wire_hop, self.clock, self.own)
                .await
        })
        .await
    }
}

/// Foxhound's fetch tiers: the pages they serve, which Collie's page
/// crate reads through it as its [`HandlerPages`] seam, and
/// the tier each Run's crawl requests take. Cheap to clone; every clone
/// shares the pages.
#[derive(Clone, Default)]
pub struct FetchTiers {
    served: Arc<Served>,
}

/// Rejects any resolved setting or Label policy that requires a browser before
/// choosing tiers, preparing executables or dispatching when
/// `fetch.strict_http` is enabled (Spec #4754 / #4850; ADR 0048).
fn refuse_strict_http_conflicts(
    settings: &Resolved,
    labels: &LabelSettings,
) -> Result<(), CallError> {
    if !settings.is_strict_http() {
        return Ok(());
    }
    goodfetch_engine::run::refuse_strict_http_run_conflicts(settings)?;
    refuse_strict_http_label_conflicts(labels)
}

fn refuse_strict_http_label_conflicts(labels: &LabelSettings) -> Result<(), CallError> {
    for (label, tier) in labels.forced() {
        if tier != FetchTier::Http {
            return Err(StrictHttpConflict::TIER.at(
                SettingsLayer::Run,
                format_args!(
                    "Label `{label}` forcing `fetch.tier: {}`: set `fetch.tier` to `http` or `auto`, or disable `fetch.strict_http`.",
                    tier.as_str()
                ),
            ));
        }
    }
    for (label, http_from) in labels.own_http_from() {
        if http_from == crate::choice::HttpFrom::Browser {
            return Err(StrictHttpConflict::HTTP_FROM.at(
                SettingsLayer::Run,
                format_args!(
                    "Label `{label}` setting `fetch.http_from: browser`: remove `fetch.http_from: browser` or disable `fetch.strict_http`."
                ),
            ));
        }
    }
    Ok(())
}

/// Refuses a Run that allows the light-browser tier beside a proxy: the
/// light-browser bridge connects to sites directly, so Lightpanda's
/// requests would show them the machine's own address the proxy hides,
/// until the bridge chains through the Session's proxy.
///
/// # Errors
///
/// `capability_unavailable` naming `fetch.light_browser`.
fn refuse_light_beside_a_proxy(settings: &Resolved) -> Result<(), CallError> {
    let Some(allowed) = settings
        .effective(&FETCH_LIGHT_BROWSER)
        .filter(|effective| effective.value == serde_json::Value::Bool(true))
    else {
        return Ok(());
    };
    let Some((key, proxied)) = proxied(settings) else {
        return Ok(());
    };
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "`{light}` allows the `light_browser` tier in {}, whose requests Lightpanda sends past the Run's proxy, which `{proxy}` sets in {}: switch `{light}` off, or unset `{proxy}`.",
            allowed.layer.as_str(),
            proxied.layer.as_str(),
            light = named::setting_in(FETCH_LIGHT_BROWSER.name, allowed.layer),
            proxy = named::setting_in(key, proxied.layer),
        ),
        &CapabilityUnavailableDetails {
            key: FETCH_LIGHT_BROWSER.name.to_owned(),
            layer: allowed.layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: "`fetch.light_browser: false`".to_owned(),
        },
    ))
}

/// `setting_not_applicable` when `fetch.tier: light_browser` is forced on a
/// scope whose Session pool holds a login or Saved identity (from `login_key`:
/// `session.source`, `session.pool.sources`, or a Label's `login` step):
/// Lightpanda opens a fresh session with `source: Some(None)` and carries no
/// Session source or login state, so forcing `light_browser` there would bypass
/// the pool's identity (ADRs 0020, 0035 and 0056; #1194).
#[must_use]
pub fn forced_light_on_login_pool(
    layer: SettingsLayer,
    label: Option<&str>,
    login_key: &str,
) -> CallError {
    let scope = label.map_or_else(
        || format!("the Run (in {})", layer.as_str()),
        |label| format!("the Label `{label}`"),
    );
    let tier_key = named::setting_in(FETCH_TIER.name, layer);
    CallError::new(
        &SETTING_NOT_APPLICABLE,
        format!(
            "`{tier_key}` forces the `light_browser` tier on {scope}, whose Session pool holds a login from `{login_key}`, which Lightpanda does not carry (it opens a fresh session without Session sources or login state): set `{tier_key}` to `browser` or `auto`, or give that pool no `{login_key}`."
        ),
        &SettingNotApplicableDetails {
            key: FETCH_TIER.name.to_owned(),
            layer,
            fix: "`fetch.tier: browser` or `fetch.tier: auto`".to_owned(),
        },
    )
}

/// Refuses forcing `fetch.tier: light_browser` at the Run level when the Run's
/// own Session pool holds a `session.source` or `session.pool.sources`.
fn refuse_forced_light_on_run_login(settings: &Resolved) -> Result<(), CallError> {
    let Some((FetchTier::LightBrowser, layer)) = forced(settings) else {
        return Ok(());
    };
    let login_key = if settings
        .effective(&SESSION_POOL_SOURCES)
        .is_some_and(|effective| {
            effective
                .value
                .as_array()
                .is_some_and(|items| !items.is_empty())
        }) {
        Some(SESSION_POOL_SOURCES.name)
    } else if settings
        .effective(&SESSION_SOURCE)
        .is_some_and(|effective| !effective.value.is_null())
    {
        Some(SESSION_SOURCE.name)
    } else {
        None
    };
    if let Some(login_key) = login_key {
        return Err(forced_light_on_login_pool(layer, None, login_key));
    }
    Ok(())
}

/// `capability_unavailable` for `fetch.tier: light_browser` forced in
/// `layer`, or by `label`, where `settings` do not allow the tier: naming
/// `fetch.light_browser` while it is off, else this platform, for which
/// Lightpanda builds nothing (ADRs 0020 and 0093).
fn light_unavailable(settings: &Resolved, layer: SettingsLayer, label: Option<&str>) -> CallError {
    let set = label.map_or_else(
        || layer.as_str().to_owned(),
        |label| format!("the Label `{label}`"),
    );
    let switched_on: bool = settings.get(&FETCH_LIGHT_BROWSER);
    let (key, fix, message) = if switched_on {
        (
            FETCH_TIER.name,
            "`fetch.tier: auto`",
            format!(
                "Lightpanda builds nothing for this platform, so no crawl request is fetched on the `light_browser` tier, which `fetch.tier` forces in {set}: set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    } else {
        (
            FETCH_LIGHT_BROWSER.name,
            "`fetch.light_browser: true`",
            format!(
                "`fetch.tier` forces the `light_browser` tier in {set}, which the Run does not allow: switch `fetch.light_browser` on, or set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    };
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        message,
        &CapabilityUnavailableDetails {
            key: key.to_owned(),
            layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// A crawl request together with its already-parsed URL, carried across the
/// crawl/fetch-tier boundary without re-parsing (#5017).
#[derive(Clone, Copy, Debug)]
pub struct ServeRequest<'a> {
    /// The crawl request being served.
    pub request: &'a CrawlRequest,
    /// Pre-parsed URL for [`Self::request`], avoiding redundant parses when present.
    pub parsed_url: Option<&'a ParsedUrl>,
}

impl FetchTiers {
    /// No tier serving any page yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// No tier serving any page yet, every Run's HTTP tier sending its hops
    /// with `transport` in place of reqwest: the fetch tiers' test seam,
    /// through which a crawl is fed from memory with no network (ADRs 0071
    /// and 0134). Its address check and egress policy still judge each URL
    /// first, by the Run's settings; a Session holding its own local
    /// addresses (`HttpTier::of_session`) still sends on reqwest. Through
    /// it no hop goes through the Run's proxy.
    pub fn serving(transport: Arc<dyn Transport>) -> Self {
        Self {
            served: Arc::new(Served::with_transport(transport)),
        }
    }

    /// The in-memory test/benchmark transport override configured via
    /// [`Self::serving`], when present.
    #[must_use]
    pub fn transport_override(&self) -> Option<Arc<dyn Transport>> {
        self.served.transport_override()
    }

    /// Registers one crawl attempt under `(RunId, crawl_request_id, lease_epoch)`
    /// and returns the [`AttemptPages`] guard that owns every page opened for it
    /// until dropped.
    pub fn attempt_pages(&self, hand_over: Arc<HandOver>) -> AttemptPages {
        self.served.register_attempt(hand_over)
    }

    /// Live entry counts across [`FetchTiers`]'s per-attempt and per-page
    /// tables.
    #[must_use]
    pub fn table_counts(&self) -> TableCounts {
        self.served.table_counts()
    }

    /// Sweeps any remaining table entries owned by `run_id` when its crawl Run
    /// finishes or stops abruptly.
    pub fn sweep_run(&self, run_id: &RunId) {
        self.served.sweep_run(run_id);
    }

    /// Refuses a Run whose `fetch.tier`, its own or one of its Labels' in
    /// `labels`, forces a tier this engine does not build yet, with
    /// `capability_unavailable` naming the setting, one that hedges or
    /// races its tiers where the second copy could never start, one
    /// whose `fetch.encoding` names no encoding, and one whose
    /// `crawl.content_types` is no list of media ranges.
    ///
    /// # Errors
    ///
    /// `capability_unavailable` for `discovered_api`, which replays a plan
    /// only a browser sample gives, for `light_browser` where
    /// `fetch.light_browser` does not allow it, and naming
    /// `fetch.light_browser` when it allows the tier beside a proxy, which
    /// Lightpanda's requests would leave past; `setting_invalid`
    /// for a Run's `fetch.encoding` that is no WHATWG Encoding label, its
    /// `crawl.content_types` that is no list of media ranges (ADR 0119)
    /// and a `fetch.redirect.max` outside 1 to 19 (ADR 0118);
    /// `setting_not_applicable` for hedges or `fetch.tier_race` switched on
    /// while a domain admits one request at a time (ADR 0086).
    pub fn check(
        settings: &Resolved,
        labels: &LabelSettings,
        context: &CallContext,
    ) -> Result<(), CallError> {
        Self::check_with_label_sources(settings, labels, &[], context)
    }

    /// As [`Self::check`], additionally validating each Label-declared
    /// `session.source` and `session.pool.sources` entry in `label_sources`
    /// against the Run's Access mode and Web Bot Auth signing plan (e.g.
    /// refusing `browser.access_mode: "identified"` with an identity-carrying
    /// Label source such as `state_file`, `cookie_header`, `installed_browser`,
    /// or `profile_directory` per `SessionSource::kind_carries_an_identity` at
    /// `crawl.start`).
    ///
    /// # Errors
    ///
    /// As [`Self::check`], plus `setting_not_applicable` when any Label source
    /// conflicts with the Run's Access mode.
    pub fn check_with_label_sources(
        settings: &Resolved,
        labels: &LabelSettings,
        label_sources: &[goodfetch_protocol::settings::session_source::SessionSource],
        context: &CallContext,
    ) -> Result<(), CallError> {
        refuse_strict_http_conflicts(settings, labels)?;
        let pool_sources = run_pool_sources(settings);
        goodfetch_page::run_signing_plan_for_sources(settings, &pool_sources, context)?;
        if !label_sources.is_empty() {
            goodfetch_page::run_signing_plan_for_sources(settings, label_sources, context)?;
        }
        Self::check_tier_rules(settings, labels)
    }

    /// Runs every tier and `fetch.strict_http` compatibility check that does
    /// not require a [`CallContext`] (for reopen validation on `run.resume`
    /// and `run.retry_failed`, Spec #4754 / #4850).
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::check`], excluding signing-plan checks.
    pub fn check_without_context(
        settings: &Resolved,
        labels: &LabelSettings,
    ) -> Result<(), CallError> {
        refuse_strict_http_conflicts(settings, labels)?;
        Self::check_tier_rules(settings, labels)
    }

    fn check_tier_rules(settings: &Resolved, labels: &LabelSettings) -> Result<(), CallError> {
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_HEDGE_ENABLED)?;
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_TIER_RACE)?;
        refuse_redirect_max(settings)?;
        refuse_light_beside_a_proxy(settings)?;
        refuse_forced_light_on_run_login(settings)?;
        if let Some(effective) = settings.effective(&FETCH_ENCODING) {
            crate::choice::encoding("the Run", &effective.value)?;
        }
        if let Some(effective) = settings.effective(&FETCH_BACKEND)
            && let Some(name) = effective.value.as_str()
            && let Err(reason) = backend::validate_name(name)
        {
            return Err(CallError::new(
                &SETTING_INVALID,
                format!(
                    "`fetch.backend` is {:?} in {}, which {reason}.",
                    name,
                    effective.layer.as_str()
                ),
                &SettingInvalidDetails {
                    key: FETCH_BACKEND.name.to_owned(),
                    layer: Some(effective.layer),
                    reason: format!("{name:?} {reason}"),
                    limit: None,
                    fix: None,
                },
            ));
        }
        if let Some(effective) = settings.effective(&CRAWL_CONTENT_TYPES) {
            ContentTypes::of(&effective.value).map_err(|reason| {
                CallError::new(
                    &SETTING_INVALID,
                    format!(
                        "`crawl.content_types` is {} in {}, which {reason}.",
                        effective.value,
                        effective.layer.as_str()
                    ),
                    &SettingInvalidDetails {
                        key: CRAWL_CONTENT_TYPES.name.to_owned(),
                        layer: Some(effective.layer),
                        reason: format!("{} {reason}", effective.value),
                        limit: None,
                        fix: None,
                    },
                )
            })?;
        }
        let run = forced(settings).map(|(tier, layer)| (tier, layer, None));
        let by_label = labels
            .forced()
            .map(|(label, tier)| (tier, SettingsLayer::Run, Some(label)));
        let light = Self::light_allowed(settings);
        for (tier, layer, label) in run.into_iter().chain(by_label) {
            if tier == FetchTier::LightBrowser && !light {
                return Err(light_unavailable(settings, layer, label));
            }
        }
        Ok(())
    }

    /// Checks that every Fetch backend capability required by
    /// `fetch.backend_capabilities` is proved before the crawl Run starts
    /// (ADR 0033; spec #597, issue 1124).
    ///
    /// # Errors
    ///
    /// `capability_unavailable` when any required capability is unproved,
    /// failed, or missing.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Reads Plugin store metadata without mutating any state.
    pub async fn check_backend_capabilities(
        settings: &Resolved,
        home: &goodfetch_engine::home::Home,
        blocking: &goodfetch_engine::tasks::BlockingThreads,
    ) -> Result<(), CallError> {
        backend::check_required_capabilities(settings, home, blocking).await
    }

    /// Starts reading what the formats of `run`'s served documents take
    /// beside their markup, once the engine's pages were handed over
    /// ([`BrowserPages::prepare_served_formats`]): a crawl whose pages read
    /// a format calls it as it starts (#2573).
    pub fn prepare_served_formats(&self, run: &Arc<BrowserRun>) {
        if let Some(pages) = self.served.browser() {
            pages.prepare_served_formats(run);
        }
    }

    /// Whether a browser can be started for `run` without downloading a
    /// missing build into the Browser cache (ADR 0048; issue 1638).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops checking and changes no engine state.
    pub async fn browser_available(&self, run: &BrowserRun, context: &CallContext) -> bool {
        match self.served.browser() {
            Some(pages) => pages.browser_available(run, context).await,
            None => false,
        }
    }

    /// The Run's own `fetch.tier`: strict HTTP when `fetch.strict_http` is
    /// enabled, else the tier `fetch.tier` forces, else `auto`.
    pub fn run_tier(settings: &Resolved) -> RunTier {
        if settings.is_strict_http() {
            RunTier::StrictHttp
        } else {
            forced(settings).map_or(RunTier::Auto, |(tier, _)| RunTier::Forced(tier))
        }
    }

    /// An HTTP tier for `run` under its settings, one per Run so its hops
    /// share connections: the one its crawl requests on the `http` tier
    /// take, and its navigation gate fetches robots.txt with, sending from
    /// `local` when the Run sets `egress.local_addresses` (ADR 0044), and
    /// through a proxy of its own when the Run sets one (#1640), its
    /// certificate exceptions pinning in `engine`'s known-certificates
    /// store. Each pool Session's own local addresses and proxy take
    /// [`HttpTier::of_session`]. Its hops are answered from the Run's
    /// Response source, `engine`'s, before they are sent (ADR 0046).
    ///
    /// # Errors
    ///
    /// A message when the transport cannot be built: the system's resolver
    /// configuration, the Session's egress policy or `tls.client_certificates`
    /// cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the tier.
    pub async fn built(
        &self,
        run: &Arc<BrowserRun>,
        context: &CallContext,
        settings: &Resolved,
        local: Option<LocalSource>,
    ) -> Result<HttpTier, BuiltError> {
        self.served
            .build_http_tier(run, context, settings, local)
            .await
    }

    /// The HTTP tier of an attempt of `run` in a Session that may move to
    /// the browser, `pooled` of the crawl's Session pool: `http` sending
    /// through browser-fetch from inside that Session's browser context,
    /// for the call `context`, the pages it sends from holding the lease of
    /// `hand_over`, the attempt's (ADR 0020). Its document, and each
    /// `page.request` of the page served from it, then carry the Session's
    /// cookies and TLS fingerprint, as its browser tier does (pitfall
    /// H20). `http` itself when the engine composed no browser pages.
    pub fn in_browser(
        &self,
        http: &HttpTier,
        run: &RunIdentity,
        pooled: &PooledSession,
        hand_over: &Arc<HandOver>,
        context: &CallContext,
    ) -> HttpTier {
        let Some(pages) = self.served.browser() else {
            return http.clone();
        };
        http.in_browser(
            Arc::clone(pages),
            run,
            pooled,
            hand_over,
            context,
            release_options(run, true),
        )
    }

    /// Fetches `request`'s document on `tier` for `run`, sent for
    /// `requester`, and opens a page served from it, whose ID the handler
    /// is given, its calls served as `choice` says. An identical request in
    /// flight from its Session answers its first hop instead, and a slow
    /// one is hedged (ADR 0040; the `redundant` module). Its redirects and
    /// refresh stubs are followed as the browser follows them (ADR 0118;
    /// the `chain` module), each hop after the first through the
    /// Frontier's checks and the navigation gate of `hand_over`, the
    /// attempt's.
    ///
    /// # Errors
    ///
    /// [`Stop::Failed`] with the fetch driver's errors (`deadline_exceeded`,
    /// `navigation_failed` with its network error, `response_truncated`)
    /// or the chain's (`too_many_redirects`, `response_not_ok`,
    /// `response_unavailable`), and `browser_required` under a forced tier
    /// for a document only a guess could read, which under `auto` opens a
    /// page already escalated at `fetch.encoding` instead (ADR 0119);
    /// [`Stop::Skipped`] for a hop the Frontier or
    /// the gate refuses, and with `domain_policy` for one the transport's
    /// egress check refuses; each with the redirect hops its chain followed
    /// ([`Unfollowed`]).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connections and opens no
    /// page.
    pub async fn serve(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        request: ServeRequest<'_>,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        let work = run.identity.metrics().counted_work();
        let (hop, following) =
            prepare_serve_hop(tier, request.request, request.parsed_url, hand_over, work)?;
        let gate = ChainGate {
            hand_over: Arc::clone(hand_over),
        };
        let accepts = Accepts {
            types: hand_over.content_types.clone(),
            handled: following.handled.clone(),
        };
        let identity = &run.identity;
        let clock = identity.clock();
        let mut first = true;
        let ahead = self.read_ahead(run, hand_over).await;
        let reading = Arc::new(OpenedReading::new(
            Arc::clone(run),
            hand_over.encoding,
            hand_over.extractor,
            Arc::clone(&hand_over.untouched),
            ahead.clone(),
        ));
        let on = ReadingRuntime {
            clock: &clock,
            owner: identity.owner(),
            reading: &reading,
        };
        let own = OwnDocument {
            accepts: &accepts,
            encoding: hand_over.encoding,
            readers: Some(&hand_over.untouched),
        };
        let tier_bound;
        let tier = if tier.has_backend() {
            tier_bound = tier.with_attempt(Arc::clone(&hand_over.lease), &hand_over.label_settings);
            &tier_bound
        } else {
            tier
        };
        let (serve_transport, deferred_cache) = tier.deferred_transport(&following);
        let mut secret_hop = SecretHop::bind(run, hand_over, tier, &serve_transport, &hop.url)?;
        let http_auth = http_auth::HttpAuth::bind(run, &hand_over.label_settings, tier)
            .map_err(|error| Unfollowed::from(Stop::failed(error)))?;
        let auth_transport = http_auth
            .as_ref()
            .map(|_| tier.secret_hop_transport(&serve_transport));
        let serve_hop = ServeHop {
            run,
            tier,
            hand_over,
            requester,
            serve_transport: &serve_transport,
            http_auth: http_auth.as_ref(),
            auth_transport: auth_transport.as_ref(),
            clock: &clock,
            own,
        };
        let fetched = follow_reading(hop, &following, &gate, on, |hop| {
            let lead = std::mem::replace(&mut first, false);
            let secret_hop = secret_hop.as_mut().map(|secret| secret.for_hop(&hop.url));
            serve_hop.fetch(hop, lead, secret_hop)
        })
        .await;
        // The document's fetch ended: the page being analysed holds no
        // place among the requests in flight (ADR 0138).
        hand_over.fetch_admission.give_back();
        let followed = fetched?;
        if let Some(refused) = followed.fetched.unaccepted {
            return Err(unaccepted_content_type(
                &followed.fetched.url,
                &refused,
                followed.redirects,
            ));
        }
        self.open_served(
            tier,
            run,
            choice,
            followed,
            OpenServedContext {
                hand_over,
                forced: hand_over.encoding,
                ahead,
                deferred_cache,
            },
        )
        .await
        .map_err(Unfollowed::from)
    }

    /// Serves a saved document response directly on a document tier without
    /// fetching from the network, robots.txt or Politeness (ADR 0105,
    /// `crawl.run_handler`). Opens a served page through [`Self::open_served`]
    /// so document parsing, encoding, block classification and served-call
    /// escalation behave identically to a live crawl.
    ///
    /// # Errors
    ///
    /// `browser_required` under a forced tier when the document's encoding
    /// requires a guess (ADR 0119).
    ///
    /// # Cancel safety
    ///
    /// As [`Self::open_served`]'s.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors `open_served`'s inputs without inventing a single-use parameter bag"
    )]
    pub async fn serve_saved(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
        url: Url,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
        origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    ) -> Result<PageId, Stop> {
        let ahead = self.read_ahead(run, hand_over).await;
        let observed_at = match origin {
            Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseRecording {
                recorded_at,
            }) => Some(recorded_at),
            Some(goodfetch_protocol::foxhound::provenance::ResponseOrigin::ResponseCache {
                fetched_at,
                ..
            }) => Some(fetched_at),
            None => goodfetch_engine::response_recording::http_date_from_headers(&headers),
        };
        let fetched = crate::driver::Fetched {
            url,
            status,
            headers: crate::headers::Headers::from_pairs(headers),
            body,
            unaccepted: None,
            certificate_exception: None,
            origin,
            observed_at,
            forwarded: false,
            text: None,
            pass: None,
        };
        self.open_served(
            tier,
            run,
            choice,
            Followed {
                fetched,
                read: None,
                redirects: Vec::new(),
                body_guard: None,
            },
            OpenServedContext {
                hand_over,
                forced: hand_over.encoding,
                ahead,
                deferred_cache: cached::DeferredStores::default(),
            },
        )
        .await
    }

    /// What the hand-off of each document a crawl request of `run` ends on
    /// reads beside its untouched readers (issue 2189): a code-free crawl's
    /// formats, which the hand-over's readers name, read with its
    /// extractor, and its Block cause, under `fetch.block_classification`.
    /// Nothing before the engine's pages were handed over.
    async fn read_ahead(&self, run: &Arc<BrowserRun>, hand_over: &HandOver) -> ReadAhead {
        let Some(pages) = self.served.browser() else {
            return ReadAhead::default();
        };
        let formats = match hand_over.untouched.formats() {
            Some(request) => {
                pages
                    .served_formats(run, request, hand_over.extractor)
                    .await
            }
            None => None,
        };
        ReadAhead::new(
            formats,
            classifies_blocks(&run.identity).then(|| Arc::clone(pages)),
        )
    }

    /// Opens a page served from `fetched` on `tier` for `run`, its calls
    /// served as `choice` says and gated by `hand_over`, the attempt's, its
    /// document read with `forced` from `fetch.encoding`, its formats with
    /// the hand-over's extractor, its Label's `content.extractor`, and its
    /// untouched page with the hand-over's readers, and what `ahead` reads
    /// of it in its hand-off to the CPU pool: `followed`, the document its
    /// chain ended on, with what the chain read of it and the redirect hops
    /// it followed.
    ///
    /// # Errors
    ///
    /// `browser_required` under a forced tier for a document only a guess
    /// could read, which under `auto` opens a page already escalated at
    /// `fetch.encoding` instead (ADR 0119).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future opens no page; the document's read, on the
    /// CPU pool, runs to its end once it started.
    async fn open_served(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        choice: &TierChoice,
        Followed {
            fetched,
            read: opened,
            redirects,
            body_guard,
        }: Followed<Opened>,
        context: OpenServedContext<'_>,
    ) -> Result<PageId, Stop> {
        let OpenServedContext {
            hand_over,
            forced,
            ahead,
            deferred_cache,
        } = context;
        // The document is decoded and streamed on the page's own task, and
        // parsed and read on the CPU pool, in one hand-off, never on an
        // async worker (STYLE.md; ADR 0138; issue 2189).
        let (opened, fetched) = if let Some(opened) = opened {
            (opened, fetched)
        } else {
            let mut fetched = fetched;
            let passed = fetched.pass.take();
            let identity = &run.identity;
            let decoding = Decoding::of(identity, &fetched, (forced, &hand_over.untouched, passed));
            if decoding.on_pool(&ahead) {
                let (reading, extractor) = (Arc::clone(run), hand_over.extractor);
                let readers = Arc::clone(&hand_over.untouched);
                identity
                    .owner()
                    .analysis(identity.metrics().counted_work(), move || {
                        let opened = decoding.finish_for_serve(
                            &reading,
                            &mut fetched,
                            extractor,
                            &readers,
                            Some(&ahead),
                        );
                        (opened, fetched)
                    })
                    .await
            } else {
                let opened = decoding.finish_for_serve(
                    run,
                    &mut fetched,
                    hand_over.extractor,
                    &hand_over.untouched,
                    None,
                );
                (opened, fetched)
            }
        };
        // A document only a guess could read is never served: under a
        // forced tier it fails, and under `auto` its page escalates before
        // its handler runs (ADR 0119). A page holding no document is never
        // decoded.
        let escalated = opened.check_escalation(choice)?;
        let certificate_exception = fetched.certificate_exception.as_ref().map(mark);
        Ok(self.served.open_served_page(
            (tier, choice, hand_over),
            opened,
            (&fetched.url, fetched.status, fetched.headers, fetched.body),
            (
                escalated,
                certificate_exception,
                fetched.origin,
                fetched.observed_at,
                fetched.forwarded,
            ),
            (redirects, deferred_cache, body_guard),
        ))
    }

    /// Whether these fetch tiers serve from an in-memory [`Transport`]
    /// fixture (benchmarks and in-memory tests) rather than the live network
    /// and out-of-process Lightpanda.
    #[must_use]
    pub fn serves_in_memory(&self) -> bool {
        self.served.has_transport_override()
    }

    /// Registers an in-memory scripted [`BrowserPages`] adapter for tests and
    /// benchmarks using [`Self::serving`]: takes precedence over
    /// `goodfetch-page`'s real browser adapter when the engine is composed,
    /// and marks `light_browser` as backed by this in-memory browser rather
    /// than the transport-only document fallback.
    pub fn open_scripted_browser(&self, pages: Arc<dyn BrowserPages>) {
        self.served.set_scripted_browser(pages);
    }

    /// Whether `light_browser` opens through the browser-backed
    /// [`Self::open_light`] path (live Lightpanda or a scripted in-memory
    /// [`BrowserPages`] adapter registered via [`Self::open_scripted_browser`])
    /// rather than the transport-only in-memory document fixture path.
    #[must_use]
    pub fn light_uses_browser(&self) -> bool {
        !self.serves_in_memory() || self.served.has_scripted_browser()
    }

    /// Loads `request`'s URL on the `light_browser` tier from the in-memory
    /// [`Transport`] fixture (for B1's `light_browser` counts cell, issue
    /// 936/1653), serving the page through [`Self::open_served`]'s one-analysis
    /// path without starting Lightpanda or opening a socket.
    ///
    /// # Errors
    ///
    /// As [`Self::serve`]'s.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future opens no page.
    pub async fn light_in_memory(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        request: ServeRequest<'_>,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        self.serve(tier, run, request, requester, choice, hand_over)
            .await
    }

    /// Opens a `light_browser` CDP page for `request` through `goodfetch-cdp`
    /// and `goodfetch-page`'s driver and interception (`lightpanda serve`, one
    /// process per Session in production; directly over the in-memory scripted
    /// [`BrowserPages`] adapter registered via [`Self::open_scripted_browser`]
    /// when [`Self::serves_in_memory`] and [`Self::light_uses_browser`] are
    /// both true; issue 1653, #5167). When `before_navigate` is `Some`,
    /// registers the opened [`PageId`] in `light_pages` before invoking
    /// `before_navigate` after settings-named `before_navigation` Hooks and
    /// before navigation (ADR 0104), cleaning up the early entry on error or
    /// cancellation.
    ///
    /// # Errors
    ///
    /// The Browser cache's Error codes, `navigation_failed`,
    /// `certificate_invalid`, `certificate_changed`, a client-certificate
    /// error when the bridge refuses upstream TLS (issue 1657),
    /// `goodfetch-page`'s navigation errors, or the error returned by
    /// `before_navigate`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future releases the page slot and opens no guarded light
    /// page.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors FetchTiers::light + browser_opening inputs for one cohesive entry point"
    )]
    pub async fn open_light(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
        (home, pinned_by): (&Home, &PinnedBy),
        before_navigate: Option<BeforeNavigate<'_>>,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let unsent = crate::light_browser::unsent(request).or_else(|| {
            hand_over
                .has_secret_headers()
                .then_some(crate::light_browser::HEADERS_CALL)
        });
        if let Some(call) = unsent {
            let error = match &choice.forced {
                Some(forced) => unsendable(choice.tier.clone(), forced, call),
                None => match unserved(choice, call, false) {
                    Unserved::Escalated(error) | Unserved::Refused(error) => error,
                },
            };
            return Err(error);
        }
        let (light_pooled, live) = self
            .prepare_light_session(tier, run, pooled, (home, pinned_by))
            .await?;
        let early_guard = served::EarlyLightPageGuard::new(&self.served, hand_over);
        let wrapped_cb = before_navigate.map(|cb| {
            let guard = &early_guard;
            move |page_id: PageId| {
                self.served.register_light_page(
                    &page_id,
                    choice,
                    tier.without_backend(),
                    hand_over,
                    None,
                );
                guard.track(page_id.clone());
                let fut: goodfetch_page::page_value::Opening<'_, Result<(), CallError>> =
                    cb(page_id);
                fut
            }
        });
        let wrapped_ref: Option<BeforeNavigate<'_>> =
            wrapped_cb.as_ref().map(|cb| cb as BeforeNavigate<'_>);
        let opened = self
            .browser_opening(
                hand_over,
                &light_pooled,
                request,
                context,
                false,
                false,
                wrapped_ref,
            )
            .await;
        match opened {
            Ok((page_id, navigated)) => {
                if let Some(early_id) = early_guard.disarm()
                    && early_id != page_id
                {
                    self.served.unregister_light_page_on_drop(
                        BorrowedAttemptKey::from_hand_over(hand_over),
                        &early_id,
                    );
                }
                self.served.finish_light_page(
                    &page_id,
                    choice,
                    tier.without_backend(),
                    hand_over,
                    live,
                );
                Ok((page_id, navigated))
            }
            Err(error) => {
                drop(early_guard);
                if let Some(live) = live
                    && let Some(tls_failure) = live.session.tls_failure()
                {
                    return Err(tls_failure.error(&request.url));
                }
                Err(error)
            }
        }
    }

    async fn prepare_light_session(
        &self,
        tier: &HttpTier,
        run: &BrowserRun,
        pooled: &PooledSession,
        (home, pinned_by): (&Home, &PinnedBy),
    ) -> Result<(PooledSession, Option<served::LiveLightSession>), CallError> {
        let (local_cdp, live) = if self.serves_in_memory() && self.served.has_scripted_browser() {
            (None, None)
        } else {
            let session = self
                .served
                .open_light_session(
                    &run.identity,
                    &pooled.id,
                    home,
                    pinned_by,
                    tier.bridge_upstream(),
                )
                .await?;
            let permit = session.acquire_page().await;
            // Clear any TLS failure left over from a prior failed navigation on
            // this Session before starting a new navigation.
            let _ = session.tls_failure();
            let ws_url = session.ws_url().to_owned();
            (
                Some(ws_url),
                Some(served::LiveLightSession {
                    session,
                    _permit: permit,
                }),
            )
        };
        let light_pooled = PooledSession {
            id: light_session_id(&pooled.id),
            source: Some(None),
            source_origin: None,
            address_ordinal: pooled.address_ordinal,
            proxy_kind: pooled.proxy_kind,
            place: pooled.place.clone(),
            local_cdp,
        };
        Ok((light_pooled, live))
    }

    /// The first call that escalated the live `light_browser` page `page_id`
    /// under `auto`, if any.
    pub fn light_escalated(&self, page_id: &PageId) -> Option<&'static str> {
        self.served.light_escalated(page_id)
    }

    /// The invalid-certificate exception the light-browser bridge recorded
    /// for `url`'s host on `page_id`, if any (issue 1657).
    pub fn light_exception(&self, page_id: &PageId, url: &str) -> Option<CertificateExceptionMark> {
        self.served.light_exception(page_id, url)
    }

    /// Closes the live `light_browser` page `page_id` in Lightpanda and
    /// releases its Session's single open-page slot.
    ///
    /// # Cancel safety
    ///
    /// `page_id` is removed from `light_pages` before the first `.await`, so
    /// dropping the future still releases the Session's single open-page slot
    /// and never leaks the `LightPage` entry, though Lightpanda's CDP target
    /// may stay open until the Session or Run ends.
    pub async fn close_light(&self, page_id: &PageId) {
        self.close_browser(page_id).await;
    }

    /// Synchronously detaches the live `light_browser` page `page_id` when its
    /// owning attempt is cancelled or dropped before [`Self::close_light`]
    /// runs, ensuring `light_pages` never leaks and Lightpanda's single
    /// open-page slot is always released (issue 1653).
    pub fn release_light(&self, page_id: &PageId) {
        self.served.release_light(page_id);
    }

    /// Whether a Run's resolved `settings` let its crawl take the
    /// `light_browser` tier: `fetch.light_browser` is on, and this platform
    /// has a pinned Lightpanda build (ADR 0020), or the tiers serve from an
    /// in-memory fixture.
    pub fn light_allowed(settings: &Resolved) -> bool {
        settings.get::<bool>(&FETCH_LIGHT_BROWSER) && crate::light_browser::pinned_here().is_some()
    }

    /// What the served page `page_id` holds of its crawl request's own
    /// document now, read as one value ([`PageFacts`]); `None` once the
    /// page closed, when [`FetchTiers::close`] answered its last.
    pub fn facts(&self, page_id: &PageId) -> Option<PageFacts> {
        self.served.facts(page_id)
    }

    /// Replaces the response body of `page_id` after an `after_response` Hook
    /// returned `{ body }` (ADR 0104): on a served HTTP / `browser_fetch` /
    /// `discovered_api` / in-memory `light_browser` page, re-decodes and
    /// replaces the document and response bytes in place and returns the
    /// updated [`PageFacts`]; on a live `browser` or `light_browser` page,
    /// stores the replaced response bytes for `response.body` and updates the
    /// main frame's document content unless the response is non-document.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before completion leaves a served page unchanged
    /// and may leave a live browser page partially updated until its attempt
    /// closes the page.
    pub async fn replace_body(
        &self,
        run: &Arc<BrowserRun>,
        page_id: &PageId,
        request_id: Option<&str>,
        body: Vec<u8>,
        encoding: goodfetch_engine::run_files::BodyEncodingHint<'_>,
    ) -> Option<PageFacts> {
        let body = bytes::Bytes::from(body);
        if let Some(page) = self.served.served_page(page_id) {
            return self.replace_served_body(run, page_id, &page, body).await;
        }
        if self
            .served
            .replace_browser_not_document_body(page_id, body.clone())
        {
            return None;
        }
        if self.served.is_light_page(page_id) {
            if let Some(request_id) = request_id {
                match run.files.store_body(body.clone(), encoding).await {
                    Ok(stored) => {
                        self.served
                            .keep_light_body(page_id, request_id.to_owned(), stored);
                    }
                    Err(error) => {
                        tracing::warn!(
                            page_id = %page_id.0,
                            %error,
                            "after_response hook body replacement failed to store light_browser body"
                        );
                    }
                }
            }
        } else if let Some(request_id) = request_id {
            self.served.replace_browser_body(
                page_id,
                request_id.to_owned(),
                body.clone(),
                encoding,
                Arc::clone(run),
            );
        }
        if let Some(browser) = self.served.browser() {
            let html = String::from_utf8_lossy(&body).into_owned();
            if let Err(error) = browser
                .read(
                    page_id,
                    "(html) => { document.open(); document.write(html); document.close(); return true; }",
                    serde_json::Value::String(html),
                    CosmeticSelectors::Omit,
                    "crawl_hook.handle",
                )
                .await
            {
                tracing::warn!(
                    page_id = %page_id.0,
                    code = error.code(),
                    message = error.message(),
                    "after_response hook body replacement failed to update browser document"
                );
            }
        }
        None
    }

    async fn replace_served_body(
        &self,
        run: &Arc<BrowserRun>,
        page_id: &PageId,
        page: &served::ServedPage,
        body: bytes::Bytes,
    ) -> Option<PageFacts> {
        let hand_over = page.hand_over();
        let (url, status, headers) = if let Some(response) = page.own_response() {
            let url = if response.url == page.document().url.as_str() {
                page.document().url.to_url()
            } else {
                Url::parse(&response.url).unwrap_or_else(|_| page.document().url.to_url())
            };
            let mut hdrs = crate::headers::Headers::new();
            for (name, value) in &response.headers {
                hdrs.push(name.clone(), value.clone());
            }
            (url, response.status, hdrs)
        } else {
            (
                page.document().url.to_url(),
                page.status(),
                crate::headers::Headers::new(),
            )
        };
        let mut fetched = crate::driver::Fetched {
            url,
            status,
            headers,
            body: body.clone(),
            unaccepted: None,
            certificate_exception: None,
            origin: None,
            observed_at: None,
            forwarded: false,
            text: None,
            pass: None,
        };
        let ahead = self.read_ahead(run, hand_over).await;
        let decoding = Decoding::of(
            &run.identity,
            &fetched,
            (hand_over.encoding, &hand_over.untouched, None),
        );
        let opened = if decoding.on_pool(&ahead) {
            let reading = Arc::clone(run);
            let extractor = hand_over.extractor;
            let readers = Arc::clone(&hand_over.untouched);
            run.identity
                .owner()
                .analysis(run.identity.metrics().counted_work(), move || {
                    decoding.finish_for_serve(
                        &reading,
                        &mut fetched,
                        extractor,
                        &readers,
                        Some(&ahead),
                    )
                })
                .await
        } else {
            decoding.finish_for_serve(
                run,
                &mut fetched,
                hand_over.extractor,
                &hand_over.untouched,
                None,
            )
        };
        self.served.replace_body(page_id, opened, body);
        self.served.facts(page_id)
    }

    /// What the served page `page_id` teaches the Frontier (ADRs 0005 and
    /// 0120): the redirect hops its chain followed, and its document's URL,
    /// page signature and `rel=canonical`, read on its Run's blocking
    /// owner; `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn lesson(&self, page_id: &PageId) -> Option<Lesson> {
        let page = self.served_page(page_id)?;
        Some(Lesson {
            redirects: Arc::clone(page.redirects()),
            signed: self.signed(page_id, &page).await,
        })
    }

    /// The URL, the page signature and the `rel=canonical` of `page`, the
    /// served page `page_id`, read on its Run's blocking owner; `None` for
    /// a page holding no document.
    async fn signed(&self, page_id: &PageId, page: &ServedPage) -> Option<Signed> {
        if page.not_document().is_some() {
            return None;
        }
        let served = Arc::clone(page.document());
        let links = self.served.page_links(page_id);
        // The readers of its untouched page signed it as they read it.
        if let Some((signature, in_head)) = page.untouched().signed() {
            let canonical = in_head
                .cloned()
                .or_else(|| crate::canonical::in_headers(&links, served.url.as_url()));
            return Some(Signed {
                url: served.url.clone(),
                signature,
                canonical,
            });
        }
        let run = served.run.identity.clone();
        let work = run.metrics().counted_work().clone();
        let extractor = chosen_extractor(&run, served.extractor);
        let signed = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                let signature = goodfetch_extractor::page_signature(
                    &goodfetch_extractor::Document {
                        html: &served.html,
                        url: served.url.as_str(),
                        base_url: served.base_url.as_str(),
                        serialization: goodfetch_extractor::Serialization::Served,
                    },
                    extractor.extractor(),
                    &work,
                );
                let canonical = canonical(
                    &served.html,
                    &links,
                    served.base_url.as_url(),
                    served.url.as_url(),
                    &work,
                );
                Signed {
                    url: served.url.clone(),
                    signature,
                    canonical,
                }
            })
            .await;
        Some(signed)
    }

    /// The elements `locator` matches in its page's document: a served page's,
    /// read on its Run's blocking owner; a browser page's, read by the page
    /// itself in the guard's isolated world with what a person sees of each
    /// element (the Frontier's `trap_links`, ADR 0035); `None` when no tier
    /// serves that page, as a closed one.
    ///
    /// # Errors
    ///
    /// When the lease ended (`attempt_ended`), the page holds no document
    /// (`response_not_document`), the served page already escalated, the
    /// locator is invalid or frame-scoped, or the browser page's read failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        let Some((page, encoding)) = self.served.open_for_links(&locator.page_id) else {
            if let Some(content_type) = self.served.browser_not_document(&locator.page_id) {
                return Some(Err(LinksUnread::Page(calls::not_document(
                    &content_type,
                    operation,
                ))));
            }
            return self.browser_links(locator, operation, work).await;
        };
        self.served_links(page, encoding, locator, operation).await
    }

    async fn served_links(
        &self,
        page: Arc<served::ServedPage>,
        encoding: &'static encoding_rs::Encoding,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        if let Err(error) = calls::leased(page.hand_over(), operation) {
            return Some(Err(LinksUnread::Page(error)));
        }
        if let Some(content_type) = page.not_document() {
            return Some(Err(LinksUnread::Page(calls::not_document(
                content_type,
                operation,
            ))));
        }
        if let Some(call) = page.escalated() {
            drop(page);
            return Some(Err(LinksUnread::Page(self.served.unserved(
                &locator.page_id,
                call,
                false,
            ))));
        }
        if !locator.frames.is_empty() {
            if let Err(error) =
                goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
            {
                return Some(Err(LinksUnread::Page(error)));
            }
            return Some(Err(LinksUnread::Page(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "`{operation}` does not support frame locators; target elements in the page's main document",
                ),
            ))));
        }
        let served = Arc::clone(page.document());
        let untouched = Arc::clone(page.untouched());
        let test_id_attribute = page.test_id_attribute();
        drop(page);
        let is_plain_css = locator.by.is_none()
            && locator.steps.is_empty()
            && !goodfetch_page::locator::is_xpath(&locator.selector)
            && !locator::has_scope_pseudo(&locator.selector);
        if is_plain_css {
            if let Err(error) =
                goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
            {
                return Some(Err(LinksUnread::Page(error)));
            }
            // The readers of its untouched page read the links the Run asked
            // for as they read it.
            if let Some(read) = untouched.links(&locator.selector) {
                return Some(
                    read.map(|elements| ServedLinks {
                        url: served.url.as_str().to_owned(),
                        base_url: served.base_url.as_str().to_owned(),
                        parsed_base_url: Some(served.base_url.clone()),
                        encoding,
                        elements,
                    })
                    .map_err(LinksUnread::Selector),
                );
            }
        }
        // Any other selector, XPath, `getBy*`, or composed chain reads the
        // page's kept tree while a handler reads it, else a parse of its
        // document (ADRs 0085, 0093, 0138, 0140).
        let work = served.run.identity.metrics().counted_work().clone();
        let query = match locator::CompiledQuery::compile(
            goodfetch_page::locator::LocatorRef::of(locator),
            &work,
        ) {
            Ok(query) => query,
            Err(error) => return Some(Err(LinksUnread::Page(error))),
        };
        let elements = calls::on_tree(&served, move |tree| {
            let nodes = query
                .resolve(
                    tree,
                    &test_id_attribute,
                    locator::VisibilityMode::Markup,
                    &work,
                )
                .unwrap_or_default();
            let controls = work.literal_selector(
                goodfetch_counted_work::Row::PageSelectorCompilations,
                document::CONTROLS,
            );
            document::matched_nodes(tree, &nodes, &controls)
        })
        .await?;
        Some(Ok(ServedLinks {
            url: served.url.as_str().to_owned(),
            base_url: served.base_url.as_str().to_owned(),
            parsed_base_url: Some(served.base_url.clone()),
            encoding,
            elements,
        }))
    }

    /// The base URL of the page `page_id`'s document, against which a
    /// handler's relative `enqueue` resolves (ADR 0120): a served page's,
    /// held as its document was read; a browser page's, read by the page
    /// itself from the document it shows now, as [`FetchTiers::links`]
    /// reads it. `None` when no tier serves that page, as a closed one.
    ///
    /// # Errors
    ///
    /// When the browser page's read failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn base_url(
        &self,
        page_id: &PageId,
        work: &CountedWork,
    ) -> Option<Result<ParsedUrl, CallError>> {
        if let Some(page) = self.served_page(page_id) {
            return Some(Ok(page.document().base_url.clone()));
        }
        // A selector that matches nothing reads the document's base URL
        // alone.
        let read = self
            .browser_links(
                &goodfetch_protocol::page::Locator::new(page_id.clone(), ":not(*)"),
                CRAWL_REQUEST_LINKS.name,
                work,
            )
            .await?;
        Some(
            read.map_err(|unread| match unread {
                LinksUnread::Page(error) => error,
                LinksUnread::Selector(invalid) => CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("the engine's own selector of no element did not parse: {invalid}"),
                ),
            })
            .and_then(|read| {
                if let Some(parsed) = read.parsed_base_url {
                    return Ok(parsed);
                }
                ParsedUrl::parse_counted(work, &read.base_url).map_err(|_| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!(
                            "The page's base URL `{}` is no absolute URL.",
                            read.base_url
                        ),
                    )
                })
            }),
        )
    }

    /// What each of `fields` finds in the page `page_id`'s document, in
    /// the order of their names: a served page's, read on its Run's
    /// blocking owner, by CSS selectors and `XPath` 1.0 expressions alike,
    /// as a browser reads them; a browser page's, read by the page itself
    /// in one engine read (ADRs 0123 and 0147). `None` when no tier serves
    /// that page, as a closed one.
    ///
    /// # Errors
    ///
    /// `invalid_params` for a CSS selector or an `XPath` expression the
    /// engine does not read, and those of the browser page's read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let Some((served, untouched, observed_at)) = self.served.open_for_fields(page_id) else {
            return self.browser_field_elements(page_id, fields).await;
        };
        let invalid =
            |sentence: String| CallError::protocol(ProtocolFailure::InvalidParams, sentence);
        // The readers of its untouched page read the value fields the Run
        // asked for as they read it.
        if let Some(locators) = document::value_locators(fields)
            && let Some(read) = untouched.fields(&locators)
        {
            return Some(
                read.map(|elements| FieldsFound {
                    base_url: served.base_url.as_str().to_owned(),
                    found: elements.into_iter().map(Found::One).collect(),
                    observed_at,
                })
                .map_err(|refused| invalid(refused.to_string())),
            );
        }
        let fields = fields.clone();
        let work = served.run.identity.metrics().counted_work().clone();
        let base_url = served.base_url.as_str().to_owned();
        let read = calls::on_tree(&served, move |tree| {
            document::found(tree, &fields, &work).map(|found| FieldsFound {
                base_url,
                found,
                observed_at,
            })
        })
        .await?;
        Some(read.map_err(invalid))
    }

    /// What each of `fields` finds in the browser page `page_id`'s
    /// document, as [`FetchTiers::field_elements`] reads them; `None` for a
    /// page no browser holds.
    async fn browser_field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let pages = self.served.browser()?;
        let answer = match pages
            .read(
                page_id,
                goodfetch_page::fields::READ,
                goodfetch_page::fields::argument(fields),
                CosmeticSelectors::Omit,
                CRAWL_START.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(error)),
        };
        let observed_at = pages.observed_at(page_id).await;
        Some(
            goodfetch_page::fields::answered(&answer, fields, CRAWL_START.name).map(|answered| {
                FieldsFound {
                    base_url: answered.base_url,
                    found: answered.found,
                    observed_at,
                }
            }),
        )
    }

    /// The elements `locator` matches in its browser page's document, as
    /// [`FetchTiers::links`] reads them; `None` for a page no browser holds.
    async fn browser_links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        static READ_SCRIPT: LazyLock<String> = LazyLock::new(|| {
            goodfetch_page::locator::wrap_call_function(goodfetch_frontier::trap_links::READ)
        });
        let pages = self.served.browser()?;
        if let Err(error) =
            goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
        {
            return Some(Err(LinksUnread::Page(error)));
        }
        if !locator.frames.is_empty() {
            return Some(Err(LinksUnread::Page(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "`{operation}` does not support frame locators; target elements in the page's main document",
                ),
            ))));
        }
        // Checked through the engine's cache for plain CSS selectors, so a Run's
        // pages compile the selector once between them (#1884's C2-3). `getBy*`
        // constructors and XPath expressions resolve directly in `resolve.js`.
        if locator.by.is_none()
            && !goodfetch_page::locator::is_xpath(&locator.selector)
            && let Err(invalid) = document::matcher(&locator.selector, work)
        {
            return Some(Err(LinksUnread::Selector(invalid)));
        }
        let answer = match pages
            .read(
                &locator.page_id,
                &READ_SCRIPT,
                goodfetch_frontier::trap_links::read_params(
                    &locator.selector,
                    locator.by.as_ref(),
                    &locator.steps,
                    None,
                ),
                CosmeticSelectors::Include,
                CRAWL_REQUEST_LINKS.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(LinksUnread::Page(error))),
        };
        if let Some(invalid) = answer.get("invalid") {
            let selector = invalid.get("selector").and_then(serde_json::Value::as_str);
            let message = invalid
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("invalid locator");
            return Some(Err(LinksUnread::Page(goodfetch_page::locator::unparsed(
                selector, message,
            ))));
        }
        let Some((url, base_url, encoding, elements)) = document::browser_matched(&answer) else {
            return Some(Err(LinksUnread::Page(CallError::protocol(
                ProtocolFailure::InternalError,
                "the browser page's read of its links answered no list of elements",
            ))));
        };
        Some(Ok(ServedLinks {
            url,
            base_url,
            parsed_base_url: None,
            encoding: Encoding::for_label(encoding.as_bytes()).unwrap_or(encoding_rs::UTF_8),
            elements,
        }))
    }

    /// Judges the served page `page_id`'s document against `check`, its
    /// Label's Page check, before its handler is given it (ADRs 0006 and
    /// 0093), read on its Run's blocking owner: a page failing its expected
    /// page, or one its markup cannot judge, escalates under `auto` and
    /// fails under a forced tier, with `page_check_failed` or, unjudged,
    /// `browser_required`; a login page fails with `logged_out` on every
    /// tier. A page holding no document has no markup to judge: it passes.
    /// `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn judge(&self, page_id: &PageId, check: &PageCheck) -> Option<Judged> {
        let page = self.served_page(page_id)?;
        if page.not_document().is_some() {
            return Some(Judged::Passed);
        }
        let document = Arc::clone(page.document());
        let status = page.status();
        let choice = page.choice();
        let run = Arc::clone(&document.run);
        let url = document.url.clone();
        let headers = page
            .own_response()
            .map(|response| response.headers.clone())
            .unwrap_or_default();
        // The readers of its untouched page judged it as they read it.
        let (verdict, noindex) = if let Some((verdict, robots)) = page.untouched().judged(check) {
            let noindex = verdict == Verdict::NotExpected
                && goodfetch_page::noindex::marked(&headers, robots);
            (verdict, noindex)
        } else {
            let check = check.clone();
            let identity = &run.identity;
            let work = identity.metrics().counted_work().clone();
            identity
                .owner()
                .analysis(identity.metrics().counted_work(), move || {
                    expected_page::judge(
                        &check,
                        document.url.as_str(),
                        &document.html,
                        &headers,
                        &work,
                    )
                })
                .await
        };
        if !matches!(verdict, Verdict::Expected) {
            page.pending_cache().keep_out();
        }
        Some(match verdict {
            Verdict::Expected => Judged::Passed,
            Verdict::LoginPage => Judged::Failed(expected_page::logged_out(url.as_str(), status)),
            Verdict::NotExpected | Verdict::Unjudged if choice.forced.is_none() => {
                Judged::Escalated
            }
            Verdict::NotExpected => {
                Judged::Failed(expected_page::failed(url.as_str(), status, noindex))
            }
            Verdict::Unjudged => match unserved(choice, PAGE_CHECK_CALL, false) {
                Unserved::Escalated(_) => Judged::Escalated,
                Unserved::Refused(error) => Judged::Failed(error),
            },
        })
    }

    /// Whether the served page `page_id` is an HTML document on a non-login
    /// path containing an `<input type="password">` without
    /// `autocomplete="new-password"` (ADR 0006, #2393). Invoked only when a
    /// resumed pool Session's first page (`revalidate: true`) has no declared
    /// `session.page_check`.
    pub async fn has_login_password_input(&self, page_id: &PageId) -> bool {
        let Some(page) = self.served_page(page_id) else {
            return false;
        };
        if page.not_document().is_some() {
            return false;
        }
        let document = Arc::clone(page.document());
        let run = Arc::clone(&document.run);
        let identity = &run.identity;
        let work = identity.metrics().counted_work().clone();
        identity
            .owner()
            .analysis(identity.metrics().counted_work(), move || {
                expected_page::has_login_password_input(
                    document.url.as_str(),
                    &document.html,
                    &work,
                )
            })
            .await
    }

    /// The Block cause of the served page `page_id`'s document, as the
    /// Product's Block classification tells it (ADR 0035), with the
    /// `blocked` its crawl request ends with when nothing moves it: the
    /// rules a browser page's navigation is judged by, so a crawl's HTTP
    /// tiers meet the blocks its browser does (spec #600). `None` for a
    /// document no rule classifies, a page holding no document, one closed,
    /// or before the engine's pages were handed over.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn block(&self, page_id: &PageId) -> Option<(Block, CallError)> {
        let page = self.served_page(page_id)?;
        if page.not_document().is_some() {
            return None;
        }
        let response = page.own_response()?;
        let found = match page.classified() {
            Classified::Read(classified) => classified.as_ref().map(|block| {
                let received = page.document().run.identity.clock().wall();
                (block.clone(), blocked(block.clone(), response, received))
            }),
            Classified::NotRead => {
                let run = Arc::clone(&page.document().run);
                if classifies_blocks(&run.identity) && self.served.browser().is_some() {
                    self.served
                        .classified(&run.identity, response.clone(), Arc::clone(page.document()))
                        .await
                } else {
                    None
                }
            }
        };
        if found.is_some() {
            page.pending_cache().keep_out();
        }
        found
    }

    /// Commits any deferred Response cache entries of the served page
    /// `page_id` once Block classification and Page check passed; discards
    /// them if either check marked the page kept out (ADRs 0006 and 0046,
    /// issue 795).
    pub async fn commit_cached(&self, page_id: &PageId) {
        let Some(page) = self.served_page(page_id) else {
            return;
        };
        page.pending_cache().commit().await;
    }

    /// The formats `request` names of the page `page_id`, served or a
    /// browser's, as `page.formats` answers them: what a code-free crawl
    /// reads of each page (ADR 0103). `None` before the engine's pages were
    /// handed over.
    ///
    /// # Errors
    ///
    /// Those of `page.formats`, such as `closed` for a page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn formats(
        &self,
        page_id: &PageId,
        request: FormatsRequest,
    ) -> Option<Result<PageFormats, CallError>> {
        if let Some(doc) = self.served.selected_doc(page_id) {
            return Some(doc.formats(request).await);
        }
        let pages = Arc::clone(self.served.browser()?);
        Some(pages.formats(page_id, request).await)
    }

    /// Returns the crawl request's own raw response bytes, forced encoding
    /// (if any), and [`CountedWork`] for `page_id` while the page is open,
    /// used by crawl feed Dataset staging (`#4857`).
    #[must_use]
    pub fn own_response_bytes(
        &self,
        page_id: &PageId,
    ) -> Option<(Bytes, Option<&'static Encoding>, CountedWork)> {
        self.served.own_response_bytes(page_id)
    }

    /// Closes the served page `page_id`: later calls on it answer
    /// `closed`. Answers what it held as it closed, the call that
    /// escalated it while its handler ran included; `None` for a page
    /// already closed.
    pub fn close(&self, page_id: &PageId) -> Option<PageFacts> {
        self.served.close(page_id)
    }

    /// Has the served page `page_id`, on `discovered_api`, replay the
    /// calls of `plan`, its Label's, for the documents its navigations
    /// reach (ADRs 0020 and 0110).
    pub fn replay_on(&self, page_id: &PageId, plan: Plan) {
        self.served.replay_on(page_id, plan);
    }

    /// Whether the browser context of `pooled` in `run_id` has already
    /// opened (spec #600; ADR 0102).
    pub async fn browser_session_open(&self, run_id: &RunId, pooled: &PooledSession) -> bool {
        match self.served.browser() {
            Some(pages) => pages.is_session_open(run_id, pooled).await,
            None => true,
        }
    }

    /// Opens the browser context of `pooled` for `hand_over`'s Run before
    /// opening a page, binding the Session's opening to `hand_over`'s attempt
    /// so the Session takes its own Label's settings, reporting waiting reason
    /// `session` while a new or replacement Session opens (spec #600; ADRs 0093
    /// and 0102).
    ///
    /// # Errors
    ///
    /// Those of `run.new_session`.
    pub async fn open_browser_session(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let run_id = hand_over.run().identity.id();
        let attempt = hand_over.attempt();
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let _opening = OwnOpening::enter(&self.served, lookup, Arc::clone(hand_over));
        match self.served.browser() {
            Some(pages) => {
                pages
                    .open_session(run_id, pooled, Some(&attempt), context)
                    .await
            }
            None => Ok(()),
        }
    }

    /// Opens Collie's page on the browser tier for a handler of the live
    /// Run `run_id`, in the Session of the crawl's Session pool that
    /// serves the handler, `pooled`, its own browser context, for the call
    /// `context`, whose
    /// Connection's Client then reaches it, and navigates it to
    /// `request`'s URL through its navigation gate, its document fetched
    /// with `request`'s method and body: the attempt hands its Run's pages over
    /// first, as `hand_over`, and the page takes that hand-over's value,
    /// reader and observer, however many of the Run's attempts handed its
    /// pages over since. Answers its ID and the navigation's answer.
    ///
    /// # Errors
    ///
    /// Those of `run.new_page` and `page.goto`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future once the page opened closes it, its navigation
    /// with it.
    pub async fn browser(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(hand_over, pooled, request, context, false, false, None)
            .await
    }

    /// As [`FetchTiers::browser`], invoking `before_navigate` with the newly
    /// opened page ID after settings-named `before_navigation` Hooks and before
    /// the browser navigates (ADR 0104).
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::browser`], or the error returned by `before_navigate`.
    pub async fn browser_with_before_navigation(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        filter_lists_off: bool,
        before_navigate: Option<BeforeNavigate<'_>>,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(
            hand_over,
            pooled,
            request,
            context,
            false,
            filter_lists_off,
            before_navigate,
        )
        .await
    }

    /// As [`FetchTiers::browser`], disabling Filter-list blocking for the
    /// opened page's lifetime (ADR 0047; issue 1637). The never-block list
    /// and `browser.block_resources` stay.
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::browser`].
    ///
    /// # Cancel safety
    ///
    /// As [`FetchTiers::browser`].
    pub async fn browser_without_blocking(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(hand_over, pooled, request, context, false, true, None)
            .await
    }

    /// Clicks every element matching `locator` on its page in document order
    /// through the guard to discover script-only links (issue 1087): on a
    /// non-browser tier it escalates under `fetch.tier: auto` and fails with
    /// `browser_required` under a forced tier.
    ///
    /// # Errors
    ///
    /// `attempt_ended` (escalated) or `browser_required` on a non-browser tier,
    /// `invalid_params` for an invalid CSS selector, `closed` when the page is
    /// closed, or the browser's error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once a click has been dispatched: dropping the future
    /// disarms discovery interception via RAII drop guard, though already-sent
    /// click inputs on the page remain applied.
    pub async fn discover_links_by_clicking(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        context: &CallContext,
    ) -> Result<DiscoveredByClicking, CallError> {
        const OPERATION: &str =
            goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS
                .name;
        if let Some(page) = self.served.served_page(&locator.page_id) {
            calls::leased(page.hand_over(), OPERATION)?;
            if let Some(content_type) = page.not_document() {
                return Err(calls::not_document(content_type, OPERATION));
            }
            if let Some(call) = page.escalated() {
                drop(page);
                return Err(self.served.unserved(&locator.page_id, call, false));
            }
            drop(page);
            if !locator.frames.is_empty() {
                goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(
                    locator,
                ))?;
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "`{OPERATION}` does not support frame locators; target elements in the page's main document",
                    ),
                ));
            }
            return Err(self.served.unserved(&locator.page_id, OPERATION, false));
        }
        if let Some(content_type) = self.served.browser_not_document(&locator.page_id) {
            return Err(calls::not_document(&content_type, OPERATION));
        }
        if !locator.frames.is_empty() {
            goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))?;
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "`{OPERATION}` does not support frame locators; target elements in the page's main document",
                ),
            ));
        }
        if self.served.is_light_page(&locator.page_id) {
            return Err(self.served.unserved_light(&locator.page_id, OPERATION));
        }
        let Some(pages) = self.served.browser() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        pages.discover_links_by_clicking(locator, context).await
    }

    /// As [`FetchTiers::browser`], bypassing the Session's HTTP cache for the
    /// navigation so a tier race's navigation does not wait in Chrome's HTTP
    /// cache lock behind its in-flight browser-fetch (ADR 0040; issue 1630).
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::browser`].
    ///
    /// # Cancel safety
    ///
    /// As [`FetchTiers::browser`]: dropping the future cancels the navigation
    /// and closes any newly opened page.
    pub async fn browser_raced(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
        filter_lists_off: bool,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(
            hand_over,
            pooled,
            request,
            context,
            true,
            filter_lists_off,
            None,
        )
        .await
    }

    /// Filter-list blocking counts and extraction removal fields recorded on
    /// the browser page `page_id` so far (ADRs 0047 and 0052; issue 1637).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops reading and changes no page state.
    pub async fn browser_sample_facts(&self, page_id: &PageId) -> BrowserSampleFacts {
        let Some(pages) = self.served.browser() else {
            return BrowserSampleFacts::default();
        };
        pages.sample_facts(page_id).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal browser-page opening path uniting normal, raced, light, and before_navigation Hook openings"
    )]
    async fn browser_opening(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
        bypass_cache: bool,
        filter_lists_off: bool,
        before_navigate: Option<BeforeNavigate<'_>>,
    ) -> Result<(PageId, Navigated), CallError> {
        let Some(pages) = self.served.browser() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        let hand_over = if hand_over.kept_responses().is_none() && hand_over.kept_config.is_some() {
            Arc::new(hand_over.with_fresh_kept_responses())
        } else {
            Arc::clone(hand_over)
        };
        hand_over.start_browser_chain(
            &request.url,
            &request.method,
            request
                .body
                .as_ref()
                .map(|body| Bytes::copy_from_slice(body.bytes())),
        );
        let run_id = hand_over.run().identity.id();
        let attempt = hand_over.attempt();
        let lookup = BorrowedAttemptKey::from_hand_over(&hand_over);
        let _opening = OwnOpening::enter(&self.served, lookup, Arc::clone(&hand_over));
        let own = OwnFetch {
            url: &request.url,
            method: request.method.as_str(),
            headers: (!request.headers.is_empty()).then_some(&request.headers),
            body: request.body.as_ref().map(HttpBody::bytes),
            bypass_cache,
            filter_lists_off,
            page_reuse: page_reuse_enabled(&hand_over.run().identity),
            attempt: Some(&attempt),
        };
        let mut opened = if before_navigate.is_some() {
            pages
                .open_with_before_navigation(run_id, pooled, own, before_navigate, context)
                .await?
        } else {
            pages.open(run_id, pooled, own, context).await?
        };
        let chain = hand_over.browser_redirects();
        if let Some(response) = &mut opened.1.response {
            if !chain.is_empty() {
                response.redirect_chain = chain
                    .iter()
                    .map(|hop| ResponseRedirect {
                        url: hop.from.to_string(),
                        status: hop.status,
                        refresh: hop.refresh,
                    })
                    .collect();
            } else if !response.redirect_chain.is_empty() {
                hand_over.record_observed_browser_chain(&response.redirect_chain, &response.url);
            }
        }
        if let Some(kept) = hand_over.kept_responses() {
            kept.bind_page(&opened.0);
            if let Some(response) = &opened.1.response {
                kept.exclude_own_document(&response.request_id);
            }
        }
        self.served
            .record_own_browser_page(lookup, &opened.0, &hand_over);
        Ok(opened)
    }

    /// The invalid-certificate exception the browser page `page_id`
    /// reached the host of `url`, its document's, through, as its Records'
    /// Provenance marks it (ADR 0042): the one its Session's egress relay
    /// terminated that host's connections under; none without one.
    pub async fn browser_exception(
        &self,
        page_id: &PageId,
        url: &str,
    ) -> Option<CertificateExceptionMark> {
        let pages = self.served.browser()?;
        let url = Url::parse(url).ok()?;
        let host = url.host_str()?;
        pages
            .certificate_exception(page_id, host)
            .await
            .as_ref()
            .map(mark)
    }

    /// Whether an HTTP or HTTPS forward proxy forwarded the document
    /// `response` of the browser page `page_id` itself (ADR 0053): false
    /// when it came from a service worker, went around the proxy via
    /// `proxy.bypass`, went over HTTPS/SOCKS, or had no proxy.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: reads recorded route state without modifying it; dropping
    /// the future discards only the answer.
    pub async fn browser_forwarded(&self, page_id: &PageId, response: &PageResponse) -> bool {
        if response.from_service_worker {
            return false;
        }
        let Some(pages) = self.served.browser() else {
            return false;
        };
        pages.forwarded(page_id, &response.url).await
    }

    /// Retires the browser context of the Session `pooled` of the Run
    /// `run_id`'s Session pool, once the pool retired that Session and no
    /// attempt holds it: its pages close, and the pool's replacement opens
    /// a new one. One that never opened a browser page changes nothing.
    ///
    /// # Errors
    ///
    /// `internal`, for a Session its table does not let the pool retire.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the browser context open, until its
    /// Run ends.
    pub async fn retire_browser(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let light_id = light_session_id(pooled);
        let result = match self.served.browser() {
            Some(pages) => {
                let first = pages.retire(run_id, pooled, context).await;
                let _ = pages.retire(run_id, &light_id, context).await;
                first
            }
            None => Ok(()),
        };
        self.served.retire_light(run_id, pooled);
        result
    }

    /// The type of the browser page `page_id`'s crawl request's own
    /// document, when its Label's `crawl.content_types` does not take it:
    /// its navigation stopped at the interception, before anything read
    /// its body, and its request ends `skipped` (ADR 0119).
    pub fn browser_refused(&self, page_id: &PageId) -> Option<String> {
        self.served.browser_refused(page_id)
    }

    /// The encoding the browser page `page_id`'s crawl request's own
    /// document was read in, as `encoding`, its `document.characterSet`,
    /// names it, and where ADR 0119's order found it; no source where only
    /// the browser's guess read it.
    pub fn browser_encoding(
        &self,
        page_id: &PageId,
        encoding: Option<&str>,
    ) -> Option<EncodingProvenance> {
        self.served.browser_encoding(page_id, encoding)
    }

    /// The URL of the last main-frame document the browser page `page_id`
    /// reached, which a script's redirect moves past its navigation's
    /// answer (ADR 0118); `None` before it reached one.
    pub fn browser_ended_at(&self, page_id: &PageId) -> Option<String> {
        self.served.browser_ended_at(page_id)
    }

    /// Computes the Page signature of an open browser page `page_id` for a
    /// Continuous crawl revisit (ADR 0139): reads the rendered document HTML
    /// via [`BrowserPages::read`], enforces `network.max_body_size` under
    /// `crawl.analysis.budget_scope: all_bodies` (spec #2194; #3250), and
    /// hashes it on `run`'s analysis pool. Returns `Ok(None)` if the page is
    /// closed or cannot be read.
    ///
    /// # Errors
    ///
    /// `response_limit_exceeded` naming `network.max_body_size` when under
    /// `all_bodies` and the rendered HTML exceeds `network.max_body_size`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the read or discards the computed signature
    /// without mutating page or tier state.
    pub async fn browser_signature(
        &self,
        run: &RunIdentity,
        page_id: &PageId,
        url: &str,
        extractor: Option<goodfetch_extractor::BuiltIn>,
    ) -> Result<Option<[u8; 32]>, CallError> {
        let Some(pages) = self.served.browser() else {
            return Ok(None);
        };
        let Ok(Some(value)) = pages
            .read(
                page_id,
                "() => ({ html: document.documentElement ? document.documentElement.outerHTML : '', base: document.baseURI || location.href })",
                serde_json::json!({}),
                CosmeticSelectors::Omit,
                "revisit.signature",
            )
            .await
        else {
            return Ok(None);
        };
        let Some(html) = value.get("html").and_then(serde_json::Value::as_str) else {
            return Ok(None);
        };
        let html = html.to_owned();
        let bytes = u64::try_from(html.len()).unwrap_or(u64::MAX);
        goodfetch_engine::response_limits::Limits::judge_rendered_document(
            run.settings()
                .map(goodfetch_engine::settings::RunSettings::resolved),
            url,
            bytes,
        )
        .map_err(|exceeded| exceeded.error())?;
        let base_url = value
            .get("base")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(url)
            .to_owned();
        let url = url.to_owned();
        let work = run.metrics().counted_work().clone();
        let extractor = chosen_extractor(run, extractor);
        let signature = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                goodfetch_extractor::page_signature(
                    &goodfetch_extractor::Document {
                        html: &html,
                        url: &url,
                        base_url: &base_url,
                        serialization: goodfetch_extractor::Serialization::Served,
                    },
                    extractor.extractor(),
                    &work,
                )
            })
            .await;
        Ok(Some(signature))
    }

    /// Closes the browser page `page_id` [`FetchTiers::browser`] opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page open, until its Run ends.
    pub async fn close_browser(&self, page_id: &PageId) {
        let held_light = self.served.take_browser_or_light(page_id);
        if let Some(pages) = self.served.browser() {
            pages.close(page_id).await;
        }
        drop(held_light);
    }

    /// Releases the browser page `page_id` back to its Session as a Spare page
    /// when `crawl.browser.page_reuse` is on and `healthy` is true, otherwise
    /// closes it (ADR 0143; #2182). Lightpanda pages always close.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page open, until its Run ends.
    pub async fn release_browser(&self, run: &RunIdentity, page_id: &PageId, healthy: bool) {
        let held_light = self.served.take_browser_or_light(page_id);
        if let Some(pages) = self.served.browser() {
            if held_light.is_some() {
                pages.close(page_id).await;
            } else {
                pages.release(page_id, release_options(run, healthy)).await;
            }
        }
        drop(held_light);
    }

    /// The [`KeptResponses`] collector attached to the open browser or
    /// `light_browser` page `page_id`, if any (ADR 0110).
    pub fn browser_kept_responses(
        &self,
        page_id: &PageId,
    ) -> Option<crate::kept_responses::KeptResponses> {
        self.served.browser_kept_responses(page_id)
    }

    /// Marks the served document-tier page `page_id` as escalated (under
    /// `auto`) or returns `browser_required` (under a forced tier) for `call`.
    pub fn unserved_call(&self, page_id: &PageId, call: &'static str) -> CallError {
        self.served.unserved(page_id, call, false)
    }

    /// As [`Self::unserved_call`], for a wait no replayed call answered.
    pub fn unserved_wait(&self, page_id: &PageId, call: &'static str) -> CallError {
        self.served.unserved(page_id, call, true)
    }

    /// Answers `crawl_request.kept_response` on the `discovered_api` page
    /// `page_id` from its replayed calls (ADRs 0093 and 0110).
    ///
    /// # Errors
    ///
    /// `egress_refused` when a replayed call violates the Run's egress policy,
    /// `response_limit_exceeded` when a replayed JSON body nests past
    /// `network.max_json_depth`, `attempt_ended` (`escalated`) under `auto` or
    /// `browser_required` under a forced tier when no replayed call matches
    /// `pattern`, or `closed` once the page closes.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops waiting; any call already
    /// replayed remains kept in the page's collector for later reads, and any
    /// in-flight call is retried on the next read without skipping the rest of
    /// its series.
    pub async fn replayed_kept_response(
        &self,
        page_id: &PageId,
        pattern: &goodfetch_page::url_pattern::UrlPattern,
    ) -> Result<PageResponse, CallError> {
        calls::replayed::kept_response(&self.served, page_id, pattern).await
    }

    /// Answers `crawl_request.kept_responses` on the `discovered_api` page
    /// `page_id` from its replayed calls (ADRs 0093 and 0110).
    ///
    /// # Errors
    ///
    /// `egress_refused`, `response_limit_exceeded`, `attempt_ended`
    /// (`escalated`) under `auto` or `browser_required` under a forced tier
    /// when replay breaks or keeps no matching call, or `closed` once the page
    /// closes.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops stepping the replay cursor;
    /// calls already replayed remain kept in the page's collector, and any
    /// in-flight call is retried on the next read without skipping the rest of
    /// its series.
    pub async fn replayed_kept_responses(
        &self,
        page_id: &PageId,
        filter: Option<&goodfetch_page::url_pattern::UrlPattern>,
    ) -> Result<Vec<PageResponse>, CallError> {
        calls::replayed::kept_responses(&self.served, page_id, filter).await
    }

    /// The served page `page_id`, while it is open.
    fn served_page(&self, page_id: &PageId) -> Option<Arc<ServedPage>> {
        self.served.served_page(page_id)
    }
}

// The Run a raw call names by a page a document tier serves, whose trace
// records it (ADR 0099); a browser page's is Collie's Sessions'.
impl RunOfCall for FetchTiers {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        let run = self
            .served_page(&PageId(page_id.to_owned()))
            .map(|page| page.hand_over().run().identity.id().clone());
        Box::pin(std::future::ready(run))
    }

    fn session_run(&self, _session_id: &str) -> Option<RunId> {
        None
    }
}

impl HandlerPages for FetchTiers {
    /// The value of the attempt named by `opening`: exact
    /// `(crawl_request_id, lease_epoch)` match when live, an ended lease
    /// failing closed with `attempt_ended` when stale, and empty for a
    /// program's own page ([`PageOpening::Program`]).
    fn value(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> PageValue {
        match opening {
            PageOpening::Program => ProgramPages.value(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                match self.served.lookup_attempt(run, attempt, own) {
                    Some(hand_over) => {
                        let (page_check, extractor) =
                            (hand_over.page_check.clone(), hand_over.extractor);
                        PageValue::new(Gate::new(Arc::clone(&hand_over)), Lease::new(hand_over))
                            .with_page_check(page_check)
                            .with_extractor(extractor)
                    }
                    None => PageValue::new(Admitted, EndedLease::new(attempt)),
                }
            }
        }
    }

    /// The response observer of the attempt opening a page: an attempt's own
    /// crawl page ([`PageOpening::Own`]) gets its kept-responses collector
    /// (ADR 0110), WARC capture observer (ADRs 0105, 0122, 0140 C5) and/or a
    /// sample's `discovered_api` capture; a page opened by a handler
    /// ([`PageOpening::Handler`]) gets only the sample capture and
    /// `warc.content: all` capture (no kept-responses observer, ADR 0110); a
    /// program's page gets none.
    fn observer(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> Option<Observer> {
        match opening {
            PageOpening::Program => ProgramPages.observer(run, session, opening),
            PageOpening::Handler(attempt) => {
                let hand_over = self.served.lookup_attempt(run, attempt, false)?;
                let warc = hand_over
                    .warc
                    .as_ref()
                    .filter(|warc| {
                        warc.content == goodfetch_protocol::foxhound::warc::WarcContent::All
                    })
                    .cloned();
                crate::kept_responses::CombinedObserver::compose(
                    hand_over.capture().cloned(),
                    None,
                    warc,
                )
            }
            PageOpening::Own(attempt) => {
                let hand_over = self.served.lookup_attempt(run, attempt, true)?;
                crate::kept_responses::CombinedObserver::compose(
                    hand_over.capture().cloned(),
                    hand_over.kept_responses().cloned(),
                    hand_over.warc.clone(),
                )
                .or_else(|| ProgramPages.observer(run, session, opening))
            }
        }
    }

    /// The browser tier's document reader of the attempt named by `opening`;
    /// none for a program's page or a stale attempt.
    fn reader(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> Option<Reader> {
        match opening {
            PageOpening::Program => ProgramPages.reader(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                let hand_over = self.served.lookup_attempt(run, attempt, own)?;
                Some(Reader::new(reading::BrowserReader::new(
                    Arc::clone(&self.served),
                    hand_over,
                )))
            }
        }
    }

    fn session_settings(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> goodfetch_engine::settings::Values {
        match opening {
            PageOpening::Own(attempt) => self
                .served
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.label_settings.clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => {
                goodfetch_engine::settings::Values::default()
            }
        }
    }

    fn own_secret_headers(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> BTreeMap<String, goodfetch_protocol::page::request::SecretHeader> {
        match opening {
            PageOpening::Own(attempt) => self
                .served
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.secret_headers().clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => BTreeMap::new(),
        }
    }

    fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        self.served.document(page_id)
    }

    /// A crawl handler's call encloses the calls on its pages (ADR 0080).
    fn encloses_calls(&self) -> bool {
        true
    }

    /// The handler call enclosing the served page's attempt, through its
    /// lease (ADR 0080).
    fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        self.served.enclosing(page_id)
    }

    fn call(
        &self,
        page_id: &PageId,
        operation: &'static str,
        params: ReadParams<'_>,
        context: &CallContext,
    ) -> Option<GuardAnswer> {
        let served = calls::answer(&self.served, page_id, operation, params, context.form())?;
        let context = context.clone();
        Some(Box::pin(async move {
            Answered::encode(&context, &served.await?)
        }))
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        self.served.set_browser(pages);
    }
}

/// The Run's resolved `session.pool.sources` list, empty when unset or `null`.
pub(crate) fn run_pool_sources(settings: &Resolved) -> Vec<SessionSource> {
    let Some(effective) = settings.effective(&SESSION_POOL_SOURCES) else {
        return Vec::new();
    };
    serde_json::from_value::<Option<Vec<SessionSource>>>(effective.value.clone())
        .ok()
        .flatten()
        .unwrap_or_default()
}
