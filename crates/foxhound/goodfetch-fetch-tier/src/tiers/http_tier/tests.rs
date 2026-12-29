#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive async HttpTier resolution and fetches on Tokio runtime"
)]

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::browser_cache::BuildPlatform;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::dns::{HostMapping, ResolverSource};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::settings::{Layers, Resolved, resolve};
use goodfetch_engine::sync::StateOwner;
use goodfetch_engine::tls::{CertificateExceptions, Trust};
use goodfetch_page::document_request::DocumentRequest;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::warc::WarcContent;
use goodfetch_protocol::page::SessionId;
use rstest::rstest;
use url::Url;

use super::{HopPurpose, HttpTier, PageRequestTransport};
use crate::driver::{Body, FetchBounds, Hop, Reuse, Sending, Sent, Transport, fetch};
use crate::headers::Headers;
use crate::sync::Mutex;
use crate::transports::{TransportConfig, TransportIdentity};
use crate::warc::WarcCapture;

struct EmptyBody;

impl Body for EmptyBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(async { Ok(None) })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedHop {
    path: String,
    cookie: Option<String>,
    accept_language: Option<String>,
}

struct RecordingTransport {
    seen: Arc<Mutex<Vec<RecordedHop>>>,
}

impl RecordingTransport {
    fn new() -> (Self, Arc<Mutex<Vec<RecordedHop>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                seen: Arc::clone(&seen),
            },
            seen,
        )
    }
}

impl Transport for RecordingTransport {
    fn tier(&self) -> FetchTier {
        FetchTier::Http
    }

    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path().to_owned();
        let cookie = hop.headers.get("cookie").map(str::to_owned);
        let accept_language = hop.headers.get("accept-language").map(str::to_owned);
        self.seen.lock().push(RecordedHop {
            path: path.clone(),
            cookie,
            accept_language,
        });
        let mut headers = Headers::new();
        headers.push("content-type", "text/plain");
        if path == "/set-cookie" {
            headers.push("set-cookie", "sid=from-server; Path=/");
        }
        Box::pin(async move {
            Ok(Sent {
                status: 200,
                headers,
                body: Box::new(EmptyBody),
                reused: false,
                decoded: false,
                certificate_exception: None,
                custom_tls: false,
                origin: None,
                forwarded: false,
            })
        })
    }

    fn presents(&self, _url: &Url) -> Headers {
        let mut headers = Headers::new();
        headers.push("accept-language", "en-US");
        headers
    }
}

fn browser_run_tier() -> (HttpTier, FetchBounds, Arc<Mutex<Vec<RecordedHop>>>) {
    let resolved: Resolved =
        resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let cfg = TransportConfig {
        trust: Trust::default_roots(),
        exceptions: CertificateExceptions::default(),
        client_certificates: None,
        proxy: None,
        egress: Policy::new(&["*"], &[] as &[&str])
            .unwrap()
            .with_private_ranges(&["127.0.0.1"])
            .unwrap(),
        resolve: HostMapping::default(),
        clock: Clock::system(),
        resolver: ResolverSource::system(),
        local: None,
        delays: Delays::default(),
    };
    let doc = DocumentRequest::of_build("141.0.7390.54-linux64", BuildPlatform::LinuxX64).unwrap();
    let (mut tier, bounds) =
        HttpTier::with_config(&resolved, cfg, Some(TransportIdentity::Browser(doc)));
    let (transport, seen) = RecordingTransport::new();
    tier.with_test_transport(Arc::new(transport));
    (tier, bounds, seen)
}

fn make_warc(content: WarcContent, clock: Clock) -> WarcCapture {
    let masks = Masks::new();
    WarcCapture::new(
        content,
        masks.for_run(Redaction::On),
        clock,
        StateOwner::new(|| {}),
    )
}

#[derive(Clone, Copy, Debug)]
enum PurposeCase {
    DeferredDocument,
    Ordinary,
    Source,
    SecretCrawlDocument,
    PageRequestStandard,
    PageRequestBypassBackend,
    PageRequestSecret,
    SiteFile,
}

impl PurposeCase {
    fn captures_under(self, content: Option<WarcContent>) -> usize {
        match content {
            None => 0,
            Some(WarcContent::All) => 1,
            Some(WarcContent::Documents) => usize::from(matches!(
                self,
                Self::DeferredDocument | Self::SecretCrawlDocument
            )),
        }
    }
}

