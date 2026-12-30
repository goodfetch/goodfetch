//! Provenance recording, secret-hop binding, block formatting, and hop/response
//! helpers shared across fetch tiers (ADRs 0023, 0033, 0040, 0042, 0079, 0118,
//! 0119 and 0139).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::known_certificates::ExceptionKind;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::settings::{Resolved, RunSettings, get_or_default};
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::{CallError, ParsedUrl, named};
use goodfetch_extractor::BuiltIn;
use goodfetch_page::blocks::Block;
use goodfetch_page::{BrowserRun, HeaderPlaceholders};
use goodfetch_protocol::foxhound::crawl::{CRAWL_HANDLE_STATUSES, CrawlRequest};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_REDIRECT_MAX, FETCH_TIER, FetchTier, REDIRECT_MAX_LIMIT,
};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionKind, CertificateExceptionMark, EncodingProvenance, EncodingSource,
    ForcedBy, ResponseOrigin, TierChosen, TierProvenance,
};
use goodfetch_protocol::foxhound::settings::FETCH_BLOCK_CLASSIFICATION;
use goodfetch_protocol::page::{BLOCKED, BlockedDetails, PageResponse};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};
use goodfetch_protocol::site_preferences::{Purpose, ResponseSitePreferences};
use url::Url;

use super::calls::secrets::{bound_headers_meta, check_secret_hop_access, label_settings_error};
use super::http_tier::HttpTier;
use crate::chain::{Following, Skip, Stop, Unfollowed};
use crate::choice::{ENCODING_CALL, TierChoice};
use crate::driver::{FetchFailure, Fetched, Hop, OwnDocument, Transport};
use crate::gate::{ConditionalRevisit, HandOver};

/// Provenance's action for the tier a crawl request's attempt ran on.
const FETCH_TIER_ACTION: &str = "fetch_tier";

/// How an attempt's run came to be on its tier, for its Provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// As its [`TierChoice`] says: forced, or the comparison's choice.
    AsChosen,
    /// One run of a sample of the crawl's sample comparison; on the
    /// browser, the call its cheaper run escalated at, if it did.
    Sample(Option<&'static str>),
    /// An escalation to the browser at this call, which the cheaper tier
    /// could not serve.
    Escalated(&'static str),
    /// The winning run of a race of browser-fetch against a navigation
    /// (`fetch.tier_race`, ADR 0040).
    Raced,
}

/// How `choice` came to fetch an attempt's document, as `how` says (ADR
/// 0023): `forced`, with who forced it, the Run or the Label; `compared`
/// under `auto`, the sample comparison's choice; `sample`, one run of a
/// sample; `escalation` to the browser, naming the call the cheaper tier
/// could not serve; or `race`, the winner of a tier race. It names no
/// client for replayed calls: the attempt that replays them does.
pub fn tier_provenance(choice: &TierChoice, how: Chosen) -> TierProvenance {
    let (chosen, call) = match how {
        Chosen::AsChosen if choice.forced.is_some() => (TierChosen::Forced, None),
        Chosen::AsChosen => (TierChosen::Compared, None),
        Chosen::Sample(call) => (TierChosen::Sample, call),
        Chosen::Escalated(call) => (TierChosen::Escalation, Some(call)),
        Chosen::Raced => (TierChosen::Race, None),
    };
    TierProvenance {
        tier: choice.tier.clone(),
        chosen,
        forced_by: choice.forced.as_ref().map(|forced| {
            if forced.label.is_some() {
                ForcedBy::Label
            } else {
                ForcedBy::Run
            }
        }),
        call: call.map(str::to_owned),
        calls_sent_on: None,
    }
}

/// One attempt's fetch-tier outcome to record in its Run's Provenance log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TierRecord<'a> {
    /// The crawl request's ID.
    pub request_id: &'a str,
    /// Its Label.
    pub label: &'a str,
    /// The tier it ran on and how it came there.
    pub tier: &'a TierProvenance,
    /// Whether the crawl's wall test was skipped for this attempt.
    pub no_wall_test: bool,
    /// The encoding its document was read in, and where it came from (ADR 0119).
    pub encoding: Option<EncodingProvenance>,
    /// The Response recording or Response cache that answered in place of the
    /// network (ADRs 0046 and 0105).
    pub origin: Option<&'a ResponseOrigin>,
    /// The Run's declared `site_preferences.purpose` (ADR 0016).
    pub purpose: Purpose,
    /// The HTTP response-header Site preferences observed on its document's
    /// response (ADRs 0016 and 0086).
    pub site_preferences: Option<&'a ResponseSitePreferences>,
}

