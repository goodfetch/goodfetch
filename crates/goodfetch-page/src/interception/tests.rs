//! The interception's sides, without a browser: what a page's end takes
//! out of its Session's, what a replacement of its request part ends, and
//! where a handler's failure waits; and the headers step 7 sends a request
//! on with when its Session signs.
use std::sync::Arc;

use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering, StaticAtomicU16};

use futures_util::FutureExt as _;
use goodfetch_clean_up_rules::matching::ResourceKind;
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_engine::CallError;
use goodfetch_engine::egress::{Policy, RequestKind};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::request_signing::{RequestSigner, SignatureProfile};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::route::{RouteEnded, RouteId, UrlMatcher};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_test_support::{TestEnv, runtime};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use super::navigations::PendingNavigation;
use super::{
    Answer, DeferredFrames, EngineRequests, Interception, Learned, LeftFailure, Overrides,
    PageInterception, PageState, Scope, SessionInterception, steps,
};
use crate::cdp::{PausedId, RequestHeaders};
use crate::live_run::LiveRun;
use crate::page_value::Permit;

/// The interception state of a page or a service worker of the Session
/// whose side is `session`: its handlers' failures wait in `failure`, the
/// page's own slot, or its Session's for a worker.
pub(crate) fn state_of(session: &SessionInterception, failure: Option<LeftFailure>) -> PageState {
    PageState {
        routes: Arc::default(),
        session: Arc::clone(&session.routes),
        own_settings: session.own_settings.clone(),
        failure: failure.unwrap_or_else(|| Arc::clone(&session.failure)),
        session_failure: Arc::clone(&session.failure),
        cosmetic: None,
        engine_requests: EngineRequests {
            policy: Policy::new(&["*"], &[] as &[&str]).expect("invariant: `*` is a host pattern"),
            blocking: steps::Blocking {
                never_block: Arc::new(NeverBlock::new()),
                lists: None,
                choices: goodfetch_clean_up_rules::matching::Choices::default(),
                work: goodfetch_counted_work::CountedWork::default(),
            },
            signing: None,
            send_gpc_header: false,
            caching: session.caching.clone(),
            trace: None,
        },
        navigation: PendingNavigation::default(),
        navigating: None,
        files: Mutex::new(None),
        own: Mutex::new(None),
        lists_on: false,
        filter_lists_off: AtomicBool::new(false),
        lists_version: None,
        scriptlets: None,
        retrying: AtomicBool::new(false),
        navigation_cache_hit: AtomicBool::new(false),
        navigation_observations: Mutex::new(std::collections::VecDeque::new()),
        lists_blocked: AtomicU64::new(0),
        lists_blocked_watermark: AtomicU64::new(0),
        document_list_blocks: Mutex::new(super::DocumentListBlocks::new()),
        has_document_list_blocks: AtomicBool::new(false),
        reset_generation: AtomicU64::new(0),
        lists_blocked_wall: AtomicU64::new(0),
        removed_fields: StaticAtomicU16::new(0),
        learned: Arc::new(Learned::default()),
        hook_blocked: Mutex::new(Vec::new()),
        has_hook_blocks: AtomicBool::new(false),
        on_document: None,
        charset_refetch: None,
        bodies: crate::page_events::PageBodies::default(),
        discovery: Mutex::new(None),
        caching: session.caching.clone(),
        pending_cache: Mutex::new(None),
        wall_refetch: Mutex::new(None),
        set_cookie_headers: Mutex::new(std::collections::BTreeMap::new()),
        blocks: Arc::new(crate::blocks::NoBlocks),
        fetch_wanted: AtomicBool::new(true),
        fetch_active: tokio::sync::OnceCell::from(()),
        deferred_driver: Mutex::new(None),
        deferred_frames: Mutex::new(DeferredFrames {
            fetch_enabled: true,
            frames: Vec::new(),
        }),
        suppress_favicon: false,
        no_cache_store: Arc::clone(&session.no_cache_store),
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    }
}

/// Whether Response cache stores are currently suppressed on `session`.
pub(crate) fn cache_store_suppressed(session: &SessionInterception) -> bool {
    session.no_cache_store.load(Ordering::Acquire) > 0
}

/// The side of the interception of the page `page` of the Session whose
/// side is `session`, held as its start holds it once the browser paused
/// its requests.
pub(crate) fn hold_page(page: &PageId, session: &SessionInterception) -> PageInterception {
    hold_serving(&watch::Sender::new(page.clone()).subscribe(), session)
}

