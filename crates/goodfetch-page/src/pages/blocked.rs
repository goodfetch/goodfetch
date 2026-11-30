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

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::{
    BLOCKED, BROWSER_BLOCK_CLASSIFICATION, BlockedDetails, PageResponse,
};
use goodfetch_protocol::run::warning::BLOCK_CLASSIFICATION_OFF;
use goodfetch_protocol::run::{AxisReason, RunKind, RunReport, RunWarning};
use serde_json::json;

use crate::blocks::{self, Block, BlockClassifier};
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::cdp::driver::PageDriver;
use crate::consent_walls::Walls;
use crate::page_events::PageEvents;
use crate::page_reads::Reads;
use crate::proxy;

/// What the page's document is read for: which of the markers asked for
/// its serialization holds, lowercase.
const READ: &str = include_str!("blocked/markers.js");

/// The operation a read for the page's next call is named by, whose
/// failure no call sees.
const NEXT_CALL: &str = "page";

/// The Block cause of the document `response` answered on the page
/// `driver` drives in `run`, as `blocks` classifies it; none when
/// `browser.block_classification` is off (ADR 0138) or when no rule decides
/// one. A failure to read the document raises the code of the operation
/// `operation` that waited for its navigation; with none, for the page's
/// next call, it reads as a document holding no marker. A read is one of its
/// navigation's detection reads, counted on `run`'s `CountedWork` (ADR 0140's
/// C4).
///
/// # Cancel safety
///
/// Cancel safe: it only reads the page.
pub(crate) async fn block_of(
    run: &BrowserRun,
    driver: &PageDriver,
    blocks: &dyn BlockClassifier,
    response: &PageResponse,
    operation: Option<&'static str>,
) -> Result<Option<Block>, CallError> {
    if !blocks::enabled(&run.identity) {
        return Ok(None);
    }
    let work = run.identity.metrics().counted_work();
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
        proxy::Party::Proxy => Vec::new(),
        proxy::Party::Site => blocks.markers(response.status),
    };
    let holding: Vec<String> = if markers.is_empty() {
        Vec::new()
    } else {
        work.count(Row::NavigationDetectionReads);
        // A navigation's judgement, the Page's own work: no call's read.
        let read = Reads::of(CdpPage::of(driver))
            .in_page(
                READ,
                json!({ "markers": markers }),
                operation.unwrap_or(NEXT_CALL),
            )
            .await;
        let found = match (read, operation) {
            (Ok(found), _) => found,
            (Err(failure), Some(_)) => return Err(failure),
            (Err(_), None) => None,
        };
        found
            .and_then(|found| serde_json::from_value(found).ok())
            .unwrap_or_default()
    };
    // The markers found, each on a line of its own, read as the document
    // reads for a classifier that looks for markers alone.
    Ok(blocks.classify(response, party, &holding.join("\n")))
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
