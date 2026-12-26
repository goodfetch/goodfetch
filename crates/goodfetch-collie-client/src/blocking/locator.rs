//! Blocking twins of the hand-written locator constructors and combinators
//! on [`Page`] and [`Locator`] (ADRs 0081 and 0085).

use goodfetch_protocol::page::pause::PauseUntil;
use goodfetch_protocol::page::{AriaRole, LocatorQuery, LocatorQueryParams};

use super::{Locator, Page, Query};
use crate::error::Error;
use crate::locator::{LocatorFilterOptions, RoleOptions, TextMatch, TextOptions};

impl From<&Locator> for LocatorQuery {
    fn from(locator: &Locator) -> Self {
        locator.id().query()
    }
}

impl From<Locator> for LocatorQuery {
    fn from(locator: Locator) -> Self {
        locator.id().query()
    }
}

impl TryFrom<&Locator> for PauseUntil {
    type Error = Error;

    /// Converts a plain CSS or XPath selector blocking [`Locator`] into a
    /// [`PauseUntil::Visible`] condition (ADR 0092).
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` when `locator` is semantic (`get_by_*`),
    /// chained (`first`, `filter`, `and`, `or`, `nth`, nested `locator`), or
    /// carries an empty or whitespace-only selector.
    fn try_from(locator: &Locator) -> Result<Self, Self::Error> {
        Self::try_from(&locator.inner)
    }
}

impl TryFrom<Locator> for PauseUntil {
    type Error = Error;

    /// Converts a plain CSS or XPath selector blocking [`Locator`] into a
    /// [`PauseUntil::Visible`] condition (ADR 0092).
    ///
    /// # Errors
    ///
    /// Returns `invalid_params` when `locator` is semantic (`get_by_*`),
    /// chained (`first`, `filter`, `and`, `or`, `nth`, nested `locator`), or
    /// carries an empty or whitespace-only selector.
    fn try_from(locator: Locator) -> Result<Self, Self::Error> {
        Self::try_from(&locator.inner)
    }
}

impl Page {
    /// Matches elements by explicit or implicit WAI-ARIA role and optional
    /// accessible name or state (ADR 0085).
    #[must_use]
    pub fn get_by_role(&self, role: AriaRole, options: RoleOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_role(role, options),
        }
    }

    /// Matches the deepest elements whose normalized text matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_text(text, options),
        }
    }

    /// Matches form controls associated with a `<label>`, `aria-labelledby`,
    /// or `aria-label` matching `text` (ADR 0085).
    #[must_use]
    pub fn get_by_label(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_label(text, options),
        }
    }

    /// Matches elements whose `placeholder` attribute matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_placeholder(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_placeholder(text, options),
        }
    }

    /// Matches elements whose `alt` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_alt_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_alt_text(text, options),
        }
    }

    /// Matches elements whose `title` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_title(&self, text: impl Into<TextMatch>, options: TextOptions) -> Locator {
        Locator {
            inner: self.inner.get_by_title(text, options),
        }
    }

    /// Matches elements whose configured `locator.test_id_attribute`
    /// (`data-testid` by default) matches `test_id` (ADR 0085).
    #[must_use]
    pub fn get_by_test_id(&self, test_id: impl Into<TextMatch>) -> Locator {
        Locator {
            inner: self.inner.get_by_test_id(test_id),
        }
    }
}

impl Locator {
    /// Matches descendants of this locator by CSS selector (piercing open
    /// shadow roots) or XPath (`//`, `..`, or `xpath=`, light DOM only;
    /// ADR 0085). Whether it reaches inside a closed shadow root depends on
    /// the browser (ADR 0121): on Chromium CSS and `getBy*` also reach closed
    /// author shadow roots (never user-agent roots, never through XPath), so a
    /// locator unique on Firefox or WebKit can raise `target_not_unique`
    /// there.
    #[must_use]
    pub fn locator(&self, selector: impl Into<String>) -> Self {
        Self {
            inner: self.inner.locator(selector),
        }
    }

    /// Matches descendants by explicit or implicit WAI-ARIA role and optional
    /// accessible name or state (ADR 0085).
    #[must_use]
    pub fn get_by_role(&self, role: AriaRole, options: RoleOptions) -> Self {
        Self {
            inner: self.inner.get_by_role(role, options),
        }
    }

    /// Matches the deepest descendants whose normalized text matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        Self {
            inner: self.inner.get_by_text(text, options),
        }
    }

    /// Matches descendant form controls associated with a `<label>`,
    /// `aria-labelledby`, or `aria-label` matching `text` (ADR 0085).
    #[must_use]
    pub fn get_by_label(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        Self {
            inner: self.inner.get_by_label(text, options),
        }
    }

    /// Matches descendants whose `placeholder` attribute matches `text`
    /// (ADR 0085).
    #[must_use]
    pub fn get_by_placeholder(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        Self {
            inner: self.inner.get_by_placeholder(text, options),
        }
    }

    /// Matches descendants whose `alt` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_alt_text(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        Self {
            inner: self.inner.get_by_alt_text(text, options),
        }
    }

    /// Matches descendants whose `title` attribute matches `text` (ADR 0085).
    #[must_use]
    pub fn get_by_title(&self, text: impl Into<TextMatch>, options: TextOptions) -> Self {
        Self {
            inner: self.inner.get_by_title(text, options),
        }
    }

    /// Matches descendants whose configured `locator.test_id_attribute`
    /// (`data-testid` by default) matches `test_id` (ADR 0085).
    #[must_use]
    pub fn get_by_test_id(&self, test_id: impl Into<TextMatch>) -> Self {
        Self {
            inner: self.inner.get_by_test_id(test_id),
        }
    }

    /// Narrows matched elements by text, descendant locator, or visibility
    /// (ADR 0085).
    #[must_use]
    pub fn filter(&self, options: LocatorFilterOptions) -> Self {
        Self {
            inner: self.inner.filter(options),
        }
    }

    /// Keeps only elements matched by both this locator and `locator`
    /// (ADR 0085).
    #[must_use]
    pub fn and(&self, locator: &Self) -> Self {
        Self {
            inner: self.inner.and(&locator.inner),
        }
    }

    /// Matches elements matched by either this locator or `locator`, in
    /// document order without duplicates (ADR 0085).
    #[must_use]
    pub fn or(&self, locator: &Self) -> Self {
        Self {
            inner: self.inner.or(&locator.inner),
        }
    }

    /// Picks the first matched element (index 0), or none if empty (ADR 0085).
    #[must_use]
    pub fn first(&self) -> Self {
        Self {
            inner: self.inner.first(),
        }
    }

    /// Picks the last matched element, or none if empty (ADR 0085).
    #[must_use]
    pub fn last(&self) -> Self {
        Self {
            inner: self.inner.last(),
        }
    }

    /// Picks the element at zero-based `index` (negative counts from the end;
    /// ADR 0085).
    #[must_use]
    pub fn nth(&self, index: i64) -> Self {
        Self {
            inner: self.inner.nth(index),
        }
    }

    /// Resolves every current match immediately, without waiting and without a
    /// timeout, returning one `nth(i)` locator per match from `count()`
    /// (ADR 0085).
    ///
    /// # Errors
    ///
    /// Once sent, `closed` when its handle or the Connection is closed, the
    /// engine's error, and `internal` when its answer does not fit its type.
    pub fn all(&self) -> Query<Vec<Self>, LocatorQueryParams> {
        let runtime = self.inner.host.runtime();
        let query = self
            .inner
            .all()
            .map(|locators| locators.into_iter().map(|inner| Self { inner }).collect());
        Query::new(query, runtime)
    }
}
