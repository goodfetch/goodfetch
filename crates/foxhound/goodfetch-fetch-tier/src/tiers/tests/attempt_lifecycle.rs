//! Attempt page guards, table reclamation, admission handback, pending-bytes enforcement, browser signatures, and `replace_body` tests.

use std::sync::Arc;

use super::fixtures::*;

/// Proof for #2288:
/// - An attempt whose browser page (and popup) recorded entries in `pages.browser`
///   leaves 0 entries when its guard drops (normally, on panic, or on abrupt Run stop);
/// - A late reader callback arriving after drop inserts nothing.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory FetchTiers leak proof"
)]
#[tokio::test]
async fn attempt_guard_drop_and_popups_leave_no_browser_table_entries() {
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    use super::super::{FetchTiers, reading};

    let live = LiveRun::start().await;
    let (of_run, second_copies) = test_run_hand_over(&live);
    let hand_over = test_hand_over(
        &of_run,
        &second_copies,
        "req-1",
        1,
        Arc::new(AlwaysLiveLease),
    );
    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&hand_over));
    let reader = reading::BrowserReader::new(Arc::clone(&tiers.served), Arc::clone(&hand_over));
    let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
    for (page, req, own) in [
        ("page-own", "req-own", true),
        ("page-popup", "req-popup", false),
    ] {
        let _ = reader.read(
            &ReadDocument {
                page_id: &PageId(page.to_owned()),
                request_id: req,
                url: "https://shop.test/own",
                status: 200,
                headers: &headers,
                own,
            },
            Some(b"<html></html>"),
        );
    }
    assert_eq!(tiers.table_counts().browser, 2);

    drop(guard);
    assert!(
        tiers.table_counts().is_empty(),
        "dropping the attempt guard must clear every table entry, got {:?}",
        tiers.table_counts()
    );

    let _ = reader.read(
        &ReadDocument {
            page_id: &PageId("page-late".to_owned()),
            request_id: "req-late",
            url: "https://shop.test/late",
            status: 200,
            headers: &headers,
            own: false,
        },
        Some(b"<html></html>"),
    );
    assert!(tiers.table_counts().is_empty());

    let panic_guard = tiers.attempt_pages(Arc::clone(&hand_over));
    let _ = reader.read(
        &ReadDocument {
            page_id: &PageId("page-panic".to_owned()),
            request_id: "req-panic",
            url: "https://shop.test/panic",
            status: 200,
            headers: &headers,
            own: true,
        },
        Some(b"<html></html>"),
    );
    assert_eq!(tiers.table_counts().browser, 1);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held = panic_guard;
        panic!("simulated attempt panic while page is served");
    }));
    assert!(panicked.is_err());
    assert!(
        tiers.table_counts().is_empty(),
        "a panicking attempt must leave zero table entries, got {:?}",
        tiers.table_counts()
    );

    // Proof for #3244: a panic while an attempt holds pending body bytes on
    // its AttemptPages guard returns the Run's pending bytes to 0 on unwind.
    let bytes_hand_over = test_hand_over(
        &of_run,
        &second_copies,
        "req-bytes",
        1,
        Arc::clone(&hand_over.lease),
    );
    let bytes_guard = tiers.attempt_pages(Arc::clone(&bytes_hand_over));
    let held_body = bytes_hand_over.attempt_bytes.hold(4_096);
    assert_eq!(of_run.pending_bytes.read(), 4_096);
    assert_eq!(of_run.pending_bytes.peak(), 4_096);
    let panicked_bytes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held_pages = bytes_guard;
        let _held_body = held_body;
        panic!("simulated attempt panic while holding pending body bytes");
    }));
    assert!(panicked_bytes.is_err());
    assert_eq!(
        of_run.pending_bytes.read(),
        0,
        "a panicking attempt must return its pending bytes to 0"
    );
    assert_eq!(of_run.pending_bytes.peak(), 4_096);

    live.finish().await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory FetchTiers attempt-matching test"
)]
#[tokio::test]
async fn page_opening_matches_exact_attempt_and_program_page_is_ungated() {
    use goodfetch_engine::lease::LeaseCheck;
    use goodfetch_page::page_value::{HandlerPages, PageOpening};
    use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
    use goodfetch_protocol::page::{PageAttempt, SessionId};

    use super::super::FetchTiers;

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let session_id = SessionId("s-1".to_owned());
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease_a = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let lease_b = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let ho_a = test_hand_over(
        &of_run,
        &second_copies,
        "req-a",
        1,
        Arc::clone(&lease_a) as Arc<dyn LeaseCheck>,
    );
    let ho_b = test_hand_over(
        &of_run,
        &second_copies,
        "req-b",
        2,
        Arc::clone(&lease_b) as Arc<dyn LeaseCheck>,
    );

    let tiers = FetchTiers::new();
    let guard_a = tiers.attempt_pages(Arc::clone(&ho_a));
    let guard_b = tiers.attempt_pages(Arc::clone(&ho_b));

    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Program)
            .is_none()
    );
    assert!(
        tiers
            .observer(&run_id, &session_id, PageOpening::Program)
            .is_none()
    );
    assert!(
        tiers
            .session_settings(&run_id, &session_id, PageOpening::Program)
            .is_empty()
    );

    let (attempt_a, attempt_b) = (ho_a.attempt(), ho_b.attempt());
    let looked_a = tiers
        .served
        .lookup_attempt(&run_id, &attempt_a, false)
        .expect("live attempt A resolves");
    let looked_b = tiers
        .served
        .lookup_attempt(&run_id, &attempt_b, false)
        .expect("live attempt B resolves");
    assert_eq!(
        (
            looked_a.crawl_request.as_str(),
            looked_b.crawl_request.as_str()
        ),
        ("req-a", "req-b")
    );
    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Handler(&attempt_a))
            .is_some()
    );
    *lease_a.released.lock() = true;
    assert!(looked_a.lease.check().is_err());
    assert!(looked_b.lease.check().is_ok());

    let stale = PageAttempt {
        crawl_request_id: "req-a".to_owned(),
        lease_epoch: 99,
    };
    assert!(
        tiers
            .served
            .lookup_attempt(&run_id, &stale, false)
            .is_none()
    );
    assert!(
        tiers
            .reader(&run_id, &session_id, PageOpening::Handler(&stale))
            .is_none()
    );
    let stale_lease = crate::gate::EndedLease::new(&stale);
    let ended = stale_lease.check().expect_err("stale lease must fail");
    assert_eq!(
        stale_lease.withheld(ended, "session.new_page").code(),
        ATTEMPT_ENDED.name
    );

    drop(guard_a);
    drop(guard_b);
    assert!(tiers.table_counts().is_empty());

    live.finish().await;
}