/// Records in the Provenance of `trace`, its Run's, the tier in `record` for
/// an attempt of `record.request_id` of `record.label`, as [`tier_provenance`]
/// gives it, and `record.encoding`, the encoding its document was read in, with
/// where it came from (ADR 0119), when it read one; a document the browser read
/// only by its guess, after an escalation at `fetch.encoding`, is recorded as
/// `detected`. Answers that encoding as recorded.
///
/// # Cancel safety
///
/// Dropping the future never stops the line being written once it began.
pub async fn record_tier(trace: &RunTrace, record: TierRecord<'_>) -> Option<EncodingProvenance> {
    let TierRecord {
        request_id,
        label,
        tier,
        no_wall_test,
        encoding,
        origin,
        purpose,
        site_preferences,
    } = record;
    // The browser reads a document only a guess decodes with its own
    // detector (ADR 0119).
    let encoding = if tier.call.as_deref() == Some(ENCODING_CALL) {
        encoding.map(|encoding| EncodingProvenance {
            source: Some(EncodingSource::Detected),
            ..encoding
        })
    } else {
        encoding
    };
    if !trace.logs_provenance() {
        return encoding;
    }
    let mut entry = serde_json::json!({
        "action": FETCH_TIER_ACTION,
        "crawl_request_id": request_id,
        "label": label,
        "tier": tier.tier,
        "chosen": tier.chosen,
        "purpose": purpose,
    });
    if let Some(forced_by) = tier.forced_by {
        entry["forced_by"] = serde_json::json!(forced_by);
    }
    if let Some(encoding) = &encoding {
        entry["encoding"] = serde_json::json!(encoding.encoding);
        if let Some(source) = encoding.source {
            entry["encoding_source"] = serde_json::json!(source);
        }
    }
    if let Some(call) = &tier.call {
        entry["call"] = serde_json::json!(call);
        if call == ENCODING_CALL && encoding.is_none() {
            entry["encoding_source"] = serde_json::json!(EncodingSource::Detected);
        }
    }
    if let Some(calls_sent_on) = &tier.calls_sent_on {
        entry["calls_sent_on"] = serde_json::json!(calls_sent_on);
    }
    if let Some(origin) = origin {
        entry["origin"] = serde_json::json!(origin);
    }
    if no_wall_test {
        entry["no_wall_test"] = serde_json::json!(true);
    }
    if let Some(site_preferences) = site_preferences.filter(|prefs| !prefs.is_empty()) {
        entry["site_preferences"] = serde_json::json!(site_preferences);
    }
    provenance(trace, entry).await;
    encoding
}

/// Records `entry`, one Provenance entry of a Run, such as of a request
/// a fetch tier sent for it, as a line of `trace`, its Run trace's
/// Provenance log; a line that cannot be written is logged and lost.
///
/// # Cancel safety
///
/// Dropping the future never stops a line being written once it began.
async fn provenance(trace: &RunTrace, entry: serde_json::Value) {
    if let Err(error) = trace.provenance(entry).await {
        tracing::warn!(%error, "a Provenance entry of the Run trace cannot be written");
    }
}

/// Provenance's action for a race of a crawl request's tiers.
const TIER_RACE_ACTION: &str = "tier_race";

/// How one run of a tier race ended (ADR 0040).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaceEnd {
    /// Its result passed the Page check and its Label's comparison first.
    Won,
    /// It answered no result that could win.
    Failed,
    /// It was sent, then cancelled once the other won.
    Cancelled,
    /// It was never sent: the other won first, or Usage had none left.
    NotSent,
}

impl RaceEnd {
    /// Its name in Provenance.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Won => "won",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::NotSent => "not_sent",
        }
    }
}

/// How a tier race of one crawl request ran, for its Provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Race<'a> {
    /// The crawl request's ID.
    pub request_id: &'a str,
    /// Its Label.
    pub label: &'a str,
    /// How long after its first request started the navigation was to
    /// start.
    pub after: Duration,
    /// The tier that sent its first request: `browser_fetch` from inside
    /// a Session's browser, `http` from a Session's own transport (#2421).
    pub first_sent_on: FetchTier,
    /// How its first request ended.
    pub first: RaceEnd,
    /// How the navigation ended.
    pub navigation: RaceEnd,
}

