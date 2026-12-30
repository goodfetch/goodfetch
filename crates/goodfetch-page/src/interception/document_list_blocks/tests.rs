use rstest::rstest;

use super::*;

#[test]
fn non_committing_navigation_preserves_committed_document_top_document_epoch_and_blocks() {
    let mut scope = DocumentListBlocks::new();

    scope.begin_navigation("https://clean-up.test/app", Some("L1"));
    scope.commit("L1", "https://clean-up.test/app");
    assert_eq!(scope.navigation_epoch(), 1);
    assert_eq!(&*scope.top_document(), "https://clean-up.test/app");

    assert_eq!(
        scope.record(
            1,
            "https://clean-up.test/js/tracker-a.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("n1"),
                loader_id: Some("L1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 1);

    // Start a pending navigation that will return 204 No Content.
    scope.begin_navigation("https://other.test/204", Some("L2"));
    assert_eq!(&*scope.top_document(), "https://clean-up.test/app");
    assert_eq!(scope.navigation_epoch(), 1);
    assert_eq!(scope.snapshot(None).len(), 1);

    // While L2 is pending, D1's subresources and OOPIF at epoch 1 still record.
    assert_eq!(
        scope.record(
            2,
            "https://clean-up.test/js/tracker-b.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("n2"),
                loader_id: Some("L1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(
        scope.record(
            3,
            "https://frame.test/js/oopif.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_epoch: Some(1),
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 3);

    // Cancel L2 (204/abort): D1 stays committed and subsequent blocks still record.
    assert_eq!(
        scope.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://clean-up.test/app"),
        }
    );
    assert_eq!(&*scope.top_document(), "https://clean-up.test/app");
    assert_eq!(scope.navigation_epoch(), 1);
    assert_eq!(scope.snapshot(None).len(), 3);
    assert_eq!(
        scope.record(
            4,
            "https://clean-up.test/js/tracker-c.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("n4"),
                loader_id: None,
                referer: Some("https://clean-up.test/app"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 4);

    // Download cancellation by URL preserves D1.
    scope.begin_navigation("https://other.test/file.pdf", Some("L3"));
    assert_eq!(
        scope.cancel_pending_navigation_by_url("https://other.test/file.pdf#page=1"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://clean-up.test/app"),
        }
    );
    assert_eq!(&*scope.top_document(), "https://clean-up.test/app");
    assert_eq!(scope.navigation_epoch(), 1);
    assert_eq!(scope.snapshot(None).len(), 4);

    // Superseding nav L4 -> L5: stale cancel(L4) must NOT cancel L5.
    scope.begin_navigation("https://other.test/l4", Some("L4"));
    scope.begin_navigation("https://other.test/l5", Some("L5"));
    assert_eq!(
        scope.cancel_pending_navigation(Some("L4")),
        CancelOutcome::NotMatched
    );
    assert_eq!(
        scope.record(
            5,
            "https://other.test/js/pre-l5.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("n5"),
                loader_id: Some("L5"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    scope.commit("L5", "https://other.test/l5");
    assert_eq!(&*scope.top_document(), "https://other.test/l5");
    assert_eq!(scope.navigation_epoch(), 2);
    let snap = scope.snapshot(None);
    assert_eq!(snap.len(), 1);
    assert_eq!(&*snap[0].url, "https://other.test/js/pre-l5.js");

    // Failed nav L6 cancelled via cancel_pending_navigation can still commit
    // a browser error page under the same loaderId L6.
    scope.begin_navigation("https://bad.test/fail", Some("L6"));
    assert_eq!(
        scope.cancel_pending_navigation(Some("L6")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://other.test/l5"),
        }
    );
    scope.commit("L6", "chrome-error://chromewebdata/");
    assert_eq!(&*scope.top_document(), "chrome-error://chromewebdata/");
    assert_eq!(scope.navigation_epoch(), 3);
    assert!(scope.is_empty());
}

#[test]
fn departing_pagehide_beacons_ping_origin_only_and_no_referrer_never_bleed() {
    // Cross-origin D1 -> D2.
    let mut scope = DocumentListBlocks::new();
    scope.begin_navigation("http://clean-up.test:4000/leave", Some("L1"));
    scope.commit("L1", "http://clean-up.test:4000/leave");
    scope.observe_subframe("sub-1", Some("main"), None);

    // Pre-commit navigation to D2.
    scope.begin_navigation("http://5.access.test:4000/interstitial", Some("L2"));
    assert_eq!(
        scope.record(
            1,
            "http://clean-up.test:4000/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("pre-ping"),
                is_ping: true,
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    scope.commit("L2", "http://5.access.test:4000/interstitial");
    assert!(scope.is_empty());

    // Post-commit Ping beacons (with/without Referer and Origin) are rejected.
    let mut assert_post_ping_rejected =
        |seq: u64, referer: Option<&str>, origin_header: Option<&str>| {
            assert_eq!(
                scope.record(
                    seq,
                    "http://clean-up.test:4000/js/adobe-analytics.js",
                    List::Trackers,
                    &ListBlockOrigin {
                        network_id: Some("post-ping"),
                        referer,
                        origin_header,
                        is_ping: true,
                        is_main_frame: true,
                        ..ListBlockOrigin::default()
                    },
                ),
                RecordOutcome::Rejected
            );
        };
    assert_post_ping_rejected(10, Some("http://clean-up.test:4000/leave"), None);
    assert_post_ping_rejected(11, None, Some("http://clean-up.test:4000"));
    assert_post_ping_rejected(12, None, None);
    assert_post_ping_rejected(
        13,
        Some("http://5.access.test:4000/interstitial"),
        Some("http://5.access.test:4000"),
    );
    assert_eq!(scope.snapshot(None), Vec::new());

    // Post-commit keepalive POST with no-referrer + departing Origin header -> Rejected.
    assert_eq!(
        scope.record(
            20,
            "http://clean-up.test:4000/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("post-keepalive-origin"),
                origin_header: Some("http://clean-up.test:4000"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());

    // Post-commit keepalive GET / Image with no-referrer, no Origin, no loader -> Unconfirmed.
    assert_eq!(
        scope.record(
            21,
            "http://clean-up.test:4000/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("post-keepalive-noref"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(scope.snapshot(None), Vec::new());

    // Departed same-process iframe `sub-1` from D1 is rejected even under no-referrer.
    assert_eq!(
        scope.record(
            22,
            "http://clean-up.test:4000/js/subframe-beacon.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("sub-1-beacon"),
                frame_id: Some("sub-1"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());

    // Legitimate D2 script under Referrer-Policy: no-referrer promotes on RequestSent(L2).
    assert_eq!(
        scope.record(
            23,
            "http://5.access.test:4000/js/challenge-check.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(scope.snapshot(None), Vec::new());
    scope.observe_request_loader("net-d2".to_owned(), "L2");
    let snap = scope.snapshot(None);
    assert_eq!(snap.len(), 1);
    assert_eq!(
        &*snap[0].url,
        "http://5.access.test:4000/js/challenge-check.js"
    );

    // Legitimate D2 same-process iframe records immediately even under no-referrer.
    assert_eq!(
        scope.record(
            24,
            "http://5.access.test:4000/js/iframe-check.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-sub-2"),
                frame_id: Some("sub-2"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 2);

    // Same-origin D1 -> D2 with origin-only Referer (`Referrer-Policy: origin`).
    let mut same_origin = DocumentListBlocks::new();
    same_origin.begin_navigation("https://shop.test/leave", Some("L1"));
    same_origin.commit("L1", "https://shop.test/leave");
    same_origin.begin_navigation("https://shop.test/challenge", Some("L2"));
    same_origin.commit("L2", "https://shop.test/challenge");

    // Departing Ping with origin-only Referer -> Rejected.
    assert_eq!(
        same_origin.record(
            1,
            "https://shop.test/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("so-ping"),
                referer: Some("https://shop.test/"),
                is_ping: true,
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // Departing non-Ping with origin-only Referer (same-origin and cross-origin targets) -> Unconfirmed, then dropped on L1.
    assert_eq!(
        same_origin.record(
            2,
            "https://shop.test/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old-same"),
                referer: Some("https://shop.test/"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        same_origin.record(
            3,
            "https://cdn.vendor.test/beacon.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old-xorig"),
                referer: Some("https://shop.test/"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(same_origin.snapshot(None), Vec::new());
    same_origin.observe_request_loader("net-old-same".to_owned(), "L1");
    same_origin.observe_request_loader("net-old-xorig".to_owned(), "L1");
    assert_eq!(same_origin.snapshot(None), Vec::new());
    assert!(!same_origin.has_any());

    // Legitimate D2 cross-origin script with observe_request_loader AFTER record().
    assert_eq!(
        same_origin.record(
            4,
            "https://cdn.vendor.test/check-after.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d2-after"),
                referer: Some("https://shop.test/"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    same_origin.observe_request_loader("net-d2-after".to_owned(), "L2");

    // Legitimate D2 cross-origin script with observe_request_loader BEFORE record().
    same_origin.observe_request_loader("net-d2-before".to_owned(), "L2");
    assert_eq!(
        same_origin.record(
            5,
            "https://cdn.vendor.test/check-before.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d2-before"),
                referer: Some("https://shop.test/"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    let snap = same_origin.snapshot(None);
    assert_eq!(snap.len(), 2);
    assert_eq!(&*snap[0].url, "https://cdn.vendor.test/check-after.js");
    assert_eq!(&*snap[1].url, "https://cdn.vendor.test/check-before.js");
}

#[test]
fn same_url_reload_dedup_collision_never_wipes_l2_entry() {
    let setup = || {
        let mut scope = DocumentListBlocks::new();
        scope.begin_navigation("https://clean-up.test/same", Some("L1"));
        scope.commit("L1", "https://clean-up.test/same");
        scope.begin_navigation("https://clean-up.test/same", Some("L2"));
        scope.commit("L2", "https://clean-up.test/same");
        scope
    };
    let target = "https://clean-up.test/js/adobe-analytics.js";

    // Ordering A: L1 (loader: None) -> L2 (loader: L2) -> observe(net-old, L1).
    let mut a = setup();
    assert_eq!(
        a.record(
            1,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        a.record(
            2,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-new"),
                loader_id: Some("L2"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    a.observe_request_loader("net-old".to_owned(), "L1");
    let snap_a = a.snapshot(None);
    assert_eq!(snap_a.len(), 1);
    assert_eq!(snap_a[0].seq, 2);

    // Ordering B: L1 (None) -> L2 (None) -> observe(net-old, L1) -> observe(net-new, L2).
    let mut b = setup();
    assert_eq!(
        b.record(
            1,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        b.record(
            2,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-new"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    b.observe_request_loader("net-old".to_owned(), "L1");
    assert_eq!(b.snapshot(None), Vec::new());
    b.observe_request_loader("net-new".to_owned(), "L2");
    let snap_b = b.snapshot(None);
    assert_eq!(snap_b.len(), 1);
    assert_eq!(snap_b[0].seq, 2);

    // Ordering C: L1 (None) -> L2 (None) -> observe(net-new, L2) -> observe(net-old, L1).
    let mut c = setup();
    assert_eq!(
        c.record(
            1,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        c.record(
            2,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-new"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    c.observe_request_loader("net-new".to_owned(), "L2");
    c.observe_request_loader("net-old".to_owned(), "L1");
    let snap_c = c.snapshot(None);
    assert_eq!(snap_c.len(), 1);
    assert_eq!(snap_c[0].seq, 2);

    // Monotonic seq: earlier unconfirmed entry reconciling after a newer
    // confirmed entry for the same (url, list) preserves the higher seq.
    let mut d = setup();
    assert_eq!(
        d.record(
            5,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-a"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        d.record(
            6,
            target,
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-b"),
                loader_id: Some("L2"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    d.observe_request_loader("net-a".to_owned(), "L2");
    let snap_d = d.snapshot(None);
    assert_eq!(snap_d.len(), 1);
    assert_eq!(snap_d[0].seq, 6);
}

#[test]
fn reset_advances_epoch_and_multi_hop_and_pushstate_invariants() {
    let mut scope = DocumentListBlocks::new();

    // reset() preserves and advances navigation_epoch monotonically and parks the page.
    scope.begin_navigation("http://a.test/p1", Some("L1"));
    scope.commit("L1", "http://a.test/p1");
    assert_eq!(scope.navigation_epoch(), 1);
    scope.reset();
    assert_eq!(scope.navigation_epoch(), 2);
    assert_eq!(
        scope.record(
            1,
            "http://frame.test/old.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_epoch: Some(1),
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    // S6: OOPIF attaching while ParkedAfterReset (even at current epoch) is rejected.
    assert_eq!(
        scope.record(
            2,
            "http://frame.test/parked-oopif.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_epoch: Some(2),
                is_frame_detached: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // Once Request 2 commits L2, detached OOPIF is rejected and live OOPIF confirms.
    scope.begin_navigation("http://b.test/p2", Some("L2"));
    scope.commit("L2", "http://b.test/p2");
    assert_eq!(scope.navigation_epoch(), 3);
    assert_eq!(
        scope.record(
            3,
            "http://frame.test/detached.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_epoch: Some(3),
                is_frame_detached: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            4,
            "http://frame.test/live.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_epoch: Some(3),
                is_frame_detached: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // Multi-hop rapid navigation D1 -> D2 -> D3 retains D1 in departing_urls.
    let mut hops = DocumentListBlocks::new();
    hops.begin_navigation("http://a.test/p1", Some("L1"));
    hops.commit("L1", "http://a.test/p1");
    hops.begin_navigation("http://b.test/p2", Some("L2"));
    hops.commit("L2", "http://b.test/p2");
    hops.begin_navigation("http://c.test/p3", Some("L3"));
    hops.commit("L3", "http://c.test/p3");
    assert_eq!(
        hops.record(
            1,
            "http://a.test/js/slow-beacon.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("late-d1"),
                referer: Some("http://a.test/p1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(hops.snapshot(None), Vec::new());

    // Same-document pushState updates committed URL without clearing blocks or
    // bumping epoch, and the updated URL becomes departing on commit.
    let mut spa = DocumentListBlocks::new();
    spa.begin_navigation("https://spa.test/home", Some("L1"));
    spa.commit("L1", "https://spa.test/home");
    assert_eq!(
        spa.record(
            1,
            "https://spa.test/js/t.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("spa-1"),
                loader_id: Some("L1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    let epoch_before = spa.navigation_epoch();
    assert!(spa.update_committed_url_within_document("https://spa.test/checkout"));
    assert_eq!(&*spa.top_document(), "https://spa.test/checkout");
    assert_eq!(spa.navigation_epoch(), epoch_before);
    assert_eq!(spa.snapshot(None).len(), 1);

    spa.begin_navigation("https://other.test/chal", Some("L2"));
    spa.commit("L2", "https://other.test/chal");
    assert_eq!(
        spa.record(
            2,
            "https://spa.test/js/bye.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("spa-bye"),
                referer: Some("https://spa.test/checkout"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(spa.snapshot(None), Vec::new());
}

#[test]
fn live_same_process_subframe_matching_departing_main_frame_url_confirms() {
    let mut scope = DocumentListBlocks::new();

    // Visit 1: top-level navigation to `/same-process-frame`.
    scope.begin_navigation("http://clean-up.test:4000/same-process-frame", Some("L1"));
    scope.commit("L1", "http://clean-up.test:4000/same-process-frame");
    scope.observe_subframe("sub-old", Some("main"), None);

    // Visit 2: top-level challenge embedding `<iframe src="/same-process-frame">`.
    scope.begin_navigation(
        "http://clean-up.test:4000/same-process-framed-challenge",
        Some("L2"),
    );
    scope.commit(
        "L2",
        "http://clean-up.test:4000/same-process-framed-challenge",
    );
    scope.observe_subframe("sub-live", Some("main"), None);

    // Live subframe of D2 whose Referer equals Visit 1's departing URL must confirm.
    assert_eq!(
        scope.record(
            1,
            "http://clean-up.test:4000/js/adobe-analytics.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-live-sub"),
                frame_id: Some("sub-live"),
                referer: Some("http://clean-up.test:4000/same-process-frame"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    let snap = scope.snapshot(None);
    assert_eq!(snap.len(), 1);
    assert_eq!(
        &*snap[0].url,
        "http://clean-up.test:4000/js/adobe-analytics.js"
    );

    // Live subframe whose Origin header matches a cross-origin departing URL also confirms.
    let mut xorig = DocumentListBlocks::new();
    xorig.begin_navigation("http://vendor.test:4000/widget", Some("L1"));
    xorig.commit("L1", "http://vendor.test:4000/widget");
    xorig.begin_navigation("http://clean-up.test:4000/challenge", Some("L2"));
    xorig.commit("L2", "http://clean-up.test:4000/challenge");
    xorig.observe_subframe("sub-live-x", Some("main"), None);
    assert_eq!(
        xorig.record(
            1,
            "http://vendor.test:4000/js/check.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-live-x"),
                frame_id: Some("sub-live-x"),
                referer: Some("http://vendor.test:4000/widget"),
                origin_header: Some("http://vendor.test:4000"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // Ping from a live subframe without a Step-3 loader match stays rejected.
    assert_eq!(
        scope.record(
            2,
            "http://clean-up.test:4000/js/ping-beacon.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-sub-ping"),
                frame_id: Some("sub-live"),
                referer: Some("http://clean-up.test:4000/same-process-frame"),
                is_ping: true,
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // Retired subframe from Visit 1 is still rejected.
    assert_eq!(
        scope.record(
            3,
            "http://clean-up.test:4000/js/old-sub.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-old-sub"),
                frame_id: Some("sub-old"),
                referer: Some("http://clean-up.test:4000/same-process-frame"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // Unobserved departing about:blank subframe with departing Referer stays rejected.
    assert_eq!(
        scope.record(
            4,
            "http://clean-up.test:4000/js/blank-sub.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-blank-sub"),
                frame_id: Some("sub-untracked-blank"),
                referer: Some("http://clean-up.test:4000/same-process-frame"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None).len(), 1);
}

#[test]
fn reset_retires_live_document_and_subframes_across_spare_page_live_reuse() {
    let mut scope = DocumentListBlocks::new();

    // Request 1 commits D1 with a live subframe `sub-1` and an uncommitted pending nav.
    scope.begin_navigation("https://clean-up.test/doc1", Some("L1"));
    scope.commit("L1", "https://clean-up.test/doc1");
    scope.observe_subframe("sub-1", Some("main"), None);
    scope.begin_navigation("https://clean-up.test/pending-r1", Some("L-pend"));
    assert_eq!(scope.navigation_epoch(), 1);

    // Release (`clear_for_release`) + reuse (`activate_for_request`) under `SparePageMode::Live`
    // call `reset()` twice while the tab stays parked on D1.
    scope.reset();
    scope.reset();
    assert_eq!(scope.navigation_epoch(), 3);
    assert!(scope.is_empty());
    assert!(!scope.has_any());

    // Pre-commit (while tab is still parked on D1): D1's subframe, loader,
    // pending loader, Referer, Origin, and no-referrer beacons must all reject
    // without buffering dead unconfirmed entries.
    assert_eq!(
        scope.record(
            1,
            "https://clean-up.test/js/sub1-pre.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-sub1-pre"),
                frame_id: Some("sub-1"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            2,
            "https://clean-up.test/js/l1-pre.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1-pre"),
                loader_id: Some("L1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            3,
            "https://clean-up.test/js/lpend-pre.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-lpend-pre"),
                loader_id: Some("L-pend"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            4,
            "https://clean-up.test/js/ref-pre.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ref-pre"),
                referer: Some("https://clean-up.test/doc1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            5,
            "https://clean-up.test/js/origin-pre.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-origin-pre"),
                origin_header: Some("https://clean-up.test"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            6,
            "https://clean-up.test/js/noref-parked.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-noref-parked"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());
    assert!(!scope.has_any());

    // Request 2 navigates to D2 (`L2`, cross-origin) and commits.
    scope.begin_navigation("https://5.access.test/interstitial", Some("L2"));
    scope.commit("L2", "https://5.access.test/interstitial");
    assert_eq!(scope.navigation_epoch(), 4);

    // Post-commit: departing D1 subframe (even no-referrer) and main-frame
    // beacons (loader L1, Referer, Origin, and no-referrer reconciled to L1)
    // must all be rejected / dropped and never enter D2.
    assert_eq!(
        scope.record(
            10,
            "https://clean-up.test/js/sub1-post.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-sub1-post"),
                frame_id: Some("sub-1"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            11,
            "https://clean-up.test/js/l1-post.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1-post"),
                loader_id: Some("L1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            12,
            "https://clean-up.test/js/ref-post.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ref-post"),
                referer: Some("https://clean-up.test/doc1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            13,
            "https://clean-up.test/js/origin-post.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-origin-post"),
                origin_header: Some("https://clean-up.test"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            14,
            "https://clean-up.test/js/noref-post.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-noref-post"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    scope.observe_request_loader("net-noref-post".to_owned(), "L1");
    assert_eq!(scope.snapshot(None), Vec::new());
    assert!(!scope.has_any());

    // Legitimate D2 main-frame and live subframe blocks record cleanly.
    scope.observe_subframe("sub-2", Some("main"), None);
    assert_eq!(
        scope.record(
            15,
            "https://5.access.test/js/chal.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d2"),
                loader_id: Some("L2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(
        scope.record(
            16,
            "https://5.access.test/js/sub2.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-sub2"),
                frame_id: Some("sub-2"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 2);

    // Same-URL reuse across `reset()`: Request 1 on `/same` -> `reset()` ->
    // Request 2 pending `/same` must NOT let D1's Referer confirm into pending.
    let mut same = DocumentListBlocks::new();
    same.begin_navigation("https://clean-up.test/same", Some("L1"));
    same.commit("L1", "https://clean-up.test/same");
    same.reset();
    same.begin_navigation("https://clean-up.test/same", Some("L2"));
    assert_eq!(
        same.record(
            1,
            "https://clean-up.test/js/d1-bye.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d1-same"),
                referer: Some("https://clean-up.test/same"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    same.observe_request_loader("net-d1-same".to_owned(), "L1");
    same.commit("L2", "https://clean-up.test/same");
    assert_eq!(same.snapshot(None), Vec::new());
    assert!(!same.has_any());
}

/// Regression for #1065 R4 B1 + S2: 65 transient iframe attach+detach(Remove)
/// cycles on D1 neither evict D1's live `sub-live` from `subframes` nor evict
/// D0's `sub-d0` from `departing_frames`; on D2 commit `sub-live` retires cleanly.
#[test]
fn transient_iframe_churn_preserves_live_subframe_and_departing_frames() {
    let mut scope = DocumentListBlocks::new();

    // D0 has `sub-d0`.
    scope.begin_navigation("https://clean-up.test/d0", Some("L0"));
    scope.commit("L0", "https://clean-up.test/d0");
    scope.observe_subframe("sub-d0", Some("main"), Some("L0-sub"));

    // Commit D1: `sub-d0` moves to `departing_frames`, D0 URL enters `departing_urls`.
    scope.begin_navigation("https://clean-up.test/d1", Some("L1"));
    scope.commit("L1", "https://clean-up.test/d1");
    scope.observe_subframe("sub-live", Some("main"), Some("L1-sub"));

    // Churn 65 transient iframes (attach + detach(Remove)).
    for idx in 0..65_u32 {
        let id = format!("tmp-{idx}");
        scope.observe_subframe(&id, Some("main"), None);
        scope.detach_subframe(&id, FrameDetachReason::Remove);
    }

    // `sub-live` stays live in `subframes` and confirms even with D0's departing Referer.
    assert_eq!(
        scope.record(
            1,
            "https://clean-up.test/js/live-after-churn.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-live"),
                frame_id: Some("sub-live"),
                referer: Some("https://clean-up.test/d0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 1);

    // `sub-d0` was NOT evicted from `departing_frames` by the 65 `detached_frames`.
    assert_eq!(
        scope.record(
            2,
            "https://clean-up.test/js/d0-sub-late.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d0-sub"),
                frame_id: Some("sub-d0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None).len(), 1);

    // Commit D2: `sub-live` retires into `departing_frames` and is rejected.
    scope.begin_navigation("https://other.test/d2", Some("L2"));
    scope.commit("L2", "https://other.test/d2");
    assert_eq!(
        scope.record(
            3,
            "https://clean-up.test/js/live-now-departing.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-live-old"),
                frame_id: Some("sub-live"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());
}

/// Regression for #1065 R4 B1 + S3 + S4:
/// - `Remove(A)` retires entire subtree `A -> B -> C`;
/// - `Swap(A)` retires descendants `B, C` while keeping `A` unretired (allowing
///   `A->B->A` child attachment and same-doc swap-back) and retires `A` on the
///   next main-frame `commit()`;
/// - cross-document subframe navigation `FrameNavigated(A, L2)` retires prior
///   descendants `B, C` while keeping `A` live.
#[test]
fn detach_remove_swap_and_subframe_cross_doc_navigation_prune_descendants() {
    // 1. Remove(A) retires A, B, C.
    let mut rem = DocumentListBlocks::new();
    rem.commit("L1", "https://site.test/d1");
    rem.observe_subframe("A", Some("main"), Some("LA1"));
    rem.observe_subframe("B", Some("A"), Some("LB1"));
    rem.observe_subframe("C", Some("B"), Some("LC1"));
    rem.detach_subframe("A", FrameDetachReason::Remove);

    assert_eq!(
        rem.record(
            1,
            "https://site.test/a.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        rem.record(
            2,
            "https://site.test/b.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("B"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        rem.record(
            3,
            "https://site.test/c.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("C"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // 2. Swap(A) retires B, C, keeps A unretired for A->B->A child + swap-back,
    //    and main-frame commit retires both live and still-swapped subframes.
    let mut swp = DocumentListBlocks::new();
    swp.commit("L0", "https://site.test/d0");
    swp.commit("L1", "https://site.test/d1");
    swp.observe_subframe("A", Some("main"), Some("LA1"));
    swp.observe_subframe("B", Some("A"), Some("LB1"));
    swp.observe_subframe("C", Some("B"), Some("LC1"));
    swp.observe_subframe("S", Some("main"), Some("LS1"));
    swp.detach_subframe("A", FrameDetachReason::Swap);
    swp.detach_subframe("S", FrameDetachReason::Swap);

    // B and C were retired on Swap(A).
    assert_eq!(
        swp.record(
            10,
            "https://site.test/b.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("B"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        swp.record(
            11,
            "https://site.test/c.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("C"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // While A is swapped out (OOPIF), an A->B->A in-process child D attaches under A and confirms.
    swp.observe_subframe("D", Some("A"), Some("LD1"));
    assert_eq!(
        swp.record(
            12,
            "https://site.test/d.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("D"),
                referer: Some("https://site.test/d0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // A swaps back in-process via FrameNavigated(A, LA2): D (from A's swapped OOPIF doc)
    // is pruned, while A becomes live again and confirms even with departing Referer.
    swp.observe_subframe("A", Some("main"), Some("LA2"));
    assert_eq!(
        swp.record(
            13,
            "https://site.test/d-stale.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("D"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        swp.record(
            14,
            "https://site.test/a-back.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                referer: Some("https://site.test/d0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // Next main-frame commit retires BOTH live A and still-swapped S into departing_frames.
    swp.commit("L2", "https://other.test/d2");
    assert_eq!(
        swp.record(
            15,
            "https://site.test/a-depart.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        swp.record(
            16,
            "https://site.test/s-depart.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("S"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // 3. Cross-doc subframe FrameNavigated(A, LA2) retires prior descendants B, C.
    let mut nav = DocumentListBlocks::new();
    nav.commit("L1", "https://site.test/d1");
    nav.observe_subframe("A", Some("main"), Some("LA1"));
    nav.observe_subframe("B", Some("A"), Some("LB1"));
    nav.observe_subframe("C", Some("B"), Some("LC1"));
    nav.observe_subframe("A", Some("main"), Some("LA2"));

    assert_eq!(
        nav.record(
            20,
            "https://site.test/b-old.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("B"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        nav.record(
            21,
            "https://site.test/c-old.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("C"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        nav.record(
            22,
            "https://site.test/a-live.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
}

/// Regression for #1065 R4 B2 + S8:
/// - `FreshInitial` tracks `sub-0` and preserves `FreshInitial.blocks` across a
///   non-committing 204 navigation (S8);
/// - first `commit(L1)` retires `sub-0` into `departing_frames` (B2);
/// - `FreshInitial` with `sub-0` (or swapped subframe) -> `reset()` enters
///   `ParkedAfterReset` and retires those subframes.
#[test]
fn fresh_initial_tracks_and_retires_subframes_and_preserves_blocks_on_non_committing_nav() {
    let mut scope = DocumentListBlocks::new();
    scope.observe_subframe("sub-0", Some("main"), Some("L0-sub"));
    assert_eq!(
        scope.record(
            1,
            "https://init.test/js/t.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("sub-0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(scope.snapshot(None).len(), 1);

    // S8: starting a non-committing 204 navigation while FreshInitial does NOT
    // eagerly clear FreshInitial.blocks, and cancelling restores `""`.
    scope.begin_navigation("https://other.test/204", Some("L-204"));
    assert_eq!(scope.snapshot(None).len(), 1);
    assert_eq!(
        scope.cancel_pending_navigation(Some("L-204")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert_eq!(scope.snapshot(None).len(), 1);

    // B2: first commit retires `sub-0` so its departing beacon cannot bleed into D1.
    scope.begin_navigation("https://site.test/d1", Some("L1"));
    scope.commit("L1", "https://site.test/d1");
    assert!(scope.is_empty());
    assert_eq!(
        scope.record(
            2,
            "https://init.test/js/sub0-bleed.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("sub-0"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());

    // FreshInitial with live + swapped subframes -> reset() enters ParkedAfterReset
    // and retires both subframes.
    let mut parked = DocumentListBlocks::new();
    parked.observe_subframe("init-sub", Some("main"), None);
    parked.observe_subframe("init-swap", Some("main"), None);
    parked.detach_subframe("init-swap", FrameDetachReason::Swap);
    parked.reset();
    assert_eq!(
        parked.record(
            1,
            "https://init.test/js/parked.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-parked"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!parked.has_any());

    parked.commit("L1", "https://site.test/d1");
    assert_eq!(
        parked.record(
            2,
            "https://init.test/js/sub.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("init-sub"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        parked.record(
            3,
            "https://init.test/js/swap.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("init-swap"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
}

/// Regression for #1065 R4 B3: late `FrameAttached`/`FrameNavigated` carrying
/// a retired `parent_frame_id` (both direct child and grandchild chain) retires
/// the child into the same retired deque rather than `live_subframes`, keeping
/// `departing_frames` immune to `detached_frames` churn.
#[test]
fn late_child_and_grandchild_of_retired_parent_retire_into_same_bucket() {
    let mut scope = DocumentListBlocks::new();
    scope.commit("L1", "https://clean-up.test/d1");
    scope.observe_subframe("sub-d1", Some("main"), Some("L1-sub"));

    // Commit D2 -> `sub-d1` moves into `departing_frames`.
    scope.commit("L2", "https://5.access.test/d2");

    // Late child and grandchild of `sub-d1` arrive on D2 -> retire into `departing_frames`.
    scope.observe_subframe("sub-d1-child", Some("sub-d1"), None);
    scope.observe_subframe("sub-d1-grandchild", Some("sub-d1-child"), Some("L1-gc"));

    // 65 transient mid-document detach(Remove) frames cannot evict `departing_frames`.
    for idx in 0..65_u32 {
        let id = format!("churn-{idx}");
        scope.observe_subframe(&id, Some("main"), None);
        scope.detach_subframe(&id, FrameDetachReason::Remove);
    }

    assert_eq!(
        scope.record(
            1,
            "https://clean-up.test/js/child.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("sub-d1-child"),
                referer: Some("https://clean-up.test/d1"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            2,
            "https://clean-up.test/js/grandchild.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("sub-d1-grandchild"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // Mid-document detached parent also retires late child + grandchild into `detached_frames`.
    scope.observe_subframe("mid-parent", Some("main"), Some("LM1"));
    scope.detach_subframe("mid-parent", FrameDetachReason::Remove);
    scope.observe_subframe("mid-child", Some("mid-parent"), None);
    scope.observe_subframe("mid-grandchild", Some("mid-child"), Some("LM-gc"));
    assert_eq!(
        scope.record(
            3,
            "https://5.access.test/js/mid-child.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("mid-child"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            4,
            "https://5.access.test/js/mid-gc.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("mid-grandchild"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
}

/// Regression for #1065 R4 B4 + S7:
/// - `cancel_pending_navigation*` return `CancelOutcome::Cancelled { restored_url: "" }`
///   on `FreshInitial` and `ParkedAfterReset`, and `NotMatched` on mismatch;
/// - `reset()` after `about:blank` commit (empty `departing_urls`) and double-`reset()`
///   both stay `ParkedAfterReset` and reject with `has_any() == false`;
/// - `update_committed_url_within_document` returns `true` iff `Committed && pending.is_none()`.
#[test]
fn cancel_outcome_parked_after_reset_about_blank_and_pushstate_guards() {
    // 1. FreshInitial cancel returns Cancelled { restored_url: "" }.
    let mut fresh = DocumentListBlocks::new();
    assert!(!fresh.update_committed_url_within_document("https://a.test/spa"));
    fresh.begin_navigation("https://other.test/204", Some("L-init"));
    assert_eq!(
        fresh.cancel_pending_navigation(Some("L-other")),
        CancelOutcome::NotMatched
    );
    assert_eq!(
        fresh.cancel_pending_navigation(Some("L-init")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    fresh.begin_navigation("https://other.test/file.bin", Some("L-dl"));
    assert_eq!(
        fresh.cancel_pending_navigation_by_url("https://other.test/file.bin"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );

    // 2. reset() after about:blank commit (even with empty loader_id) enters
    //    ParkedAfterReset, persists across double-reset(), ignores pushState,
    //    rejects with has_any()==false when pending==None, and cancels to "".
    let mut blank = DocumentListBlocks::new();
    blank.commit("", "about:blank");
    blank.reset();
    blank.reset();
    assert!(!blank.update_committed_url_within_document("https://stale.test/spa"));
    assert_eq!(
        blank.record(
            1,
            "https://stale.test/js/dead.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-dead"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!blank.has_any());

    blank.begin_navigation("https://other.test/204", Some("L-parked"));
    assert_eq!(
        blank.cancel_pending_navigation(Some("L-parked")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );

    // 3. Committed + pending: pushState updates committed.url without returning true,
    //    and subsequent cancel restores the updated pushState URL.
    blank.commit("L1", "https://spa.test/v1");
    assert!(blank.update_committed_url_within_document("https://spa.test/v2"));
    blank.begin_navigation("https://other.test/pending", Some("L2"));
    assert!(!blank.update_committed_url_within_document("https://spa.test/v3"));
    assert_eq!(
        blank.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://spa.test/v3"),
        }
    );
}

/// Regression for #1065 R4 S6: OOPIF `record` is rejected when `frame_id` is in
/// `detached_frames` (before `Target.detachedFromTarget` flips `is_frame_detached`)
/// and when `CommittedState::ParkedAfterReset`.
#[test]
fn oopif_rejected_when_frame_id_detached_or_parked_after_reset() {
    let mut scope = DocumentListBlocks::new();
    scope.commit("L1", "https://site.test/d1");
    let epoch = scope.navigation_epoch();

    scope.observe_subframe("oopif-1", Some("main"), Some("L-oopif"));
    scope.detach_subframe("oopif-1", FrameDetachReason::Remove);

    assert_eq!(
        scope.record(
            1,
            "https://frame.test/js/dying-oopif.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("oopif-1"),
                frame_epoch: Some(epoch),
                is_frame_detached: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );

    // ParkedAfterReset rejects even a fresh OOPIF matching current epoch.
    scope.reset();
    let parked_epoch = scope.navigation_epoch();
    assert_eq!(
        scope.record(
            2,
            "https://frame.test/js/parked-oopif.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("oopif-fresh"),
                frame_epoch: Some(parked_epoch),
                is_frame_detached: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!scope.has_any());
}

/// Regression for #1065 R4 S9: opaque-origin committed documents (`about:blank`,
/// `chrome-error://chromewebdata/`, `data:text/html,...`) still reject
/// cross-origin departing `Origin` and `Referer` headers.
#[rstest]
#[case::about_blank("about:blank")]
#[case::chrome_error("chrome-error://chromewebdata/")]
#[case::data_url("data:text/html,<h1>ok</h1>")]
fn opaque_committed_origin_rejects_cross_origin_departing_origin_and_referer(
    #[case] committed_opaque_url: &str,
) {
    let mut scope = DocumentListBlocks::new();
    scope.begin_navigation("https://clean-up.test/leave", Some("L1"));
    scope.commit("L1", "https://clean-up.test/leave");
    scope.commit("L2", committed_opaque_url);

    assert_eq!(
        scope.record(
            1,
            "https://clean-up.test/js/beacon-origin.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-orig"),
                origin_header: Some("https://clean-up.test"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            2,
            "https://clean-up.test/js/beacon-ref-root.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ref-root"),
                referer: Some("https://clean-up.test/"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            3,
            "https://clean-up.test/js/beacon-ref-path.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ref-path"),
                referer: Some("https://clean-up.test/other"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(scope.snapshot(None), Vec::new());
    assert!(!scope.has_any());
}

/// Regression for #1065 R5 B2: cancelling a pending navigation while
/// `CommittedState::ParkedAfterReset` (by loader ID or by download URL) clears
/// `self.unconfirmed` so `has_any()` drops back to `false` when `pending == None`,
/// while cancelling on `Committed` preserves `unconfirmed` blocks that may still
/// reconcile to the committed document.
#[test]
fn cancel_pending_navigation_clears_unconfirmed_when_parked_after_reset() {
    let mut scope = DocumentListBlocks::new();
    scope.commit("L1", "https://clean-up.test/d1");
    scope.reset();
    assert!(!scope.has_any());

    // 1. Cancel by loader ID while ParkedAfterReset clears buffered unconfirmed blocks.
    scope.begin_navigation("https://site.test/next-1", Some("L-next-1"));
    assert_eq!(
        scope.record(
            1,
            "https://site.test/js/ambig-1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ambig-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(scope.has_any());
    assert_eq!(
        scope.cancel_pending_navigation(Some("L-other")),
        CancelOutcome::NotMatched
    );
    assert!(scope.has_any());
    assert_eq!(
        scope.cancel_pending_navigation(Some("L-next-1")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert!(!scope.has_any());

    // 2. Cancel by download URL while ParkedAfterReset also clears buffered unconfirmed blocks.
    scope.begin_navigation("https://site.test/next-2.bin", Some("L-next-2"));
    assert_eq!(
        scope.record(
            2,
            "https://site.test/js/ambig-2.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-ambig-2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(scope.has_any());
    assert_eq!(
        scope.cancel_pending_navigation_by_url("https://other.test/unrelated.bin"),
        CancelOutcome::NotMatched
    );
    assert!(scope.has_any());
    assert_eq!(
        scope.cancel_pending_navigation_by_url("https://site.test/next-2.bin"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert!(!scope.has_any());

    // 3. Contrast: on Committed, cancelling pending L3 preserves unconfirmed entries
    //    so a late Network.requestWillBeSent for committed L2 still reconciles cleanly.
    scope.commit("L2", "https://site.test/d2");
    scope.begin_navigation("https://other.test/204", Some("L3"));
    assert_eq!(
        scope.record(
            3,
            "https://site.test/js/d2-late.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-d2-late"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(scope.has_any());
    assert_eq!(
        scope.cancel_pending_navigation(Some("L3")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d2"),
        }
    );
    assert!(scope.has_any());
    scope.observe_request_loader("net-d2-late".to_owned(), "L2");
    assert_eq!(scope.snapshot(None).len(), 1);
    assert_eq!(
        &*scope.snapshot(None)[0].url,
        "https://site.test/js/d2-late.js"
    );
}

/// Regression for #1065 R6: cancelling a pending navigation while
/// `CommittedState::FreshInitial` (by loader ID or by download URL) clears
/// `self.unconfirmed` so `has_any()` drops back to `false` and a subsequent
/// browser error-page commit (`chrome-error://chromewebdata/`) under the same
/// `loaderId` cannot promote stale unconfirmed blocks when a late
/// `Network.requestWillBeSent` arrives.
#[test]
fn cancel_pending_navigation_clears_unconfirmed_when_fresh_initial_and_prevents_error_page_leak() {
    // 1. Cancel by loader ID while FreshInitial clears unconfirmed blocks and
    //    prevents a subsequent same-loader error-page commit from leaking them.
    let mut by_loader = DocumentListBlocks::new();
    assert!(!by_loader.has_any());
    by_loader.begin_navigation("https://bad.test/fail", Some("L-fresh-1"));
    assert_eq!(
        by_loader.record(
            1,
            "https://bad.test/js/ambig-1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-fresh-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(by_loader.has_any());
    assert_eq!(
        by_loader.cancel_pending_navigation(Some("L-other")),
        CancelOutcome::NotMatched
    );
    assert!(by_loader.has_any());
    assert_eq!(
        by_loader.cancel_pending_navigation(Some("L-fresh-1")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert!(!by_loader.has_any());

    by_loader.commit("L-fresh-1", "chrome-error://chromewebdata/");
    assert_eq!(&*by_loader.top_document(), "chrome-error://chromewebdata/");
    by_loader.observe_request_loader("net-fresh-1".to_owned(), "L-fresh-1");
    assert_eq!(by_loader.snapshot(None), Vec::new());
    assert!(!by_loader.has_any());

    // 2. Cancel by download URL while FreshInitial also clears unconfirmed blocks
    //    and prevents a subsequent same-loader error-page commit from leaking them.
    let mut by_url = DocumentListBlocks::new();
    assert!(!by_url.has_any());
    by_url.begin_navigation("https://bad.test/file.bin", Some("L-fresh-2"));
    assert_eq!(
        by_url.record(
            2,
            "https://bad.test/js/ambig-2.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-fresh-2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(by_url.has_any());
    assert_eq!(
        by_url.cancel_pending_navigation_by_url("https://other.test/unrelated.bin"),
        CancelOutcome::NotMatched
    );
    assert!(by_url.has_any());
    assert_eq!(
        by_url.cancel_pending_navigation_by_url("https://bad.test/file.bin#part"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert!(!by_url.has_any());

    by_url.commit("L-fresh-2", "chrome-error://chromewebdata/");
    assert_eq!(&*by_url.top_document(), "chrome-error://chromewebdata/");
    by_url.observe_request_loader("net-fresh-2".to_owned(), "L-fresh-2");
    assert_eq!(by_url.snapshot(None), Vec::new());
    assert!(!by_url.has_any());
}

/// Regression for #1065 R5 B3:
/// - first `Page.frameNavigated` on a subframe (`loader_id: None -> Some(new_loader)`)
///   prunes descendants of the subframe's initial document while same-loader updates
///   keep current children live;
/// - swapping a subframe back in via `Page.frameAttached` (`loader_id: None`,
///   `swapped.is_some()`) also prunes descendants attached while swapped out.
#[test]
fn subframe_first_nav_and_swap_back_without_loader_prune_descendants() {
    let mut scope = DocumentListBlocks::new();
    scope.commit("L1", "https://site.test/d1");

    // 1. FrameAttached(A, loader=None) -> attach initial-doc child + grandchild ->
    //    first FrameNavigated(A, loader=Some("LA1")) prunes initial-doc descendants.
    scope.observe_subframe("A", Some("main"), None);
    scope.observe_subframe("A-init-child", Some("A"), None);
    scope.observe_subframe("A-init-gc", Some("A-init-child"), None);
    scope.observe_subframe("A", Some("main"), Some("LA1"));

    assert_eq!(
        scope.record(
            1,
            "https://site.test/init-child.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A-init-child"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            2,
            "https://site.test/init-gc.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A-init-gc"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            3,
            "https://site.test/a-live.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // Same-loader re-observation preserves children of LA1.
    scope.observe_subframe("A-live-child", Some("A"), Some("L-child"));
    scope.observe_subframe("A", Some("main"), Some("LA1"));
    assert_eq!(
        scope.record(
            4,
            "https://site.test/a-live-child.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A-live-child"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );

    // 2. Swap(A) -> child D & grandchild E observed while A is swapped ->
    //    swap-back via FrameAttached(A, loader=None) prunes D and E while keeping A live.
    scope.detach_subframe("A", FrameDetachReason::Swap);
    scope.observe_subframe("D", Some("A"), Some("LD1"));
    scope.observe_subframe("E", Some("D"), Some("LE1"));
    scope.observe_subframe("A", Some("main"), None);

    assert_eq!(
        scope.record(
            5,
            "https://site.test/d-stale.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("D"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            6,
            "https://site.test/e-stale.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("E"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(
        scope.record(
            7,
            "https://site.test/a-back-no-loader.js",
            List::Trackers,
            &ListBlockOrigin {
                frame_id: Some("A"),
                is_main_frame: false,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
}

/// Regression for #1065 R7 B1: cancelling a pending navigation while
/// `CommittedState::Committed` (by loader ID or by download URL) disarms
/// `pending_loader_at_record` on buffered `unconfirmed` entries so:
/// - genuine `L1` `no-referrer` requests still reconcile onto `L1`;
/// - a subsequent `chrome-error://chromewebdata/` commit under the cancelled
///   `loaderId` drops all pre-cancel `unconfirmed` entries, keeping
///   `has_any() == false` and preventing late `observe_request_loader`
///   promotion onto the error page.
#[test]
fn committed_cancel_disarms_pending_loader_and_prevents_error_page_leak() {
    // 1. Cancel by loader ID on Committed: pre-cancel unconfirmed entry must
    //    not survive L2's error-page commit or promote on late RequestSent(L2).
    let mut by_loader = DocumentListBlocks::new();
    by_loader.commit("L1", "https://site.test/d1");
    by_loader.begin_navigation("https://bad.test/fail", Some("L2"));
    assert_eq!(
        by_loader.record(
            1,
            "https://bad.test/js/ambig-1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(by_loader.has_any());
    assert_eq!(
        by_loader.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );

    by_loader.commit("L2", "chrome-error://chromewebdata/");
    assert_eq!(&*by_loader.top_document(), "chrome-error://chromewebdata/");
    assert!(!by_loader.has_any());
    by_loader.observe_request_loader("net-2".to_owned(), "L2");
    assert_eq!(by_loader.snapshot(None), Vec::new());
    assert!(!by_loader.has_any());

    // 2. Cancel by download URL (with fragment) on Committed: same guarantee.
    let mut by_url = DocumentListBlocks::new();
    by_url.commit("L1", "https://site.test/d1");
    by_url.begin_navigation("https://bad.test/file.bin", Some("L2"));
    assert_eq!(
        by_url.record(
            1,
            "https://bad.test/js/ambig-2.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-dl"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert!(by_url.has_any());
    assert_eq!(
        by_url.cancel_pending_navigation_by_url("https://bad.test/file.bin#part"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );

    by_url.commit("L2", "chrome-error://chromewebdata/");
    assert_eq!(&*by_url.top_document(), "chrome-error://chromewebdata/");
    assert!(!by_url.has_any());
    by_url.observe_request_loader("net-dl".to_owned(), "L2");
    assert_eq!(by_url.snapshot(None), Vec::new());
    assert!(!by_url.has_any());

    // 3. Ordinary L1 no-referrer request buffered while L2 is pending:
    //    (a) drops cleanly on L2 error-page commit (has_any() == false);
    //    (b) still reconciles onto L1 when L1 stays committed.
    let mut err_page = DocumentListBlocks::new();
    err_page.commit("L1", "https://site.test/d1");
    err_page.begin_navigation("https://bad.test/fail", Some("L2"));
    assert_eq!(
        err_page.record(
            1,
            "https://tracker.test/l1-noref.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1-noref"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        err_page.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );
    err_page.commit("L2", "chrome-error://chromewebdata/");
    assert!(!err_page.has_any());
    assert_eq!(err_page.snapshot(None), Vec::new());

    let mut stays_l1 = DocumentListBlocks::new();
    stays_l1.commit("L1", "https://site.test/d1");
    stays_l1.begin_navigation("https://bad.test/fail", Some("L2"));
    assert_eq!(
        stays_l1.record(
            1,
            "https://tracker.test/l1-noref.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1-noref"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        stays_l1.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );
    stays_l1.observe_request_loader("net-l1-noref".to_owned(), "L1");
    let snap = stays_l1.snapshot(None);
    assert_eq!(snap.len(), 1);
    assert_eq!(&*snap[0].url, "https://tracker.test/l1-noref.js");
}

/// Regression for #1065 R7 O1: superseding `begin_navigation` (`L1 -> L2`)
/// clears/disarms `pending_loader_at_record` and tombstones `request_loaders`
/// for `L1` so if `L1` later commits `chrome-error://chromewebdata/`, stale
/// pre-supersede entries cannot survive or promote, while committed `L0`
/// unconfirmed blocks still reconcile onto `L0`.
#[test]
fn superseded_begin_navigation_disarms_unconfirmed_and_tombstones_request_loaders() {
    // 1. FreshInitial: L1 superseded by L2 clears unconfirmed and tombstones L1's
    //    request_loaders before a later L1 error-page commit.
    let mut fresh = DocumentListBlocks::new();
    fresh.begin_navigation("https://bad.test/l1", Some("L1"));
    assert_eq!(
        fresh.record(
            1,
            "https://bad.test/js/ambig-1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    fresh.observe_request_loader("net-pre".to_owned(), "L1");
    assert!(fresh.has_any());

    fresh.begin_navigation("https://other.test/l2", Some("L2"));
    assert!(!fresh.has_any());

    fresh.commit("L1", "chrome-error://chromewebdata/");
    assert_eq!(&*fresh.top_document(), "chrome-error://chromewebdata/");
    assert!(!fresh.has_any());
    fresh.observe_request_loader("net-1".to_owned(), "L1");
    assert_eq!(
        fresh.record(
            2,
            "https://bad.test/js/pre-1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-pre"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(fresh.snapshot(None), Vec::new());
    assert!(!fresh.has_any());

    // 2. Committed(L0): L1 superseded by L2 preserves L0 reconciliation while
    //    disarming L1's pending_loader_at_record against a later L1 error commit.
    let mut committed = DocumentListBlocks::new();
    committed.commit("L0", "https://site.test/d0");
    committed.begin_navigation("https://bad.test/l1", Some("L1"));
    assert_eq!(
        committed.record(
            1,
            "https://site.test/js/l0-noref.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l0"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        committed.record(
            2,
            "https://bad.test/js/l1-ambig.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    committed.begin_navigation("https://other.test/l2", Some("L2"));

    // L0's in-flight unconfirmed block still reconciles cleanly onto L0.
    committed.observe_request_loader("net-l0".to_owned(), "L0");
    let snap_l0 = committed.snapshot(None);
    assert_eq!(snap_l0.len(), 1);
    assert_eq!(&*snap_l0[0].url, "https://site.test/js/l0-noref.js");

    // If L1 commits an error page, L1's disarmed unconfirmed entry is dropped.
    committed.commit("L1", "chrome-error://chromewebdata/");
    assert!(!committed.has_any());
    committed.observe_request_loader("net-l1".to_owned(), "L1");
    assert_eq!(committed.snapshot(None), Vec::new());
    assert!(!committed.has_any());
}

/// Regression for #1065 R7 O2: reverse CDP ordering (`observe_request_loader`
/// before cancel — or after cancel before commit — followed by a delayed
/// `record`) must reject cancelled requests on `FreshInitial`, `Committed`
/// (including same-URL reloads), and subsequent `chrome-error://chromewebdata/`
/// commits under the reused `loaderId`, while still confirming genuinely new
/// post-commit subrequests.
#[test]
fn cancelled_loader_tombstones_request_loaders_on_reverse_cdp_order() {
    // 1. FreshInitial cancel by loader ID: observe_request_loader before cancel,
    //    delayed record before commit AND after same-loader error-page commit.
    let mut by_loader = DocumentListBlocks::new();
    by_loader.begin_navigation("https://bad.test/fail", Some("L-fresh-1"));
    by_loader.observe_request_loader("net-1".to_owned(), "L-fresh-1");
    assert_eq!(
        by_loader.cancel_pending_navigation(Some("L-fresh-1")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert_eq!(
        by_loader.record(
            1,
            "https://bad.test/js/delayed-before-commit.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(by_loader.snapshot(None), Vec::new());
    assert!(!by_loader.has_any());

    by_loader.commit("L-fresh-1", "chrome-error://chromewebdata/");
    assert_eq!(
        by_loader.record(
            2,
            "https://bad.test/js/delayed-after-commit.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    // Late duplicate RequestSent (e.g. redirect hop) for the cancelled network_id
    // cannot resurrect it.
    by_loader.observe_request_loader("net-1".to_owned(), "L-fresh-1");
    assert_eq!(
        by_loader.record(
            3,
            "https://bad.test/js/delayed-redirect.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(by_loader.snapshot(None), Vec::new());
    assert!(!by_loader.has_any());

    // Brand new post-commit subrequest under the reused loaderId still confirms.
    by_loader.observe_request_loader("net-err-new".to_owned(), "L-fresh-1");
    assert_eq!(
        by_loader.record(
            4,
            "https://err.test/js/new.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-err-new"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(by_loader.snapshot(None).len(), 1);

    // 2. FreshInitial cancel by download URL: same reverse-order rejection.
    let mut by_url = DocumentListBlocks::new();
    by_url.begin_navigation("https://bad.test/file.bin", Some("L-fresh-2"));
    by_url.observe_request_loader("net-2".to_owned(), "L-fresh-2");
    assert_eq!(
        by_url.cancel_pending_navigation_by_url("https://bad.test/file.bin#part"),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    assert_eq!(
        by_url.record(
            1,
            "https://bad.test/js/dl-before.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    by_url.commit("L-fresh-2", "chrome-error://chromewebdata/");
    assert_eq!(
        by_url.record(
            2,
            "https://bad.test/js/dl-after.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(by_url.snapshot(None), Vec::new());
    assert!(!by_url.has_any());

    // 3. FreshInitial cancel -> late observe_request_loader BEFORE commit ->
    //    delayed record before AND after error-page commit stays Rejected.
    let mut post_cancel_obs = DocumentListBlocks::new();
    post_cancel_obs.begin_navigation("https://bad.test/fail", Some("L-fresh-3"));
    assert_eq!(
        post_cancel_obs.cancel_pending_navigation(Some("L-fresh-3")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from(""),
        }
    );
    post_cancel_obs.observe_request_loader("net-3".to_owned(), "L-fresh-3");
    assert_eq!(
        post_cancel_obs.record(
            1,
            "https://bad.test/js/post-cancel-before.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-3"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    post_cancel_obs.commit("L-fresh-3", "chrome-error://chromewebdata/");
    assert_eq!(
        post_cancel_obs.record(
            2,
            "https://bad.test/js/post-cancel-after.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-3"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(post_cancel_obs.snapshot(None), Vec::new());
    assert!(!post_cancel_obs.has_any());

    // 4. Committed(L1) same-URL reload L1 -> L2 cancelled: L1's own requests
    //    keep confirming while L2's tombstoned request is rejected (even with
    //    matching Referer on L1 and after L2 commits chrome-error://).
    let mut reload = DocumentListBlocks::new();
    reload.commit("L1", "https://site.test/d1");
    reload.begin_navigation("https://site.test/d1", Some("L2"));
    reload.observe_request_loader("net-l1".to_owned(), "L1");
    reload.observe_request_loader("net-l2".to_owned(), "L2");
    assert_eq!(
        reload.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );
    assert_eq!(
        reload.record(
            1,
            "https://site.test/js/l1-ok.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(
        reload.record(
            2,
            "https://site.test/js/l2-stale-on-l1.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l2"),
                referer: Some("https://site.test/d1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(reload.snapshot(None).len(), 1);
    assert_eq!(
        &*reload.snapshot(None)[0].url,
        "https://site.test/js/l1-ok.js"
    );

    reload.commit("L2", "chrome-error://chromewebdata/");
    assert_eq!(
        reload.record(
            3,
            "https://site.test/js/l2-stale-on-err.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l2"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(reload.snapshot(None), Vec::new());
    assert!(!reload.has_any());
}

/// Regression for #1065 R8 B1: `DocumentListBlocks::reset()` must tombstone
/// existing `request_loaders` entries in place (`cancel_all_requests`) rather
/// than deleting them, preventing delayed pre-reset `record()` calls from
/// leaking across `SparePageMode::Live` pool reuse in all three paths:
/// 1. Same-URL reuse confirming a pre-reset pending request into Request 2;
/// 2. Ordinary committed Request 1 `no-referrer` request latching `has_any()`
///    onto Request 2's clean document;
/// 3. Pre-reset pending request promoting onto `chrome-error://chromewebdata/`
///    under the reused `loaderId`, and `FreshInitial` confirming a pre-reset
///    request after `reset()`.
#[test]
fn reset_tombstones_pre_reset_request_loaders_across_pool_reuse() {
    // 1. Same-URL reuse: pending L1 observed before reset() must not confirm
    //    into Request 2's same-URL pending/committed document via Referer.
    let mut same_url = DocumentListBlocks::new();
    same_url.commit("L0", "https://site.test/prev");
    same_url.begin_navigation("https://site.test/challenge", Some("L1"));
    same_url.observe_request_loader("net-r1".to_owned(), "L1");
    same_url.reset();

    same_url.begin_navigation("https://site.test/challenge", Some("L2"));
    assert_eq!(
        same_url.record(
            1,
            "https://tracker.test/r1-stale.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r1"),
                referer: Some("https://site.test/challenge"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!same_url.has_any());

    same_url.commit("L2", "https://site.test/challenge");
    assert_eq!(same_url.snapshot(None), Vec::new());
    assert!(!same_url.has_any());

    // Genuine Request 2 subrequest under L2 still confirms cleanly.
    same_url.observe_request_loader("net-r2".to_owned(), "L2");
    assert_eq!(
        same_url.record(
            2,
            "https://tracker.test/r2-real.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r2"),
                referer: Some("https://site.test/challenge"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    let snap = same_url.snapshot(None);
    assert_eq!(snap.len(), 1);
    assert_eq!(&*snap[0].url, "https://tracker.test/r2-real.js");

    // 2. Ordinary committed Request 1 no-referrer subrequest observed before
    //    reset() must be rejected (never buffered as Unconfirmed) so it cannot
    //    permanently latch has_any() == true on Request 2's clean page.
    let mut clean_reuse = DocumentListBlocks::new();
    clean_reuse.commit("L1", "https://site.test/d1");
    clean_reuse.observe_request_loader("net-r1".to_owned(), "L1");
    clean_reuse.reset();

    clean_reuse.begin_navigation("https://good.test/d2", Some("L2"));
    assert_eq!(
        clean_reuse.record(
            1,
            "https://tracker.test/r1-noref.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!clean_reuse.has_any());

    clean_reuse.commit("L2", "https://good.test/d2");
    assert_eq!(clean_reuse.snapshot(None), Vec::new());
    assert!(!clean_reuse.has_any());

    // 3a. Pre-reset pending L1 committing chrome-error://chromewebdata/ after
    //     reset() (which unretires L1) must still reject pre-reset net-r1 even
    //     if a late duplicate observe_request_loader arrives, while confirming
    //     brand-new post-commit subrequests.
    let mut err_reuse = DocumentListBlocks::new();
    err_reuse.begin_navigation("https://bad.test/fail", Some("L1"));
    err_reuse.observe_request_loader("net-r1".to_owned(), "L1");
    err_reuse.reset();

    err_reuse.commit("L1", "chrome-error://chromewebdata/");
    assert_eq!(
        err_reuse.record(
            1,
            "https://bad.test/js/r1-err.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert!(!err_reuse.has_any());
    err_reuse.observe_request_loader("net-r1".to_owned(), "L1");
    assert_eq!(
        err_reuse.record(
            2,
            "https://bad.test/js/r1-err-dup.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(err_reuse.snapshot(None), Vec::new());
    assert!(!err_reuse.has_any());

    err_reuse.observe_request_loader("net-err-new".to_owned(), "L1");
    assert_eq!(
        err_reuse.record(
            3,
            "https://err.test/js/post-commit.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-err-new"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(err_reuse.snapshot(None).len(), 1);

    // 3b. FreshInitial (no commit/pending/frames) observed before reset()
    //     stays FreshInitial across reset() and must reject the pre-reset
    //     request while still confirming genuine new FreshInitial requests.
    let mut fresh_reuse = DocumentListBlocks::new();
    fresh_reuse.observe_request_loader("net-init".to_owned(), "L-init");
    fresh_reuse.reset();

    assert_eq!(
        fresh_reuse.record(
            1,
            "https://init.test/js/stale.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-init"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Rejected
    );
    assert_eq!(fresh_reuse.snapshot(None), Vec::new());
    assert!(!fresh_reuse.has_any());

    fresh_reuse.observe_request_loader("net-r2-init".to_owned(), "L-r2-init");
    assert_eq!(
        fresh_reuse.record(
            2,
            "https://init.test/js/fresh-r2.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-r2-init"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Confirmed
    );
    assert_eq!(fresh_reuse.snapshot(None).len(), 1);
}

/// Regression for #1065 R8 O2: if a pending navigation (`L2`) is cancelled on
/// `Committed(L1)` (disarming `pending_loader_at_record` on buffered
/// `unconfirmed` entries) and `begin_navigation(..., Some("L2"))` subsequently
/// re-begins the same `loader_id` (e.g., `route.fetch(204)` followed by
/// `route.fulfill(200)`), `reconcile_unconfirmed` must require
/// `entry.pending_loader_at_record.as_deref() == Some(loader_id)` before
/// promoting into `pending.blocks`, while still promoting genuinely new
/// post-rebegin `L2` requests and reconciling `L1` requests onto `L1`.
#[test]
fn reconcile_unconfirmed_drops_disarmed_entry_when_same_loader_is_rebegun() {
    let mut scope = DocumentListBlocks::new();
    scope.commit("L1", "https://site.test/d1");
    scope.begin_navigation("https://other.test/204", Some("L2"));

    // Buffered before cancel: pre-cancel L2 request and an L1 no-referrer request.
    assert_eq!(
        scope.record(
            1,
            "https://bad.test/js/pre-cancel.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-pre-cancel"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        scope.record(
            2,
            "https://site.test/js/l1-noref.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-l1"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );

    // Cancel L2 (disarms pending_loader_at_record = None), then re-begin L2.
    assert_eq!(
        scope.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );
    scope.begin_navigation("https://other.test/200", Some("L2"));

    // Late observe_request_loader for pre-cancel entry must NOT promote into
    // pending.blocks because its pending_loader_at_record was disarmed.
    scope.observe_request_loader("net-pre-cancel".to_owned(), "L2");

    // Genuine L1 request buffered before cancel still reconciles onto L1.
    scope.observe_request_loader("net-l1".to_owned(), "L1");
    let snap_l1 = scope.snapshot(None);
    assert_eq!(snap_l1.len(), 1);
    assert_eq!(&*snap_l1[0].url, "https://site.test/js/l1-noref.js");

    // Genuinely new post-rebegin L2 request (stamped with pending_loader_at_record = Some("L2"))
    // reconciles into pending.blocks and promotes on commit("L2").
    assert_eq!(
        scope.record(
            3,
            "https://other.test/js/post-rebegin.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-post-rebegin"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    scope.observe_request_loader("net-post-rebegin".to_owned(), "L2");

    scope.commit("L2", "https://other.test/200");
    let snap_l2 = scope.snapshot(None);
    assert_eq!(snap_l2.len(), 1);
    assert_eq!(&*snap_l2[0].url, "https://other.test/js/post-rebegin.js");
    assert!(scope.has_any());

    // Pure clean re-begin (without any post-rebegin block): committing L2 leaves
    // snapshot empty and has_any() == false.
    let mut clean = DocumentListBlocks::new();
    clean.commit("L1", "https://site.test/d1");
    clean.begin_navigation("https://other.test/204", Some("L2"));
    assert_eq!(
        clean.record(
            1,
            "https://bad.test/js/pre-cancel.js",
            List::Trackers,
            &ListBlockOrigin {
                network_id: Some("net-x"),
                is_main_frame: true,
                ..ListBlockOrigin::default()
            },
        ),
        RecordOutcome::Unconfirmed
    );
    assert_eq!(
        clean.cancel_pending_navigation(Some("L2")),
        CancelOutcome::Cancelled {
            restored_url: Arc::from("https://site.test/d1"),
        }
    );
    clean.begin_navigation("https://other.test/200", Some("L2"));
    clean.observe_request_loader("net-x".to_owned(), "L2");
    clean.commit("L2", "https://other.test/200");
    assert_eq!(clean.snapshot(None), Vec::new());
    assert!(!clean.has_any());
}
