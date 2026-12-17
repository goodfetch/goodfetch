//! A crawl's fetch tiers (spec #579; ADRs 0020 and 0093): `fetch.tier`,
//! the tier that fetches a crawl request's document, and the tier
//! `crawl_request.handle` names when the engine fetched it; and the HTTP
//! tier's redundant requests (ADR 0040, RT-20): hedged requests,
//! `fetch.hedge.*`, and coalescing, `fetch.coalesce`; and `browser_required`,
//! a call a forced tier cannot serve exactly. Foxhound's own, since only a
//! crawl's requests are fetched by a tier.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::catalog::{
    Authority, Entries, ErrorCodeDefinition, ErrorGroup, PluginKind, PluginMethod, ProtocolVersion,
    Setting, Stability, ValueKind, ValueShape, Yielding, schema_of,
};
use crate::foxhound::session_pool::SESSION_POOL_SOURCES;
use crate::open_value::UnknownValue;
use crate::page::access_mode::BROWSER_ACCESS_MODE;
use crate::page::route::UrlMatcher;
use crate::plugin::PluginKindName;
use crate::plugin::net::{NetFetchBody, NetFetchHeader};
use crate::settings::SESSION_SOURCE;

const ARRIVED_IN: ProtocolVersion = ProtocolVersion { major: 0, minor: 1 };

/// A tier that fetches a crawl request's document (ADR 0020), from the
/// cheapest up.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("open" = true), transform = crate::open_value::known_members)]
#[non_exhaustive]
pub enum FetchTier {
    /// An HTTP request, over reqwest in `standard` and `identified`
    /// Sessions.
    Http,
    /// The site's own API, found from its pages.
    DiscoveredApi,
    /// A request sent from a browser page's context.
    BrowserFetch,
    /// A browser that runs scripts without layout.
    LightBrowser,
    /// Collie's browser page.
    Browser,
    /// A tier a newer engine reports that this reader does not know, kept as
    /// received (ADR 0079).
    #[serde(untagged)]
    #[schemars(skip)]
    Unknown(UnknownValue),
}

impl FetchTier {
    /// The tiers this reader knows, in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Http,
        Self::DiscoveredApi,
        Self::BrowserFetch,
        Self::LightBrowser,
        Self::Browser,
    ];

    /// Its name on the wire and in settings.
    pub const fn as_str(&self) -> &str {
        match self {
            Self::Http => "http",
            Self::DiscoveredApi => "discovered_api",
            Self::BrowserFetch => "browser_fetch",
            Self::LightBrowser => "light_browser",
            Self::Browser => "browser",
            Self::Unknown(tier) => tier.as_str(),
        }
    }

    /// The tier `name` names, `None` for `auto` and any other text.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tier| tier.as_str() == name)
    }
}

/// The values `fetch.tier` takes: `auto`, then each tier.
pub const FETCH_TIERS: &[&str] = &[
    "auto",
    "http",
    "discovered_api",
    "browser_fetch",
    "light_browser",
    "browser",
];

fn auto() -> Value {
    Value::String("auto".to_owned())
}

