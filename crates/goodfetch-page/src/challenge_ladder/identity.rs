//! Pure Step 4 Challenge page identity types and handover verification
//! (ADR 0033; story:8-86, ticket #4400).
//!
//! Enforces Invariant 1 across four independent planes before any Step 4 exit
//! may transition into `HumanPaused`:
//! 1. main frame and full descendant frame tree (same-origin + OOPIFs),
//! 2. CDP pierced DOM (`DOM.getDocument(depth: -1, pierce: true)` across the
//!    main target and every attached OOPIF — light DOM, open and closed author
//!    shadow roots, `<template>`, same-origin `contentDocument`),
//! 3. guard-world node preservation, rendered `innerText`, CSSOM
//!    (`adoptedStyleSheets`, `styleSheets`, and `@import` rules), script-created
//!    Web Animations (`getAnimations`), and computed visual properties across
//!    the main frame, open shadow roots, and every non-main descendant frame
//!    (in-process frames including opaque-origin `data:` iframes, plus every
//!    attached OOPIF),
//! 4. page- and Session-level mutator epochs (`init_scripts`, `routes`,
//!    `external_drivers`, `js_evaluations`, `session_pages`).

use std::collections::BTreeMap;

use goodfetch_protocol::block::BlockCause;

/// Whether two URLs match ignoring any `#fragment` suffix (HTTP responses strip
/// fragments while `Page.getFrameTree` preserves them).
pub(crate) fn urls_match_ignoring_fragment(left: &str, right: &str) -> bool {
    left.split('#').next() == right.split('#').next()
}

/// Guard-world runtime DOM, CSSOM, Web Animations, and computed visual
/// fingerprint of a challenged document (main frame or descendant frame)
/// captured immediately before Step 4 invokes `challenge.solve` and re-checked
/// before opening a Human pause (ADR 0033; story:8-86).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct ChallengeGuardDom {
    /// Normalized `document.title`.
    pub(crate) title: String,
    /// Count of `<input type="password">` elements across light DOM, open
    /// shadow roots, and accessible same-origin child documents.
    pub(crate) password_inputs: u32,
    /// Normalized visible `document.body.innerText`.
    pub(crate) body_text: String,
    /// Whether `document.documentElement`, `document.body`, and every initial
    /// direct child element stayed connected (and visible if initially
    /// visible) under this snapshot's guard-world token.
    pub(crate) root_preserved: bool,
    /// Signature of `document.adoptedStyleSheets`, `document.styleSheets`
    /// (recursing into `CSSImportRule.styleSheet`), open shadow root sheets,
    /// and accessible same-origin child document stylesheets.
    pub(crate) stylesheet_signature: String,
    /// Signature of script-created Web Animations (`Animation`),
    /// `CSSAnimation`, and `CSSTransition` instances (target node identity,
    /// name, composite, fill, timing parameters, `playbackRate`,
    /// `playState`/paused state, and keyframes) across the document, open
    /// shadow roots, and accessible same-origin child documents.
    pub(crate) animation_signature: String,
    /// Signature of computed visual-presentation properties (`position`,
    /// `transform`, Transform L2 `translate`/`scale`/`rotate`, `clipPath`,
    /// `filter`, `backgroundImage`, `backgroundColor`, `color`, `fontSize`,
    /// `display`, `visibility`, `opacity`, `zIndex`, `width`, `height`,
    /// `marginTop`/`marginRight`/`marginBottom`/`marginLeft`,
    /// `overflowX`/`overflowY`, `boxShadow`, positioned insets
    /// `top`/`left`/`right`/`bottom` when `position !== "static"`, and
    /// `::before`/`::after` pseudo-elements whenever `content !== "none"`,
    /// exempting only properties interpolated by actively running, non-zero
    /// `playbackRate`, active-phase live animations) collected via bounded BFS
    /// (up to 128 elements per container) across `documentElement`, `body`,
    /// open shadow roots, and accessible same-origin child documents.
    pub(crate) visual_signature: String,
}

impl ChallengeGuardDom {
    /// Strict same-document verification: root/body preservation, rendered
    /// text, title, password input bound, CSSOM rules, Web Animations, and
    /// computed visual properties must match.
    pub(crate) fn matches_same_document(&self, observed: &Self) -> bool {
        observed.root_preserved
            && observed.password_inputs <= self.password_inputs
            && observed.title == self.title
            && observed.body_text == self.body_text
            && observed.stylesheet_signature == self.stylesheet_signature
            && observed.animation_signature == self.animation_signature
            && observed.visual_signature == self.visual_signature
    }