#[tokio::test]
async fn of_session_with_none_locale_clears_prior_session_accept_language_across_transports() {
    let (run_tier, _bounds, seen) = browser_run_tier();
    let sid = SessionId("s-locale-clear".to_owned());
    let url = Url::parse("http://127.0.0.1/check").unwrap();
    let clock = Clock::system();

    let with_fr = run_tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .expect("of_session with fr-FR succeeds")
        .keeping_cookies_of(&sid);
    assert_eq!(
        with_fr
            .engine_transport()
            .presents(&url)
            .get("accept-language"),
        Some("fr-FR")
    );

    // Rebinding the Session with `locale: None` must explicitly clear the prior
    // `fr-FR` override across ordinary, deferred, engine, secret, and
    // `without_backend` transports.
    let cleared = with_fr
        .of_session(&sid, None, None, None)
        .expect("of_session with None locale succeeds");

    cleared
        .fetch_hop(&Hop::get(url.clone()), &clock)
        .await
        .unwrap();
    let (deferred, _) = cleared.deferred_transport(cleared.following());
    let engine = cleared.engine_transport();
    let secret_pr = cleared.secret_page_request_transport();
    let secret_hop = cleared.secret_hop_transport(&engine);
    let no_backend = cleared.without_backend().engine_transport();

    assert_eq!(
        seen.lock()
            .last()
            .and_then(|hop| hop.accept_language.as_deref()),
        Some("en-US"),
        "ordinary fetch_hop must clear prior Accept-Language when locale is None"
    );
    assert_eq!(
        deferred.presents(&url).get("accept-language"),
        Some("en-US")
    );
    assert_eq!(engine.presents(&url).get("accept-language"), Some("en-US"));
    assert_eq!(
        secret_pr.presents(&url).get("accept-language"),
        Some("en-US")
    );
    assert_eq!(
        secret_hop.presents(&url).get("accept-language"),
        Some("en-US")
    );
    assert_eq!(
        no_backend.presents(&url).get("accept-language"),
        Some("en-US")
    );
}

/// Parameterized `(TierConfig, HopPurpose)` matrix verifying stage composition
/// (`WithLocale`, `WithJar`, `WarcCapture`) and zero WARC double-wrapping
/// across every hop purpose (spec #5181 / #5183).
#[rstest]
#[case::deferred_docs_locale_cookies(
    Some("de-DE"),
    true,
    Some(WarcContent::Documents),
    PurposeCase::DeferredDocument
)]
#[case::deferred_all_locale_cookies(
    Some("de-DE"),
    true,
    Some(WarcContent::All),
    PurposeCase::DeferredDocument
)]
#[case::ordinary_docs_no_warc(
    Some("fr-FR"),
    true,
    Some(WarcContent::Documents),
    PurposeCase::Ordinary
)]
#[case::ordinary_all_captures_once(
    Some("fr-FR"),
    true,
    Some(WarcContent::All),
    PurposeCase::Ordinary
)]
#[case::source_all_captures_once(None, true, Some(WarcContent::All), PurposeCase::Source)]
#[case::secret_crawl_docs_captures_once(
    Some("ja-JP"),
    true,
    Some(WarcContent::Documents),
    PurposeCase::SecretCrawlDocument
)]
#[case::secret_crawl_all_captures_once(
    Some("ja-JP"),
    true,
    Some(WarcContent::All),
    PurposeCase::SecretCrawlDocument
)]
#[case::page_req_standard_docs_no_warc(
    Some("es-ES"),
    false,
    Some(WarcContent::Documents),
    PurposeCase::PageRequestStandard
)]
#[case::page_req_bypass_all_captures_once(
    Some("es-ES"),
    true,
    Some(WarcContent::All),
    PurposeCase::PageRequestBypassBackend
)]
#[case::page_req_secret_docs_no_warc(
    Some("it-IT"),
    true,
    Some(WarcContent::Documents),
    PurposeCase::PageRequestSecret
)]
#[case::page_req_secret_all_captures_once(
    Some("it-IT"),
    true,
    Some(WarcContent::All),
    PurposeCase::PageRequestSecret
)]
#[case::site_file_docs_no_warc(
    Some("pt-BR"),
    true,
    Some(WarcContent::Documents),
    PurposeCase::SiteFile
)]
#[case::site_file_all_captures_once(
    Some("pt-BR"),
    true,
    Some(WarcContent::All),
    PurposeCase::SiteFile
)]
#[case::site_file_no_warc_no_cookies(None, false, None, PurposeCase::SiteFile)]
#[tokio::test]
async fn hop_purpose_resolver_composes_locale_cookies_and_warc_without_double_wrapping(
    #[case] locale: Option<&str>,
    #[case] with_cookies: bool,
    #[case] warc_content: Option<WarcContent>,
    #[case] purpose: PurposeCase,
) {
    let (run_tier, bounds, seen) = browser_run_tier();
    let clock = Clock::system();
    let sid = SessionId("s-matrix".to_owned());

    // Seed cookie when cookies are active.
    let mut tier = run_tier
        .of_session(&sid, None, None, locale)
        .expect("of_session succeeds");
    if with_cookies {
        tier = tier.keeping_cookies_of(&sid);
        tier.fetch_hop(
            &Hop::get(Url::parse("http://127.0.0.1/set-cookie").unwrap()),
            &clock,
        )
        .await
        .unwrap();
    }

    let capture = warc_content.map(|content| make_warc(content, clock));
    if let Some(cap) = &capture {
        tier = tier.with_warc_capture(cap.clone());
    }

    let target = Url::parse("http://127.0.0.1/target").unwrap();
    let deferred_stores = crate::cached::DeferredStores::default();
    let serve_transport = tier.engine_transport();
    let following = tier.following();
    let resolved = match purpose {
        PurposeCase::DeferredDocument => tier.resolve_transport(HopPurpose::DeferredDocument {
            following,
            deferred: &deferred_stores,
        }),
        PurposeCase::Ordinary => tier.resolve_transport(HopPurpose::Ordinary),
        PurposeCase::Source => tier.resolve_transport(HopPurpose::Source { following }),
        PurposeCase::SecretCrawlDocument => {
            tier.resolve_transport(HopPurpose::SecretCrawlDocument {
                serve_transport: &serve_transport,
            })
        }
        PurposeCase::PageRequestStandard => {
            tier.resolve_transport(HopPurpose::PageRequest(PageRequestTransport::Standard))
        }
        PurposeCase::PageRequestBypassBackend => {
            tier.resolve_transport(HopPurpose::PageRequest(PageRequestTransport::BypassBackend))
        }
        PurposeCase::PageRequestSecret => {
            tier.resolve_transport(HopPurpose::PageRequest(PageRequestTransport::Secret))
        }
        PurposeCase::SiteFile => tier.resolve_transport(HopPurpose::SiteFile),
    };

    fetch(resolved.as_ref(), &Hop::get(target), &bounds, &clock)
        .await
        .unwrap();

    let last = seen.lock().last().cloned().expect("hop recorded");
    assert_eq!(last.path, "/target");
    assert_eq!(
        last.accept_language.as_deref(),
        Some(locale.unwrap_or("en-US"))
    );
    assert_eq!(
        last.cookie.as_deref(),
        with_cookies.then_some("sid=from-server")
    );
    if let Some(cap) = capture {
        assert_eq!(
            cap.take().len(),
            purpose.captures_under(warc_content),
            "WARC capture count must match purpose without double-wrapping"
        );
    }
}

