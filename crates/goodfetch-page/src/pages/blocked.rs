//! A Block cause on a Session a program or an Agent opened (spec #577's
//! `sessions`, ticket #711; ADRs 0088, 0092, 0098 and 0118): the document a
//! page's navigation reached is classified by its Product's Block
//! classification, and a Block cause raises `blocked` with the cause, the
//! URL, the status and the time the site's `Retry-After` asks for. The
//! Session stays open with its cookies: the engine never replaces it, never
//! waits on the `Retry-After` and writes nothing to Politeness's domain
//! limits, so the program decides whether to wait, open another Session or
//! pause for a person. The Challenge ladder runs before surfacing a
//! Challenge as `blocked`.

use std::time::SystemTime;

use goodfetch_engine::CallError;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::{BROWSER_BLOCK_CLASSIFICATION, PageResponse};
use goodfetch_protocol::run::warning::BLOCK_CLASSIFICATION_OFF;
use goodfetch_protocol::run::{AxisReason, RunKind, RunReport, RunWarning};

use crate::blocks::Block;
use crate::consent_walls::Walls;
use crate::errors;
use crate::page_events::PageEvents;

/// `blocked` with `consent_required` for the consent wall the Consent
/// prompt runner left in a page's `walls`, the page whose events are
/// `events`, taken so it is raised once; none when it left none in the
/// document the main frame holds now (ADR 0048).
pub(super) fn consent_wall(walls: &Walls, events: &PageEvents) -> Option<CallError> {
    let wall = walls.take()?;
    let (loader, response, received) = events.document()?;
    (loader == wall.loader).then(|| {
        blocked(
            Block {
                cause: BlockCause::ConsentRequired,
                rule: wall.rule,
            },
            &response,
            received,
        )
    })
}

/// `blocked` for `block` on the document `response` answered, received at
/// `received` on the Run's clock.
pub(super) fn blocked(block: Block, response: &PageResponse, received: SystemTime) -> CallError {
    errors::blocked(response, received, block.cause, |cause, until| {
        let asked = until.map_or_else(String::new, |at| {
            format!(" The site asks for no request before {at}.")
        });
        format!(
            "The page `{}`, answered with {}, is a block, `{}`: {} (rule `{}`).{asked} The Session stays open with its cookies: wait, open another Session, or pause for a person.",
            response.url,
            response.status,
            cause.as_str(),
            cause.description(),
            block.rule,
        )
    })
}

/// Reports `browser.block_classification: false` in the Run's report: adds the
/// `block_classification_off` warning and lowers the Verdict to `needs_review`
/// naming `browser.block_classification` (ADRs 0029 and 0138; #857).
pub(super) struct ReportPart;

impl ReportPart {
    fn apply(report: &mut RunReport) {
        if !report
            .weakened
            .iter()
            .any(|setting| setting.key == BROWSER_BLOCK_CLASSIFICATION.name)
        {
            return;
        }
        if !report
            .warnings
            .iter()
            .any(|warning| warning.code == BLOCK_CLASSIFICATION_OFF)
        {
            report.warnings.push(RunWarning {
                code: BLOCK_CLASSIFICATION_OFF.to_owned(),
                message: "`browser.block_classification` is off: no browser page navigation was read for Block markers or classified for a Block cause, so a page a site blocked may be among the results."
                    .to_owned(),
                sessions: Vec::new(),
                folder: None,
                path: None,
                details: None,
            });
        }
        report.needs_review(AxisReason {
            code: BROWSER_BLOCK_CLASSIFICATION.name.to_owned(),
            message: format!(
                "`{}` was switched off: no browser page navigation was classified for a Block cause, so a page a site blocked may be among the results.",
                BROWSER_BLOCK_CLASSIFICATION.name
            ),
            count: None,
            call_id: None,
        });
    }
}

impl goodfetch_engine::runs::ReportPart for ReportPart {
    fn fill(
        &self,
        _connection: &rusqlite::Connection,
        report: &mut RunReport,
    ) -> rusqlite::Result<()> {
        Self::apply(report);
        Ok(())
    }

    fn fill_without_state(&self, _kind: RunKind, report: &mut RunReport) {
        Self::apply(report);
    }
}