    /// Verification after an engine-initiated reload of the fixed pre-Step-4
    /// URL: tolerates a new DOM tree and server-rotated dynamic text tokens
    /// (checked via [`PiercedReloadIdentity::normalized_text_digest`]) while
    /// refusing spoofed title, added password inputs, mutated CSSOM, injected
    /// Web Animations, or visual overlays/off-screen transforms.
    pub(crate) fn matches_after_engine_reload(&self, observed: &Self) -> bool {
        observed.password_inputs <= self.password_inputs
            && observed.title == self.title
            && observed.stylesheet_signature == self.stylesheet_signature
            && observed.animation_signature == self.animation_signature
            && observed.visual_signature == self.visual_signature
    }
}

/// Guard-world runtime DOM, CSSOM, Web Animations, and visual fingerprint of
/// one non-main descendant frame (in-process child frame, including opaque-origin
/// `data:` iframes, or attached cross-origin OOPIF target).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameGuardDom {
    pub(crate) frame_id: String,
    pub(crate) base_url: String,
    pub(crate) guard_dom: ChallengeGuardDom,
}

/// One descendant frame (same-origin or OOPIF) tracked in page identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChildFrameIdentity {
    pub(crate) frame_id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) url: String,
    pub(crate) loader: Option<String>,
}

/// Reload-invariant structural and token-normalized text summary from the CDP
/// pierced DOM walk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PiercedReloadIdentity {
    pub(crate) closed_shadow_roots: u32,
    pub(crate) open_shadow_roots: u32,
    pub(crate) password_inputs: u32,
    pub(crate) forms: Vec<String>,
    pub(crate) editable_inputs: Vec<String>,
    pub(crate) embed_owners: Vec<String>,
    pub(crate) headings: Vec<String>,
    pub(crate) links: Vec<String>,
    pub(crate) body_landmarks: Vec<String>,
    pub(crate) normalized_text_digest: [u8; 32],
}

impl PiercedReloadIdentity {
    /// Verifies that an engine-reloaded document keeps the same pierced
    /// structure and token-normalized text without added shadow roots or
    /// password inputs.
    pub(crate) fn matches(&self, observed: &Self) -> bool {
        observed.closed_shadow_roots <= self.closed_shadow_roots
            && observed.open_shadow_roots <= self.open_shadow_roots
            && observed.password_inputs <= self.password_inputs
            && observed.forms == self.forms
            && observed.editable_inputs == self.editable_inputs
            && observed.embed_owners == self.embed_owners
            && observed.headings == self.headings
            && observed.links == self.links
            && observed.body_landmarks == self.body_landmarks
            && observed.normalized_text_digest == self.normalized_text_digest
    }
}

/// Pierced DOM identity from `DOM.getDocument(depth: -1, pierce: true)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PiercedDomIdentity {
    pub(crate) exact_digest: [u8; 32],
    pub(crate) reload_structure: PiercedReloadIdentity,
}

/// Lock-free monotonic counts of page- and Session-level mutators captured
/// before Step 4 and re-read before opening a Human pause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageMutatorEpochs {
    pub(crate) init_scripts: u64,
    pub(crate) routes: u64,
    pub(crate) external_drivers: u64,
    pub(crate) js_evaluations: u64,
    pub(crate) session_pages: u64,
}

/// How [`ChallengedPageIdentity::verify`] checks a live page before opening
/// Step 6 (`HumanPaused`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecheckMode {
    /// Must still be the exact same document (URL, events URL, generation,
    /// `loaderId`, mutator epochs, full child frame tree, challenge cause,
    /// pierced exact DOM digest, and guard DOM/CSSOM).
    StrictSameDocument,
    /// The engine itself reloaded the fixed pre-Step-4 URL after `solved: true`
    /// with no solver-triggered navigation and received a fresh still-challenged
    /// response.
    AfterEngineReload,
}

