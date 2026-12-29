use goodfetch_protocol::page::PageId;

use crate::cdp::TargetSession;
use crate::navigation_provenance::NavigationKey;

use super::{Frame, Frames};

fn session(name: &str) -> TargetSession {
    TargetSession(name.to_owned())
}

fn page_id(name: &str) -> PageId {
    PageId(name.to_owned())
}

fn frame(session_name: &str, frame: &str) -> Frame {
    Frame {
        session: session(session_name),
        id: frame.to_owned(),
        context: 1,
        navigation: NavigationKey::new(page_id("page-1"), "loader-1"),
    }
}

/// The page with an in-process iframe `inner`, an out-of-process iframe
/// target `child` (frame `child-main`) holding an in-process iframe
/// `child-inner`.
fn page() -> Frames {
    let mut frames = Frames::new(session("page"), "main".to_owned());
    frames.attach(&session("page"), &session("child"), "child-main".to_owned());
    frames
}

/// A click's point is read through each owner between its frame and the
/// page: none for the page's own frame; an in-process iframe's owner in
/// its target; an out-of-process iframe's owner in its parent target; and
/// for a frame in an out-of-process iframe, its owner there, then that
/// target's owner in the page.
#[test]
fn the_way_up_from_a_frame_names_each_owner_with_the_target_that_holds_it() {
    let frames = page();
    assert_eq!(
        [
            frames.owner_chain(&frame("page", "main")),
            frames.owner_chain(&frame("page", "inner")),
            frames.owner_chain(&frame("child", "child-main")),
            frames.owner_chain(&frame("child", "child-inner")),
        ],
        [
            Some(vec![]),
            Some(vec![(session("page"), "inner".to_owned())]),
            Some(vec![(session("page"), "child-main".to_owned())]),
            Some(vec![
                (session("child"), "child-inner".to_owned()),
                (session("page"), "child-main".to_owned()),
            ]),
        ]
    );
}

/// A frame of a target that detached has no way up.
#[test]
fn a_frame_of_a_detached_target_has_no_way_up() {
    let mut frames = page();
    frames.forget_session(&session("child"));
    assert_eq!(frames.owner_chain(&frame("child", "child-main")), None);
}

/// Recording a new loader clears the previous document's guard-world context
/// and rejects a late `document` registration from an older in-flight `begin`.
#[test]
fn navigated_rejects_stale_document_registration_from_prior_loader() {
    let mut frames = page();
    let main_session = session("page");
    let main_frame = "main".to_owned();

    let pid = page_id("page-1");
    assert!(frames.navigated(&main_session, &main_frame, "loader-1", &pid));
    assert!(frames.document(&main_session, &main_frame, 10, "loader-1"));
    assert_eq!(frames.context(&main_session, &main_frame), Some(10));

    // A newer document commits before a slower `begin("loader-1")` finishes.
    assert!(frames.navigated(&main_session, &main_frame, "loader-2", &pid));
    assert_eq!(frames.context(&main_session, &main_frame), None);
    assert!(frames.document(&main_session, &main_frame, 20, "loader-2"));
    assert!(!frames.document(&main_session, &main_frame, 11, "loader-1"));
    assert_eq!(frames.context(&main_session, &main_frame), Some(20));
    assert_eq!(
        frames.loader(&main_session, &main_frame).as_deref(),
        Some("loader-2")
    );
    assert!(frames.is_current(&main_session, &main_frame, 20, "loader-2"));
    assert!(!frames.is_current(&main_session, &main_frame, 20, "loader-1"));

    // A duplicate `navigated` for the current loader keeps its context and
    // reports `false` so `consent::react` does not spawn a second `begin`.
    assert!(!frames.navigated(&main_session, &main_frame, "loader-2", &pid));
    assert_eq!(frames.context(&main_session, &main_frame), Some(20));
}

