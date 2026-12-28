use crate::cdp::TargetSession;

use super::{Documents, Key, Part, Write};

fn key(session: &str, frame: &str) -> Key {
    (TargetSession(session.to_owned()), frame.to_owned())
}

/// The write `documents` asks for to set `part` of `key` to `text`, gone
/// through with the sheet `sheet`.
fn set(documents: &mut Documents, key: &Key, part: Part, text: &str, sheet: &str) -> Write {
    let write = documents
        .set(key, part, text.to_owned())
        .expect("the change needs a write");
    documents.written(&write, sheet.to_owned());
    write
}

/// Live hiding's rules and the Consent prompt runner's share one sheet per
/// document: the sheet is made once, on the target's first write with its
/// domains enabled, and every later change sets the whole text of both
/// parts in it.
#[test]
fn both_parts_of_a_document_share_one_sheet_made_once() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    assert_eq!(documents.release(&main, None), None);
    let first = set(
        &mut documents,
        &main,
        Part::Hiding,
        ".ad { display: none }",
        "s1",
    );
    let second = set(
        &mut documents,
        &main,
        Part::Consent,
        "#cmp { opacity: 0 }",
        "s1",
    );
    assert_eq!(
        (first, second),
        (
            Write {
                key: main.clone(),
                loader: Some("loader-1".to_owned()),
                enable: true,
                sheet: None,
                text: ".ad { display: none }".to_owned(),
            },
            Write {
                key: main.clone(),
                loader: Some("loader-1".to_owned()),
                enable: false,
                sheet: Some("s1".to_owned()),
                text: ".ad { display: none }\n#cmp { opacity: 0 }".to_owned(),
            },
        )
    );
}

/// A change that leaves the whole text as the sheet holds it, and an empty
/// part of a document with no sheet, need no command.
#[test]
fn a_change_that_leaves_the_text_needs_no_write() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    assert_eq!(documents.set(&main, Part::Consent, String::new()), None);
    set(&mut documents, &main, Part::Hiding, ".ad {}", "s1");
    assert_eq!(
        documents.set(&main, Part::Hiding, ".ad {}".to_owned()),
        None
    );
}

/// A new document starts with no sheet and no rule; the same document
/// reported again, by another of the page's listeners, keeps both.
#[test]
fn a_new_document_starts_with_no_sheet_and_the_same_one_keeps_its_own() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    documents.release(&main, None);
    set(&mut documents, &main, Part::Hiding, ".ad {}", "s1");
    documents.navigated(&main.0, &main.1, "loader-1");
    let kept = documents.set(&main, Part::Consent, "#cmp {}".to_owned());
    documents.navigated(&main.0, &main.1, "loader-2");
    let fresh = documents.set(&main, Part::Consent, "#cmp {}".to_owned());
    assert_eq!(
        (
            kept.map(|write| (write.sheet, write.text)),
            fresh.map(|write| (write.sheet, write.text)),
        ),
        (
            Some((Some("s1".to_owned()), ".ad {}\n#cmp {}".to_owned())),
            Some((None, "#cmp {}".to_owned())),
        )
    );
}

/// A click in a frame empties every other document's sheet that holds a
/// rule; a rule set meanwhile waits, the clicked frame's own goes in; and
/// the click's end gives each document its whole text, the waiting rule
/// included. A click in the page's own frame lifts nothing.
#[test]
fn a_click_in_a_frame_lifts_every_other_document_until_it_ends() {
    let mut documents = Documents::default();
    let (main, inner, child) = (
        key("page", "main"),
        key("page", "inner"),
        key("child", "child-main"),
    );
    set(&mut documents, &main, Part::Consent, "#a {}", "s1");
    set(&mut documents, &child, Part::Consent, "#b {}", "s2");
    assert_eq!(documents.lift(&main, &main), Vec::new());
    let lifted = documents.lift(&child, &main);
    for write in &lifted {
        documents.written(write, write.sheet.clone().unwrap_or_default());
    }
    let waiting = documents.set(&main, Part::Hiding, ".ad {}".to_owned());
    let own = documents.set(&child, Part::Consent, "#c {}".to_owned());
    if let Some(write) = &own {
        documents.written(write, "s2".to_owned());
    }
    let quiet = documents.set(&inner, Part::Consent, String::new());
    let restored = documents.restore();
    assert_eq!(
        (
            lifted,
            waiting,
            own.map(|write| write.text),
            quiet,
            restored,
        ),
        (
            vec![Write {
                key: main.clone(),
                loader: None,
                enable: false,
                sheet: Some("s1".to_owned()),
                text: String::new(),
            }],
            None,
            Some("#c {}".to_owned()),
            None,
            vec![Write {
                key: main,
                loader: None,
                enable: false,
                sheet: Some("s1".to_owned()),
                text: ".ad {}\n#a {}".to_owned(),
            }],
        )
    );
}

