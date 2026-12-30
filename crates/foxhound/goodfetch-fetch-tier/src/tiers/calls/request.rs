//! `page.request` handling on document-served and `light_browser` pages
//! (ADRs 0067, 0086, 0093 and 0106): validates headers and redirect bounds,
//! sends each hop over the Session's HTTP transport through the attempt's
//! navigation gate, stores the body for `response.body`, and translates
//! gate/redirect refusals.

use std::sync::Arc;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_engine::hostile_input::check_headers;
use goodfetch_engine::run_files::RunFiles;
use goodfetch_engine::{CallError, named};
use goodfetch_page::page_value::{DocumentResponse, NavigationGate};
use goodfetch_protocol::page::request::{MAX_REDIRECTS, PAGE_REQUEST, PageRequestParams};
use goodfetch_protocol::page::{
    NAVIGATION_FAILED, NavigationFailedDetails, PageId, PageResponse, RedirectLimit,
    SITE_PREFERENCES_REFUSED, SitePreferencesRefusedDetails, TOO_MANY_REDIRECTS,
    TooManyRedirectsDetails,
};
use goodfetch_protocol::settings::{SETTING_INVALID, SettingInvalidDetails, SettingsLayer};
use url::Url;

use super::super::http_auth::HttpAuth;
use super::super::http_tier::{HttpTier, PageRequestTransport};
use super::super::provenance::page_response;
use super::super::served::{Served as ServedState, ServedPage};
use super::{leased, secrets};
use crate::driver::{FetchFailure, Fetched, Hop};
use crate::gate::{self, Gate, HandOver};
use crate::redirects;

/// `page.request` from the served page `page_id`, sent on its tier's HTTP
/// transport through the navigation gate of the attempt the page belongs
/// to, following up to its count of redirects as Fetch does, each hop
/// through the gate and checking that attempt's lease first; its
/// response's body is kept for `response.body`.
pub(in crate::tiers) async fn request(
    tiers: &ServedState,
    page_id: &PageId,
    page: Arc<ServedPage>,
    params: PageRequestParams,
) -> Result<PageResponse, CallError> {
    let files = page.document().run.files.clone();
    let fetched = sent(&page, &params).await?;
    // Its answer changes the page, which would copy it while this call
    // held it.
    drop(page);
    answered(tiers, page_id, &files, fetched, None).await
}

/// What a request `params` of the served page `page` was answered, its
/// redirects followed as `page.request` follows them, with Fetch's method,
/// body and header rules, each hop through the navigation gate of the
/// page's own attempt, and sent only while that attempt's lease holds.
///
/// # Errors
///
/// As [`request`]'s: `header_value_invalid` for a header no request may
/// send, `egress_refused` for a hop the Run's egress policy refuses,
/// `site_preferences_refused` for a hop the gate refuses or a response
/// whose AI-use signals refuse the Run's Purpose, and `attempt_ended` once
/// the attempt's lease ended.
pub(super) async fn sent(
    page: &ServedPage,
    params: &PageRequestParams,
) -> Result<Fetched, CallError> {
    sent_with(&page.document().run, page.hand_over(), page.http(), params).await
}

pub(super) async fn sent_with(
    run: &Arc<goodfetch_page::BrowserRun>,
    hand_over: &Arc<HandOver>,
    http: &HttpTier,
    params: &PageRequestParams,
) -> Result<Fetched, CallError> {
    let max_redirects = params.max_redirects.unwrap_or(MAX_REDIRECTS);
    if max_redirects > MAX_REDIRECTS {
        return Err(CallError::new(
            &SETTING_INVALID,
            format!(
                "`{}` is {max_redirects}, above {MAX_REDIRECTS}, the most redirects a request follows",
                named::parameter("max_redirects")
            ),
            &SettingInvalidDetails {
                key: "max_redirects".to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: format!("{max_redirects} is above {MAX_REDIRECTS}"),
                limit: None,
                fix: None,
            },
        ));
    }
    let gate = Gate::new(Arc::clone(hand_over));
    let Asked {
        url,
        method,
        headers,
        body,
    } = asked(params)?;
    let request_secrets =
        secrets::RequestSecrets::bind(run, &hand_over.label_settings, params, body.as_ref())?;
    let http_auth = HttpAuth::bind(run, &hand_over.label_settings, http)?;
    let mut hop = Hop {
        url,
        read: Hop::idempotent(&method),
        method,
        headers,
        body,
    };
    let mut chain = vec![hop.url.to_string()];
    loop {
        let fetched = send_hop(
            run,
            hand_over,
            &gate,
            http,
            &hop,
            request_secrets.as_ref(),
            http_auth.as_ref(),
        )
        .await?;
        match location(&fetched) {
            // A count of 0 answers the 3xx itself.
            Some(_) if max_redirects == 0 => {}
            Some(next) => {
                if chain.len() > usize::try_from(max_redirects).unwrap_or(usize::MAX) {
                    return Err(too_many_redirects(&chain, max_redirects));
                }
                // Fetch's method rule: a 303 turns any method but `HEAD`
                // into a `GET`, and a 301 or 302 a `POST`, dropping the
                // body and its headers; `Authorization` is removed once a
                // hop goes to another origin (the `redirects` module).
                let to_get = (fetched.status == 303 && hop.method != http::Method::HEAD)
                    || (matches!(fetched.status, 301 | 302) && hop.method == http::Method::POST);
                hop = redirects::hop_to(&hop, next, to_get);
                hop.read = Hop::idempotent(&hop.method);
                chain.push(hop.url.to_string());
                continue;
            }
            None => {}
        }
        gate.judge_document(&DocumentResponse {
            url: fetched.url.as_str(),
            status: fetched.status,
            headers: fetched.headers.as_pairs(),
            body: &fetched.body,
        })
        .await
        .map_err(|refusal| refused(fetched.url.as_str(), &refusal))?;
        return Ok(fetched);
    }
}

