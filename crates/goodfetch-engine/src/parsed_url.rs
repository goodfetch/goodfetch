//! A validated, parsed URL carried across internal crawl, fetch-tier, and
//! page boundaries without re-parsing (`Arc<url::Url>`, #5017).

use std::fmt;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use url::{ParseError, Url};

/// A validated WHATWG URL stored behind an [`Arc`] so cloning across crawl,
/// fetch-tier, and page boundaries is a reference-count bump rather than a
/// string allocation or re-parse (#5017).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParsedUrl(Arc<Url>);

impl ParsedUrl {
    /// Parses `input` as a WHATWG URL.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] when `input` is not a valid absolute URL.
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        Url::parse(input).map(Self::from_url)
    }

    /// Parses `input` as a WHATWG URL and counts the parse on
    /// [`Row::PageUrlParses`] (`F1.url_parses`, ADR 0140, #5017).
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] when `input` is not a valid absolute URL.
    pub fn parse_counted(work: &CountedWork, input: &str) -> Result<Self, ParseError> {
        work.count(Row::PageUrlParses);
        Self::parse(input)
    }

    /// Wraps an already-parsed [`Url`] with no re-parse.
    #[must_use]
    pub fn from_url(url: Url) -> Self {
        Self(Arc::new(url))
    }

    /// Borrows the underlying [`Url`].
    #[must_use]
    pub fn as_url(&self) -> &Url {
        &self.0
    }

    /// Borrows the exact serialized URL text without re-parsing or allocating.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns an owned [`Url`], moving out without cloning when this handle
    /// is the sole reference.
    #[must_use]
    pub fn into_url(self) -> Url {
        Arc::unwrap_or_clone(self.0)
    }

    /// Clones the underlying [`Url`] for APIs that require an owned `Url`.
    #[must_use]
    pub fn to_url(&self) -> Url {
        (*self.0).clone()
    }

    /// Resolves `input` relative to this URL without re-parsing the base.
    ///
    /// Named `resolve` rather than `join` so it does not shadow
    /// [`Url::join`](url::Url::join) through [`Deref`] with a different return
    /// type.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError`] when `input` cannot be resolved against `self`.
    pub fn resolve(&self, input: &str) -> Result<Self, ParseError> {
        self.0.join(input).map(Self::from_url)
    }
}

impl Deref for ParsedUrl {
    type Target = Url;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Url> for ParsedUrl {
    fn as_ref(&self) -> &Url {
        &self.0
    }
}

impl AsRef<str> for ParsedUrl {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for ParsedUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0.as_str())
    }
}

impl FromStr for ParsedUrl {
    type Err = ParseError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl From<Url> for ParsedUrl {
    fn from(url: Url) -> Self {
        Self::from_url(url)
    }
}

impl From<Arc<Url>> for ParsedUrl {
    fn from(url: Arc<Url>) -> Self {
        Self(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_shares_allocation_and_preserves_exact_text() {
        let original = ParsedUrl::parse("https://Example.Test/a/b?x=1#frag").unwrap();
        let cloned = original.clone();

        assert!(Arc::ptr_eq(&original.0, &cloned.0));
        assert_eq!(original.as_str(), "https://example.test/a/b?x=1#frag");
        assert_eq!(cloned.as_str(), original.as_str());
        assert_eq!(original.to_string(), original.as_str());
    }

    #[test]
    fn parse_counted_records_page_url_parses_row() {
        let work = CountedWork::default();
        assert_eq!(work.read(Row::PageUrlParses), 0);

        let parsed = ParsedUrl::parse_counted(&work, "https://scope.test/page").unwrap();
        assert_eq!(parsed.as_str(), "https://scope.test/page");
        assert_eq!(work.read(Row::PageUrlParses), 1);

        let err = ParsedUrl::parse_counted(&work, "not a url");
        assert!(err.is_err());
        assert_eq!(work.read(Row::PageUrlParses), 2);
    }

    #[test]
    fn resolve_relative_reference_without_reparsing_base() {
        let base = ParsedUrl::parse("https://scope.test/dir/page.html").unwrap();
        let resolved = base.resolve("../next?a=1").unwrap();
        assert_eq!(resolved.as_str(), "https://scope.test/next?a=1");
    }
}
