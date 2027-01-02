//! Foxhound's fetch tiers (spec #579; ADRs 0020, 0087, 0093, 0118, 0119
//! and 0129): the tiers that fetch a crawl request's document without the
//! browser, and the page they hand its handler. The fetch driver
//! (`driver`) owns what every tier shares, the transport-failure enum and
//! what each of its variants leads to, the engine's timeouts and the
//! decoding of a body's content codings (`decoding`); each tier that sends
//! HTTP itself fills its one primitive, `send(hop)`, with a transport
//! (`transports`: direct `hyper-util` in `standard` and `identified` Sessions, `wreq`
//! in HTTP-only `stealth` ones, presenting the Session's HTTP profile,
//! `http_profile`, and browser-fetch, from inside the Session's browser
//! context, in any Session that may move to the browser). The
//! `tiers` module is the crate's one composition value (ADR 0087):
//! [`FetchTiers`], which serves a crawl request on the tier `fetch.tier`
//! names and hands its handler a Collie page served from the document.
//! Its own crate under `crates/foxhound/`, since only Foxhound links it
//! and Collie's `cargo-deny` ban list keeps its HTTP transports out of
//! Collie's executable (STYLE.md, reason 2).

mod backend;
#[doc(hidden)]
pub mod bench_api;
mod cached;
mod canonical;
mod chain;
mod charset;
#[cfg(test)]
mod charset_tests;
mod choice;
mod content_types;
mod cookies;
mod decoding;
mod discovered_api;
mod document;
mod driver;
mod expected_page;
mod gate;
mod headers;
mod hedging;
mod http_profile;
mod kept_responses;
mod light_browser;
mod pending_bytes;
mod proxied;
mod redirects;
mod redundant;
mod refresh;
mod served_calls;
mod site_preferences;
mod sniffing;
#[cfg(test)]
#[path = "sniffing/tests.rs"]
mod sniffing_tests;
mod sync;
mod tiers;
mod transports;
mod untouched;
mod use_signals;
mod warc;
mod xpath;

pub use backend::{
    BackendFuture, FetchBackendDriver, FetchBackendPrimitives, ProcessFetchBackend,
    RunFetchBackend, SdkFetchBackend, handler_failed as fetch_handler_failed,
    unavailable as fetch_backend_unavailable,
};
pub use cached::over as cached_transport;
pub use chain::{
    FollowRuntime, Following, Gating, HopGate, Redirected, Skip, Stop, Unfollowed, follow,
    follow_robots_txt,
};
#[doc(hidden)]
pub use charset::fuzz_prescan;
pub use choice::{
    Choosing, Forced, HttpFrom, LabelSettings, RevisitSiteHints, RunTier, SetTier, TierChoice,
};
pub use content_types::ContentTypes;
pub use discovered_api::{Call as CapturedCall, Capture, Plan as ReplayPlan, infer as infer_plan};
pub use document::{
    Matched, SelectorInvalid, check_fields, check_selector, check_xpath, value_locators,
};
pub use driver::{
    Body, CallFailure, CutResponseHead, FetchBounds, FetchFailure, Fetched, Finishing, Hop,
    ObservationTime, Reuse, Sending, Sent, Transport, TransportFailure, fetch,
};
pub use gate::{
    ChainHop, ConditionalRevisit, FetchAdmission, HandOver, HandOverInputs, HopAnswer, HopChecks,
    NavigationCancel, ReservedSend, RobotsTxtFetch, RunHandOver, room_taken,
};
pub use goodfetch_extractor::BuiltIn;
pub use goodfetch_page::BrowserRun;
pub use goodfetch_page::locator::{LocatorRef, render as render_locator};
pub use goodfetch_page::page_value::{
    BeforeNavigate, BrowserSampleFacts, DiscoveredByClicking, HeldPlace, Opening, Permit,
    PooledSession, PooledSourceOrigin, RemovedFields,
};
pub use goodfetch_page::{OfferedProxyKind, is_login_redirect, offered_proxy_kinds};
pub use headers::Headers;
pub use http_profile::HttpProfile;
pub use kept_responses::{
    KeptResponses, KeptResponsesConfig, compile_matcher as compile_kept_matcher,
    describe_matcher as describe_kept_matcher,
};
pub use light_browser::{
    LIGHTPANDA, Prepared as LightBrowserBuild, pins as light_browser_pins,
    prepare as prepare_light_browser, unsent as light_browser_unsent,
};
pub use pending_bytes::{
    AttemptBytes, BudgetScope, HedgeBytesGuard, PendingBytes, PendingBytesGuard,
};
pub use redundant::Requester;
pub use refresh::fuzz_refresh;
pub use served_calls::serves as tier_serves;
pub use site_preferences::{
    AfterRobotsTxt, Allowed, NotAllowed, Reading, Refusal, RefusedBy, Request, RobotsTxtCopies,
    SitePreferences, skip_reason,
};
pub use sniffing::sniff;
pub use tiers::calls::markup::compile_selectors as compile_served_call_selectors;
pub use tiers::{
    AttemptPages, BrowserOpenOptions, BuiltError, Chosen, FetchTiers, FieldsFound, HandOverScope,
    HttpTier, Judged, Lesson, LightOpen, LinksUnread, PAGE_CHECK_CALL, PageFacts, Race, RaceEnd,
    SavedResponse, ServeRequest, ServedLinks, Signed, SourceFetched, SourceHeaders, SourceKind,
    TableCounts, WebSubSubscribeError, record_race, record_tier, tier_provenance,
};
pub use transports::{
    AddressCheck, HyperTransport, LocalSource, TransportConfig, TransportUnavailable, Wreq,
};
pub use untouched::{UntouchedDemand, UntouchedReaders};
pub use use_signals::UseSignals;
pub use warc::WarcCapture;
pub use xpath::XpathInvalid;
