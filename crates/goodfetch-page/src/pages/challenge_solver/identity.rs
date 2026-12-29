//! Step 4 Challenge page-identity snapshot and guard-world read helpers
//! (ADR 0033; story:8-86, ticket #4400).
//!
//! Captures and re-reads all four Invariant 1 verification planes before Step
//! 4 invokes `challenge.solve` and before any non-passing exit may open
//! `HumanPaused`: frame trees, CDP pierced DOM, per-frame guard-world DOM /
//! CSSOM (including `@import`) / script-created Web Animations / computed
//! visual properties (across the main frame and every non-main descendant
//! frame, including opaque-origin `data:` iframes and attached OOPIFs), and
//! lock-free page/Session mutator epochs.

use std::collections::BTreeMap;

use goodfetch_engine::CallError;
use goodfetch_protocol::page::PageResponse;
use serde::Serialize;

use super::is_fatal_lifecycle_error;
use crate::cdp::{CdpPage, ChildFrameSnapshot, FrameSnapshotTarget, PiercedDomSnapshot};
use crate::challenge_ladder::{
    ChallengeGuardDom, ChallengeLadder, ChallengedPageIdentity, ChildFrameIdentity, FrameGuardDom,
    PageMutatorEpochs, PiercedDomIdentity, PiercedReloadIdentity, urls_match_ignoring_fragment,
};
use crate::page_events::PageEvents;
use crate::page_reads::{self, Reads};
use crate::sessions::OpenPage;
use crate::sync::{Ordering, StaticAtomicU64};

/// Guard-world script that snapshots and re-verifies runtime DOM node
/// preservation, rendered text, CSSOM stylesheets (including `@import`),
/// script-created Web Animations, and computed visual properties across the
/// main frame and every non-main descendant frame (ADR 0033; story:8-86).
const CHALLENGE_IDENTITY_READ: &str = include_str!("../challenge_identity.js");

/// Monotonic token generator for guard-world challenge DOM snapshots.
static NEXT_DOM_TOKEN: StaticAtomicU64 = StaticAtomicU64::new(1);