/// The side of the interception of the page whose request's Page ID
/// `page` holds, of the Session whose side is `session`, held as
/// [`hold_page`] holds it.
pub(crate) fn hold_serving(
    page: &watch::Receiver<PageId>,
    session: &SessionInterception,
) -> PageInterception {
    hold_serving_with_state(page, session).0
}

/// Like [`hold_serving`], also returning the page's [`PageState`] so tests can
/// observe or inject interception-side navigation observation transitions.
pub(crate) fn hold_serving_with_state(
    page: &watch::Receiver<PageId>,
    session: &SessionInterception,
) -> (PageInterception, Arc<PageState>) {
    let state = Arc::new(state_of(session, Some(LeftFailure::default())));
    let interception = PageInterception::joined(page, &session.pending, &state);
    (interception, state)
}

/// Like [`hold_serving`], also returning the page's [`LeftFailure`] slot so
/// tests can inject interception-left page failures (e.g. `egress_refused`).
pub(crate) fn hold_serving_with_failure(
    page: &watch::Receiver<PageId>,
    session: &SessionInterception,
) -> (PageInterception, LeftFailure) {
    let failure = LeftFailure::default();
    let state = Arc::new(state_of(session, Some(Arc::clone(&failure))));
    let interception = PageInterception::joined(page, &session.pending, &state);
    (interception, failure)
}

/// Builds [`EngineRequests`] backed by `caching` for unit tests of
/// `browser_fetch` replay without spawning a full Session.
pub(crate) fn engine_requests_with_caching(
    caching: Option<Arc<goodfetch_engine::response_cache::Caching>>,
) -> EngineRequests {
    EngineRequests {
        policy: Policy::new(&["*"], &[] as &[&str]).expect("invariant: `*` is a host pattern"),
        blocking: steps::Blocking {
            never_block: Arc::new(NeverBlock::new()),
            lists: None,
            choices: goodfetch_clean_up_rules::matching::Choices::default(),
            work: goodfetch_counted_work::CountedWork::default(),
        },
        signing: None,
        send_gpc_header: false,
        caching,
        trace: None,
    }
}

/// The side of the interception of a Session `session-1`, held by its
/// relay and unsigned.
pub(crate) fn session_side() -> SessionInterception {
    SessionInterception::new(
        SessionId("session-1".to_owned()),
        None,
        None,
        false,
        false,
        goodfetch_engine::settings::Values::default(),
    )
}

/// The page and the side of the Session the tests hold.
fn page_and_session() -> (PageId, SessionInterception) {
    (PageId("page-1".to_owned()), session_side())
}

#[rstest]
#[case::unicode_host("https://user@Shop.Bücher.Test.:8443/a", Some("xn--bcher-kva.test"))]
#[case::ascii_host("https://shop.xn--bcher-kva.test/", Some("xn--bcher-kva.test"))]
#[case::private_suffix("https://images.alice.github.io/", Some("alice.github.io"))]
#[case::ipv6_address("http://[2001:0DB8:0::A]:8080/", Some("2001:db8::a"))]
#[case::ipv4_shorthand("http://127.1:8080/", Some("127.0.0.1"))]
#[case::no_host("file:///tmp/page.html", None)]
fn blocking_uses_the_browsers_host_spelling_and_the_private_suffix_list(
    #[case] url: &str,
    #[case] key: Option<&str>,
) {
    assert_eq!(super::domain_key(url).as_deref(), key);
}

/// A page that closes before its navigation's `load` gives back the permit
/// a service worker's request took for that navigation, so a pooled
/// Session's domain is not held for its life.
#[test]
fn a_page_that_closes_before_load_gives_back_its_navigations_permit() {
    let (page, session) = page_and_session();
    let held = hold_page(&page, &session);
    held.state.navigation.started("http://a.test/#top");
    let carried = session.pending.take("http://a.test/");
    let released = Arc::new(AtomicBool::new(false));
    let releasing = Arc::clone(&released);
    held.state
        .navigation
        .hold(Permit::new(move || releasing.store(true, Ordering::SeqCst)));

    held.close();

    assert_eq!(
        (
            carried.is_some_and(|carried| Arc::ptr_eq(&carried, &held.state)),
            released.load(Ordering::SeqCst),
            session.pending.any(),
        ),
        (true, true, false)
    );
}

#[test]
fn an_answer_for_a_route_that_was_never_opened_names_that_route() {
    let interception = Interception::default();

    let Err(error) = interception.answer(
        &RouteId("route-7".to_owned()),
        Answer::Continue(Overrides::default()),
    ) else {
        panic!("an unknown route cannot accept an answer");
    };

    assert_eq!(error.code(), CLOSED.name);
    assert!(!error.retryable());
    assert_eq!(error.details().unwrap()["route_id"], "route-7");
}