/// Every builder call order of `of_session`, `keeping_cookies_of`,
/// `with_warc_capture`, and `without_backend` yields the same resolved
/// stage stack, header presentation, single WARC capture, and value-keyed
/// Session `WithJar` reuse (spec #5181 / #5183).
#[rstest]
#[case::session_cookies_warc_nobackend(0)]
#[case::cookies_session_warc_nobackend(1)]
#[case::warc_cookies_nobackend_session(2)]
#[case::nobackend_warc_session_cookies(3)]
#[tokio::test]
async fn builder_call_orders_yield_identical_stage_composition_and_cache_reuse(#[case] order: u8) {
    let (run_tier, bounds, seen) = browser_run_tier();
    let clock = Clock::system();
    let sid = SessionId("s-order".to_owned());
    let capture = make_warc(WarcContent::All, clock);

    let tier = match order {
        0 => run_tier
            .of_session(&sid, None, None, Some("fr-FR"))
            .unwrap()
            .keeping_cookies_of(&sid)
            .with_warc_capture(capture.clone())
            .without_backend(),
        1 => run_tier
            .keeping_cookies_of(&sid)
            .of_session(&sid, None, None, Some("fr-FR"))
            .unwrap()
            .with_warc_capture(capture.clone())
            .without_backend(),
        2 => run_tier
            .with_warc_capture(capture.clone())
            .keeping_cookies_of(&sid)
            .without_backend()
            .of_session(&sid, None, None, Some("fr-FR"))
            .unwrap(),
        _ => run_tier
            .without_backend()
            .with_warc_capture(capture.clone())
            .of_session(&sid, None, None, Some("fr-FR"))
            .unwrap()
            .keeping_cookies_of(&sid),
    };

    // Baseline tier built in canonical order without WARC shares the same
    // value-keyed `WithJar` entry inside `Jars`.
    let canonical_no_warc = run_tier
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap()
        .keeping_cookies_of(&sid);
    let reverse_no_warc = run_tier
        .keeping_cookies_of(&sid)
        .of_session(&sid, None, None, Some("fr-FR"))
        .unwrap();
    assert!(Arc::ptr_eq(
        &canonical_no_warc.engine_transport(),
        &reverse_no_warc.engine_transport()
    ));

    // `deferred_transport` and `engine_transport` share the single `WarcTap`
    // under `WarcContent::All` and never double-capture.
    let (deferred, _) = tier.deferred_transport(tier.following());
    assert!(Arc::ptr_eq(&tier.engine_transport(), &deferred));

    let set_url = Url::parse("http://127.0.0.1/set-cookie").unwrap();
    let next_url = Url::parse("http://127.0.0.1/next").unwrap();
    fetch(deferred.as_ref(), &Hop::get(set_url), &bounds, &clock)
        .await
        .unwrap();
    tier.fetch_hop(&Hop::get(next_url), &clock).await.unwrap();

    assert_eq!(capture.take().len(), 2);
    assert_eq!(
        *seen.lock(),
        vec![
            RecordedHop {
                path: "/set-cookie".to_owned(),
                cookie: None,
                accept_language: Some("fr-FR".to_owned()),
            },
            RecordedHop {
                path: "/next".to_owned(),
                cookie: Some("sid=from-server".to_owned()),
                accept_language: Some("fr-FR".to_owned()),
            },
        ]
    );
}