/// Snapshot of the challenged page's identity captured immediately before Step
/// 4 invokes `challenge.solve`, used to re-verify page integrity before
/// opening a Human pause (ADR 0033; story:8-86).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChallengedPageIdentity {
    /// Exact main-frame URL (including any `#fragment`) reported by the browser.
    pub(crate) url: String,
    /// Main-frame document `loaderId`, when reported by the browser.
    pub(crate) loader: Option<String>,
    /// Main-frame document generation counter in `PageEvents`.
    pub(crate) generation: u64,
    /// Challenge Block cause (`challenge` or `captcha`).
    pub(crate) block_cause: BlockCause,
    /// Monotonic guard-world token stamped when capturing `guard_dom`.
    pub(crate) dom_token: u64,
    /// Persistent mutator epochs snapshotted before Step 4 started.
    pub(crate) mutator_epochs: PageMutatorEpochs,
    /// Full descendant frame tree keyed by `frame_id`.
    pub(crate) child_frames: BTreeMap<String, ChildFrameIdentity>,
    /// CDP pierced DOM digest and reload structure.
    pub(crate) pierced_dom: PiercedDomIdentity,
    /// Guard-world runtime DOM, CSSOM, Web Animations, and visual fingerprint
    /// of the main frame.
    pub(crate) guard_dom: ChallengeGuardDom,
    /// Guard-world fingerprints of every non-main descendant frame (in-process
    /// child frames and attached cross-origin OOPIFs), ordered by `frame_id`.
    pub(crate) frame_guard_doms: Vec<FrameGuardDom>,
}

/// Fast-path metadata slice verified before running guard JS or block
/// detection on re-check.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReCheckedMetadata<'a> {
    pub(crate) live_url: &'a str,
    pub(crate) live_loader: Option<&'a str>,
    pub(crate) generation: u64,
    pub(crate) events_url: Option<&'a str>,
    pub(crate) mutator_epochs: PageMutatorEpochs,
    pub(crate) child_frames: &'a BTreeMap<String, ChildFrameIdentity>,
}

/// Live page state observed after Step 4 before opening a Human pause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReCheckedPage {
    /// Current main-frame URL (including any `#fragment`) from `Page.getFrameTree`.
    pub(crate) live_url: String,
    /// Current main-frame `loaderId` from `Page.getFrameTree`.
    pub(crate) live_loader: Option<String>,
    /// Current `PageEvents` document generation counter.
    pub(crate) generation: u64,
    /// Current URL observed by `PageEvents`, if any.
    pub(crate) events_url: Option<String>,
    /// Persistent mutator epochs observed during re-check.
    pub(crate) mutator_epochs: PageMutatorEpochs,
    /// Current descendant frame tree keyed by `frame_id`.
    pub(crate) child_frames: BTreeMap<String, ChildFrameIdentity>,
    /// Challenge Block cause currently detected on the live page (`None` if no
    /// longer classified as a challenge).
    pub(crate) detected_cause: Option<BlockCause>,
    /// Live CDP pierced DOM snapshot read during re-check.
    pub(crate) pierced_dom: PiercedDomIdentity,
    /// Live guard-world runtime DOM, CSSOM, Web Animations, and visual
    /// fingerprint of the main frame read during re-check.
    pub(crate) guard_dom: ChallengeGuardDom,
    /// Live guard-world fingerprints of every non-main descendant frame
    /// (in-process child frames and attached cross-origin OOPIFs), ordered by
    /// `frame_id`.
    pub(crate) frame_guard_doms: Vec<FrameGuardDom>,
}

/// Outcome of re-checking page identity and challenge context before opening a
/// Human pause after Step 4 (ADR 0033; story:8-86).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NeedsHumanCheck {
    /// Page identity, URL, document, frame tree, mutators, pierced DOM, CSSOM,
    /// and challenge context all still match.
    Confirmed,
    /// Page moved, reloaded, was tampered with, armed persistent mutators, or
    /// is no longer the challenged page.
    Refused(&'static str),
}