/// Result of snapshotting the challenged page before Step 4 invokes a solver.
pub(super) enum ChallengedSnapshot {
    /// Live page matches `ladder.url()` and `challenged_response`'s loader with
    /// its captured frame tree, pierced DOM, per-frame guard DOM/CSSOM/WAAPI/
    /// visual signatures, and mutator epochs.
    Matched(Box<ChallengedPageIdentity>),
    /// Live page moved off `ladder.url()` or superseded `challenged_response`'s
    /// document before Step 4 started.
    Drifted(&'static str),
    /// Non-fatal error prevented capturing a stable baseline (fail-closed on re-check).
    Unavailable,
}

#[derive(Serialize)]
struct ChallengeIdentityArg {
    mode: &'static str,
    token: u64,
}

pub(super) fn read_mutator_epochs(page: &OpenPage) -> PageMutatorEpochs {
    PageMutatorEpochs {
        init_scripts: page.owner.init_script_generation(),
        routes: page.owner.route_generation(),
        external_drivers: page.driver.other_code_generation(),
        js_evaluations: page.owner.js_evaluation_generation(),
        session_pages: page.session_pages_generation(),
    }
}

pub(super) fn convert_child_frames(
    frames: BTreeMap<String, ChildFrameSnapshot>,
) -> BTreeMap<String, ChildFrameIdentity> {
    frames
        .into_iter()
        .map(|(id, frame)| {
            (
                id,
                ChildFrameIdentity {
                    frame_id: frame.frame_id,
                    parent_id: frame.parent_id,
                    url: frame.url,
                    loader: frame.loader,
                },
            )
        })
        .collect()
}

pub(super) fn convert_pierced_dom(dom: PiercedDomSnapshot) -> PiercedDomIdentity {
    PiercedDomIdentity {
        exact_digest: dom.exact_digest,
        reload_structure: PiercedReloadIdentity {
            closed_shadow_roots: dom.reload_structure.closed_shadow_roots,
            open_shadow_roots: dom.reload_structure.open_shadow_roots,
            password_inputs: dom.reload_structure.password_inputs,
            forms: dom.reload_structure.forms,
            editable_inputs: dom.reload_structure.editable_inputs,
            embed_owners: dom.reload_structure.embed_owners,
            headings: dom.reload_structure.headings,
            links: dom.reload_structure.links,
            body_landmarks: dom.reload_structure.body_landmarks,
            normalized_text_digest: dom.reload_structure.normalized_text_digest,
        },
    }
}

/// Runs `challenge_identity.js` in the guard's isolated world for the main
/// frame and every non-main descendant frame target (in-process frames,
/// including opaque-origin `data:` iframes, and attached OOPIFs).
pub(super) async fn read_challenge_guards(
    page: &OpenPage,
    guard_frames: &[FrameSnapshotTarget],
    mode: &'static str,
    token: u64,
) -> Result<Option<(ChallengeGuardDom, Vec<FrameGuardDom>)>, CallError> {
    let reads = Reads::of(CdpPage::of(&page.driver));
    let arg = ChallengeIdentityArg { mode, token };
    let Some(main) = reads
        .in_page_typed::<_, ChallengeGuardDom>(CHALLENGE_IDENTITY_READ, &arg, "challenge_identity")
        .await?
    else {
        return Ok(None);
    };
    let mut per_frame = Vec::with_capacity(guard_frames.len());
    for frame in guard_frames {
        let Some((_, guard_dom)) = reads
            .in_target_frame_typed::<_, ChallengeGuardDom>(
                (&frame.session, &frame.frame_id),
                CHALLENGE_IDENTITY_READ,
                &arg,
                "challenge_identity",
            )
            .await?
        else {
            return Ok(None);
        };
        per_frame.push(FrameGuardDom {
            frame_id: frame.frame_id.clone(),
            base_url: frame.base_url.clone(),
            guard_dom,
        });
    }
    Ok(Some((main, per_frame)))
}

/// Captures a consistent pre-Step-4 baseline of the challenged page across
/// frame trees, pierced DOM, per-frame guard DOM/CSSOM/WAAPI/visual
/// signatures, and mutator epochs.
pub(super) async fn snapshot_challenged_identity(
    page: &OpenPage,
    ladder: &ChallengeLadder,
    challenged_response: &PageResponse,
) -> Result<ChallengedSnapshot, CallError> {
    let expected_loader = PageEvents::loader_of(&challenged_response.request_id);
    for _attempt in 0..2 {
        let gen_before = page.owner.document_generation();
        let snap = match page_reads::challenge_page_snapshot(&CdpPage::of(&page.driver)).await {
            Ok(snap) => snap,
            Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
            Err(_) => return Ok(ChallengedSnapshot::Unavailable),
        };
        if !urls_match_ignoring_fragment(&snap.url, ladder.url())
            || page
                .owner
                .current_url()
                .as_deref()
                .is_some_and(|url| !urls_match_ignoring_fragment(url, ladder.url()))
        {
            return Ok(ChallengedSnapshot::Drifted("page_url_changed"));
        }
        if snap.loader.as_deref() != Some(expected_loader) {
            return Ok(ChallengedSnapshot::Drifted("page_document_changed"));
        }
        let mutator_epochs = read_mutator_epochs(page);
        let dom_token = NEXT_DOM_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (guard_dom, frame_guard_doms) =
            match read_challenge_guards(page, &snap.guard_frames, "snapshot", dom_token).await {
                Ok(Some(guards)) => guards,
                Err(error) if is_fatal_lifecycle_error(&error) => return Err(error),
                Ok(None) | Err(_) => return Ok(ChallengedSnapshot::Unavailable),
            };
        let gen_after = page.owner.document_generation();
        if gen_after != gen_before {
            continue;
        }
        let epochs_after = read_mutator_epochs(page);
        if epochs_after != mutator_epochs {
            continue;
        }
        return Ok(ChallengedSnapshot::Matched(Box::new(
            ChallengedPageIdentity {
                url: snap.url,
                loader: snap.loader,
                generation: gen_after,
                block_cause: ladder.block_cause().clone(),
                dom_token,
                mutator_epochs: epochs_after,
                child_frames: convert_child_frames(snap.child_frames),
                pierced_dom: convert_pierced_dom(snap.pierced_dom),
                guard_dom,
                frame_guard_doms,
            },
        )));
    }
    Ok(ChallengedSnapshot::Unavailable)
}