/// Proof for #3246 (ADR 0138): an attempt gives its HTTP admission back once
/// each hop's fetch finishes, BEFORE its document's markup read waits for the
/// CPU pool (including refresh-stub detection), and takes a fresh HTTP
/// admission again before sending a follow-up refresh hop.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory fetch chain proof"
)]
#[tokio::test]
async fn http_admission_is_given_back_before_analysis_and_reacquired_on_refresh_hop() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_engine::governor::RunGovernor;
    use goodfetch_protocol::governor::WorkKind;

    use crate::chain::{Following, HopRead, Reading, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::{ChainGate, FetchAdmission};
    use crate::headers::Headers;
    use crate::refresh::{self, Refresh};

    struct CheckingReading {
        governor: RunGovernor,
        work: CountedWork,
        usage_during_read: crate::sync::Mutex<Vec<u32>>,
    }

    impl Reading for CheckingReading {
        type Read = ();
        type Decoded = Fetched;

        fn decode(&self, fetched: Fetched) -> Fetched {
            fetched
        }

        fn on_pool(&self, _: &Fetched) -> bool {
            true
        }

        fn read(&self, fetched: Fetched, follows: &dyn Fn(&Refresh) -> bool) -> HopRead<()> {
            self.usage_during_read
                .lock()
                .push(self.governor.share().usage(WorkKind::Http).0);
            match refresh::in_markup(&fetched.url, &fetched.body, &self.work) {
                Some(refresh) if follows(&refresh) => HopRead::Refresh(refresh),
                Some(_) | None => HopRead::Document(()),
            }
        }

        fn work(&self) -> &CountedWork {
            &self.work
        }
    }

    let live = LiveRun::start().await;
    let layers = goodfetch_engine::settings::Layers {
        run: goodfetch_engine::settings::Values::read(
            goodfetch_protocol::settings::SettingsLayer::Run,
            serde_json::json!({
                "site_preferences": {
                    "respect_robots_txt": false,
                    "respect_use_signals": false,
                }
            })
            .as_object()
            .unwrap(),
            goodfetch_protocol::catalog::Product::Foxhound,
        )
        .unwrap(),
        ..goodfetch_engine::settings::Layers::default()
    };
    let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
    let governor = live.browser.governor.clone();

    let permit = governor
        .share()
        .try_admit(WorkKind::Http)
        .expect("governor admits initial HTTP permit");
    assert_eq!(governor.share().usage(WorkKind::Http).0, 1);

    let hand_over = hand_over_with(
        &test_hand_over(
            &of_run,
            &second_copies,
            "req-refresh",
            1,
            Arc::new(AlwaysLiveLease),
        ),
        |inputs| inputs.fetch_admission = FetchAdmission::holding(permit),
    );

    let gate = ChainGate {
        hand_over: Arc::clone(&hand_over),
    };
    let reading = Arc::new(CheckingReading {
        governor: governor.clone(),
        work: CountedWork::default(),
        usage_during_read: crate::sync::Mutex::new(Vec::new()),
    });
    let following = Following {
        max: 5,
        refresh: true,
        refresh_max_delay: Some(std::time::Duration::from_secs(5)),
        handled: std::collections::BTreeSet::new(),
        retry_after_max: None,
        conditional_revisit: false,
    };
    let first = Hop::get(url::Url::parse("https://shop.test/stub").unwrap());
    let usage_during_fetch = Arc::new(crate::sync::Mutex::new(Vec::new()));
    let usage_fetch_ref = Arc::clone(&usage_during_fetch);
    let governor_ref = governor.clone();
    let clock = live.parts.identity.clock();
    let owner = live.parts.identity.owner();

    let followed = follow_reading(
        first,
        &following,
        &gate,
        ReadingRuntime {
            clock: &clock,
            owner,
            reading: &reading,
        },
        |hop| {
        let usage_fetch_ref = Arc::clone(&usage_fetch_ref);
        let governor_ref = governor_ref.clone();
        async move {
            usage_fetch_ref
                .lock()
                .push(governor_ref.share().usage(WorkKind::Http).0);
            let body = if hop.url.path() == "/stub" {
                r#"<!doctype html><html><head><meta http-equiv="refresh" content="0;url=/final"></head><body>redirecting</body></html>"#
            } else {
                "<!doctype html><html><body><h1>Final</h1></body></html>"
            };
            Ok::<Fetched, FetchFailure>(Fetched {
                url: hop.url,
                status: 200,
                headers: Headers::from_pairs(vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )]),
                body: bytes::Bytes::from_static(body.as_bytes()),
                unaccepted: None,
                text: None,
                pass: None,
                certificate_exception: None,
                origin: None,
                observed_at: None,
                forwarded: false,
            })
        }
    })
    .await
    .expect("refresh chain must succeed");

    assert_eq!(followed.fetched.url.path(), "/final");
    assert_eq!(
        *usage_during_fetch.lock(),
        vec![1, 1],
        "HTTP admission must be held during hop 1 fetch AND re-acquired for refresh hop 2 fetch"
    );
    assert_eq!(
        *reading.usage_during_read.lock(),
        vec![0, 0],
        "HTTP admission must be given back BEFORE markup/CPU-pool read on BOTH hop 1 and hop 2"
    );
    assert_eq!(governor.share().usage(WorkKind::Http).0, 0);

    drop(followed);
    assert_eq!(of_run.pending_bytes.read(), 0);
    live.finish().await;
}

