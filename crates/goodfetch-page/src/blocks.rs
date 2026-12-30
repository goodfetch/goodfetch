//! The seam through which a page's document is classified (ADR 0035):
//! Block classification is rule data its Product holds, so the page crate
//! asks the classifier its composition gave for a document's Block cause
//! and never names the rules. The pages read it to tell a Challenge that
//! the Filter lists touched, and a page whose Page check failed for a Block
//! cause, from a page that blocking may have broken (ADR 0047).

pub use goodfetch_engine::proxy_party::Party;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{RunSettings, get_or_default};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::page::{BROWSER_BLOCK_CLASSIFICATION, PageResponse};

/// Whether `run`'s browser pages classify navigations for Block causes
/// (`browser.block_classification`, ADRs 0035 and 0138).
pub(crate) fn enabled(run: &RunIdentity) -> bool {
    get_or_default(
        run.settings().map(RunSettings::resolved),
        &BROWSER_BLOCK_CLASSIFICATION,
    )
}

/// A Block cause, and the name of the rule that gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// The cause.
    pub cause: BlockCause,
    /// The rule's name, which Provenance records.
    pub rule: &'static str,
}

impl Block {
    /// Whether the site checks the browser before it lets it through: a
    /// Challenge or a captcha, which ADR 0047 retries with blocking off
    /// when the Filter lists touched it.
    pub fn checks_the_browser(&self) -> bool {
        matches!(self.cause, BlockCause::Challenge | BlockCause::Captcha)
    }
}

/// Classifies a page's document: the Block cause of the document
/// `response` answered, whose markup the page now holds, if a rule decides
/// one.
pub trait BlockClassifier: Send + Sync {
    /// The Block cause of `response`'s document, whose markup is `markup`,
    /// given by `party` as the proxy-or-site rule told where the engine saw
    /// the answer (ADR 0127); none for a document no rule classifies, and
    /// none for the proxy's own answer, a proxy error and never a Block
    /// cause (ADR 0053).
    fn classify(&self, response: &PageResponse, party: Party, markup: &str) -> Option<Block>;

    /// The markers, lowercase, its rules look for in the document of a
    /// response with `status`, each once; empty when no rule reads such a
    /// document, which then needs no reading. Borrowed from a table built
    /// once so no navigation allocates or sorts a marker list (ADR 0140's C4,
    /// case C4-6). Given as `markup` the markers a document holds, each on a
    /// line of its own, it decides as on the whole document, so a page's
    /// document is read for them alone (#711).
    fn markers(&self, status: u16) -> &'static [&'static str] {
        let _ = status;
        &[]
    }

    /// Classifies a response whose document was replaced by a same-URL reload
    /// before its DOM or response body could be read (such as an inline JS
    /// clearance script calling `window.location.reload()`). Only the
    /// Product's classifier knows which statuses correspond to its
    /// interstitial Challenge rules; `goodfetch-page` never names rules or
    /// status codes.
    fn classify_self_reloaded(&self, response: &PageResponse, party: Party) -> Option<Block> {
        let _ = (response, party);
        None
    }

    /// The challenge or anti-bot vendor named by `rule`, if `rule` is
    /// vendor-specific (ADR 0047; ticket #1065). Used to flag the vendor in
    /// Provenance and the Run report (`filter_vendor_flagged`) when a
    /// Filter-list retry clears a challenge.
    fn vendor(&self, rule: &str) -> Option<&'static str> {
        let _ = rule;
        None
    }
}

/// The classifier of a composition that holds no Block classification
/// rules: no document has a Block cause.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct NoBlocks;

impl BlockClassifier for NoBlocks {
    fn classify(&self, _response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
        None
    }
}