impl ChallengedPageIdentity {
    /// Fast-path check of URL, document generation/loader, persistent mutator
    /// epochs, and descendant frame tree before invoking guard JS or block
    /// re-detection.
    pub(crate) fn verify_metadata(
        &self,
        observed: &ReCheckedMetadata<'_>,
        mode: RecheckMode,
    ) -> NeedsHumanCheck {
        match mode {
            RecheckMode::StrictSameDocument => {
                if observed.live_url != self.url {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed.events_url.is_some_and(|url| url != self.url) {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed.generation != self.generation {
                    return NeedsHumanCheck::Refused("page_document_changed");
                }
                if observed.live_loader != self.loader.as_deref() {
                    return NeedsHumanCheck::Refused("page_document_changed");
                }
                if observed.mutator_epochs != self.mutator_epochs {
                    return NeedsHumanCheck::Refused("page_dom_tampered");
                }
                if *observed.child_frames != self.child_frames {
                    return NeedsHumanCheck::Refused("page_dom_tampered");
                }
            }
            RecheckMode::AfterEngineReload => {
                if !urls_match_ignoring_fragment(observed.live_url, &self.url) {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed
                    .events_url
                    .is_some_and(|url| !urls_match_ignoring_fragment(url, &self.url))
                {
                    return NeedsHumanCheck::Refused("page_url_changed");
                }
                if observed.mutator_epochs != self.mutator_epochs {
                    return NeedsHumanCheck::Refused("page_dom_tampered");
                }
                if child_frame_base_urls(observed.child_frames)
                    != child_frame_base_urls(&self.child_frames)
                {
                    return NeedsHumanCheck::Refused("page_dom_tampered");
                }
            }
        }
        NeedsHumanCheck::Confirmed
    }

    /// Full verification of `observed` against this pre-Step-4 baseline under
    /// `mode` (`StrictSameDocument` or `AfterEngineReload`), refusing handover
    /// on any URL, document, frame tree, mutator epoch, pierced DOM, CSSOM,
    /// guard DOM, or challenge context drift.
    pub(crate) fn verify(&self, observed: &ReCheckedPage, mode: RecheckMode) -> NeedsHumanCheck {
        let meta = ReCheckedMetadata {
            live_url: &observed.live_url,
            live_loader: observed.live_loader.as_deref(),
            generation: observed.generation,
            events_url: observed.events_url.as_deref(),
            mutator_epochs: observed.mutator_epochs,
            child_frames: &observed.child_frames,
        };
        if let refused @ NeedsHumanCheck::Refused(_) = self.verify_metadata(&meta, mode) {
            return refused;
        }
        match observed.detected_cause.as_ref() {
            Some(cause) if *cause == self.block_cause => {}
            Some(_) => return NeedsHumanCheck::Refused("challenge_context_changed"),
            None => return NeedsHumanCheck::Refused("page_no_longer_challenged"),
        }
        let dom_ok = match mode {
            RecheckMode::StrictSameDocument => {
                observed.pierced_dom.exact_digest == self.pierced_dom.exact_digest
                    && self.guard_dom.matches_same_document(&observed.guard_dom)
                    && frame_guards_match_same_document(
                        &self.frame_guard_doms,
                        &observed.frame_guard_doms,
                    )
            }
            RecheckMode::AfterEngineReload => {
                self.pierced_dom
                    .reload_structure
                    .matches(&observed.pierced_dom.reload_structure)
                    && self
                        .guard_dom
                        .matches_after_engine_reload(&observed.guard_dom)
                    && frame_guards_match_after_engine_reload(
                        &self.frame_guard_doms,
                        &observed.frame_guard_doms,
                    )
            }
        };
        if !dom_ok {
            return NeedsHumanCheck::Refused("page_dom_tampered");
        }
        NeedsHumanCheck::Confirmed
    }
}

fn frame_guards_match_same_document(
    expected: &[FrameGuardDom],
    observed: &[FrameGuardDom],
) -> bool {
    expected.len() == observed.len()
        && expected.iter().zip(observed).all(|(exp, obs)| {
            obs.frame_id == exp.frame_id
                && obs.base_url == exp.base_url
                && exp.guard_dom.matches_same_document(&obs.guard_dom)
        })
}

fn frame_guards_match_after_engine_reload(
    expected: &[FrameGuardDom],
    observed: &[FrameGuardDom],
) -> bool {
    if expected.len() != observed.len() {
        return false;
    }
    let mut used = vec![false; observed.len()];
    expected.iter().all(|exp| {
        if let Some((idx, _)) = observed.iter().enumerate().find(|(idx, obs)| {
            !used[*idx]
                && obs.base_url == exp.base_url
                && exp.guard_dom.matches_after_engine_reload(&obs.guard_dom)
        }) {
            used[idx] = true;
            true
        } else {
            false
        }
    })
}

fn child_frame_base_urls(frames: &BTreeMap<String, ChildFrameIdentity>) -> Vec<(usize, &str)> {
    let mut entries: Vec<(usize, &str)> = frames
        .values()
        .map(|frame| {
            let depth = frame_depth(frame, frames);
            let base = frame.url.split(['?', '#']).next().unwrap_or(&frame.url);
            (depth, base)
        })
        .collect();
    entries.sort_unstable();
    entries
}

fn frame_depth(frame: &ChildFrameIdentity, frames: &BTreeMap<String, ChildFrameIdentity>) -> usize {
    let mut depth = 1;
    let mut current = frame.parent_id.as_deref();
    let max_hops = frames.len();
    while let Some(parent_id) = current {
        let Some(parent) = frames.get(parent_id) else {
            break;
        };
        depth += 1;
        if depth > max_hops + 1 {
            break;
        }
        current = parent.parent_id.as_deref();
    }
    depth
}
