//! A Block cause on a Session a program or an Agent opened (spec #577's
//! `sessions`, ticket #711; ADRs 0088, 0092, 0098 and 0118): the document a
//! page's navigation reached is classified by its Product's Block
//! classification, and a Block cause raises `blocked` with the cause, the
//! URL, the status and the time the site's `Retry-After` asks for. The
//! Session stays open with its cookies: the engine never replaces it, never
//! waits on the `Retry-After` and writes nothing to Politeness's domain
//! limits, so the program decides whether to wait, open another Session or
//! pause for a person. A Challenge raises `blocked` too, until area 8's
//! Challenge ladder runs first.
//!
//! A document is read only when the classifier looks into documents of its
//! response's status, and then only for the markers it names, found in the
//! page's own serialization, so a page's markup never crosses the debugging
//! pipe whole.

use std::time::SystemTime;

use goodfetch_engine::CallError;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::{
    BLOCKED, BROWSER_BLOCK_CLASSIFICATION, BlockedDetails, PageResponse,
};
use goodfetch_protocol::run::warning::BLOCK_CLASSIFICATION_OFF;
use goodfetch_protocol::run::{AxisReason, RunKind, RunReport, RunWarning};

use crate::blocks::{self, Block, BlockClassifier};
use crate::browser_run::BrowserRun;
use crate::cdp::driver::PageDriver;
use crate::consent_walls::Walls;
use crate::page_events::PageEvents;
use crate::proxy;

/// What block detection asks a navigation's composed detection read for:
/// who answered (`party`) and which lowercase document markers to look for
/// (`markers`, empty when `browser.block_classification` is off, when the
/// Session's proxy answered, or when no rule inspects documents of the
/// response's status).
pub(crate) struct BlockPlan {
    pub(crate) party: proxy::Party,
    pub(crate) markers: &'static [&'static str],
}

/// Plans block detection for `response` on the page `driver` drives in `run`
/// without reading the document itself; `recovery`'s composed detection read
/// reads `markers` alongside every other navigation detector (ADR 0140's C4).
pub(crate) fn plan(
    run: &BrowserRun,
    driver: &PageDriver,
    blocks: &dyn BlockClassifier,
    response: &PageResponse,
) -> BlockPlan {
    if !blocks::enabled(&run.identity) {
        return BlockPlan {
            party: proxy::Party::Site,
            markers: &[],
        };
    }
    // Who answered, by the proxy-or-site rule: the Session's proxy's own
    // answer, such as its 429, is a proxy error the classifier never reads
    // as a site's Block cause (ADR 0053), so its document is not read.
    let party = driver.proxy().map_or(proxy::Party::Site, |proxy| {
        let proxy_status = response
            .headers
            .get(proxy::PROXY_STATUS)
            .map(String::as_str);
        proxy::party(proxy.response(&response.url, proxy_status))
    });
    let markers = match party {
        proxy::Party::Proxy => &[][..],
        proxy::Party::Site => blocks.markers(response.status),
    };
    BlockPlan { party, markers }
}

/// Classifies the Block cause of `response` from `holding`, the markers
/// found by `recovery`'s composed detection read; none when
/// `browser.block_classification` is off (ADR 0138) or when no rule decides
/// one.
pub(crate) fn classify(
    run: &BrowserRun,
    blocks: &dyn BlockClassifier,
    response: &PageResponse,
    party: proxy::Party,
    holding: &[String],
) -> Option<Block> {
    if !blocks::enabled(&run.identity) {
        return None;
    }
    // The markers found, each on a line of its own, read as the document
    // reads for a classifier that looks for markers alone.
    if holding.is_empty() {
        return blocks.classify(response, party, "");
    }
    blocks.classify(response, party, &holding.join("\n"))
}

/// Classifies the Block cause of `response` from raw document markup
/// `document`; none when `browser.block_classification` is off (ADR 0138)
/// or when no rule decides one.
pub(crate) fn classify_document(
    run: &BrowserRun,
    blocks: &dyn BlockClassifier,
    response: &PageResponse,
    party: proxy::Party,
    document: &str,
) -> Option<Block> {
    if !blocks::enabled(&run.identity) {
        return None;
    }
    blocks.classify(response, party, document)
}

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
    let retry_after = response
        .headers
        .get("retry-after")
        .map(|value| {
            retry_after::read(
                value,
                response.headers.get("date").map(String::as_str),
                received,
            )
        })
        .and_then(|asked| match asked {
            RetryAfter::Until(until) => jiff::Timestamp::try_from(until).ok(),
            RetryAfter::NoWait | RetryAfter::Unparsable => None,
        });
    let asked = retry_after.map_or_else(String::new, |at| {
        format!(" The site asks for no request before {at}.")
    });
    CallError::new(
        &BLOCKED,
        format!(
            "The page `{}`, answered with {}, is a block, `{}`: {} (rule `{}`).{asked} The Session stays open with its cookies: wait, open another Session, or pause for a person.",
            response.url,
            response.status,
            block.cause.as_str(),
            block.cause.description(),
            block.rule,
        ),
        &BlockedDetails {
            cause: block.cause,
            url: response.url.clone(),
            status: Some(response.status),
            retry_after: retry_after.map(SystemTime::from),
        },
    )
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