/// Subframes and out-of-process iframes pin their owning main-frame navigation
/// key (`page_id`, main `loader_id`) at commit time, so reusing a Page for a
/// new `PageId` / loader cannot reassign an older frame's evidence to the next
/// document.
#[test]
fn frames_pin_owning_main_navigation_across_iframes_and_page_reuse() {
    let mut frames = page();
    let main_session = session("page");
    let child_session = session("child");
    let first_page = page_id("page-1");
    let second_page = page_id("page-2");

    assert!(frames.navigated(&main_session, "main", "loader-main-1", &first_page));
    assert!(frames.document(&main_session, "main", 10, "loader-main-1"));
    assert!(frames.navigated(&main_session, "inner", "loader-inner-1", &first_page));
    assert!(frames.document(&main_session, "inner", 11, "loader-inner-1"));
    assert!(frames.navigated(&child_session, "child-main", "loader-oopif-1", &first_page));
    assert!(frames.document(&child_session, "child-main", 12, "loader-oopif-1"));

    let expected_first = NavigationKey::new(first_page.clone(), "loader-main-1");
    assert_eq!(
        frames.frame_of(&main_session, 10).unwrap().navigation,
        expected_first
    );
    assert_eq!(
        frames.frame_of(&main_session, 11).unwrap().navigation,
        expected_first
    );
    assert_eq!(
        frames.frame_of(&child_session, 12).unwrap().navigation,
        expected_first
    );

    // Page is reused for `page-2` and commits `loader-main-2`.
    assert!(frames.navigated(&main_session, "main", "loader-main-2", &second_page));
    assert!(frames.document(&main_session, "main", 20, "loader-main-2"));
    let expected_second = NavigationKey::new(second_page, "loader-main-2");
    assert_eq!(
        frames.frame_of(&main_session, 20).unwrap().navigation,
        expected_second
    );
    // An un-navigated out-of-process iframe from the first document still stays
    // pinned to `expected_first` rather than leaking onto `expected_second`.
    assert_eq!(
        frames.frame_of(&child_session, 12).unwrap().navigation,
        expected_first
    );
}

/// A large child frame clipped inside a small non-central top-document region
/// is visible but does NOT obstruct the top document; an obstructing frame
/// covering >= 50% of the top viewport or hitting its center DOES obstruct; a
/// fully clipped/hidden frame is neither visible nor obstructing (#4925).
#[test]
fn top_doc_obstruction_distinguishes_clipped_small_region_from_covering_and_hidden_frames() {
    use crate::cdp::FrameOwnerRect;

    use super::{TopDocObstruction, evaluate_top_doc_rect};

    // 1. Large child frame clipped to a 240x120 bottom-right region of a 1280x720 viewport.
    let small_region = evaluate_top_doc_rect(&FrameOwnerRect {
        visible: true,
        left: 1024.0,
        top: 584.0,
        right: 1264.0,
        bottom: 704.0,
        viewport_w: 1280.0,
        viewport_h: 720.0,
        center_hit: false,
        selector: Some("#small-slot > iframe:nth-of-type(1)".to_owned()),
    });
    assert_eq!(
        small_region,
        TopDocObstruction {
            visible: true,
            obstructs: false,
            selector: Some("#small-slot > iframe:nth-of-type(1)".to_owned()),
        }
    );

    // 2. Frame covering >= 50% of the top viewport (1280x360 = exactly 50%).
    let half_viewport = evaluate_top_doc_rect(&FrameOwnerRect {
        visible: true,
        left: 0.0,
        top: 360.0,
        right: 1280.0,
        bottom: 720.0,
        viewport_w: 1280.0,
        viewport_h: 720.0,
        center_hit: false,
        selector: Some("#cmp-frame".to_owned()),
    });
    assert!(half_viewport.visible);
    assert!(half_viewport.obstructs);

    // 3. Smaller centered modal hitting the top viewport center (300x200).
    let centered_modal = evaluate_top_doc_rect(&FrameOwnerRect {
        visible: true,
        left: 490.0,
        top: 260.0,
        right: 790.0,
        bottom: 460.0,
        viewport_w: 1280.0,
        viewport_h: 720.0,
        center_hit: true,
        selector: Some("#modal-frame".to_owned()),
    });
    assert!(centered_modal.visible);
    assert!(centered_modal.obstructs);

    // 4. Fully clipped / invisible frame (zero clipped width/height) never obstructs.
    let hidden_frame = evaluate_top_doc_rect(&FrameOwnerRect {
        visible: false,
        left: 0.0,
        top: 0.0,
        right: 0.0,
        bottom: 0.0,
        viewport_w: 1280.0,
        viewport_h: 720.0,
        center_hit: true,
        selector: None,
    });
    assert!(!hidden_frame.visible);
    assert!(!hidden_frame.obstructs);
}

