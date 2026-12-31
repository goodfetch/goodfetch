//! Consent-wall Human-pause outcome classification and Audit recording
//! (ADR 0048; #4926).

use goodfetch_protocol::page::{PageId, SessionId};

use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::trace;

/// Observed outcome after a person finishes a `consent.on_wall: ask` Human
/// pause (#4926, ADR 0048).
///
/// Ending a Human pause alone never proves the site accepted consent: only a
/// non-empty cookie/storage diff between pre- and post-pause snapshots proves
/// an observed site response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ConsentPauseOutcome {
    /// Both pre- and post-pause snapshots succeeded and captured a non-empty
    /// consent cookie/storage diff on the site.
    ConfirmedAccepted(crate::cdp::carried::ConsentAcceptedItems),
    /// Both pre- and post-pause snapshots succeeded and observed no consent
    /// cookie/storage change on the site.
    EndedNoChange,
    /// Pre-pause or post-pause snapshot was unavailable or timed out, so site
    /// consent state changes cannot be confirmed.
    EndedUnknown,
}

impl ConsentPauseOutcome {
    fn classify(
        before: Option<&crate::cdp::carried::Carried>,
        after: Option<&crate::cdp::carried::Carried>,
    ) -> Self {
        match (before, after) {
            (Some(before), Some(after)) => {
                let diff = crate::cdp::carried::Carried::diff_consent_items(before, after);
                if diff.is_empty() {
                    Self::EndedNoChange
                } else {
                    Self::ConfirmedAccepted(diff)
                }
            }
            _ => Self::EndedUnknown,
        }
    }

    const fn answer(&self) -> &'static str {
        match self {
            Self::ConfirmedAccepted(_) => "accepted_by_person",
            Self::EndedNoChange => "pause_ended_no_change",
            Self::EndedUnknown => "pause_ended_unknown",
        }
    }

    const fn verification(&self) -> crate::navigation_provenance::ConsentVerification {
        match self {
            Self::ConfirmedAccepted(_) => {
                crate::navigation_provenance::ConsentVerification::Verified
            }
            Self::EndedNoChange => crate::navigation_provenance::ConsentVerification::Unverified,
            Self::EndedUnknown => crate::navigation_provenance::ConsentVerification::Unknown,
        }
    }

    const fn site_response(&self) -> &'static str {
        match self {
            Self::ConfirmedAccepted(_) => "confirmed",
            Self::EndedNoChange => "none_observed",
            Self::EndedUnknown => "unknown",
        }
    }
}

/// Target page and run state for recording the observed outcome of a
/// `consent.on_wall: ask` Human pause (#4926, ADR 0048).
pub(super) struct ConsentPauseTarget<'a> {
    pub(super) page_id: &'a PageId,
    pub(super) session_id: &'a SessionId,
    pub(super) run: &'a BrowserRun,
    pub(super) driver: &'a crate::cdp::driver::PageDriver,
    pub(super) accepted_consent: &'a crate::sync::AsyncMutex<crate::sessions::ConsentAcceptedState>,
    pub(super) domain: &'a str,
    pub(super) loader_id: Option<&'a str>,
    pub(super) person: Option<&'a str>,
    pub(super) surface: Option<goodfetch_protocol::connection::Surface>,
}

/// Records observed consent-set cookies/storage, Provenance, and (only when
/// an observed diff confirms acceptance) `CONSENT_WALL_ACCEPTED` Audit log
/// after a person finishes a `consent.on_wall: ask` Human pause (#4926,
/// ADR 0048).
pub(super) async fn record_consent_pause_outcome(
    target: &ConsentPauseTarget<'_>,
    before: Option<&crate::cdp::carried::Carried>,
) -> bool {
    let after = match before {
        Some(_) => tokio::time::timeout(
            crate::consent::SNAPSHOT_TIMEOUT,
            crate::consent::snapshot_consent_state(target.driver),
        )
        .await
        .ok()
        .flatten(),
        None => None,
    };
    let outcome = ConsentPauseOutcome::classify(before, after.as_ref());
    let answer = outcome.answer();
    let verification = outcome.verification();
    let site_response = outcome.site_response();
    let (confirmed_accepted, state_changed) = match outcome {
        ConsentPauseOutcome::ConfirmedAccepted(diff) => {
            target
                .accepted_consent
                .lock()
                .await
                .record(target.domain, diff);
            (true, true)
        }
        ConsentPauseOutcome::EndedNoChange => (false, false),
        ConsentPauseOutcome::EndedUnknown => {
            target
                .accepted_consent
                .lock()
                .await
                .mark_scope_unconfirmed(target.domain);
            (false, true)
        }
    };
    let url = CdpPage::of(target.driver)
        .document_url(&crate::errors::Call::Document)
        .await
        .unwrap_or_else(|_| format!("https://{}/", target.domain));
    if let Some(loader) = target.loader_id {
        target.run.navigation_provenance.record_non_runner(
            &crate::navigation_provenance::NavigationKey::new(
                target.page_id.clone(),
                loader.to_owned(),
            ),
            crate::navigation_provenance::NonRunnerEvent {
                actor: crate::navigation_provenance::ProvenanceActor::Person,
                kind: answer.to_owned(),
                detail: Some(target.domain.to_owned()),
            },
        );
    }
    trace::provenance_with(&target.run.trace, || {
        let mut entry = serde_json::json!({
            "action": "consent",
            "page_id": target.page_id,
            "url": url,
            "actor": crate::navigation_provenance::ProvenanceActor::Person,
            "answer": answer,
            "verification": verification,
            "site_response": site_response,
            "domain": target.domain,
        });
        if let Some(name) = target.person {
            entry["person"] = serde_json::json!(name);
        }
        if let Some(loader) = target.loader_id {
            entry["loader_id"] = serde_json::json!(loader);
        }
        entry
    })
    .await;
    if confirmed_accepted {
        record_confirmed_consent_pause_audit(target, &url).await;
    }
    state_changed
}

/// Writes the `CONSENT_WALL_ACCEPTED` Audit log entry once pre- and post-pause
/// snapshots have observed a concrete consent state change (#4926, ADR 0048).
async fn record_confirmed_consent_pause_audit(target: &ConsentPauseTarget<'_>, url: &str) {
    let origin = goodfetch_engine::audit::Origin {
        actor: target
            .person
            .map_or(goodfetch_protocol::audit::Actor::Engine, |name| {
                goodfetch_protocol::audit::Actor::Person {
                    name: name.to_owned(),
                }
            }),
        surface: target.surface,
        layer: Some(goodfetch_protocol::settings::SettingsLayer::Run),
        run_id: Some(target.run.identity.id().clone()),
    };
    let mut details = serde_json::json!({
        "domain": target.domain,
        "session_id": target.session_id,
        "key": goodfetch_protocol::settings::CONSENT_ON_WALL.name,
        "layer": goodfetch_protocol::settings::SettingsLayer::Run,
        "by": "person",
        "verification": "confirmed",
        "url": url,
    });
    if let Some(name) = target.person {
        details["person"] = serde_json::json!(name);
    }
    let _ = target
        .run
        .engine
        .audit()
        .record(
            &origin,
            &goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED,
            details,
            target.run.identity.clock().timestamp(),
        )
        .await;
}
