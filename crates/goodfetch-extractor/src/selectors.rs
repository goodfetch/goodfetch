//! Read-only bounded text location and example-based selector suggestion
//! over one immutable document snapshot (Spec #4756, tickets #4862 and #4863).
//!
//! Pure over its input: no I/O, no navigation, no waiting, no input dispatch,
//! and no Guard verdict. Every suggested or located CSS selector is verified
//! against the same [`DocumentSnapshot`] through [`CountedWork::selector`]
//! before being returned.

mod css;
mod locate;
mod suggest;
#[cfg(test)]
mod tests;

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use sha2::{Digest, Sha256};

pub use locate::{
    LocateTextBounds, LocateTextError, LocateTextRequest, MatchSelector, SearchTruncation,
    TextLocateReport, TextMatch, TextQuery, UniqueSelectorFailure, UniqueSelectorFailureReason,
    locate_text,
};
pub use suggest::{
    AmbiguityReason, ExampleLocator, ExampleTarget, RelatedNode, RelatedSuggestion,
    RelatedSuggestionReport, SuggestRelatedBounds, SuggestRelatedError, SuggestRelatedRequest,
    SuggestTruncation, SuggestionAmbiguity, suggest_related, verify_group_selector,
};

/// Branded revision token identifying one immutable document observation.
///
/// Callers may supply a tier-provided revision identifier (for example a
/// browser document/frame generation) or derive a deterministic SHA-256
/// digest of the serialized HTML via [`SnapshotRevision::from_html`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SnapshotRevision(String);

impl SnapshotRevision {
    /// Creates a revision token from a non-empty, non-whitespace identifier.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        if id.trim().is_empty() {
            None
        } else {
            Some(Self(id))
        }
    }

    /// Derives a deterministic revision token from serialized HTML bytes.
    #[must_use]
    pub fn from_html(html: &str) -> Self {
        let digest = Sha256::digest(html.as_bytes());
        let mut hex = String::with_capacity(7 + digest.len() * 2);
        hex.push_str("sha256:");
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// Returns the revision identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Branded 0-based document-order index of an element within a
/// [`DocumentSnapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ElementIndex(pub usize);

/// A CSS selector verified on the originating [`DocumentSnapshot`] to match
/// exclusively the one target element.
///
/// Cannot be constructed outside same-snapshot 1-node round-trip verification.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerifiedSelector(String);

impl VerifiedSelector {
    pub(crate) fn from_verified(selector: String) -> Self {
        Self(selector)
    }

    /// Returns the verified CSS selector string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A CSS selector verified on the originating [`DocumentSnapshot`] to
/// reproduce its exact reported member group inside the declared subtree
/// boundary.
///
/// Cannot be constructed outside same-snapshot exact-group verification.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct VerifiedGroupSelector(String);

impl VerifiedGroupSelector {
    pub(crate) fn from_verified(selector: String) -> Self {
        Self(selector)
    }

    /// Returns the verified CSS selector string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One immutable document observation borrowing a parsed HTML tree and
/// carrying its [`SnapshotRevision`].
///
/// Borrowing [`ParsedHtml`] ensures zero additional HTML parses and zero tree
/// copies when callers reuse an already-parsed document (ADR 0138 / ADR 0140).
pub struct DocumentSnapshot<'a> {
    tree: &'a ParsedHtml,
    revision: SnapshotRevision,
}

impl<'a> DocumentSnapshot<'a> {
    /// Wraps an existing parsed HTML tree with its observation revision.
    #[must_use]
    pub fn new(tree: &'a ParsedHtml, revision: SnapshotRevision) -> Self {
        Self { tree, revision }
    }

    /// Returns the underlying immutable parsed HTML tree.
    #[must_use]
    pub fn tree(&self) -> &'a ParsedHtml {
        self.tree
    }

    /// Returns this snapshot's revision token.
    #[must_use]
    pub fn revision(&self) -> &SnapshotRevision {
        &self.revision
    }

    /// Checks whether `expected` matches this snapshot's revision.
    #[must_use]
    pub fn matches_revision(&self, expected: &SnapshotRevision) -> bool {
        &self.revision == expected
    }
}

/// Validates revision/pattern/scope first (performing zero HTML parses on
/// stale or invalid inputs), then parses `html` once (counted on `F1.parses`),
/// binds `revision`, and runs [`locate_text`] on the resulting immutable
/// [`DocumentSnapshot`].
///
/// # Errors
///
/// Propagates [`LocateTextError`] from [`locate_text`].
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: single HTML parse for a page observation with no kept tree"
)]
pub fn locate_text_html(
    html: &str,
    revision: SnapshotRevision,
    request: &LocateTextRequest,
    work: &CountedWork,
) -> Result<TextLocateReport, LocateTextError> {
    let prepared = locate::prepare_locate(&revision, request, work)?;
    let tree = work.parse_html(Row::PageParses, html);
    let snapshot = DocumentSnapshot::new(&tree, revision);
    Ok(locate::locate_text_prepared(
        &snapshot, request, &prepared, work,
    ))
}

/// Validates revision and selector syntax first (performing zero HTML parses on
/// stale or syntactically invalid inputs), then parses `html` once (counted on
/// `F1.parses`), binds `revision`, and runs [`suggest_related`] on the
/// resulting immutable [`DocumentSnapshot`].
///
/// # Errors
///
/// Propagates [`SuggestRelatedError`] from [`suggest_related`].
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: single HTML parse for a page observation with no kept tree"
)]
pub fn suggest_related_html(
    html: &str,
    revision: SnapshotRevision,
    request: &SuggestRelatedRequest,
    work: &CountedWork,
) -> Result<RelatedSuggestionReport, SuggestRelatedError> {
    let prepared = suggest::prepare_suggest(&revision, request, work)?;
    let tree = work.parse_html(Row::PageParses, html);
    let snapshot = DocumentSnapshot::new(&tree, revision);
    suggest::suggest_related_prepared(&snapshot, request, &prepared, work)
}