/// `owner_chain_with_host` walks nested same-process and out-of-process frames
/// up to the top document, pairing each child frame with the exact owning
/// frame inside the owning target session (#4925).
#[test]
fn owner_chain_with_host_tracks_nested_same_process_and_oopif_owners() {
    let mut frames = page();
    frames.set_parent(&session("page"), "inner-1", Some("main"));
    frames.set_parent(&session("page"), "inner-2", Some("inner-1"));
    frames.set_parent(&session("child"), "child-inner", Some("child-main"));

    assert_eq!(
        frames.owner_chain_with_host(&frame("page", "inner-2")),
        Some(vec![
            (session("page"), "inner-1".to_owned(), "inner-2".to_owned()),
            (session("page"), "main".to_owned(), "inner-1".to_owned()),
        ])
    );
    assert_eq!(
        frames.owner_chain_with_host(&frame("child", "child-inner")),
        Some(vec![
            (
                session("child"),
                "child-main".to_owned(),
                "child-inner".to_owned()
            ),
            (session("page"), "main".to_owned(), "child-main".to_owned()),
        ])
    );
}

/// `contexts_for_navigation` returns only live contexts whose owning main-frame
/// navigation matches the target `NavigationKey`, excluding stale subframes
/// from earlier loads or prior `PageId`s.
#[test]
fn contexts_for_navigation_filters_to_owning_navigation_only() {
    let mut frames = page();
    let main_session = session("page");
    let child_session = session("child");
    let page_1 = page_id("page-1");
    let page_2 = page_id("page-2");

    assert!(frames.navigated(&main_session, "main", "loader-1", &page_1));
    assert!(frames.document(&main_session, "main", 10, "loader-1"));
    assert!(frames.navigated(&main_session, "inner", "loader-inner-1", &page_1));
    assert!(frames.document(&main_session, "inner", 11, "loader-inner-1"));
    assert!(frames.navigated(&child_session, "child-main", "loader-oopif-1", &page_1));
    assert!(frames.document(&child_session, "child-main", 12, "loader-oopif-1"));

    let nav_1 = NavigationKey::new(page_1.clone(), "loader-1");
    let mut first_contexts = frames.contexts_for_navigation(&nav_1);
    first_contexts.sort_by_key(|(_, ctx)| *ctx);
    assert_eq!(
        first_contexts,
        vec![
            (main_session.clone(), 10),
            (main_session.clone(), 11),
            (child_session.clone(), 12),
        ]
    );

    // Main frame navigates to `loader-2`: stale child frames from `loader-1`
    // must NOT be returned for `loader-2` (or for a reused `page-2`).
    assert!(frames.navigated(&main_session, "main", "loader-2", &page_1));
    let nav_2 = NavigationKey::new(page_1.clone(), "loader-2");
    assert_eq!(frames.contexts_for_navigation(&nav_2), Vec::new());

    assert!(frames.navigated(&main_session, "inner", "loader-inner-2", &page_1));
    assert!(frames.document(&main_session, "inner", 21, "loader-inner-2"));
    assert_eq!(
        frames.contexts_for_navigation(&nav_2),
        vec![(main_session.clone(), 21)]
    );

    assert!(frames.navigated(&main_session, "main", "loader-1", &page_2));
    let nav_reused = NavigationKey::new(page_2, "loader-1");
    assert_eq!(frames.contexts_for_navigation(&nav_reused), Vec::new());
}
