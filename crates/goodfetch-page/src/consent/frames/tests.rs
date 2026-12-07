use crate::cdp::TargetSession;

use super::{Frame, Frames};

fn session(name: &str) -> TargetSession {
    TargetSession(name.to_owned())
}

fn frame(session_name: &str, frame: &str) -> Frame {
    Frame {
        session: session(session_name),
        id: frame.to_owned(),
        context: 1,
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

    assert!(frames.navigated(&main_session, &main_frame, "loader-1"));
    assert!(frames.document(&main_session, &main_frame, 10, "loader-1"));
    assert_eq!(frames.context(&main_session, &main_frame), Some(10));

    // A newer document commits before a slower `begin("loader-1")` finishes.
    assert!(frames.navigated(&main_session, &main_frame, "loader-2"));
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
    assert!(!frames.navigated(&main_session, &main_frame, "loader-2"));
    assert_eq!(frames.context(&main_session, &main_frame), Some(20));
}