/// A page's routes, the failure a handler left and its pending navigation
/// belong to its request (ADR 0146): once its request part was replaced,
/// the earlier request's route has ended, neither the failure its handler
/// left nor one it leaves later reaches the next request's call, the
/// navigation's permit is back, and the next request arms its own routes,
/// the page's errors naming the next request's Page ID.
#[test]
fn a_replaced_request_ends_its_routes_and_leaves_no_failure_nor_navigation() {
    let (page, session) = page_and_session();
    let next = PageId("page-2".to_owned());
    let cell = watch::Sender::new(page.clone());
    let held = hold_serving(&cell.subscribe(), &session);
    let matcher = UrlMatcher::Glob {
        pattern: "**/*".to_owned(),
    };
    let failed = || CallError::new(&CLOSED, "the handler failed", &json!({}));

    let replaced = runtime().block_on(async {
        let env = TestEnv::new();
        let (live, engine) = LiveRun::start(&env).await;
        let arm = |call| {
            Interception::arm(
                Scope::Page(&held),
                &matcher,
                &live.client,
                &RequestId::Number(call),
            )
        };
        let earlier = arm(1).expect("the page holds routes");
        let route = Arc::clone(&held.state.routes.latest_first()[0]);
        held.state.leave(failed());
        held.state.navigation.started("http://a.test/");
        let released = Arc::new(AtomicBool::new(false));
        let releasing = Arc::clone(&released);
        held.state
            .navigation
            .hold(Permit::new(move || releasing.store(true, Ordering::SeqCst)));

        // The request part's one cell names `next`, as the page's events
        // write it, before the interception's replacement.
        cell.send_replace(next.clone());
        held.replace_request();

        let replaced = (
            matches!(earlier.ended().now_or_never(), Some(Ok(RouteEnded {}))),
            route.fail(failed()),
            held.take_failure().is_none(),
            released.load(Ordering::SeqCst),
            arm(2)
                .ok()
                .map(|_armed| held.state.routes.latest_first().len()),
            {
                held.close();
                arm(3).err().and_then(|error| error.details().cloned())
            },
        );
        drop(live);
        engine.await;
        replaced
    });

    assert_eq!(
        replaced,
        (
            true,
            false,
            true,
            true,
            Some(1),
            json!({ "page_id": next }).as_object().cloned(),
        )
    );
}

/// A service worker's request to a page's pending navigation takes it
/// once: a second request to its URL carries none.
#[test]
fn a_pending_navigation_is_taken_once() {
    let (page, session) = page_and_session();
    let held = hold_page(&page, &session);
    held.state.navigation.started("http://a.test/");

    let first = session.pending.take("http://a.test/#top");
    let second = session.pending.take("http://a.test/");

    assert_eq!((first.is_some(), second.is_some()), (true, false));
}

/// A Session route's handler that fails on a service worker's request,
/// which belongs to no page, leaves its failure on the Session: the next
/// call on a page of the Session raises it, once.
#[test]
fn a_failure_on_a_service_workers_request_waits_for_the_sessions_next_call() {
    let (page, session) = page_and_session();
    let held = hold_page(&page, &session);
    let worker = state_of(&session, None);

    worker.leave(CallError::new(
        &CLOSED,
        "the handler failed",
        &serde_json::json!({}),
    ));

    assert_eq!(
        (
            held.take_failure().map(|failure| failure.code()),
            held.take_failure().is_none(),
        ),
        (Some(CLOSED.name), true)
    );
}

/// RFC 9421, Appendix B.1.4's Ed25519 test key, as an `identified`
/// Session's Secret holds it.
const RFC_KEY: &str = r#"{"kty":"OKP","crv":"Ed25519","d":"n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU","x":"JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"}"#;

#[expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Entropy (ADR 0059)"
)]
fn signer() -> RequestSigner {
    RequestSigner::new(
        &SecretString::from(RFC_KEY.to_owned()),
        "https://bot.example",
        SignatureProfile::Cloudflare,
        Entropy::seeded(1551),
    )
    .expect("the key signs")
}