/// Admits, sends, and records latency for one hop of a served page's
/// `page.request` (ADRs 0086 and 0106; #1621).
async fn send_hop(
    run: &Arc<goodfetch_page::BrowserRun>,
    hand_over: &Arc<HandOver>,
    gate: &Gate,
    http: &HttpTier,
    hop: &Hop,
    request_secrets: Option<&secrets::RequestSecrets>,
    http_auth: Option<&HttpAuth>,
) -> Result<Fetched, CallError> {
    leased(hand_over, PAGE_REQUEST.name)?;
    // Enforce access guards (`other_code_may_read`, `tls.accept_invalid_certs`)
    // and bound domains on every surviving Secret placeholder before DNS/egress,
    // politeness permits, or secret resolution (ADRs 0042, 0092 and 0104).
    if let Some(request_secrets) = request_secrets {
        request_secrets.admit_for_hop(
            &hop.url,
            hop.body.is_some(),
            http.secret_hop_access(&hop.url),
        )?;
    }
    // The Run's egress policy judges the hop before anything is sent
    // for it, robots.txt included (spec #565).
    hand_over
        .of_run
        .address_check(&hop.url)
        .await
        .map_err(|refused| refused.error())?;
    let permit = {
        let _waiting = hand_over.lease.permit_wait(hop.url.as_str());
        gate.admitted(&hop.url)
            .await
            .map_err(|refusal| refused(hop.url.as_str(), &gate::refusal(refusal)))?
    };
    // The wait for the permit may outlast the lease.
    leased(hand_over, PAGE_REQUEST.name)?;
    // Resolve surviving Secret placeholders onto a per-hop wire clone so
    // redirect state and latency recording never hold plaintext Secrets.
    let mut wire_hop;
    let hop_to_send = if let Some(request_secrets) = request_secrets {
        wire_hop = hop.clone();
        request_secrets.apply_to_hop(&mut wire_hop).await?;
        leased(hand_over, PAGE_REQUEST.name)?;
        &wire_hop
    } else {
        hop
    };
    // Record the hop's send for every run sharing its domain key before
    // it leaves (ADR 0086; #1621).
    hand_over.sent(hop.url.as_str(), false).await?;
    // Each hop marks the attempt's send window before it goes out
    // (ADR 0106).
    run.send_window
        .sending(Some(hand_over.lease.as_ref()), PAGE_REQUEST.name)
        .await?;
    // A Secret-bearing `page.request` (or one to a host covered by
    // `session.http_credentials`) bypasses any Fetch backend and the
    // Response cache (unless replaying); an Effect bypasses any Fetch backend
    // (ADRs 0033, 0092, 0104 and 0106).
    let transport_mode =
        if request_secrets.is_some() || http_auth.is_some_and(|auth| auth.covers(&hop.url)) {
            PageRequestTransport::Secret
        } else if run.send_window.in_effect() {
            PageRequestTransport::BypassBackend
        } else {
            PageRequestTransport::Standard
        };
    let sent = run.identity.clock().now();
    let fetched = http
        .send_page_request(hop_to_send, &run.identity.clock(), transport_mode)
        .await;
    let fetched = match fetched {
        Ok(fetched) => match http_auth {
            Some(auth) => {
                auth.retry_if_challenged(run, http, hop_to_send, fetched, |wire_hop| async move {
                    leased(hand_over, PAGE_REQUEST.name)?;
                    hand_over.sent(wire_hop.url.as_str(), false).await?;
                    run.send_window
                        .sending(Some(hand_over.lease.as_ref()), PAGE_REQUEST.name)
                        .await?;
                    http.send_page_request(
                        &wire_hop,
                        &run.identity.clock(),
                        PageRequestTransport::Secret,
                    )
                    .await
                    .map_err(FetchFailure::into_error)
                })
                .await
            }
            None => Ok(fetched),
        },
        Err(failure) => Err(failure.into_error()),
    };
    drop(permit);
    let fetched = fetched?;
    hand_over
        .of_run
        .answered(hop, run.identity.clock().now().duration_since(sent))
        .await;
    Ok(fetched)
}