/// Out-of-order drops of overlapping [`OwnOpening`] guards (e.g. a cancelled
/// tier-race navigation unwinding after an escalation already entered its own
/// opening) must preserve the newer opening's `own_hand_over`, while LIFO drops
/// restore the enclosing opening's `own_hand_over`.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory OwnOpening drop-order test"
)]
#[tokio::test]
async fn own_opening_out_of_order_drop_preserves_newer_hand_over() {
    use goodfetch_engine::lease::LeaseCheck;

    use super::super::FetchTiers;
    use super::super::served::{BorrowedAttemptKey, OwnOpening};

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let limits =
        goodfetch_engine::response_limits::Limits::of_run(live.browser.identity.settings());
    let base = test_hand_over(&of_run, &second_copies, "req-race", 1, Arc::clone(&lease));
    let first = Arc::new(base.capturing(crate::Capture::under(limits)));
    let second = Arc::new(base.capturing(crate::Capture::under(limits)));

    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&base));
    let attempt = base.attempt();
    let lookup = BorrowedAttemptKey::from_hand_over(&base);

    // Out-of-order drop: #1 enters, #2 enters, #1 drops first -> #2 stays active.
    let opening_1 = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&first));
    let opening_2 = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&second));
    let active_before = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("active opening");
    assert!(Arc::ptr_eq(&active_before, &second));

    drop(opening_1);
    let active_after_first_drop = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("newer opening must survive out-of-order drop of older opening");
    assert!(Arc::ptr_eq(&active_after_first_drop, &second));

    drop(opening_2);
    let restored_base = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("base hand_over restored once all openings drop");
    assert!(Arc::ptr_eq(&restored_base, &base));

    // Nested LIFO drop: #1 enters, #2 enters, #2 drops first -> #1 restored.
    let outer = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&first));
    let inner = OwnOpening::enter(&tiers.served, lookup, Arc::clone(&second));
    drop(inner);
    let restored_outer = tiers
        .served
        .lookup_attempt(&run_id, &attempt, true)
        .expect("enclosing opening restored on LIFO drop");
    assert!(Arc::ptr_eq(&restored_outer, &first));
    drop(outer);
    assert!(Arc::ptr_eq(
        &tiers
            .served
            .lookup_attempt(&run_id, &attempt, true)
            .unwrap(),
        &base
    ));

    drop(guard);
    assert!(tiers.table_counts().is_empty());
    live.finish().await;
}

