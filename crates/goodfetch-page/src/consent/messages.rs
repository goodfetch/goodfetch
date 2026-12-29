//! What the Consent prompt runner reports through its world's binding, and
//! the functions the engine calls in that world (ADR 0048). Pure, so each
//! message's reading is tested without a browser.

use serde::{Deserialize, Serialize};

/// The binding the runner reports through, added to the guard's world of
/// every frame by the world's name.
pub(crate) const BINDING: &str = "__goodfetch_consent__";

/// Starts the runner in its world, reporting through the binding its
/// argument's `binding` names, answering prompts unless its `answering` is
/// false and pausing clicks while `control_held` is true (ordered by monotonic
/// `control_seq`); `absent` when the document's world never ran the bundle.
pub(crate) const START: &str = "function start({ binding, answering, control_held, control_seq }) { const runner = globalThis[Symbol.for(\"goodfetch.consent\")]; return runner === undefined ? \"absent\" : runner.start(binding, answering, control_held, control_seq); }";

/// Pauses or resumes the runner's clicks when a person takes or hands back
/// Live view control (ADR 0048), ordered by monotonic `seq`.
pub(crate) const SET_CONTROL: &str = "function setControl({ held, seq }) { return globalThis[Symbol.for(\"goodfetch.consent\")]?.setControl(held, seq) ?? \"absent\"; }";

/// Gives the runner the engine's answer to one of its requests.
pub(crate) const ANSWER: &str = "function answer({ id, value }) { return globalThis[Symbol.for(\"goodfetch.consent\")]?.answer(id, value) ?? false; }";

/// Starts the runner's detection again, on a route change of a single-page
/// app.
pub(crate) const RESTART: &str = "function restart() { return globalThis[Symbol.for(\"goodfetch.consent\")]?.restart() ?? \"absent\"; }";

/// One message of the runner.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Message {
    /// A trusted click, through the guard, on the element its world's
    /// registry of guard targets holds under `handle`; answered with
    /// whether it landed.
    Click {
        /// The request's ID, which the answer names.
        id: u64,
        /// The element's handle.
        handle: u64,
    },
    /// A snippet to run in the frame's main world; answered with its
    /// result as a boolean.
    Eval {
        /// The request's ID.
        id: u64,
        /// The snippet's name in autoconsent's library.
        snippet: String,
        /// Its source, a call expression.
        code: String,
    },
    /// The whole text of the document's hiding sheet; answered once set.
    Sheet {
        /// The request's ID.
        id: u64,
        /// Its CSS.
        text: String,
    },
    /// A consent wall in the frame's document: answered `read` when
    /// `wall.domains` lets the engine read past served content, `accept` when
    /// answering is enabled and `consent.domains` approves, `block` otherwise.
    Wall {
        /// The request's ID.
        id: u64,
        /// What makes it a wall.
        reason: WallReason,
        /// CSS selector for the covering light-DOM prompt element, when known.
        #[serde(default)]
        selector: Option<String>,
    },
    /// A prompt with no refusal inside a child frame: the engine judges
    /// obstruction and payment against the top document and answers `hide`,
    /// `left`, `read`, `accept`, or `block` (#4925).
    FramePrompt {
        /// The request's ID.
        id: u64,
        /// Whether one of the prompt's non-accept buttons asks for payment or a
        /// subscription.
        pays: bool,
        /// CSS selector for the prompt element inside its child frame, when known.
        #[serde(default)]
        selector: Option<String>,
    },
    /// What the runner did with a prompt.
    Outcome(Outcome),
    /// A person in control of the Live view clicked a consent prompt button
    /// themselves (ADR 0048): recorded as theirs for that Session only.
    PersonAnswer {
        /// The document's URL.
        url: String,
        /// Whether the person accepted or refused the prompt.
        answer: PersonConsentAnswer,
        /// The detector that recognised the prompt (`vendor` or `heuristic`).
        rule: String,
        /// Monotonic control-session sequence active when the person clicked
        /// (ADR 0048); omitted by legacy callers.
        #[serde(default)]
        control_seq: Option<u64>,
    },
    /// The document's first detection pass found a prompt: a vendor's, a
    /// pre-hide rule's or one the heuristics know.
    Detected,
    /// The document's first detection pass and wall test ended.
    Settled,
}

/// Whether a person holding Live view control accepted or refused a consent
/// prompt (ADR 0048).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PersonConsentAnswer {
    /// The person accepted the prompt.
    Accepted,
    /// The person refused the prompt.
    Refused,
}

/// What makes a prompt with no refusal a consent wall (ADR 0048).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WallReason {
    /// It covers the main content.
    Covers,
    /// It offers payment or a subscription instead of a refusal.
    Pays,
}

impl WallReason {
    /// The name of the wall test's rule that found it, which `blocked` and
    /// Provenance name.
    pub(crate) const fn rule(self) -> &'static str {
        match self {
            Self::Covers => "consent-wall-covers",
            Self::Pays => "consent-wall-pays",
        }
    }
}

/// What the runner did with one prompt, as Provenance records it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Outcome {
    /// The document's URL.
    pub(crate) url: String,
    /// What it did.
    pub(crate) action: Action,
    /// The rule that matched: a vendor rule's name, or `heuristic`.
    pub(crate) rule: String,
    /// Whether the prompt was seen gone afterwards, when the runner looked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) verified: Option<bool>,
    /// What made it a wall, for a wall or an accepted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<WallReason>,
}

/// What the runner did with a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Action {
    /// It refused it.
    Refused,
    /// It hid a prompt with no refusal that leaves the content readable.
    Hidden,
    /// It left a prompt: one in a frame, whose cover it does not measure,
    /// or, with the engine's answering off, any prompt that is no wall.
    Left,
    /// Its refusal did not go through; the next step was tried.
    Failed,
    /// It accepted a consent wall on a domain a person approved.
    Accepted,
    /// It found a consent wall and left it: `consent_required`.
    Wall,
}

impl Message {
    /// The message `payload` carries; `None` for one the runner never
    /// sends.
    pub(crate) fn read(payload: &str) -> Option<Self> {
        serde_json::from_str(payload).ok()
    }
}

#[cfg(test)]
mod tests;
