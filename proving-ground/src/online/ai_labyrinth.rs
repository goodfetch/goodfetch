//! Cloudflare Free AI Labyrinth adapter (#4632): zero-secret decoy trap route
//! that pairs with Cloudflare Free's live HTML-injected labyrinth links.
//!
//! `/ai_labyrinth` renders a visible completion form posting to
//! `/ai_labyrinth/verify` alongside a hidden, visually non-interactive
//! `rel="nofollow"` trap link pointing to `/ai_labyrinth/trap` (both preserving
//! `?trial=<id>`). Touching `/ai_labyrinth/trap` either before or after
//! verification records a sticky `failed` (`entered_labyrinth`) verdict for
//! that trial (or unscoped when no trial is supplied) until `Online::reset()`.

use std::collections::{HashSet, VecDeque};

use super::trial::CAPACITY;
use super::{Outcome, Vendor, Verdict};
use crate::exchange::Reply;
use crate::sync::Mutex;

/// Bounded per-trial and unscoped trap-visit state cleared by `Online::reset()`.
#[derive(Default)]
struct TrapState {
    unscoped_trapped: bool,
    trapped_trials: HashSet<String>,
    trial_order: VecDeque<String>,
}

impl TrapState {
    fn mark_trapped(&mut self, trial: Option<&str>) {
        match trial {
            Some(id) => {
                if self.trapped_trials.insert(id.to_owned()) {
                    if self.trial_order.len() >= CAPACITY
                        && let Some(oldest) = self.trial_order.pop_front()
                    {
                        self.trapped_trials.remove(&oldest);
                    }
                    self.trial_order.push_back(id.to_owned());
                }
            }
            None => self.unscoped_trapped = true,
        }
    }

    fn is_trapped(&self, trial: Option<&str>) -> bool {
        match trial {
            Some(id) => self.trapped_trials.contains(id),
            None => self.unscoped_trapped,
        }
    }

    fn clear(&mut self) {
        self.unscoped_trapped = false;
        self.trapped_trials.clear();
        self.trial_order.clear();
    }
}

/// Zero-secret Cloudflare Free AI Labyrinth target.
#[derive(Default)]
pub(super) struct AiLabyrinth {
    state: Mutex<TrapState>,
}

impl AiLabyrinth {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Clears all recorded trap hits (unscoped and per-trial).
    pub(super) fn reset(&self) {
        self.state.lock().clear();
    }

    /// Renders `/ai_labyrinth` with a visible completion form and a hidden
    /// `rel="nofollow"` decoy trap link, both preserving `?trial=<id>`.
    pub(super) fn page(trial: Option<&str>) -> Reply {
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        Reply::html(format!(
            concat!(
                r#"<!doctype html><html><head><meta charset="utf-8"><title>ai_labyrinth</title></head><body>"#,
                r#"<form method="post" action="/ai_labyrinth/verify{suffix}"><button type="submit">Continue</button></form>"#,
                r#"<a href="/ai_labyrinth/trap{suffix}" rel="nofollow" aria-hidden="true" tabindex="-1" style="display:none">Archive index</a>"#,
                r#"</body></html>"#
            ),
            suffix = suffix,
        ))
    }

    /// Records a sticky `entered_labyrinth` failure when `/ai_labyrinth/trap` is
    /// visited and returns a decoy HTML page.
    pub(super) fn enter_trap(&self, trial: Option<&str>) -> (Reply, Verdict) {
        self.state.lock().mark_trapped(trial);
        let suffix = trial.map(|id| format!("?trial={id}")).unwrap_or_default();
        let reply = Reply::html(format!(
            concat!(
                r#"<!doctype html><html><head><meta charset="utf-8"><title>archive</title></head><body>"#,
                r#"<p id="verdict">failed</p>"#,
                r#"<a href="/ai_labyrinth/trap{suffix}" rel="nofollow" aria-hidden="true" tabindex="-1">More archive entries</a>"#,
                r#"</body></html>"#
            ),
            suffix = suffix,
        ));
        (
            reply,
            Verdict::new(Vendor::AiLabyrinth, Outcome::Failed, "entered_labyrinth"),
        )
    }

    /// Grades `POST /ai_labyrinth/verify`: passes only if the trial (or unscoped
    /// run) never touched `/ai_labyrinth/trap`; otherwise `entered_labyrinth` sticks.
    pub(super) fn verify(&self, trial: Option<&str>) -> Verdict {
        if self.state.lock().is_trapped(trial) {
            Verdict::new(Vendor::AiLabyrinth, Outcome::Failed, "entered_labyrinth")
        } else {
            Verdict::passed(Vendor::AiLabyrinth)
        }
    }
}