/// A write that failed makes the sheet again on the next one, and a
/// detached target or frame takes its documents along.
#[test]
fn a_failed_write_makes_the_sheet_again_and_detached_documents_go() {
    let mut documents = Documents::default();
    let (main, child) = (key("page", "main"), key("child", "child-main"));
    let write = set(&mut documents, &main, Part::Hiding, ".ad {}", "s1");
    documents.failed(&write);
    let again = documents.set(&main, Part::Hiding, ".ad {}".to_owned());
    set(&mut documents, &child, Part::Consent, "#b {}", "s2");
    documents.forget_session(&child.0);
    let after_forget = documents.set(&child, Part::Consent, "#b {}".to_owned());
    documents.forget_frame(&main.0, &main.1);
    let after_frame = documents.set(&main, Part::Hiding, ".ad {}".to_owned());
    assert_eq!(
        (
            again.map(|write| write.sheet),
            after_forget.map(|write| (write.enable, write.sheet)),
            after_frame.map(|write| (write.enable, write.sheet)),
        ),
        (Some(None), Some((true, None)), Some((false, None)))
    );
}

/// In a document a navigation named, live hiding's part waits until the
/// Consent prompt runner's first pass there ends, while the runner's own
/// part goes in; the release writes the whole text once. A release named by
/// another load leaves the document waiting, and one by its own load lets
/// it go.
#[test]
fn live_hiding_waits_in_a_new_document_until_the_runners_first_pass_ends() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");

    let waiting = documents.set(&main, Part::Hiding, ".ad {}".to_owned());
    let consent = set(&mut documents, &main, Part::Consent, "#cmp {}", "s1");
    let released = documents.release(&main, None);
    let again = documents.release(&main, None);
    documents.navigated(&main.0, &main.1, "loader-2");
    documents.set(&main, Part::Hiding, ".ad {}".to_owned());
    let other_load = documents.release(&main, Some("loader-1"));
    let own_load = documents.release(&main, Some("loader-2"));

    assert_eq!(
        (
            waiting,
            consent.text,
            released.map(|write| write.text),
            again,
            other_load,
            own_load.map(|write| write.text),
        ),
        (
            None,
            "#cmp {}".to_owned(),
            Some(".ad {}\n#cmp {}".to_owned()),
            None,
            None,
            Some(".ad {}".to_owned()),
        )
    );
}

/// When the guard finds an action's target hidden by the Consent prompt
/// runner, that rule is lifted from the document's sheet (ADR 0048 hides
/// as ADR 0047 does): the runner's later texts keep it out, extraction
/// still removes what the runner hid, and the document's next load holds
/// it again.
#[test]
fn a_rule_of_the_runner_the_guard_lifts_stays_out_of_its_documents_sheet() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    let runner = "#cmp { display: none !important }\n.cmp-wall { opacity: 0 !important }";
    set(&mut documents, &main, Part::Consent, runner, "s1");

    let lifted = documents.lift_consent(&main, &["#cmp".to_owned()]);
    let lifted_text = lifted.as_ref().map(|write| write.text.clone());
    if let Some(write) = &lifted {
        documents.written(write, "s1".to_owned());
    }
    let rewritten = documents.set(&main, Part::Consent, runner.to_owned());
    let extracted = documents.consent_selectors(&main);
    documents.navigated(&main.0, &main.1, "loader-2");
    let next_load = documents.set(&main, Part::Consent, runner.to_owned());

    assert_eq!(
        (
            lifted_text,
            rewritten,
            extracted,
            next_load.map(|write| write.text)
        ),
        (
            Some(".cmp-wall { opacity: 0 !important }".to_owned()),
            None,
            vec!["#cmp".to_owned(), ".cmp-wall".to_owned()],
            Some(runner.to_owned()),
        )
    );
}