/// What a `page.request` asks for: its first hop's URL, method, headers and
/// body.
struct Asked {
    url: Url,
    method: http::Method,
    headers: crate::headers::Headers,
    body: Option<Bytes>,
}

/// What `params` ask for.
///
/// # Errors
///
/// `navigation_failed` for a URL, a method or a body that does not read,
/// and `header_value_invalid` for a header value holding a CR, an LF or a
/// NUL, before anything is sent (ADR 0067).
fn asked(params: &PageRequestParams) -> Result<Asked, CallError> {
    let url = Url::parse(&params.url).map_err(|error| failed(&params.url, &error))?;
    check_headers(
        params
            .headers
            .iter()
            .flatten()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
    .map_err(|refused| refused.error())?;
    let method = params
        .method
        .as_deref()
        .map(|method| http::Method::from_bytes(method.to_ascii_uppercase().as_bytes()))
        .transpose()
        .map_err(|error| failed(&params.url, &error))?
        .unwrap_or(http::Method::GET);
    let headers = params
        .headers
        .iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let body = params
        .post_data
        .as_ref()
        .map(|data| BASE64.decode(data.as_bytes()).map(Bytes::from))
        .transpose()
        .map_err(|error| failed(&params.url, &error))?;
    Ok(Asked {
        url,
        method,
        headers,
        body,
    })
}

/// Where the redirect `fetched` answers leads, for a redirect status with
/// a `Location` that names an HTTP(S) URL.
fn location(fetched: &Fetched) -> Option<Url> {
    if !matches!(fetched.status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    fetched
        .headers
        .get("location")
        .and_then(|to| fetched.url.join(to).ok())
        .filter(|to| matches!(to.scheme(), "http" | "https"))
}

/// The response `fetched` a `page.request` or handler navigation of the
/// served page `page_id` got, as the call answers it, its body kept in
/// `files`, its Run's, for `response.body`. When the caller already decoded
/// `fetched` as a document, `document_encoding` supplies its resolved WHATWG
/// encoding hint (ADR 0119).
pub(super) async fn answered(
    tiers: &ServedState,
    page_id: &PageId,
    files: &RunFiles,
    fetched: Fetched,
    document_encoding: Option<&str>,
) -> Result<PageResponse, CallError> {
    let request_id = tiers.next_request(page_id);
    let stored = files
        .store_body(
            fetched.body,
            goodfetch_engine::run_files::BodyEncodingHint::new(
                document_encoding,
                fetched.headers.get("content-type"),
            ),
        )
        .await
        .map_err(|error| failed(fetched.url.as_str(), &error))?;
    tiers.keep_body(page_id, &request_id, stored);
    Ok(page_response(
        &fetched.url,
        fetched.status,
        fetched.headers,
        request_id,
    ))
}

/// `navigation_failed` for a request to `url` that could not be sent.
pub(super) fn failed(url: &str, error: &impl std::fmt::Display) -> CallError {
    CallError::new(
        &NAVIGATION_FAILED,
        format!("The request to {url} could not be sent: {error}."),
        &NavigationFailedDetails {
            url: Some(url.to_owned()),
            error: None,
        },
    )
}

/// The error of the request to `url` the gate refused: `egress_refused`,
/// `site_preferences_refused`, or `response_limit_exceeded` when a file of
/// the preferences passed a limit.
pub(super) fn refused(url: &str, refusal: &goodfetch_page::page_value::Refusal) -> CallError {
    use goodfetch_page::page_value::Refusal;
    match refusal {
        Refusal::Preference { reason, message } => CallError::new(
            &SITE_PREFERENCES_REFUSED,
            format!("the site's preferences refused {url}: {message}"),
            &SitePreferencesRefusedDetails {
                url: url.to_owned(),
                reason: *reason,
            },
        ),
        Refusal::PastALimit(limit) => limit.error(),
        Refusal::NotRecorded(missing) => missing.to_call_error(),
        Refusal::Egress(refused) => refused.error(),
        Refusal::Aborted { message } => CallError::new(
            &goodfetch_protocol::page::NAVIGATION_FAILED,
            message.clone(),
            &goodfetch_protocol::page::NavigationFailedDetails {
                url: Some(url.to_owned()),
                error: Some("net::ERR_ABORTED".to_owned()),
            },
        ),
        Refusal::Withheld(error) => error.0.clone(),
    }
}

/// `too_many_redirects` for `chain`, past `max_redirects`.
fn too_many_redirects(chain: &[String], max_redirects: u32) -> CallError {
    let first = chain.first().cloned().unwrap_or_default();
    CallError::new(
        &TOO_MANY_REDIRECTS,
        format!(
            "the request to {first} was redirected again after {max_redirects} redirects, past its `{}`",
            named::parameter("max_redirects")
        ),
        &TooManyRedirectsDetails {
            url: first.clone(),
            hops: chain.iter().skip(1).cloned().collect(),
            limit: RedirectLimit::Option {
                name: "max_redirects".to_owned(),
                count: max_redirects,
            },
        },
    )
}