/// Records in the Provenance of `trace`, its Run's, how a tier race ran (ADR 0040): its
/// delay, how each run ended, the first request under the name of the tier
/// that sent it, `browser_fetch` or `http`, and which won, that tier,
/// `browser` or none.
///
/// # Cancel safety
///
/// Dropping the future never stops the line being written once it began.
pub async fn record_race(trace: &RunTrace, race: &Race<'_>) {
    let first = race.first_sent_on.as_str();
    let winner = if race.first == RaceEnd::Won {
        Some(first)
    } else if race.navigation == RaceEnd::Won {
        Some(FetchTier::Browser.as_str())
    } else {
        None
    };
    let mut entry = serde_json::json!({
        "action": TIER_RACE_ACTION,
        "crawl_request_id": race.request_id,
        "label": race.label,
        "after_ms": u64::try_from(race.after.as_millis()).unwrap_or(u64::MAX),
        "navigation": race.navigation.as_str(),
        "winner": winner,
    });
    entry[first] = serde_json::Value::from(race.first.as_str());
    provenance(trace, entry).await;
}

/// Refuses a `fetch.redirect.max` outside 1 to 19, as many redirects as
/// the browser follows (ADR 0118), with `setting_invalid`.
pub(super) fn refuse_redirect_max(settings: &Resolved) -> Result<(), CallError> {
    let Some(effective) = settings.effective(&FETCH_REDIRECT_MAX) else {
        return Ok(());
    };
    let max = effective.value.as_u64().unwrap_or_default();
    if (1..=REDIRECT_MAX_LIMIT).contains(&max) {
        return Ok(());
    }
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is {max} in {}, but a fetch follows from 1 to {REDIRECT_MAX_LIMIT} redirects, as many as the browser follows: list a redirect status in `{}` to hand it to the handler unfollowed.",
            named::setting_in(FETCH_REDIRECT_MAX.name, effective.layer),
            effective.layer.as_str(),
            named::setting_in(CRAWL_HANDLE_STATUSES.name, effective.layer),
        ),
        &SettingInvalidDetails {
            key: FETCH_REDIRECT_MAX.name.to_owned(),
            layer: Some(effective.layer),
            reason: format!("expected a count from 1 to {REDIRECT_MAX_LIMIT}, found `{max}`"),
            limit: None,
            fix: None,
        },
    ))
}

/// The tier `fetch.tier` forces and the layer that set it; `None` under
/// `auto`.
pub(super) fn forced(settings: &Resolved) -> Option<(FetchTier, SettingsLayer)> {
    let effective = settings.effective(&FETCH_TIER)?;
    let tier = FetchTier::named(effective.value.as_str()?)?;
    Some((tier, effective.layer))
}

/// Bound before-request Hook Secret placeholders and cross-origin tracking for
/// a crawl request's redirect chain (ADRs 0033, 0042, 0092, 0104 and 0118).
#[derive(Clone)]
pub(super) struct SecretHop {
    placeholders: Arc<HeaderPlaceholders>,
    bound_headers: Arc<[(String, String, SecretReference)]>,
    transport: Arc<dyn Transport>,
    last_origin: url::Origin,
    auth_dropped: bool,
}

impl SecretHop {
    /// Binds `hand_over`'s before-request Hook Secret placeholder headers and
    /// selects the transport for secret-bearing hops.
    pub(super) fn bind(
        run: &BrowserRun,
        hand_over: &HandOver,
        tier: &HttpTier,
        serve_transport: &Arc<dyn Transport>,
        first_url: &Url,
    ) -> Result<Option<Self>, Unfollowed> {
        if !hand_over.has_secret_headers() {
            return Ok(None);
        }
        let effective = run
            .identity
            .settings()
            .map(|settings| settings.resolved().beneath(&hand_over.label_settings))
            .transpose()
            .map_err(|error| Unfollowed::from(Stop::failed(label_settings_error(error))))?;
        let Some(placeholders) = HeaderPlaceholders::bind(
            (&run.identity, &run.keys),
            effective.as_ref(),
            hand_over.secret_headers(),
        )
        .map_err(|error| Unfollowed::from(Stop::failed(error)))?
        else {
            return Ok(None);
        };
        let bound_headers: Arc<[(String, String, SecretReference)]> = Arc::from(
            bound_headers_meta(effective.as_ref(), hand_over.secret_headers()),
        );
        let transport = tier.secret_hop_transport(serve_transport);
        Ok(Some(Self {
            placeholders: Arc::new(placeholders),
            bound_headers,
            transport,
            last_origin: first_url.origin(),
            auth_dropped: false,
        }))
    }

