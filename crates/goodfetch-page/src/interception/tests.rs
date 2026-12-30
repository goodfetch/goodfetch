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
        routes: Arc::new(super::routes::RouteTable::counting(Arc::clone(
            &session.routes_armed,
        ))),
        session: Arc::clone(&session.routes),
        session_routes_armed: Arc::clone(&session.routes_armed),
        session_pages: Arc::clone(&session.pending),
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
        wall_refetch_domain: Mutex::new(None),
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
        closed: tokio_util::sync::CancellationToken::new(),
        routed: Arc::new(watch::Sender::new(0)),
    }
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
            Interception::arm_pending(
                Scope::Page(&held),
                &matcher,
                &live.client,
                &RequestId::Number(call),
            )
            .map(|pending| pending.activate().expect("route activates"))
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

/// Revoking routes for a Step 4 Challenge solver Connection removes and retires
/// every page-level and Session-level route owned by that Connection without
/// disturbing routes owned by unrelated Connections (ADR 0033; #4400).
#[test]
fn revoke_routes_for_client_retires_only_matching_connection_routes_across_page_and_session() {
    let (page, session) = page_and_session();
    let held = hold_page(&page, &session);
    let matcher = UrlMatcher::Glob {
        pattern: "**/*".to_owned(),
    };

    runtime().block_on(async {
        let env1 = TestEnv::new();
        let env2 = TestEnv::new();
        let (solver, engine1) = LiveRun::start(&env1).await;
        let (other, engine2) = LiveRun::start(&env2).await;

        let solver_page_route = Interception::arm_pending(
            Scope::Page(&held),
            &matcher,
            &solver.client,
            &RequestId::Number(1),
        )
        .expect("page route inserts")
        .activate()
        .expect("page route activates");
        let solver_session_route = Interception::arm_pending(
            Scope::Session(&session),
            &matcher,
            &solver.client,
            &RequestId::Number(2),
        )
        .expect("solver session route inserts")
        .activate()
        .expect("solver session route activates");
        let other_session_route = Interception::arm_pending(
            Scope::Session(&session),
            &matcher,
            &other.client,
            &RequestId::Number(3),
        )
        .expect("unrelated session route inserts")
        .activate()
        .expect("unrelated session route activates");

        assert!(held.has_routes_for_client(&solver.client));
        assert!(held.has_routes_for_client(&other.client));

        let revoked = held.revoke_routes_for_client(&solver.client);
        assert_eq!(
            revoked, 2,
            "must revoke both page and Session solver routes"
        );
        assert!(!held.has_routes_for_client(&solver.client));
        assert!(
            held.has_routes_for_client(&other.client),
            "unrelated Connection route must stay armed"
        );

        assert!(matches!(
            solver_page_route.ended().now_or_never(),
            Some(Ok(RouteEnded {}))
        ));
        assert!(matches!(
            solver_session_route.ended().now_or_never(),
            Some(Ok(RouteEnded {}))
        ));
        let mut other_ended = Box::pin(other_session_route.ended());
        assert!(
            other_ended.as_mut().now_or_never().is_none(),
            "unrelated Connection route must stay live until closed"
        );

        drop(other_ended);
        drop((solver, other));
        tokio::join!(engine1, engine2);
    });
}

/// Session-wide route generation, audit, revocation across sibling pages, and
/// Dekker `arm_pending` / `abort` / `activate` semantics (ADR 0033; #4400).
#[test]
fn session_wide_route_generation_audit_revocation_and_pending_arm_semantics() {
    let session = session_side();
    let p1_id = PageId("page-1".to_owned());
    let p2_id = PageId("page-2".to_owned());
    let p1 = hold_page(&p1_id, &session);
    let p2 = hold_page(&p2_id, &session);
    let matcher = UrlMatcher::Glob {
        pattern: "**/*".to_owned(),
    };

    runtime().block_on(async {
        let env1 = TestEnv::new();
        let env2 = TestEnv::new();
        let (solver, engine1) = LiveRun::start(&env1).await;
        let (other, engine2) = LiveRun::start(&env2).await;

        assert_eq!(p1.route_generation(), 0);
        assert_eq!(p2.route_generation(), 0);

        // `arm_pending` + `abort` leaves the Session-wide route epoch untouched.
        let aborted = Interception::arm_pending(
            Scope::Page(&p2),
            &matcher,
            &other.client,
            &RequestId::Number(10),
        )
        .expect("pending route inserts");
        assert_eq!(
            p1.route_generation(),
            0,
            "pending route must not bump Session route epoch before activate"
        );
        aborted.abort();
        assert_eq!(p1.route_generation(), 0);
        assert!(!p1.has_routes_for_client(&other.client));

        // Activating a route on sibling `p2` bumps `p1.route_generation()` and
        // is visible to `p1.has_routes_for_client` + `p1.revoke_routes_for_client`.
        let solver_p2 = Interception::arm_pending(
            Scope::Page(&p2),
            &matcher,
            &solver.client,
            &RequestId::Number(11),
        )
        .expect("pending sibling route inserts")
        .activate()
        .expect("sibling route activates");
        assert_eq!(p1.route_generation(), 1);
        assert_eq!(p2.route_generation(), 1);
        assert!(p1.has_routes_for_client(&solver.client));

        let other_p2 = Interception::arm_pending(
            Scope::Page(&p2),
            &matcher,
            &other.client,
            &RequestId::Number(12),
        )
        .expect("unrelated sibling route inserts")
        .activate()
        .expect("unrelated sibling route activates");
        assert_eq!(p1.route_generation(), 2);

        // Pending route revoked before `activate()` must fail activation with zero epoch bump.
        let solver_pending_session = Interception::arm_pending(
            Scope::Session(&session),
            &matcher,
            &solver.client,
            &RequestId::Number(13),
        )
        .expect("pending session route inserts");
        assert_eq!(p1.route_generation(), 2);

        let revoked = p1.revoke_routes_for_client(&solver.client);
        assert_eq!(
            revoked, 2,
            "must revoke both sibling p2 active route and pending session route"
        );
        assert!(
            solver_pending_session.activate().is_err(),
            "revoked pending route must refuse activation"
        );
        assert_eq!(
            p1.route_generation(),
            2,
            "failed activation after revoke must not bump Session route epoch"
        );
        assert!(!p1.has_routes_for_client(&solver.client));
        assert!(p1.has_routes_for_client(&other.client));
        assert!(matches!(
            solver_p2.ended().now_or_never(),
            Some(Ok(RouteEnded {}))
        ));
        let mut other_ended = Box::pin(other_p2.ended());
        assert!(other_ended.as_mut().now_or_never().is_none());

        drop(other_ended);
        drop((solver, other));
        tokio::join!(engine1, engine2);
    });
}