/// The order of a document's last refresh goes with the document: a page
/// whose frames come and go keeps no order of a frame that detached, nor
/// of a target that went, and a frame's later refresh still wins over an
/// earlier one.
#[test]
fn a_detached_documents_refresh_order_goes_with_it() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    for frame in 0..100 {
        let child = key("page", &format!("child-{frame}"));
        assert!(documents.ordered(&child, Part::Hiding, frame));
        documents.forget_frame(&child.0, &child.1);
    }
    let target = key("child", "child-main");
    assert!(documents.ordered(&target, Part::Hiding, 100));
    documents.forget_session(&target.0);
    let (later, earlier) = (
        documents.ordered(&main, Part::Hiding, 102),
        documents.ordered(&main, Part::Hiding, 101),
    );

    assert_eq!(
        (later, earlier, documents.orders.keys().collect::<Vec<_>>()),
        (true, false, vec![&(main.clone(), Part::Hiding)])
    );
}

/// A detected Consent prompt keeps live hiding held across the 5 s cosmetic
/// fallback timer (`release_fallback`), even across duplicate detection
/// notifications, until `release` (first pass settled) arrives; a page with no
/// detected prompt still releases on the 5 s fallback, and a duplicate
/// detection after settlement never re-holds the document (#4924, ADR 0048).
#[test]
fn detected_consent_prompt_blocks_cosmetic_fallback_until_settled() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    assert_eq!(
        documents.set(
            &main,
            Part::Hiding,
            ".cmp-banner { display: none }".to_owned()
        ),
        None
    );

    // Runner detects a prompt (twice, simulating duplicate notification).
    documents.consent_detected(&main, Some("loader-1"));
    documents.consent_detected(&main, Some("loader-1"));

    // 5 s cosmetic fallback MUST skip releasing while prompt is pending.
    assert_eq!(documents.release_fallback(&main, "loader-1"), None);

    // Settling at 8 s releases live hiding once.
    let released = documents
        .release(&main, Some("loader-1"))
        .expect("settlement releases held live hiding");
    assert_eq!(released.text, ".cmp-banner { display: none }");
    documents.written(&released, "s1".to_owned());

    // Duplicate detection after settlement cannot re-hold the document.
    documents.consent_detected(&main, Some("loader-1"));
    let updated = documents
        .set(&main, Part::Hiding, ".ad { display: none }".to_owned())
        .expect("settled document remains unheld");
    assert_eq!(updated.text, ".ad { display: none }");

    // A document with NO prompt detected still releases on the 5 s fallback.
    documents.navigated(&main.0, &main.1, "loader-2");
    assert_eq!(
        documents.set(&main, Part::Hiding, ".ad { display: none }".to_owned()),
        None
    );
    let fallback = documents
        .release_fallback(&main, "loader-2")
        .expect("fallback releases document with no detected prompt");
    assert_eq!(fallback.text, ".ad { display: none }");
}