/// [`AttemptPages::scoped_hand_over`] applies a temporary [`HandOver`] (such as
/// attaching a browser-sample `Capture`) only while its guard is held and
/// restores the base [`HandOver`] on drop so subsequent tiers never see stale
/// capture state.
#[expect(
    clippy::disallowed_methods,
    reason = "tokio::test builds a test runtime for the in-memory scoped_hand_over test"
)]
#[tokio::test]
async fn scoped_hand_over_restores_previous_on_drop() {
    use goodfetch_engine::lease::LeaseCheck;

    use super::super::FetchTiers;

    let live = LiveRun::start().await;
    let run_id = live.browser.identity.id().clone();
    let (of_run, second_copies) = test_run_hand_over(&live);
    let lease: Arc<dyn LeaseCheck> = Arc::new(ToggleLease {
        released: crate::sync::Mutex::new(false),
    });
    let limits =
        goodfetch_engine::response_limits::Limits::of_run(live.browser.identity.settings());
    let base = test_hand_over(&of_run, &second_copies, "req-sample", 1, lease);
    let with_capture = Arc::new(base.capturing(crate::Capture::under(limits)));

    let tiers = FetchTiers::new();
    let guard = tiers.attempt_pages(Arc::clone(&base));
    let attempt = base.attempt();
    assert!(
        tiers
            .served
            .lookup_attempt(&run_id, &attempt, false)
            .unwrap()
            .capture()
            .is_none()
    );

    {
        let _scope = guard.scoped_hand_over(Arc::clone(&with_capture));
        let during = tiers
            .served
            .lookup_attempt(&run_id, &attempt, false)
            .unwrap();
        assert!(during.capture().is_some());
        assert!(Arc::ptr_eq(&during, &with_capture));
    }

    let after = tiers
        .served
        .lookup_attempt(&run_id, &attempt, false)
        .unwrap();
    assert!(after.capture().is_none());
    assert!(Arc::ptr_eq(&after, &base));

    drop(guard);
    assert!(tiers.table_counts().is_empty());
    live.finish().await;
}