    /// Advances cross-origin tracking for `url` and returns `(self, drop_authorization)`.
    pub(super) fn for_hop(&mut self, url: &Url) -> (Self, bool) {
        let origin = url.origin();
        if origin != self.last_origin {
            self.auth_dropped = true;
            self.last_origin = origin;
        }
        (self.clone(), self.auth_dropped)
    }

    /// Checks access guards (`other_code_may_read`, `tls.accept_invalid_certs`)
    /// and this hop's Secret placeholders against `hop`'s URL (dropping
    /// `Authorization` once a redirect crosses origins; ADRs 0042, 0092, 0104
    /// and 0118), resolves and injects the remaining Secret headers, and
    /// fetches the hop through the bound transport.
    pub(super) async fn fetch(
        &self,
        drop_authorization: bool,
        tier: &HttpTier,
        hop: &mut Hop,
        clock: &Clock,
        own: OwnDocument<'_>,
    ) -> Result<Fetched, FetchFailure> {
        let first = self
            .bound_headers
            .iter()
            .find(|(name, _, _)| {
                !(drop_authorization && name.eq_ignore_ascii_case("authorization"))
            })
            .map(|(_, placeholder, reference)| (placeholder.as_str(), reference));
        check_secret_hop_access(first, &hop.url, tier.secret_hop_access(&hop.url))?;
        self.placeholders
            .admit_for_hop(hop.url.as_str(), drop_authorization)?;
        let mut pairs = std::mem::take(&mut hop.headers).into_pairs();
        self.placeholders
            .apply_to_headers_for_hop(hop.url.as_str(), drop_authorization, &mut pairs)
            .await?;
        hop.headers = crate::headers::Headers::from_pairs(pairs);
        tier.fetch_own_hop(self.transport.as_ref(), hop, clock, own)
            .await
    }
}

/// The first hop of `request`'s fetch.
///
/// # Errors
///
/// `navigation_failed` for a URL that does not parse.
fn first_hop(
    request: &CrawlRequest,
    parsed_url: Option<&ParsedUrl>,
    work: &CountedWork,
) -> Result<Hop, Stop> {
    let url = match parsed_url {
        Some(parsed) => parsed.to_url(),
        None => ParsedUrl::parse_counted(work, &request.url)
            .map(ParsedUrl::into_url)
            .map_err(|error| {
                Stop::failed(CallError::new(
                    &goodfetch_protocol::page::NAVIGATION_FAILED,
                    format!(
                        "The crawl request's URL `{}` does not parse: {error}.",
                        request.url
                    ),
                    &goodfetch_protocol::page::NavigationFailedDetails {
                        url: Some(request.url.clone()),
                        error: None,
                    },
                ))
            })?,
    };
    Ok(Hop {
        url,
        method: http::Method::from_bytes(request.method.as_str().as_bytes())
            .unwrap_or(http::Method::GET),
        headers: request
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        body: request
            .body
            .as_ref()
            .map(|body| Bytes::copy_from_slice(body.bytes())),
        // A crawl request is a read whatever its method (ADR 0106).
        read: true,
    })
}

/// The Provenance mark of the exception `used`.
pub(super) fn mark(used: &ExceptionUsed) -> CertificateExceptionMark {
    CertificateExceptionMark {
        kind: match used.kind {
            ExceptionKind::Any => CertificateExceptionKind::Any,
            ExceptionKind::TrustOnFirstUse => CertificateExceptionKind::TrustOnFirstUse,
        },
        spki_sha256: used.certificate.to_string(),
    }
}

/// Whether the Run `run` reads its documents for a Block cause, its
/// `fetch.block_classification` (ADR 0138).
pub(super) fn classifies_blocks(run: &RunIdentity) -> bool {
    get_or_default(
        run.settings().map(RunSettings::resolved),
        &FETCH_BLOCK_CLASSIFICATION,
    )
}