/// The headers step 8 sends a request to `url` on with, the request
/// carrying `headers` under `overrides` and its Session signing with
/// `signing`; none when it is sent on with its own.
fn sent_headers(
    url: &str,
    headers: &Map<String, Value>,
    overrides: &steps::Overrides,
    additions: steps::Additions<'_>,
) -> Option<Vec<(String, String)>> {
    let state = state_of(&session_side(), None);
    let request_id = PausedId::new("request-1".to_owned());
    let paused = steps::Paused {
        id: &request_id,
        url,
        method: "GET",
        overrides,
        headers: RequestHeaders::of(headers),
        kind: ResourceKind::Xhr,
        source_url: url,
        egress: RequestKind::Page,
    };
    let EngineRequests {
        policy, blocking, ..
    } = &state.engine_requests;
    match steps::send_on(&paused, policy, blocking, additions, false) {
        Ok(steps::Sent::Continue(command)) => command.headers.map(|headers| {
            headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect()
        }),
        other => panic!("the request is sent on: {other:?}"),
    }
}

/// The names of `headers`.
fn names(headers: &[(String, String)]) -> Vec<&str> {
    headers.iter().map(|(name, _)| name.as_str()).collect()
}

/// An `identified` Session signs each request over the headers it carries,
/// in place of any signature a page put on it (#1551).
#[test]
fn an_identified_session_signs_a_request_in_place_of_the_signature_it_carried() {
    let carried = json!({ "Accept": "text/html", "signature": "sig1=:forged:" });
    let carried = carried.as_object().expect("an object");

    let sent = sent_headers(
        "https://identity.test/",
        carried,
        &steps::Overrides::default(),
        steps::Additions {
            signing: Some(&signer()),
            send_gpc_header: false,
        },
    )
    .expect("the request is sent with its signature");

    assert_eq!(
        names(&sent),
        ["Accept", "Signature-Agent", "Signature-Input", "Signature"]
    );
    assert!(!sent.iter().any(|(_, value)| value.contains("forged")));
}

/// A route's headers replace the request's whole, and the signature is
/// added to them.
#[test]
fn a_routes_headers_are_signed_in_place_of_the_requests() {
    let overrides = steps::Overrides {
        headers: Some(vec![("X-Route".to_owned(), "1".to_owned())]),
        ..steps::Overrides::default()
    };

    let sent = sent_headers(
        "https://identity.test/",
        json!({ "Accept": "text/html" })
            .as_object()
            .expect("an object"),
        &overrides,
        steps::Additions {
            signing: Some(&signer()),
            send_gpc_header: false,
        },
    )
    .expect("the request is sent with its signature");

    assert_eq!(
        names(&sent),
        ["X-Route", "Signature-Agent", "Signature-Input", "Signature"]
    );
}

/// A Session that does not sign sends a request on with its own headers.
#[test]
fn a_session_that_does_not_sign_keeps_the_requests_own_headers() {
    let sent = sent_headers(
        "https://identity.test/",
        json!({ "Accept": "text/html" })
            .as_object()
            .expect("an object"),
        &steps::Overrides::default(),
        steps::Additions::default(),
    );

    assert_eq!(sent, None);
}

/// On a Borrowed browser with `consent.gpc: on`, step 7 injects `Sec-GPC: 1`
/// in place of any carried header of the same name (ADR 0048, issue 758).
#[test]
fn header_only_gpc_adds_sec_gpc_in_place_of_any_carried_one() {
    let carried = json!({ "Accept": "text/html", "sec-gpc": "0" });
    let carried = carried.as_object().expect("an object");

    let sent = sent_headers(
        "https://consent.test/gpc",
        carried,
        &steps::Overrides::default(),
        steps::Additions {
            signing: None,
            send_gpc_header: true,
        },
    )
    .expect("the request is sent with Sec-GPC");

    assert_eq!(
        sent,
        vec![
            ("Accept".to_owned(), "text/html".to_owned()),
            ("Sec-GPC".to_owned(), "1".to_owned()),
        ]
    );
}