/// Proof for F2 + F3: browser document `record_own_document` entries in
/// `Pages::pending_bytes` are cleaned up on `detach_browser_page` and
/// `AttemptPages::drop` (`table_counts().pending_bytes == 0`), and
/// oversized browser documents never charge past `max_body_size`.
#[test]
fn browser_reader_cleans_pending_bytes_and_enforces_max_body_size() {
    use goodfetch_page::page_value::{DocumentReader as _, ReadDocument};
    use goodfetch_protocol::page::PageId;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let tiers = super::super::FetchTiers::new();
        let (of_run, second_copies) = test_run_hand_over(&live);
        let pending =
            crate::PendingBytes::untracked_with(crate::BudgetScope::AllBodies, Some(2_048), 1_024);

        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = hand_over_with(
            &test_hand_over(
                &of_run,
                &second_copies,
                "req-browser",
                1,
                Arc::clone(&lease),
            ),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        let attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));

        let reader = super::super::reading::BrowserReader::new(
            Arc::clone(&tiers.served),
            Arc::clone(&hand_over),
        );
        let page_id = PageId("browser-page-1".to_owned());
        let headers = vec![("content-type".to_owned(), "text/html".to_owned())];
        let doc = ReadDocument {
            page_id: &page_id,
            request_id: "net-1",
            own: true,
            url: "https://shop.test/page",
            status: 200,
            headers: &headers,
        };
        let body = vec![b'a'; 512];
        let _ = reader.read(&doc, Some(&body));
        assert_eq!(tiers.table_counts().pending_bytes, 1);
        assert_eq!(pending.read(), 512);

        // Detaching the browser page must remove its pending_bytes entry immediately.
        tiers.served.detach_browser_page(&page_id);
        assert_eq!(tiers.table_counts().pending_bytes, 0);
        assert_eq!(pending.read(), 0);

        drop(attempt_pages);
        assert!(tiers.table_counts().is_empty());

        // Oversized browser document (> 1024 B slot) never charges past max_body_size,
        // and AttemptPages drop reclaims its pending_bytes table entry.
        let ho_big = hand_over_with(
            &test_hand_over(&of_run, &second_copies, "req-big", 1, lease),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        let guard_big = tiers.attempt_pages(Arc::clone(&ho_big));
        let reader_big = super::super::reading::BrowserReader::new(
            Arc::clone(&tiers.served),
            Arc::clone(&ho_big),
        );
        let page_big = PageId("browser-page-big".to_owned());
        let doc_big = ReadDocument {
            page_id: &page_big,
            request_id: "net-2",
            own: true,
            url: "https://shop.test/big",
            status: 200,
            headers: &headers,
        };
        let big_body = vec![b'z'; 3_000];
        let _ = reader_big.read(&doc_big, Some(&big_body));
        assert_eq!(tiers.table_counts().pending_bytes, 1);
        assert!(pending.read() <= 1_024, "must never exceed max_body_size");
        assert!(pending.peak() <= 2_048, "must never exceed budget");
        drop(guard_big);
        assert!(tiers.table_counts().is_empty());
        assert_eq!(pending.read(), 0);

        live.finish().await;
    });
}

struct MetaRefreshReader(goodfetch_counted_work::CountedWork);

impl crate::chain::Reading for MetaRefreshReader {
    type Read = ();
    type Decoded = crate::driver::Fetched;
    fn decode(&self, fetched: crate::driver::Fetched) -> crate::driver::Fetched {
        fetched
    }
    fn on_pool(&self, _: &crate::driver::Fetched) -> bool {
        true
    }
    fn read(
        &self,
        fetched: crate::driver::Fetched,
        follows: &dyn Fn(&crate::refresh::Refresh) -> bool,
    ) -> crate::chain::HopRead<()> {
        match crate::refresh::in_markup(&fetched.url, &fetched.body, &self.0) {
            Some(refresh) if follows(&refresh) => crate::chain::HopRead::Refresh(refresh),
            Some(_) | None => crate::chain::HopRead::Document(()),
        }
    }
    fn work(&self) -> &goodfetch_counted_work::CountedWork {
        &self.0
    }
}