/// `fetch.tier` (ADRs 0020 and 0093; spec #579).
pub const FETCH_TIER: Setting = Setting {
    name: "fetch.tier",
    description: "The tier that fetches each crawl request's document, set for the Run or for one of its Labels: `auto` (the default) lets the engine choose, whether set or left at the built-in default: it learns the tier per Label on each domain by sample comparison, the first `fetch.sample.count` requests (3) of a Label on a domain each run on `http` and then on `browser`, whose run commits (sent from one Session, or from two that share nothing where `fetch.http_from` sends the Label's HTTP from the transport), and, under `fetch.http_from: learned`, where its `http` run differed, once more on `browser_fetch` from the hop page of the browser run's Session, its run discarded, the Label moving to `http` once all of them staged the same Records (compared after Unicode NFC and whitespace normalization of their strings, in any order) and the same enqueues, the browser's run never matching where it ended on another URL or read its document in another `document.characterSet`, and staying on `browser` for the Run where its browser sample met a consent wall; split by the first segment of its URL paths when its samples disagree by segment (a segment whose own samples disagree stays on `browser`; at most 16 segments per Label and domain, the rest on `browser`), to `browser_fetch` under `learned` once every sample matched there or over `http`, and on `browser` otherwise; a choice is sampled again as `fetch.sample.refresh_after` says; the choice is kept in the run file, so a resumed crawl takes it again, and Provenance records the tier that sent each attempt's document, `browser_fetch` where a document tier's request left from inside the Session's browser, as it does under `auto` unless `fetch.http_from` sends it from the Session's own transport, and whether it was forced; a request on `http` escalates to the browser at the first call that tier cannot serve exactly, in a Session of its own whose client is its browser where the request was sent from a Session's own transport; `http` and `browser` force those tiers, nothing escalating, and a call the forced tier cannot serve fails with `browser_required`; a `standard` Session forced onto `http` sends from its own transport, which presents its browser's `User-Agent` and document request headers (where the browser is an installed one, such as the distribution's Chromium on Linux arm64 and musl, those of the version its executable prints for `--version`, read once per Run without starting a browser; none, with the Run warned `browser_version_unread`, where no browser is installed or it does not print a version and exit within 10 seconds), as do the reads of robots.txt, sitemaps and AI-use signal files that transport sends under every tier, and keeps the Session's cookies in a jar of its own, over reqwest's TLS fingerprint, not the browser's; `light_browser` forces the Lightpanda tier where `fetch.light_browser` allows it, and under `auto` a Run that allows it also runs a sample on `light_browser` where its `http` run differed, the Label moving to `light_browser` once every sample matched there or over `http`; under `auto`, a sample whose `http` run escalated at a network wait also runs on `discovered_api` once its browser run answered: the JSON calls the browser's page made, read as a page-number or cursor plan, are replayed over HTTP for the same request, from the client its `http` run was sent from, and under `fetch.http_from: learned` once more from inside the Session's browser where that replay differed, each replayed call passing the navigation gate, a `page.wait_for_response` armed before a navigation of its page answered from the calls that navigation replays and any other escalating, and a Label whose samples all matched there, or over `http`, moves to `discovered_api`, its later requests replaying the plan for their own pages from the client every sample's replay matched from, its own transport where each matched there and the browser otherwise, which Provenance names in `calls_sent_on`; `browser_fetch` forces the HTTP tier sent from inside the Session's browser context, the one tier that sends HTTP with the browser's own TLS fingerprint, its cookies the Session's, nothing escalating; `discovered_api` forces the discovered-API tier, taking one blocking-off browser sample for each Label on a domain to capture the replay plan and run the consent wall test, then replaying that plan for later requests; forced `http`, `browser_fetch` and `light_browser` take one blocking-off browser wall probe per Label on a domain when a browser is installed and `consent.handling` is not `off` (recording `no_wall_test` in the Run trace's Provenance when no browser is available).",
    kind: ValueKind::Choice(FETCH_TIERS),
    default: auto,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.strict_http` (Spec #4754 / #4850; ADR 0048).
pub const FETCH_STRICT_HTTP: Setting = Setting {
    name: "fetch.strict_http",
    description: "Prohibits every browser invocation, executable discovery, `--version` probe, download and consent wall probe for the Run, forcing HTTP across every scope. Off by default with zero added work. Resolves before tier selection, executable preparation and dispatch while preserving effective consent policy and locks: fails the crawl's start when `consent.handling` is not `off`, `consent.on_wall` is `ask`, `fetch.tier_race` or `fetch.light_browser` is on, or any Run or Label policy requires a browser (`fetch.tier` other than `auto`/`http`, `fetch.kept_responses.urls`, `crawl.keep_url_fragment`, or a Profile directory / Borrowed browser). Any later rendering, probe or undeclared-encoding requirement fails with `browser_required`.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.tier_race` (ADRs 0040 and 0093).
pub const FETCH_TIER_RACE: Setting = Setting {
    name: "fetch.tier_race",
    description: "Whether a crawl request races its tiers: the document tier first, sent from where its Label learned to send its HTTP from where `fetch.http_from` is `learned` or `transport` and through browser-fetch otherwise, then the navigation after the Label-on-domain's median latency of that first request, the first result that passes the Page check and the Label's comparison winning, both counting in Politeness and Usage. The loser is cancelled, and Provenance records the race. A race does not feed the sample comparison, so a request whose Label on its domain is due a sample takes the sample instead, and a request a hidden link reached races with no navigation. Set for the Run only: a Label setting it is refused with `setting_not_applicable`, as is a Run switching it on while `politeness.domain.concurrency` is 1, where the navigation could never start. Off by default.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.light_browser` (ADRs 0020 and 0093; spec #579).
pub const FETCH_LIGHT_BROWSER: Setting = Setting {
    name: "fetch.light_browser",
    description: "Whether a crawl may fetch on the `light_browser` tier: Lightpanda, run out of process, its build downloaded on first use into the Browser cache with its pinned digest and never bundled, so its AGPL licence stays outside the distribution. It runs the page's scripts without layout, and its page is the document they leave, so a wait for scripted content is served from it while a call that needs layout, pixels, a script of the handler's or a navigation escalates under `auto` and fails with `browser_required` under a forced tier. Set for the Run only. Off by default: `fetch.tier: light_browser` then fails the crawl's start with `capability_unavailable` naming this key, as it does on a platform Lightpanda builds nothing for.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The values `fetch.http_from` takes: from the browser always, the ladder
/// (the default, issue 3106) and from the transport always, the one value
/// that weakens browser-fetch for identity consistency (ADR 0023).
pub const HTTP_FROM_VALUES: &[&str] = &["browser", "learned", "transport"];

/// The default: each Label learns which client its site accepts (ADR 0020's
/// note of 2026-11-13, issue 3106).
fn learned_per_label() -> Value {
    Value::String("learned".to_owned())
}

/// Whether a `fetch.http_from` sends a Label's HTTP from anywhere but the
/// Session's browser, so a pool holding a login overrides it (#2418).
fn not_from_the_browser(value: &Value) -> bool {
    value.as_str().is_some_and(|from| from != "browser")
}

/// Whether a `fetch.http_from` never sends from the browser, whatever a
/// sample shows: the weakened control (ADR 0023's note of 2026-11-21).
/// `learned` is the default, and a default is not a weakening.
fn from_the_transport_always(value: &Value) -> bool {
    value.as_str() == Some("transport")
}

/// `fetch.http_from` (ADRs 0020 and 0023; spec #2413).
pub const FETCH_HTTP_FROM: Setting = Setting {
    name: "fetch.http_from",
    description: "Where a Label's HTTP leaves from where the engine chooses its tier, under `fetch.tier: auto`, set for the Run or for one of its Labels; a forced `fetch.tier` ignores it. `browser` sends a sample's `http` run and a Label learned onto `http` from inside the Session's browser, recorded as `browser_fetch`, so the site meets one TLS fingerprint and one cookie jar. `transport` sends them from a Session's own HTTP transport, over its own TLS fingerprint and headers, recorded as `http`: a sample's `http` run and its `browser` run are drawn from two Sessions, one of each client, which share no cookie, storage or local address, and a Label learned onto `http` sends its documents, their redirect hops and its served pages' requests from a Session's own transport. `learned` (the default) behaves as `transport` until the engine learns per Label which client a site accepts: a sample whose `http` run differed runs once more from inside the browser, as does its replay of its browser's calls on `discovered_api`, and its Label keeps the cheapest client that matched every sample. Under either, a request a Session's own transport sent on the tier its Label's comparison chose, which the site refuses as `ip_block` (a 403 whose page says the visitor is blocked; a bare 401 or 403 is no block), retires that Session and drops the Label's choice on the domain: the request runs again as a sample, retried under the Run's retry policy, whose comparison may move the Label to `browser_fetch` or `browser`, and the domain's proxy tier moves up only where the browser's run is refused too. A choice learned under one value is sampled again under another that no longer allows its sender. A pool whose Sessions hold a login, set by a `session.source` or, for a Label's own pool, by its `login`, sends from the browser whatever this says, so the login is never shown under a second client: `config explain` names the Run's `session.source` in this key's `yields_to`, and a `transport` set where such a pool's Sessions open, by the Run on its own pool or by a Label on its pool, fails the crawl's start with `setting_locked`; HTTP credentials and secrets alone hold no login. `transport` is a weakened control, named in the Run report's `weakened` and recorded in the Audit log as `feature_switched_off`; `learned`, the default, and `browser` are not reported weakened.",
    kind: ValueKind::Choice(HTTP_FROM_VALUES),
    default: learned_per_label,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(from_the_transport_always),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.http_from` away from `browser` yields to the Run's
/// `session.source`: a pool whose Sessions hold a login sends its HTTP from
/// the browser, so the login is never shown under a second client (#2418).
pub const HTTP_FROM_YIELDS_TO_A_LOGIN: Yielding = Yielding {
    key: &FETCH_HTTP_FROM,
    when: not_from_the_browser,
    to: &SESSION_SOURCE,
    to_values: set,
    unless: None,
    reason: "its Sessions hold a login, so their HTTP leaves from the browser",
};

/// `fetch.http_from` away from `browser` yields to the Run's
/// `session.pool.sources`: a pool whose Sessions rotate across Session
/// sources holds logins, so its HTTP leaves from the browser (#1081, #2418).
pub const HTTP_FROM_YIELDS_TO_POOL_SOURCES: Yielding = Yielding {
    key: &FETCH_HTTP_FROM,
    when: not_from_the_browser,
    to: &SESSION_POOL_SOURCES,
    to_values: non_empty_list,
    unless: None,
    reason: "its Sessions hold a login, so their HTTP leaves from the browser",
};

/// Whether a `session.source` is set: any value but `null`.
fn set(source: &Value) -> bool {
    !source.is_null()
}

/// Whether `session.pool.sources` lists at least one Session source.
fn non_empty_list(sources: &Value) -> bool {
    sources.as_array().is_some_and(|items| !items.is_empty())
}

/// `fetch.encoding` (ADR 0119).
pub const FETCH_ENCODING: Setting = Setting {
    name: "fetch.encoding",
    description: "The encoding forced on each crawl request's own document after its BOM, a WHATWG Encoding label such as `shift_jis`, set for the Run or for one of its Labels; none by default. It stands where ADR 0119's order puts it: after the BOM, before the `Content-Type` charset, the `<meta>` prescan and UTF-8. It applies to the request's own document on every attempt, not to a handler's own navigations. A value that is no Encoding label is refused with `setting_invalid` when the crawl starts.",
    kind: ValueKind::Text,
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// One entry of `fetch.kept_responses.urls` (ADR 0110): a glob string such as
/// `**/api/**`, or an explicit [`UrlMatcher`] (glob or `regex`-crate
/// expression).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum KeptResponseUrl {
    /// A glob, read as Playwright reads one.
    Glob(String),
    /// An explicit glob or `regex`-crate expression.
    Matcher(UrlMatcher),
}

impl From<String> for KeptResponseUrl {
    fn from(pattern: String) -> Self {
        Self::Glob(pattern)
    }
}

impl From<&str> for KeptResponseUrl {
    fn from(pattern: &str) -> Self {
        Self::Glob(pattern.to_owned())
    }
}

impl From<UrlMatcher> for KeptResponseUrl {
    fn from(matcher: UrlMatcher) -> Self {
        Self::Matcher(matcher)
    }
}

impl crate::catalog::SettingJson for KeptResponseUrl {
    fn into_setting_json(self) -> Value {
        crate::catalog::shape_json(self)
    }
}

/// `fetch.kept_responses.urls`'s item shape: a [`KeptResponseUrl`].
pub const KEPT_RESPONSE_URL_SHAPE: ValueShape = ValueShape {
    name: "KeptResponseUrl",
    check: |value| {
        serde_json::from_value::<KeptResponseUrl>(value.clone())
            .map(|_| ())
            .map_err(|error| {
                format!(
                    "expected a URL glob string or a URL matcher (`{{\"kind\": \"glob\" | \"regex\", \"pattern\": \"...\"}}`): {error}"
                )
            })
    },
    schema: || {
        let schema = SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<KeptResponseUrl>();
        let mut schema = serde_json::to_value(schema).expect("invariant: a JSON Schema is JSON");
        if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
            object.remove("title");
        }
        schema
    },
    examples: || {
        vec![
            json!("**/api/**"),
            json!({ "kind": "regex", "pattern": "/api/quotes\\?page=\\d+" }),
            json!({ "kind": "glob", "pattern": "**/api/*.json" }),
        ]
    },
};

/// `fetch.kept_responses.max_size`'s default: 16 MiB (ADR 0110).
pub const DEFAULT_KEPT_RESPONSES_MAX_SIZE: u64 = 16 * 1024 * 1024;

/// `fetch.kept_responses.urls` (ADR 0110).
pub const FETCH_KEPT_RESPONSES_URLS: Setting = Setting {
    name: "fetch.kept_responses.urls",
    description: "URL patterns, each a glob or a regular expression matched in the engine, naming the responses of a crawl request's own navigation kept for its handler's `keptResponse` and `keptResponses`, set for the Run or for one of its Labels, whose own list wins for its requests. None by default: nothing is kept. Only a tier that runs the page's scripts, or `discovered_api`, can keep them: forcing `http` or `browser_fetch` where a list is set fails the crawl's start with `setting_not_applicable`.",
    kind: ValueKind::List(&ValueKind::Shape(&KEPT_RESPONSE_URL_SHAPE)),
    default: no_patterns,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.kept_responses.max_size` (ADR 0110).
pub const FETCH_KEPT_RESPONSES_MAX_SIZE: Setting = Setting {
    name: "fetch.kept_responses.max_size",
    description: "The most bytes of kept response bodies one crawl attempt holds for its handler's `keptResponse` and `keptResponses`, 16 MiB (16777216) by default; set for the Run or for one of its Labels, whose own value wins for its requests. A matching response past it is still kept and listed, but reading its body raises `body_unavailable` naming this setting, and the Run trace records it.",
    kind: ValueKind::Count,
    default: sixteen_mebibytes,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

fn sixteen_mebibytes() -> Value {
    Value::from(DEFAULT_KEPT_RESPONSES_MAX_SIZE)
}

fn no_patterns() -> Value {
    Value::Array(Vec::new())
}

fn null() -> Value {
    Value::Null
}

fn off() -> Value {
    Value::Bool(false)
}

fn on() -> Value {
    Value::Bool(true)
}

fn five() -> Value {
    Value::from(5_u64)
}

/// `fetch.hedge.enabled` (ADRs 0040 and 0086; RT-20).
pub const FETCH_HEDGE_ENABLED: Setting = Setting {
    name: "fetch.hedge.enabled",
    description: "Whether the HTTP tier hedges a crawl request: once a GET or HEAD from a work item that declares no Effect has not answered within its route's 95th-percentile latency, a second copy is sent on a new connection through the Session's own exit, and the first answer wins, the other cancelled. Both copies hold per-domain slots and count in Usage; a Paid fetch is never hedged. Off by default; a crawl that switches it on while `politeness.domain.concurrency` is 1 is refused with `setting_not_applicable`.",
    kind: ValueKind::Boolean,
    default: off,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.hedge.max_percent` (ADR 0040; RT-20).
pub const FETCH_HEDGE_MAX_PERCENT: Setting = Setting {
    name: "fetch.hedge.max_percent",
    description: "The most hedges a run sends, as a whole percentage of the crawl requests its HTTP tier sent: 5 by default.",
    kind: ValueKind::Count,
    default: five,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.coalesce` (ADR 0040; RT-20).
pub const FETCH_COALESCE: Setting = Setting {
    name: "fetch.coalesce",
    description: "Whether identical GET or HEAD crawl requests in flight at once from one Session, from work items that declare no Effect, wait for one response: the same method, URL, headers and body. Never across Sessions or runs, never for a Paid fetch; Provenance records each response shared. On by default.",
    kind: ValueKind::Boolean,
    default: on,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `browser_required` details (ADR 0093).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BrowserRequiredDetails {
    /// The setting that forced the tier: `fetch.tier`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub key: String,
    /// The tier it forced.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub tier: FetchTier,
    /// The Label whose requests it forced, when it was set on one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// The call the tier cannot serve exactly, by its operation's name, or
    /// the setting that judges the request's own document in its place:
    /// `session.page_check` for a page its markup cannot judge, and
    /// `fetch.encoding` for one only a guess could decode; or the part of
    /// the crawl request the tier cannot send: `crawl_request.method` for
    /// a method other than `GET`, and `crawl_request.body` for a body.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub call: String,
    /// What serves it: another tier, and for a wait also content the page
    /// may simply lack.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// A call a forced tier cannot serve exactly (ADR 0093).
pub const BROWSER_REQUIRED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "browser_required",
    description: "A handler's call on a page its forced fetch tier serves from a document, which that tier cannot serve exactly, such as a click, `evaluate` or a wait for content the document lacks: under a forced tier nothing escalates to the browser. The details name `fetch.tier`, the tier, the Label that forced it when one did, and the call; the fix names `fetch.tier: auto` or `browser`, and for a wait also content the page may simply lack. A request's own document that declares no encoding and is not UTF-8, which only the browser's guess reads, fails the same way under a forced tier (ADR 0119), its call `fetch.encoding` and its fix naming `fetch.encoding` and `fetch.tier`. So does a crawl request with a method other than `GET` or a body on a forced `light_browser`, which sends neither, its call `crawl_request.method` or `crawl_request.body`.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// What `response_not_document` details (ADR 0119).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResponseNotDocumentDetails {
    /// The response's content type, as its `Content-Type` names it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_type: String,
    /// The call on the document, by its operation's name.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub call: String,
    /// What reads such a response: the handler's `ctx.response`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub fix: String,
}

/// A call on the document of a page whose response is no HTML document
/// (ADR 0119).
pub const RESPONSE_NOT_DOCUMENT: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "response_not_document",
    description: "A handler's call that reads, waits on or acts on the document of a page whose accepted response is not an HTML document, such as a PDF its Label's `crawl.content_types` lists: a locator, `content()`, `formats`, `evaluate`, a screenshot or an AI verb. It fails at once on every tier and never escalates. The details name the response's content type and the call; the fix names `ctx.response`, which holds the body.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

fn nineteen() -> Value {
    Value::from(19_u64)
}

fn hundred_seconds() -> Value {
    Value::from(100_000_u64)
}

/// The most redirects `fetch.redirect.max` takes: as many as the pinned
/// browser follows in a navigation (ADR 0118).
pub const REDIRECT_MAX_LIMIT: u64 = 19;

/// `fetch.redirect.max` (ADR 0118; pitfall U12).
pub const FETCH_REDIRECT_MAX: Setting = Setting {
    name: "fetch.redirect.max",
    description: "How many redirects a crawl request's fetch follows, a refresh stub's hop counted as one: 19 by default, as many as the browser follows in a navigation, from 1 to 19; any other value is refused with `setting_invalid` when the crawl starts. One more fails the request with `too_many_redirects`, so a redirect loop costs a site this many requests and one more. To hand a redirect to the handler unfollowed, list its status in `crawl.handle_statuses`.",
    kind: ValueKind::Count,
    default: nineteen,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `fetch.refresh.max_delay` (ADR 0118; pitfall U13).
pub const FETCH_REFRESH_MAX_DELAY: Setting = Setting {
    name: "fetch.refresh.max_delay",
    description: "The longest delay of a refresh stub a crawl request's fetch follows: a `Refresh` header, or a `<meta http-equiv=\"refresh\">` outside `<noscript>`, to another URL with a delay up to this is followed at once as one more hop, counted in `fetch.redirect.max`. 100 s by default; `0` follows instant refreshes only, and `null` any delay. A refresh with no URL or to the document's own is never followed.",
    kind: ValueKind::Duration,
    default: hundred_seconds,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The samples `fetch.sample.count` takes by default (ADR 0020; spec
/// #579).
pub const SAMPLE_COUNT: u64 = 3;

fn sample_count() -> Value {
    Value::from(SAMPLE_COUNT)
}

/// Whether a `fetch.sample.count` takes fewer samples than the built-in
/// three: a weakened control (ADR 0023).
fn fewer_samples(value: &Value) -> bool {
    value.as_u64().is_some_and(|count| count < SAMPLE_COUNT)
}

/// `fetch.sample.count` (ADRs 0020 and 0023; spec #579).
pub const FETCH_SAMPLE_COUNT: Setting = Setting {
    name: "fetch.sample.count",
    description: "How many of a Label's first requests on a domain are samples under `fetch.tier: auto`, each fetched on `http` and then on `browser`, whose run commits, from two Sessions that share nothing where `fetch.http_from` sends the Label's HTTP from the transport, and under `fetch.http_from: learned`, where its `http` run differed, once more on `browser_fetch` from the hop page of the browser run's Session: the Label moves to `http` once all of them gave the same Records and enqueues, and to `browser_fetch` under `learned` once every sample matched there or over `http`. 3 by default; set for the Run only. Fewer than 3 is a weakened control, named in the Run report's `weakened`.",
    kind: ValueKind::Count,
    default: sample_count,
    clearable: false,
    authority: Authority::Every,
    weakens: Some(fewer_samples),
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The fields of a `fetch.sample.refresh_after` value.
const SAMPLE_REFRESH_FIELDS: &[&str] = &["requests", "after"];

/// When a Label's tier choice is sampled again: after it served
/// `requests`, or after `after` milliseconds, whichever comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SampleRefresh {
    /// The requests a choice serves before it is sampled again.
    pub requests: u64,
    /// The milliseconds a choice stands before it is sampled again.
    pub after: u64,
}

impl crate::catalog::SettingJson for SampleRefresh {
    fn into_setting_json(self) -> Value {
        crate::catalog::shape_json(self)
    }
}

impl SampleRefresh {
    /// The value `value` holds, or what is wrong with it.
    ///
    /// # Errors
    ///
    /// When `value` is no table of whole `requests` and `after`.
    pub fn read(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|error| {
            format!(
                "`fetch.sample.refresh_after` is a table of `requests` and `after` (milliseconds), each a whole number: {error}"
            )
        })
    }
}

/// A value of `fetch.sample.refresh_after`.
pub const SAMPLE_REFRESH_SHAPE: ValueShape = ValueShape {
    name: "SampleRefresh",
    check: |value| SampleRefresh::read(value).map(drop),
    schema: || {
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": SAMPLE_REFRESH_FIELDS,
            "properties": {
                "requests": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "The requests a Label's tier choice on a domain serves before it is sampled again.",
                },
                "after": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "The milliseconds a Label's tier choice on a domain stands before it is sampled again.",
                },
            },
        })
    },
    examples: || {
        vec![
            serde_json::json!({ "requests": 500, "after": 86_400_000 }),
            serde_json::json!({ "requests": 100, "after": 3_600_000 }),
        ]
    },
};

fn refresh_after() -> Value {
    serde_json::json!({ "requests": 500, "after": 86_400_000 })
}

/// `fetch.sample.refresh_after` (ADR 0020; spec #579).
pub const FETCH_SAMPLE_REFRESH_AFTER: Setting = Setting {
    name: "fetch.sample.refresh_after",
    description: "When a Label's tier choice on a domain under `fetch.tier: auto` is sampled again: after it served `requests` crawl requests, or `after` milliseconds after it was made, whichever comes first; 500 requests or 24 hours (86,400,000 ms) by default. Set for the Run only. A Label whose browser sample showed a consent wall stays on `browser` and is not sampled again.",
    kind: ValueKind::Shape(&SAMPLE_REFRESH_SHAPE),
    default: refresh_after,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The longest `identified.contact` value, enough for a URL or email
/// address placed in a `User-Agent` comment.
const CONTACT_LIMIT: usize = 512;

/// `identified.contact`'s values: a contact URL or email address appended
/// to an `identified` Session's product `User-Agent` as ` (+<address>)`,
/// so printable non-whitespace ASCII without `(`, `)` or `\`.
pub const CONTACT_SHAPE: ValueShape = ValueShape {
    name: "IdentifiedContact",
    check: |value| {
        let Some(text) = value.as_str() else {
            return Err(format!("a contact URL or email address, found `{value}`"));
        };
        if text.is_empty() {
            return Err("a non-empty contact URL or email address".to_owned());
        }
        if text.len() > CONTACT_LIMIT {
            return Err(format!(
                "at most {CONTACT_LIMIT} bytes, found {}",
                text.len()
            ));
        }
        match text.chars().find(|character| {
            !matches!(character, '!'..='~') || matches!(character, '(' | ')' | '\\')
        }) {
            Some(character) => Err(format!(
                "printable ASCII without spaces, `(`, `)` or `\\`, found {character:?}"
            )),
            None => Ok(()),
        }
    },
    schema: || {
        json!({
            "type": "string",
            "minLength": 1,
            "maxLength": CONTACT_LIMIT,
            "pattern": "^[!-'*-\\[\\]-~]+$",
            "description": "A contact URL or email address appended to an `identified` Session's product `User-Agent` as ` (+<address>)`.",
        })
    },
    examples: || vec![json!("https://bot.example/contact")],
};

/// `identified.contact` (ADRs 0021 and 0090; #2497).
pub const IDENTIFIED_CONTACT: Setting = Setting {
    name: "identified.contact",
    description: "The contact address an `identified` Session's HTTP transport appends to its product `User-Agent`, as `goodfetch-foxhound/<version> (+<address>)`, such as `https://bot.example/contact` or `ops@bot.example`. None by default, in which case the header ends at the version. When the Access mode is not `identified`, it yields to the Access mode. A Label refuses it with `setting_not_applicable`.",
    kind: ValueKind::Shape(&CONTACT_SHAPE),
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// Whether an Access mode is one `identified.contact` yields to.
fn not_identified(mode: &Value) -> bool {
    mode.as_str().is_some_and(|mode| mode != "identified")
}

/// `identified.contact` yields to an Access mode that is not `identified`.
pub const CONTACT_YIELDS_TO_THE_ACCESS_MODE: Yielding = Yielding {
    key: &IDENTIFIED_CONTACT,
    when: set,
    to: &BROWSER_ACCESS_MODE,
    to_values: not_identified,
    unless: None,
    reason: "only an `identified` Session declares a contact address",
};

/// The Fetch backend Plugin kind's wire name (ADR 0104).
pub const FETCH_KIND: PluginKindName = PluginKindName::from_static("fetch");

/// The Fetch backend's method, its wire name with its kind's (ADRs 0033 and 0104).
pub const FETCH_REQUEST: &str = "fetch.request";

/// `fetch.backend` (ADRs 0033, 0088 and 0104; spec #597).
pub const FETCH_BACKEND: Setting = Setting {
    name: "fetch.backend",
    description: "The Fetch backend Plugin or registered SDK handler that carries the HTTP fetch tiers' requests of a crawl; unset (`null`) by default, which keeps the engine's own HTTP client (`reqwest` or `wreq`). Every target and every redirect target is checked under the page class and the Run's domain policy before the backend receives it, and a forced tier that does not use the HTTP client (`browser`, `light_browser`, `browser_fetch`) never calls it.",
    kind: ValueKind::Text,
    default: null,
    clearable: true,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// The Fetch backend capabilities proved one at a time by the `fetch-backend`
/// conformance suite (ADR 0033; spec #597, issue 1124).
pub const FETCH_BACKEND_CAPABILITY_NAMES: &[&str] = &["http2", "proxies", "tls_impersonation"];

fn no_capabilities() -> Value {
    Value::Array(Vec::new())
}

/// `fetch.backend_capabilities` (ADR 0033; spec #597, issue 1124).
pub const FETCH_BACKEND_CAPABILITIES: Setting = Setting {
    name: "fetch.backend_capabilities",
    description: "Fetch backend capabilities that must be proved before a crawl Run starts (`http2`, `proxies`, `tls_impersonation`); empty (`[]`) by default. When `fetch.backend` names a Plugin, every listed capability must be recorded as `proved` in its `fetch-backend` conformance result (from `plugin test` or the signed Plugin index); an unproved, failed or missing capability refuses the Run's start with `capability_unavailable`. When `fetch.backend` is unset, the engine's own HTTP client supplies `http2` and `proxies`, and `tls_impersonation` only under `browser.access_mode: stealth`. Set for the Run only.",
    kind: ValueKind::List(&ValueKind::Choice(FETCH_BACKEND_CAPABILITY_NAMES)),
    default: no_capabilities,
    clearable: false,
    authority: Authority::Every,
    weakens: None,
    fixed_for_run: false,
    unbuilt: None,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// What `fetch.request` hands a Fetch backend Plugin or SDK handler: one HTTP
/// hop to send after the engine's page-class and domain-policy checks (ADRs
/// 0033, 0104 and 0129). Fields a newer engine adds are ignored by the
/// receiver (ADRs 0077 and 0082).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FetchRequestParams {
    /// The absolute target URL, `http` or `https`, already checked under the
    /// page class and the Run's domain policy.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub url: String,
    /// The HTTP method, such as `GET` or `POST`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub method: String,
    /// The request's headers, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: Vec<NetFetchHeader>,
    /// The request's body, in Base64 (RFC 4648, with padding), when it has
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: Option<NetFetchBody>,
    /// The Session's proxy server URL with no credentials (such as
    /// `http://proxy.test:8080`), when the Session leaves through a proxy
    /// without a password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub proxy: Option<String>,
    /// The registered SDK handler's name when the engine routes
    /// `fetch.request` to a Client's SDK handler; absent for a process Plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub handler: Option<String>,
}

/// What a Fetch backend Plugin or SDK handler answers to `fetch.request`: one
/// HTTP response, a 3xx returned as an answer so the engine checks and asks
/// for its redirect target as a new request (ADRs 0033 and 0129). Any unknown
/// field is refused and becomes `fetch_handler_failed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchRequestResult {
    /// The HTTP status code, 100 to 599.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub status: u16,
    /// The response's headers, in order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub headers: Vec<NetFetchHeader>,
    /// The response's body, in Base64 (RFC 4648, with padding).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub body: NetFetchBody,
}

crate::plugin::handler_failed_details_struct! {
    /// What `fetch_handler_failed` details (ADRs 0104 and 0127).
    pub struct FetchHandlerFailedDetails {
        /// The Fetch backend, as `fetch.backend` names it.
        #[schemars(extend("arrived_in" = "0.1"))]
        pub backend: String,
        /// The URL of the request it was fetching.
        #[schemars(extend("arrived_in" = "0.1"))]
        pub url: String,
    }
    handler_doc = "The SDK handler's name when an SDK handler failed; absent for a process\nPlugin.",
    exception_type_doc = "The exception's type name when an SDK handler raised; `BoxError` or\n`panic` from Rust (ADR 0109).",
    exception_message_doc = "The exception's message when an SDK handler raised.",
    exception_stack_doc = "The frames of the program's code when an SDK handler raised; empty from\nRust.",
}

/// What `fetch_backend_unavailable` details (ADR 0104; spec #597).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FetchBackendUnavailableDetails {
    /// The Fetch backend, as `fetch.backend` names it.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub backend: String,
}

/// A Fetch backend whose answer the engine cannot take or whose SDK handler
/// raised (ADRs 0104 and 0127).
pub const FETCH_HANDLER_FAILED: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "fetch_handler_failed",
    description: "The Fetch backend `fetch.backend` names raised an exception or answered `fetch.request` with what the engine cannot take: an answer it cannot read, a result whose shape is not `{ status, headers, body }`, an invalid status or header, or an Error code the catalog does not know. For a process Plugin, its text is logged, never returned. Retried only when `crawl.retry.handler_failed` is on for the request's Label. Fix the Fetch backend, or unset `fetch.backend` to use the engine's own client.",
    group: ErrorGroup::Program,
    retryable: false,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// A Fetch backend that no one answers for (ADR 0104; spec #597).
pub const FETCH_BACKEND_UNAVAILABLE: ErrorCodeDefinition = ErrorCodeDefinition {
    name: "fetch_backend_unavailable",
    description: "No one answers for the Fetch backend `fetch.backend` names: no installed Plugin of the `fetch` kind has its name, its Plugin cannot start, or it is a handler the program registered that left its call unanswered. The details name the backend. Install the Plugin or unset `fetch.backend`, or retry once the program reads its Fetch backend's calls again.",
    group: ErrorGroup::Unavailable,
    retryable: true,
    exit_code: None,
    arrived_in: ARRIVED_IN,
};

/// The Fetch backend Plugin kind (ADRs 0033, 0104 and 0129).
pub const FETCH_BACKEND_KIND: PluginKind = PluginKind {
    name: "fetch",
    description: "Carries the HTTP tiers' requests of a crawl, each hop checked under the page class and the Run's domain policy before the backend receives it.",
    methods: &[PluginMethod {
        name: "request",
        description: "Sends one HTTP hop and answers its status, headers and body, returning 3xx responses unfollowed.",
        params: schema_of::<FetchRequestParams>,
        result: schema_of::<FetchRequestResult>,
    }],
    chosen_by: Some(&FETCH_BACKEND),
    sdk_option: Some("fetch_backends"),
    sdk_builder: Some("fetch_backend"),
    sdk_stream: None,
    handler_failed: Some(&FETCH_HANDLER_FAILED),
    unavailable: Some(&FETCH_BACKEND_UNAVAILABLE),
    stability: Stability::Experimental,
    arrived_in: ARRIVED_IN,
};

/// Reads each line of `data` as a JSON-RPC message and exercises the
/// `fetch.request` params and result decoders (ADR 0067; spec #597).
pub fn fuzz_fetch_request_messages(data: &[u8]) {
    use crate::jsonrpc::{Message, Request, Response};

    for line in data.split(|byte| *byte == b'\n') {
        let Ok(message) = serde_json::from_slice::<Message>(line) else {
            continue;
        };
        match message {
            Message::Request(Request { method, params, .. }) if method == FETCH_REQUEST => {
                let _ = FetchRequestParams::deserialize(params.unwrap_or_default());
            }
            Message::Response(Response { result, .. }) => {
                let _ = FetchRequestResult::deserialize(&result);
            }
            Message::Request(_) | Message::Notification(_) | Message::Error(_) => {}
        }
    }
}
/// Every entry this module defines.
pub const ENTRIES: Entries = Entries {
    defined_in: module_path!(),
    operations: &[],
    events: &[],
    handler_requests: &[],
    error_codes: &[
        BROWSER_REQUIRED,
        RESPONSE_NOT_DOCUMENT,
        FETCH_HANDLER_FAILED,
        FETCH_BACKEND_UNAVAILABLE,
    ],
    plugin_kinds: &[FETCH_BACKEND_KIND],
    metrics: &[],
    settings: &[
        FETCH_TIER,
        FETCH_STRICT_HTTP,
        FETCH_TIER_RACE,
        FETCH_LIGHT_BROWSER,
        FETCH_HTTP_FROM,
        FETCH_BACKEND,
        FETCH_BACKEND_CAPABILITIES,
        FETCH_SAMPLE_COUNT,
        FETCH_SAMPLE_REFRESH_AFTER,
        FETCH_ENCODING,
        FETCH_HEDGE_ENABLED,
        FETCH_HEDGE_MAX_PERCENT,
        FETCH_COALESCE,
        FETCH_REDIRECT_MAX,
        FETCH_REFRESH_MAX_DELAY,
        FETCH_KEPT_RESPONSES_URLS,
        FETCH_KEPT_RESPONSES_MAX_SIZE,
        IDENTIFIED_CONTACT,
    ],
    hook_stages: &[],
    shared_type_values: &[],
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        BrowserRequiredDetails, FETCH_TIERS, FetchRequestParams, FetchRequestResult, FetchTier,
    };
    use crate::foxhound::crawl::CrawlRequestHandleParams;
    use crate::foxhound::provenance::TierProvenance;
    use crate::plugin::net::{NetFetchBody, NetFetchHeader};

    /// An unknown tier reported in `CrawlRequestHandleParams`, `TierProvenance`
    /// or `BrowserRequiredDetails` reads as `FetchTier::Unknown` keeping the
    /// string sent, while `fetch.tier` settings stay closed to the five known
    /// tiers and `auto` (ADRs 0079 and 0095; issue 3968).
    ///
    /// Covers: story:11-1085
    #[test]
    fn unknown_reported_fetch_tier_reads_as_string_while_settings_stay_closed() {
        let handle: CrawlRequestHandleParams = serde_json::from_value(json!({
            "run_id": "r-1",
            "crawl_request": {
                "id": "req-1",
                "url": "https://example.test/",
                "label": "page",
                "depth": 0,
                "method": "GET",
                "headers": {}
            },
            "attempt": 1,
            "lease_epoch": 1,
            "session": { "id": "sess-1", "proxy_tier": "none", "revalidate": false },
            "tier": "future_tier",
            "page_id": "page-1"
        }))
        .expect("unknown reported tier deserializes");
        assert_eq!(handle.tier.as_str(), "future_tier");

        let provenance: TierProvenance = serde_json::from_value(json!({
            "tier": "future_tier",
            "chosen": "compared",
            "calls_sent_on": "future_calls_tier"
        }))
        .expect("unknown provenance tiers deserialize");
        assert_eq!(provenance.tier.as_str(), "future_tier");
        assert_eq!(
            provenance.calls_sent_on.as_ref().map(FetchTier::as_str),
            Some("future_calls_tier")
        );

        let details: BrowserRequiredDetails = serde_json::from_value(json!({
            "key": "fetch.tier",
            "tier": "future_tier",
            "call": "page.evaluate",
            "fix": "`fetch.tier: auto`"
        }))
        .expect("unknown error-details tier deserializes");
        assert_eq!(details.tier.as_str(), "future_tier");

        assert_eq!(
            FETCH_TIERS,
            &[
                "auto",
                "http",
                "discovered_api",
                "browser_fetch",
                "light_browser",
                "browser",
            ]
        );
        assert_eq!(FetchTier::named("future_tier"), None);
    }

    #[test]
    fn fetch_request_params_ignore_fields_from_a_newer_engine() {
        let params: FetchRequestParams = serde_json::from_value(json!({
            "url": "https://shop.test/kettle",
            "method": "GET",
            "headers": [{ "name": "accept", "value": "text/html" }],
            "proxy": "http://proxy.test:8080",
            "added_in_a_minor": true
        }))
        .unwrap();
        assert_eq!(params.url, "https://shop.test/kettle");
        assert_eq!(params.method, "GET");
        assert_eq!(
            params.headers,
            vec![NetFetchHeader {
                name: "accept".to_owned(),
                value: "text/html".to_owned(),
            }]
        );
        assert_eq!(params.proxy.as_deref(), Some("http://proxy.test:8080"));
        assert!(params.body.is_none());
        assert!(params.handler.is_none());
    }

    #[test]
    fn fetch_request_result_refuses_unknown_fields_and_round_trips() {
        let result = FetchRequestResult {
            status: 200,
            headers: vec![NetFetchHeader {
                name: "content-type".to_owned(),
                value: "text/html".to_owned(),
            }],
            body: NetFetchBody::new(b"<h1>Kettle</h1>".to_vec()),
        };
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(
            serde_json::from_value::<FetchRequestResult>(wire.clone()).unwrap(),
            result
        );
        let mut extra = wire;
        extra["unexpected"] = json!(1);
        assert!(serde_json::from_value::<FetchRequestResult>(extra).is_err());
    }

    /// `CrawlRequestHandleParams` requires both `tier` and `page_id` since
    /// every crawl request is served on a tier with a page (issue 2511).
    #[test]
    fn crawl_request_handle_params_requires_tier_and_page_id() {
        let base = || {
            json!({
                "run_id": "r-1",
                "crawl_request": {
                    "id": "req-1",
                    "url": "https://example.test/",
                    "label": "page",
                    "depth": 0,
                    "method": "GET",
                    "headers": {}
                },
                "attempt": 1,
                "lease_epoch": 1,
                "session": { "id": "sess-1", "proxy_tier": "none", "revalidate": false },
                "tier": "http",
                "page_id": "page-1"
            })
        };
        assert!(serde_json::from_value::<CrawlRequestHandleParams>(base()).is_ok());

        let mut no_tier = base();
        no_tier.as_object_mut().unwrap().remove("tier");
        assert!(serde_json::from_value::<CrawlRequestHandleParams>(no_tier).is_err());

        let mut no_page = base();
        no_page.as_object_mut().unwrap().remove("page_id");
        assert!(serde_json::from_value::<CrawlRequestHandleParams>(no_page).is_err());
    }

    mod fetch_messages_fuzz {
        goodfetch_test_support::fuzz_replay!(
            super::super::fuzz_fetch_request_messages,
            "fuzz/plugin_messages"
        );
    }
}