/// Regression for #4900 (R3/R4 B2): `take_navigation_observation(loader)` is
/// keyed by `network_id`/`loaderId`, destructive per loader, bounded to
/// [`super::MAX_NAVIGATION_OBSERVATIONS`], and isolates sibling redirects
/// (`L1`/`L2`) as well as non-Fetch commits.
#[test]
fn take_navigation_observation_is_destructive_and_resets_to_live() {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{MAX_NAVIGATION_OBSERVATIONS, NavigationObservation};

    let (page_id, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    let page = PageInterception::joined(
        &watch::Sender::new(page_id).subscribe(),
        &session.pending,
        &state,
    );
    let t1 = UNIX_EPOCH + Duration::from_secs(1_772_000_000);
    let t2 = t1 + Duration::from_secs(3_600);

    // Default before any cached/recorded response is Live.
    assert_eq!(
        page.take_navigation_observation(Some("l0")),
        NavigationObservation::Live
    );
    assert_eq!(
        page.take_navigation_observation(None),
        NavigationObservation::Live
    );

    // Taking a cached/recorded timestamp for `l1` returns it once and leaves `l2` intact.
    state.note_navigation_observation(Some("l1"), NavigationObservation::At(t1));
    state.note_navigation_observation(Some("l2"), NavigationObservation::At(t2));
    assert_eq!(
        page.take_navigation_observation(Some("l1")),
        NavigationObservation::At(t1)
    );
    assert_eq!(
        page.take_navigation_observation(Some("l1")),
        NavigationObservation::Live
    );
    assert_eq!(
        page.take_navigation_observation(Some("l2")),
        NavigationObservation::At(t2)
    );
    assert_eq!(
        page.take_navigation_observation(Some("l2")),
        NavigationObservation::Live
    );

    // Setting Live removes only that loader's entry.
    state.note_navigation_observation(Some("l3"), NavigationObservation::At(t1));
    state.note_navigation_observation(Some("l4"), NavigationObservation::Unknown);
    state.note_navigation_observation(Some("l3"), NavigationObservation::Live);
    assert_eq!(
        page.take_navigation_observation(Some("l3")),
        NavigationObservation::Live
    );
    assert_eq!(
        page.take_navigation_observation(Some("l4")),
        NavigationObservation::Unknown
    );
    assert_eq!(
        page.take_navigation_observation(Some("l4")),
        NavigationObservation::Live
    );

    // Bounded capacity evicts the oldest entry once MAX_NAVIGATION_OBSERVATIONS is exceeded.
    for idx in 0..=MAX_NAVIGATION_OBSERVATIONS {
        state.note_navigation_observation(
            Some(&format!("bound-{idx}")),
            NavigationObservation::At(t1 + Duration::from_secs(idx as u64)),
        );
    }
    assert_eq!(
        page.take_navigation_observation(Some("bound-0")),
        NavigationObservation::Live,
        "oldest entry must be evicted once capacity is exceeded"
    );
    assert_eq!(
        page.take_navigation_observation(Some(&format!("bound-{MAX_NAVIGATION_OBSERVATIONS}"))),
        NavigationObservation::At(t1 + Duration::from_secs(MAX_NAVIGATION_OBSERVATIONS as u64))
    );

    // replace_request clears all remaining entries.
    page.replace_request();
    assert_eq!(
        page.take_navigation_observation(Some("bound-1")),
        NavigationObservation::Live
    );
}

/// Test helper recording a Filter-list block with default origin metadata.
fn record_blocked(state: &PageState, url: &str, list: goodfetch_clean_up_rules::list::List) {
    state.blocked_by_lists_with_origin(url, list, &super::ListBlockOrigin::default());
}

#[test]
fn lists_blocked_watermark_tracks_settled_delta_and_resets_on_replace_request() {
    use goodfetch_clean_up_rules::list::List;

    let (page_id, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    let page = PageInterception::joined(
        &watch::Sender::new(page_id).subscribe(),
        &session.pending,
        &state,
    );

    assert_eq!(page.lists_blocked(), 0);
    assert_eq!(page.lists_blocked_watermark(), 0);

    record_blocked(&state, "https://tracker.test/a.js", List::Trackers);
    record_blocked(&state, "https://tracker.test/b.js", List::Trackers);
    assert_eq!(page.lists_blocked(), 2);
    assert_eq!(
        page.lists_blocked()
            .saturating_sub(page.lists_blocked_watermark()),
        2
    );

    // Settling a document advances the watermark so subsequent navigations
    // see zero delta until new Filter-list blocks occur.
    page.advance_lists_blocked_watermark();
    assert_eq!(page.lists_blocked_watermark(), 2);
    assert_eq!(
        page.lists_blocked()
            .saturating_sub(page.lists_blocked_watermark()),
        0
    );

    record_blocked(&state, "https://tracker.test/c.js", List::Trackers);
    assert_eq!(
        page.lists_blocked()
            .saturating_sub(page.lists_blocked_watermark()),
        1
    );

    // Spare-page request replacement resets both counter and watermark.
    page.replace_request();
    assert_eq!(page.lists_blocked(), 0);
    assert_eq!(page.lists_blocked_watermark(), 0);
}

/// The interception pipeline marks Filter-list-blocked requests per document
/// in memory with monotonic sequence numbers, updates `seq` on repeat hits so
/// `since_seq` filters never miss a re-blocked script, caps distinct entries
/// at [`super::MAX_DOCUMENT_LIST_BLOCKS`], and clears the document mark on a
/// new main-frame navigation while keeping `lists_blocked` monotonic
/// (ADR 0047, ADR 0140 C5, #1065).
#[test]
fn document_list_blocks_tracks_refused_requests_filters_by_seq_and_resets_on_navigation() {
    use goodfetch_clean_up_rules::list::List;

    use super::ListBlockedRequest;
    use super::document_list_blocks::MAX_DOCUMENT_LIST_BLOCKS;

    let (page_id, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    let page = PageInterception::joined(
        &watch::Sender::new(page_id).subscribe(),
        &session.pending,
        &state,
    );

    assert_eq!(
        page.document_list_blocks(None),
        Vec::<ListBlockedRequest>::new()
    );
    assert_eq!(page.lists_blocked(), 0);

    record_blocked(&state, "https://cdn.vendor.test/sensor.js", List::Trackers);
    assert_eq!(page.lists_blocked(), 1);
    assert_eq!(
        page.document_list_blocks(None),
        vec![ListBlockedRequest {
            seq: 1,
            url: Arc::from("https://cdn.vendor.test/sensor.js"),
            list: List::Trackers,
        }]
    );

    // Repeating the same (url, list) updates its sequence number so a caller
    // filtering with `since_seq` still sees the new block.
    let mark = page.lists_blocked();
    record_blocked(&state, "https://cdn.vendor.test/sensor.js", List::Trackers);
    record_blocked(&state, "https://ads.example/a.js", List::Ads);
    assert_eq!(page.lists_blocked(), 3);
    assert_eq!(
        page.document_list_blocks(Some(mark)),
        vec![
            ListBlockedRequest {
                seq: 2,
                url: Arc::from("https://cdn.vendor.test/sensor.js"),
                list: List::Trackers,
            },
            ListBlockedRequest {
                seq: 3,
                url: Arc::from("https://ads.example/a.js"),
                list: List::Ads,
            },
        ]
    );

    // A new main-frame navigation commit clears the per-document mark without
    // resetting the page-lifetime blocked count.
    state.commit_document_list_blocks("L-next", "https://site.test/next");
    assert_eq!(
        page.document_list_blocks(None),
        Vec::<ListBlockedRequest>::new()
    );
    assert_eq!(page.lists_blocked(), 3);

    // Distinct blocked entries are bounded in memory.
    for idx in 0..=(MAX_DOCUMENT_LIST_BLOCKS + 5) {
        record_blocked(
            &state,
            &format!("https://tracker.test/s-{idx}.js"),
            List::Trackers,
        );
    }
    assert_eq!(
        page.document_list_blocks(None).len(),
        MAX_DOCUMENT_LIST_BLOCKS
    );
}

/// Replacing a page's request part (ADR 0146) clears both `document_list_blocks`
/// and its lock-free fast-path flag `has_document_list_blocks`, resets
/// `lists_blocked` to 0, and lets subsequent requests on the reused page record
/// cleanly starting from sequence 1 (Blocker #4; ticket #1065).
#[test]
fn replace_request_clears_document_list_blocks_and_fast_path_flag() {
    use goodfetch_clean_up_rules::list::List;

    let (page_id, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    let page = PageInterception::joined(
        &watch::Sender::new(page_id).subscribe(),
        &session.pending,
        &state,
    );

    record_blocked(&state, "https://cdn.vendor.test/sensor.js", List::Trackers);
    assert!(state.has_document_list_blocks.load(Ordering::Acquire));
    assert_eq!(page.document_list_blocks(None).len(), 1);
    assert_eq!(page.lists_blocked(), 1);

    page.replace_request();

    assert!(
        !state.has_document_list_blocks.load(Ordering::Acquire),
        "replace_request must reset has_document_list_blocks"
    );
    assert!(
        page.document_list_blocks(None).is_empty(),
        "replace_request must clear document_list_blocks"
    );
    assert_eq!(page.lists_blocked(), 0);

    // Subsequent blocked requests on the reused page start fresh at seq 1.
    record_blocked(&state, "https://cdn.vendor.test/next.js", List::Ads);
    assert!(state.has_document_list_blocks.load(Ordering::Acquire));
    let recorded = page.document_list_blocks(None);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].seq, 1);
    assert_eq!(&*recorded[0].url, "https://cdn.vendor.test/next.js");
    assert_eq!(recorded[0].list, List::Ads);

    // Under `SparePageMode::Live`, committing a document + subframe and then
    // calling `replace_request()` retires that live document/subframe and bumps
    // `reset_generation` so departing beacons and stale `in_flight.document`
    // cannot bleed into the reused request (B2, S7).
    let gen_before = state.reset_generation();
    state.commit_document_list_blocks("L-r1", "https://clean-up.test/doc1");
    state.observe_subframe("sub-r1", Some("main"), None);
    page.replace_request();
    assert_eq!(state.reset_generation(), gen_before + 1);
    assert!(!state.has_document_list_blocks.load(Ordering::Acquire));
    state.commit_document_list_blocks("L-r2", "https://5.access.test/chal");
    state.blocked_by_lists_with_origin(
        "https://clean-up.test/js/departing-sub.js",
        List::Trackers,
        &super::ListBlockOrigin {
            network_id: Some("net-r1-sub"),
            frame_id: Some("sub-r1"),
            is_main_frame: false,
            ..super::ListBlockOrigin::default()
        },
    );
    state.blocked_by_lists_with_origin(
        "https://clean-up.test/js/departing-main.js",
        List::Trackers,
        &super::ListBlockOrigin {
            network_id: Some("net-r1-main"),
            referer: Some("https://clean-up.test/doc1"),
            is_main_frame: true,
            ..super::ListBlockOrigin::default()
        },
    );
    assert_eq!(page.document_list_blocks(None), Vec::new());
    assert!(!state.has_document_list_blocks.load(Ordering::Acquire));
}

/// Concurrent `blocked_by_lists` and `commit_document_list_blocks` calls keep
/// `has_document_list_blocks` strictly synchronized with the underlying mutex
/// state so no blocked entry survives a commit invisibly and no flag remains
/// stuck `true` after committing (Blocker #6; ticket #1065).
#[test]
fn begin_document_list_blocks_and_blocked_by_lists_keep_flag_consistent() {
    use goodfetch_clean_up_rules::list::List;
    use tokio_util::task::TaskTracker;

    let (_, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(3)
        .build()
        .expect("multi-thread test runtime builds");

    rt.block_on(async {
        for round in 0..32_u32 {
            let tracker = TaskTracker::new();
            let s1 = Arc::clone(&state);
            let s2 = Arc::clone(&state);
            let s3 = Arc::clone(&state);
            tracker.spawn(async move {
                for idx in 0..200 {
                    record_blocked(
                        &s1,
                        &format!("https://tracker.test/a-{}.js", idx % 8),
                        List::Trackers,
                    );
                }
            });
            tracker.spawn(async move {
                for idx in 0..200 {
                    record_blocked(
                        &s2,
                        &format!("https://ads.test/b-{}.js", idx % 8),
                        List::Ads,
                    );
                }
            });
            tracker.spawn(async move {
                for idx in 0..200_u32 {
                    s3.commit_document_list_blocks(
                        &format!("L-{round}-{idx}"),
                        &format!("https://site.test/nav-{round}-{idx}"),
                    );
                }
            });
            tracker.close();
            tracker.wait().await;

            let flag = state.has_document_list_blocks.load(Ordering::Acquire);
            let non_empty = !state.document_list_blocks(None).is_empty();
            assert_eq!(
                flag, non_empty,
                "has_document_list_blocks must equal !blocks.is_empty() once writers quiesce"
            );
        }
    });

    state.commit_document_list_blocks("L-final", "https://site.test/final");
    assert!(!state.has_document_list_blocks.load(Ordering::Acquire));
    assert_eq!(state.document_list_blocks(None), Vec::new());
}

/// Learning a top-level document's domain off disables Filter lists for
/// subresources and cross-origin iframes owned by that document while keeping
/// lists active for top-level navigations to other domains (Blocker #3;
/// ADR 0047 "document or frames", ticket #1065).
#[test]
fn lists_off_checks_owning_top_level_document_for_cross_origin_frames() {
    let (page_id, session) = page_and_session();
    let mut raw = state_of(&session, Some(LeftFailure::default()));
    raw.lists_on = true;
    let state = Arc::new(raw);
    let page = PageInterception::joined(
        &watch::Sender::new(page_id).subscribe(),
        &session.pending,
        &state,
    );

    state.begin_navigation_list_blocks("http://clean-up.test:4000/framed-challenge", Some("L1"));
    state.commit_document_list_blocks("L1", "http://clean-up.test:4000/framed-challenge");
    assert!(
        !state.lists_off("http://clean-up-frame.test:4000/challenge-frame", true),
        "cross-origin iframe stays filtered before owning domain is learned off"
    );

    assert_eq!(
        page.learn_off("http://clean-up.test:4000/framed-challenge")
            .as_deref(),
        Some("clean-up.test")
    );
    assert!(
        state.lists_off("http://clean-up-frame.test:4000/challenge-frame", true),
        "cross-origin iframe owned by learned-off clean-up.test must have lists off"
    );
    assert!(
        !state.lists_off("http://other.test:4000/page", false),
        "new top-level navigation to another domain must not inherit clean-up.test's learned-off state"
    );

    // Starting a pending non-committing navigation (e.g. 204 or download)
    // preserves the committed top_document while pending AND after cancel.
    state.begin_navigation_list_blocks("http://other.test:4000/204", Some("L2"));
    assert!(
        state.lists_off("http://clean-up-frame.test:4000/challenge-frame", true),
        "pending uncommitted navigation must not clobber committed clean-up.test lists_off"
    );
    assert_eq!(
        state.cancel_pending_navigation_list_blocks(Some("L2")),
        super::CancelOutcome::Cancelled {
            restored_url: Arc::from("http://clean-up.test:4000/framed-challenge"),
        }
    );
    assert!(
        state.lists_off("http://clean-up-frame.test:4000/challenge-frame", true),
        "cancelled pending navigation must keep committed clean-up.test lists_off active"
    );

    // Committing a navigation to an unlearned domain turns lists back on for its frames.
    state.begin_navigation_list_blocks("http://other.test:4000/page", Some("L3"));
    state.commit_document_list_blocks("L3", "http://other.test:4000/page");
    assert!(
        !state.lists_off("http://clean-up-frame.test:4000/challenge-frame", true),
        "once top-level document commits to unlearned domain, cross-origin iframe is filtered again"
    );
}

/// Concurrent OOPIF `record`, `commit`, and `observe_request_loader` calls
/// share one mutex so dying OOPIFs never bleed past a commit boundary (B4) and
/// `observe_request_loader` never races `blocked_by_lists_with_origin` (S1).
#[test]
fn concurrent_oopif_record_commit_and_request_loader_have_no_toctou() {
    use goodfetch_clean_up_rules::list::List;
    use tokio_util::task::TaskTracker;

    let (_, session) = page_and_session();
    let state = Arc::new(state_of(&session, Some(LeftFailure::default())));
    state.begin_navigation_list_blocks("http://clean-up.test:4000/doc-1", Some("L1"));
    state.commit_document_list_blocks("L1", "http://clean-up.test:4000/doc-1");
    let dying_oopif_epoch = state.navigation_epoch();
    assert_eq!(dying_oopif_epoch, 1);

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(3)
        .build()
        .expect("multi-thread test runtime builds");

    rt.block_on(async {
        let tracker = TaskTracker::new();
        let s_commit = Arc::clone(&state);
        let s_oopif = Arc::clone(&state);
        let s_loader = Arc::clone(&state);

        // Task 1: commits L2 ..= L100 sequentially.
        tracker.spawn(async move {
            for nav in 2..=100_u32 {
                let loader = format!("L{nav}");
                let url = format!("http://clean-up.test:4000/doc-{nav}");
                s_commit.begin_navigation_list_blocks(&url, Some(&loader));
                s_commit.commit_document_list_blocks(&loader, &url);
                tokio::task::yield_now().await;
            }
        });

        // Task 2: dying OOPIF captured at epoch 1 repeatedly attempts to record.
        tracker.spawn(async move {
            for idx in 0..400_u32 {
                s_oopif.blocked_by_lists_with_origin(
                    &format!("http://dying-oopif.test/js/t-{idx}.js"),
                    List::Trackers,
                    &super::ListBlockOrigin {
                        frame_epoch: Some(dying_oopif_epoch),
                        ..super::ListBlockOrigin::default()
                    },
                );
            }
        });

        // Task 3: concurrently races observe_request_loader and blocked_by_lists_with_origin
        // for retired L1 vs active L100.
        tracker.spawn(async move {
            for idx in 0..200_u32 {
                let retired_net = format!("net-retired-{idx}");
                s_loader.blocked_by_lists_with_origin(
                    &format!("http://clean-up.test:4000/js/retired-{idx}.js"),
                    List::Trackers,
                    &super::ListBlockOrigin {
                        network_id: Some(&retired_net),
                        is_main_frame: true,
                        ..super::ListBlockOrigin::default()
                    },
                );
                s_loader.observe_request_loader(retired_net, "L1");
            }
        });

        tracker.close();
        tracker.wait().await;
    });

    let blocks = state.document_list_blocks(None);
    assert!(
        blocks
            .iter()
            .all(|entry| !entry.url.contains("dying-oopif.test") && !entry.url.contains("retired")),
        "dying OOPIF or retired L1 blocks must never survive into final committed document: {blocks:?}"
    );
    let flag = state.has_document_list_blocks.load(Ordering::Acquire);
    let has_any = super::lock(&state.document_list_blocks).has_any();
    assert_eq!(
        flag, has_any,
        "has_document_list_blocks must equal blocks.has_any() once writers quiesce"
    );
}