/// Proof for F5(a): under `all_bodies`, a `<meta http-equiv="refresh">`
/// hop keeps its sole reserved slot across the refresh hop and settles it
/// once on `Step::End`, so peak bytes never exceed `max_body_size`.
#[test]
fn all_bodies_refresh_hop_keeps_reservation_until_final_document() {
    use goodfetch_counted_work::CountedWork;

    use crate::chain::{Following, ReadingRuntime, follow_reading};
    use crate::driver::{FetchFailure, Fetched, Hop};
    use crate::gate::ChainGate;
    use crate::headers::Headers;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let layers = goodfetch_engine::settings::Layers {
            run: goodfetch_engine::settings::Values::read(
                goodfetch_protocol::settings::SettingsLayer::Run,
                serde_json::json!({
                    "site_preferences": {
                        "respect_robots_txt": false,
                        "respect_use_signals": false,
                    }
                })
                .as_object()
                .unwrap(),
                goodfetch_protocol::catalog::Product::Foxhound,
            )
            .unwrap(),
            ..goodfetch_engine::settings::Layers::default()
        };
        let (of_run, second_copies) = test_run_hand_over_with(&live, &layers);
        let pending =
            crate::PendingBytes::untracked_with(crate::BudgetScope::AllBodies, Some(1_024), 1_024);
        let hand_over = hand_over_with(
            &test_hand_over(
                &of_run,
                &second_copies,
                "req-refresh-ab",
                1,
                Arc::new(AlwaysLiveLease),
            ),
            |inputs| inputs.attempt_bytes = pending.try_reserve_attempt(1, false).unwrap(),
        );
        assert_eq!(pending.read(), 1_024);

        let gate = ChainGate {
            hand_over: Arc::clone(&hand_over),
        };
        let reading = Arc::new(MetaRefreshReader(CountedWork::default()));
        let following = Following {
            max: 5,
            refresh: true,
            refresh_max_delay: Some(std::time::Duration::from_secs(5)),
            handled: std::collections::BTreeSet::new(),
            retry_after_max: None,
            conditional_revisit: false,
        };
        let first = Hop::get(url::Url::parse("https://shop.test/stub").unwrap());
        let followed = follow_reading(
            first,
            &following,
            &gate,
            ReadingRuntime {
                clock: &live.browser.identity.clock(),
                owner: live.browser.identity.owner(),
                reading: &reading,
            },
            |hop| async move {
                let body: &'static [u8] = if hop.url.path() == "/stub" {
                    br#"<html><head><meta http-equiv="refresh" content="0;url=/final"></head></html>"#
                } else {
                    b"<html><body>final page</body></html>"
                };
                Ok::<_, FetchFailure>(Fetched {
                    url: hop.url,
                    status: 200,
                    headers: Headers::from_pairs(vec![(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )]),
                    body: bytes::Bytes::from_static(body),
                    unaccepted: None,
                    text: None,
                    pass: None,
                    certificate_exception: None,
                    origin: None,
                    observed_at: None,
                    forwarded: false,
                })
            },
        )
        .await
        .expect("two-hop meta refresh must succeed");

        assert_eq!(followed.redirects.len(), 1);
        assert_eq!(
            pending.read(),
            u64::try_from(followed.fetched.body.len()).unwrap()
        );
        assert_eq!(pending.peak(), 1_024);
        drop(followed);
        assert_eq!(pending.read(), 0);
        live.finish().await;
    });
}

/// Proof for F8: `FetchTiers::browser_signature` enforces
/// `Limits::judge_rendered_document` under `crawl.analysis.budget_scope: all_bodies`,
/// refusing rendered HTML larger than `network.max_body_size` with
/// `response_limit_exceeded` naming `network.max_body_size`, while succeeding
/// under `waiting`.
#[test]
fn browser_signature_enforces_max_body_size_under_all_bodies() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;
    use goodfetch_protocol::response_limits::{NETWORK_MAX_BODY_SIZE, RESPONSE_LIMIT_EXCEEDED};

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let big_html = format!(
            "<html><body><main>{}</main></body></html>",
            "x".repeat(2_048)
        );
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::oversized_dom(big_html)));
        let page_id = PageId("sig-page-1".to_owned());

        let live_all = LiveRun::start_with(Some(serde_json::json!({
            "crawl": {
                "analysis": {
                    "budget_scope": "all_bodies",
                    "max_pending_bytes": 4_096,
                }
            },
            "network": { "max_body_size": 1_024 },
        })))
        .await;
        let refused = tiers
            .browser_signature(
                &live_all.browser.identity,
                &page_id,
                "https://shop.test/big-dom",
                None,
            )
            .await
            .expect_err("all_bodies must refuse oversized DOM before hashing");
        assert_eq!(refused.code(), RESPONSE_LIMIT_EXCEEDED.name);
        assert!(
            refused.message().contains(NETWORK_MAX_BODY_SIZE.name),
            "refusal must name network.max_body_size: {refused}"
        );
        live_all.finish().await;

        let live_wait = LiveRun::start_with(Some(serde_json::json!({
            "crawl": {
                "analysis": {
                    "budget_scope": "waiting",
                    "max_pending_bytes": 4_096,
                }
            },
            "network": { "max_body_size": 1_024 },
        })))
        .await;
        let allowed = tiers
            .browser_signature(
                &live_wait.browser.identity,
                &page_id,
                "https://shop.test/big-dom",
                None,
            )
            .await
            .expect("waiting must allow oversized DOM signature");
        assert!(allowed.is_some());
        live_wait.finish().await;
    });
}