/// Engine-owned Wall-allowance hide rules added via `append_consent` live
/// outside `runner.js`'s `Part::Consent` snapshot so later `set(Part::Consent,
/// "")` (`undoPrehide` / `sync`) cannot erase them, while `lift_consent`
/// removes them from live CSS (keeping extraction `consent_selectors`) and a
/// new navigation resets them (#4925, ADR 0052).
#[test]
fn wall_allowance_append_consent_survives_runner_sheet_sync_respects_lift_and_resets_on_nav() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    let wall_rule = "#cmp-wall { display: none !important; }";
    let appended = documents
        .append_consent(&main, wall_rule.to_owned())
        .expect("wall allowance appends a write");
    assert_eq!(appended.text, wall_rule);
    documents.written(&appended, "s1".to_owned());

    // Subsequent runner `undoPrehide` / `sync()` clears `Part::Consent` to `""`.
    assert_eq!(
        documents.set(&main, Part::Consent, String::new()),
        None,
        "clearing runner consent text must keep wall_consent intact with no erase write"
    );
    assert_eq!(documents.effective_consent_text(&main), wall_rule);
    assert_eq!(documents.consent_selectors(&main), vec!["#cmp-wall"]);

    // Subsequent runner `hide()` merges alongside `wall_consent`.
    let merged = documents
        .set(
            &main,
            Part::Consent,
            "#small-notice { display: none !important; }".to_owned(),
        )
        .expect("runner rule merges alongside wall_consent");
    assert_eq!(
        merged.text,
        "#small-notice { display: none !important; }\n#cmp-wall { display: none !important; }"
    );
    documents.written(&merged, "s1".to_owned());
    assert_eq!(
        documents.consent_selectors(&main),
        vec!["#small-notice", "#cmp-wall"]
    );

    // Guard lift removes `#cmp-wall` from live CSS while retaining extraction exclusion.
    let lifted = documents
        .lift_consent(&main, &["#cmp-wall".to_owned()])
        .expect("lifting wall_consent selector rewrites live sheet");
    assert_eq!(lifted.text, "#small-notice { display: none !important; }");
    documents.written(&lifted, "s1".to_owned());
    assert_eq!(
        documents.consent_applied(&main),
        vec!["#small-notice".to_owned()]
    );
    assert_eq!(
        documents.consent_selectors(&main),
        vec!["#small-notice", "#cmp-wall"]
    );

    // Next navigation clears `wall_consent` cleanly.
    documents.navigated(&main.0, &main.1, "loader-2");
    assert_eq!(documents.effective_consent_text(&main), "");
    assert_eq!(documents.consent_selectors(&main), Vec::<String>::new());
}

/// Out-of-order CDP delivery (`hiding::follow` advancing to `loader-2` before
/// `consent::listen` / `pages::consent_verdict` delivers `loader-1`) must
/// never rewind `Documents` back to `loader-1` or wipe `loader-2`'s hiding
/// rules (#4924).
#[test]
fn late_navigated_or_consent_detected_for_past_loader_cannot_rewind_newer_document() {
    let mut documents = Documents::default();
    let main = key("page", "main");
    documents.navigated(&main.0, &main.1, "loader-1");
    documents.navigated(&main.0, &main.1, "loader-2");
    let _ = documents.release(&main, Some("loader-2"));
    let written = set(
        &mut documents,
        &main,
        Part::Hiding,
        ".ad-2 { display: none }",
        "s2",
    );
    assert_eq!(written.loader.as_deref(), Some("loader-2"));

    // Late `navigated` and `consent_detected` for superseded `loader-1` must be no-ops.
    documents.navigated(&main.0, &main.1, "loader-1");
    documents.consent_detected(&main, Some("loader-1"));

    // `loader-2`'s sheet and rules remain intact (no rewrite needed, same loader).
    assert_eq!(
        documents.set(&main, Part::Hiding, ".ad-2 { display: none }".to_owned()),
        None
    );
    let updated = documents
        .set(&main, Part::Consent, "#notice-2 { opacity: 0 }".to_owned())
        .expect("loader-2 sheet accepts consent update alongside intact hiding rules");
    assert_eq!(updated.loader.as_deref(), Some("loader-2"));
    assert_eq!(updated.sheet.as_deref(), Some("s2"));
    assert_eq!(
        updated.text,
        ".ad-2 { display: none }\n#notice-2 { opacity: 0 }"
    );

    // Forward race: `consent_detected` arriving for unseen `loader-3` ahead of
    // `navigated("loader-3")` holds `loader-3` across fallback and ignores
    // subsequent duplicate `navigated("loader-3")`.
    documents.consent_detected(&main, Some("loader-3"));
    documents.navigated(&main.0, &main.1, "loader-3");
    assert_eq!(
        documents.set(&main, Part::Hiding, ".ad-3 { display: none }".to_owned()),
        None
    );
    assert_eq!(
        documents.release_fallback(&main, "loader-3"),
        None,
        "forward-raced consent_detected must block 5 s fallback for loader-3"
    );
    let released = documents
        .release(&main, Some("loader-3"))
        .expect("settlement releases loader-3");
    assert_eq!(released.text, ".ad-3 { display: none }");
}