/// The `blocked` a crawl request whose document `response` answered,
/// received at `received`, ends with for `block`: its cause, URL, status
/// and the time the site's `Retry-After` asks for (ADR 0079).
pub(super) fn blocked(
    block: Block,
    response: &PageResponse,
    received: std::time::SystemTime,
) -> CallError {
    let retry_after = response
        .headers
        .get("retry-after")
        .map(|value| {
            retry_after::read(
                value,
                response.headers.get("date").map(String::as_str),
                received,
            )
        })
        .and_then(|asked| match asked {
            RetryAfter::Until(until) => Some(until),
            RetryAfter::NoWait | RetryAfter::Unparsable => None,
        });
    CallError::new(
        &BLOCKED,
        format!(
            "The document of `{}`, answered with {}, is a block, `{}`: {} (rule `{}`). Its fetch tier is forced, so the request is not moved to the browser.",
            response.url,
            response.status,
            block.cause.as_str(),
            block.cause.description(),
            block.rule,
        ),
        &BlockedDetails {
            cause: block.cause,
            url: response.url.clone(),
            status: Some(response.status),
            retry_after,
        },
    )
}

/// The main-content step a page of `run` is signed with, the one its
/// formats read its main content with: the page crate's one resolver, given
/// its Label's `content.extractor`, `label` (ADR 0138; spec #2164).
pub(super) fn chosen_extractor(
    run: &RunIdentity,
    label: Option<BuiltIn>,
) -> goodfetch_extractor::Chosen {
    goodfetch_page::extractor::served(run.settings().map(RunSettings::resolved), label)
}

/// Builds the initial hop and redirect-following settings for `request` on
/// `tier`, attaching conditional revisit validators when present (ADR 0139).
pub(super) fn prepare_serve_hop(
    tier: &HttpTier,
    request: &CrawlRequest,
    parsed_url: Option<&ParsedUrl>,
    hand_over: &HandOver,
    work: &CountedWork,
) -> Result<(Hop, Following), Unfollowed> {
    let mut hop = first_hop(request, parsed_url, work)?;
    let mut following = tier.following().clone();
    following.handled.clone_from(&hand_over.handle_statuses);
    if let Some(validators) = &hand_over.conditional_revisit {
        validators.apply(&mut hop, &mut following);
    }
    Ok((hop, following))
}

/// Builds the `skipped` (`content_type`) error when `url` answered a type its
/// Label's `crawl.content_types` does not accept (ADR 0119).
pub(super) fn unaccepted_content_type(
    url: &Url,
    refused: &str,
    redirects: Vec<crate::chain::Redirected>,
) -> Unfollowed {
    Unfollowed {
        stop: Stop::Skipped(Skip {
            reason: SkipReason::ContentType,
            message: format!(
                "`{url}` answered `{refused}`, which its Label's `crawl.content_types` does not list: its body was not read."
            ),
        }),
        redirects: redirects.into(),
    }
}

impl ConditionalRevisit {
    /// Sending validators and accepting an unchanged reply are one decision
    /// for both Page and feed revisits (ADR 0139).
    pub(super) fn apply(&self, hop: &mut Hop, following: &mut Following) {
        following.conditional_revisit = true;
        if let Some(etag) = &self.etag
            && !hop.headers.contains("if-none-match")
        {
            hop.headers.push("if-none-match", etag.clone());
        }
        if let Some(last_modified) = &self.last_modified
            && !hop.headers.contains("if-modified-since")
        {
            hop.headers.push("if-modified-since", last_modified.clone());
        }
    }
}

/// The response from `url` with `status` and `headers`, whose body
/// `response.body` reads under `request_id`, as a call answers it: its
/// headers joined by name, as the browser joins them.
pub(in crate::tiers) fn page_response(
    url: &Url,
    status: u16,
    received: crate::headers::Headers,
    request_id: String,
) -> PageResponse {
    let mut headers = BTreeMap::<String, String>::new();
    for (name, value) in received {
        headers
            .entry(name)
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(&value);
            })
            .or_insert(value);
    }
    PageResponse {
        url: url.to_string(),
        status,
        status_text: http::StatusCode::from_u16(status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or_default()
            .to_owned(),
        headers,
        encoding: None,
        request_id,
        from_service_worker: false,
        redirect_chain: Vec::new(),
    }
}