/// Regression for `after_response` `{ body }` on live browser pages:
/// - Document pages update the DOM via `document.write` AND serve the
///   replaced bytes from `response.body`.
/// - Non-document/binary pages update the stored bytes for `response.body`
///   and skip `document.write`.
#[test]
fn replace_body_updates_live_browser_response_and_skips_document_write_for_non_document() {
    use goodfetch_page::page_value::HandlerPages as _;
    use goodfetch_protocol::page::PageId;

    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let live = LiveRun::start().await;
        let reads = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let tiers = super::super::FetchTiers::new();
        tiers.opened(Arc::new(StubBrowserPages::recording_reads(Arc::clone(
            &reads,
        ))));

        let doc_page = PageId("doc-page".to_owned());
        let html = b"<html><body>replaced</body></html>";
        tiers
            .replace_body(
                &live.browser,
                &doc_page,
                Some("req-doc"),
                html.to_vec(),
                goodfetch_engine::run_files::BodyEncodingHint::new(
                    Some("sjis"),
                    Some("text/html; charset=utf-8"),
                ),
            )
            .await;
        assert_eq!(reads.lock().len(), 1);
        assert_eq!(
            reads.lock()[0],
            serde_json::json!("<html><body>replaced</body></html>")
        );
        let Some(super::super::served::PageCall::Browser(doc_state)) =
            tiers.served.page_call(&doc_page, None)
        else {
            panic!("replaced browser page state present");
        };
        let replaced = (*doc_state)
            .into_call_parts()
            .replaced_body
            .expect("replaced_body recorded for live browser document page");
        assert!(replaced.matches_request("req-doc"));
        let store = replaced.into_store_parts();
        assert_eq!(store.request_id, "req-doc");
        assert_eq!(store.body.as_ref(), html);
        assert_eq!(store.document_encoding.as_deref(), Some("sjis"));
        assert_eq!(
            store.content_type.as_deref(),
            Some("text/html; charset=utf-8")
        );

        let (of_run, second_copies) = test_run_hand_over(&live);
        let lease: Arc<dyn goodfetch_engine::lease::LeaseCheck> = Arc::new(ToggleLease {
            released: crate::sync::Mutex::new(false),
        });
        let hand_over = test_hand_over(&of_run, &second_copies, "req-bin", 1, lease);
        let _attempt_pages = tiers.attempt_pages(Arc::clone(&hand_over));
        let bin_page = PageId("bin-page".to_owned());
        tiers.served.learn_browser_not_document(
            &hand_over,
            &bin_page,
            super::super::served::NotDocument::new(
                "application/octet-stream".to_owned(),
                Some("application/octet-stream; charset=windows-1252".to_owned()),
                "req-bin".to_owned(),
                bytes::Bytes::from_static(b"orig"),
                None,
                Arc::clone(&live.browser),
                None,
            ),
        );
        let replacement = vec![0xFF, 0x00, 0x42];
        tiers
            .replace_body(
                &live.browser,
                &bin_page,
                Some("req-bin"),
                replacement.clone(),
                goodfetch_engine::run_files::BodyEncodingHint::default(),
            )
            .await;
        assert_eq!(
            reads.lock().len(),
            1,
            "non-document browser page must NOT run document.write"
        );
        let Some(super::super::served::PageCall::Browser(bin_state)) =
            tiers.served.page_call(&bin_page, None)
        else {
            panic!("non-document browser page state present");
        };
        let not_doc = (*bin_state)
            .into_call_parts()
            .not_document
            .expect("not_document state preserved");
        assert!(not_doc.matches_request("req-bin"));
        let bin_store = not_doc.into_store_parts();
        assert_eq!(bin_store.request_id, "req-bin");
        assert_eq!(bin_store.body.as_ref(), replacement.as_slice());
        assert_eq!(
            bin_store.content_type_header.as_deref(),
            Some("application/octet-stream; charset=windows-1252")
        );

        live.finish().await;
    });
}
