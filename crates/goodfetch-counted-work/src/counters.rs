//! One engine's shared counters and the primitives that count their work (ADR 0140).
//! The type stays at the crate root because Callgrind identifies its constructor by name.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::batch_seals::{self, BatchSeal, BatchSealCounts};
use crate::compiled::Compiled;
use crate::html;
use crate::sync::Count;
use crate::{CountedWork, ParsedHtml, Row};

impl Default for CountedWork {
    /// Never inlined: `just counts` reads `F3.counted_work_constructions`
    /// as Callgrind's count of this function's calls, which a copy inlined
    /// into its caller would escape.
    #[inline(never)]
    fn default() -> Self {
        Self(Arc::default())
    }
}

/// What every clone of a [`CountedWork`] shares, behind its one `Arc`: a
/// clone costs one reference count and its handle stays a pointer wide, as
/// each dispatched message's handler future holds one (E1.instructions).
#[derive(Debug, Default)]
pub(super) struct Shared {
    counts: Counts,
    batch_seals: batch_seals::BatchSeals,
    pub(super) compiled: Compiled,
}

#[derive(Debug)]
struct Counts([Count; Row::ALL.len()]);

// By hand: the standard library derives `Default` for arrays of at most 32.
impl Default for Counts {
    fn default() -> Self {
        Self(std::array::from_fn(|_| Count::default()))
    }
}

impl CountedWork {
    /// Counts one unit of `row`'s work.
    pub fn count(&self, row: Row) {
        self.0.counts.0[row.index()].add_one();
    }

    /// Counts `units` units of `row`'s work.
    pub fn count_many(&self, row: Row, units: u64) {
        self.0.counts.0[row.index()].add(units);
    }

    /// The units of `row`'s work counted so far.
    #[must_use]
    pub fn read(&self, row: Row) -> u64 {
        self.0.counts.0[row.index()].read()
    }

    /// Records one physical batched commit under its [`BatchSeal`] reason.
    pub fn record_batch_seal(&self, seal: BatchSeal) {
        match seal {
            BatchSeal::Planned => self.0.batch_seals.record_planned(),
            BatchSeal::OneOff => self.0.batch_seals.record_one_off(),
            BatchSeal::Early => self.count(Row::RunBatches),
        }
    }

    /// Physical batched commits broken down by seal reason.
    #[must_use]
    pub fn batch_seals(&self) -> BatchSealCounts {
        self.0.batch_seals.snapshot(self.read(Row::RunBatches))
    }

    /// `html` parsed into a tree, counted on `row`: the one function an HTML
    /// parse goes through (ADR 0140). Element nesting depth is capped at
    /// [`crate::MAX_HTML_NESTING_DEPTH`] at parse time (#3614).
    #[must_use]
    pub fn parse_html(&self, row: Row, html: &str) -> ParsedHtml {
        self.count(row);
        ParsedHtml(html::parse_html(html))
    }

    /// A copy of the tree `tree`, counted on `row`: the one function a parsed
    /// tree is copied through (ADR 0138), never a parse.
    #[must_use]
    pub fn copy_tree(&self, row: Row, tree: &ParsedHtml) -> ParsedHtml {
        self.count(row);
        ParsedHtml(tree.0.clone())
    }

    /// `selector` compiled, counted on `row`, none when it is no selector: the
    /// one function a CSS selector compiles through (ADR 0140), which a
    /// tree reader then matches with `select_matcher`.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "the one counted function of a selector's compilation (ADR 0140)"
    )]
    pub fn compile_selector(&self, row: Row, selector: &str) -> Option<dom_query::Matcher> {
        self.count(row);
        dom_query::Matcher::new(selector).ok()
    }

    /// `selector` parsed for lol-html's streaming pass, counted on `row`,
    /// none when lol-html reads no such selector: the one function a
    /// streaming pass's selector is parsed through (ADR 0140), parsed once
    /// and lent to each pass (ADR 0138).
    #[must_use]
    pub fn compile_stream_selector(&self, row: Row, selector: &str) -> Option<lol_html::Selector> {
        self.count(row);
        selector.parse().ok()
    }

    /// The selector `selector`, from the engine's cache, compiled through
    /// [`Self::compile_selector`] and counted on `row` only when the cache
    /// does not keep it: what a tree reader matches with, never a
    /// `select("…")` that compiles on each call (ADR 0138).
    #[must_use]
    pub fn selector(&self, row: Row, selector: &str) -> Option<dom_query::Matcher> {
        self.0
            .compiled
            .selector(None, selector, || self.compile_selector(row, selector))
    }

    /// [`Self::selector`] of a selector of the Clean-up rules of the version
    /// whose digest is `rules`, kept apart from another version's.
    #[must_use]
    pub fn rules_selector(
        &self,
        row: Row,
        rules: &str,
        selector: &str,
    ) -> Option<dom_query::Matcher> {
        self.0.compiled.selector(Some(rules), selector, || {
            self.compile_selector(row, selector)
        })
    }

    /// [`Self::selector`] of a selector written in the code.
    ///
    /// # Panics
    ///
    /// When `selector` is no selector, which a test of its code shows.
    #[must_use]
    pub fn literal_selector(&self, row: Row, selector: &'static str) -> dom_query::Matcher {
        self.selector(row, selector)
            .expect("invariant: a selector written in the code is CSS")
    }

    /// The regular expression `pattern`, from the engine's cache, compiled
    /// through [`Self::compile_regex`] and counted on `row` only when the
    /// cache does not keep it.
    ///
    /// # Errors
    ///
    /// When `pattern` is no regular expression.
    pub fn regex(&self, row: Row, pattern: &str) -> Result<regex::Regex, regex::Error> {
        self.0
            .compiled
            .regex(pattern, || self.compile_regex(row, pattern))
    }

    /// The glob `pattern`, from the engine's cache, compiled through the one
    /// counted function of a glob's compilation and counted on `row` only
    /// when the cache does not keep it: a glob compiles only through it
    /// (ADR 0140).
    ///
    /// # Errors
    ///
    /// When `pattern` is no glob.
    pub fn glob(&self, row: Row, pattern: &str) -> Result<glob::Pattern, Arc<glob::PatternError>> {
        self.0
            .compiled
            .glob(pattern, || self.compile_glob(row, pattern))
    }

    /// What `build` makes of `text`, from the engine's cache, built and
    /// counted on `row` only when the cache keeps nothing of `T` for it:
    /// what a reader learns of a text, such as a locale's printed forms,
    /// built once for the engine rather than for each call that reads with
    /// it (ADR 0140). `None` when `build` makes nothing of it, which is kept
    /// too.
    #[must_use]
    pub fn built<T: Send + Sync + 'static>(
        &self,
        row: Row,
        text: &str,
        build: impl FnOnce() -> Option<T>,
    ) -> Option<Arc<T>> {
        self.0.compiled.built(text, || {
            self.count(row);
            build()
        })
    }

    /// How many selectors the engine's cache keeps, at most [`crate::compiled::CAPACITY`].
    #[cfg(test)]
    pub(super) fn kept(&self) -> u64 {
        self.0.compiled.selectors()
    }

    /// `pattern` compiled, counted on `row`: the one function a regular
    /// expression compiles through (ADR 0140).
    ///
    /// # Errors
    ///
    /// When `pattern` is no regular expression.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one counted function of a regular expression's compilation (ADR 0140)"
    )]
    pub fn compile_regex(&self, row: Row, pattern: &str) -> Result<regex::Regex, regex::Error> {
        self.count(row);
        regex::Regex::new(pattern)
    }

    /// `pattern` compiled, counted on `row`: the one function a glob compiles
    /// through (ADR 0140).
    ///
    /// # Errors
    ///
    /// When `pattern` is no glob.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one counted function of a glob's compilation (ADR 0140)"
    )]
    pub(super) fn compile_glob(
        &self,
        row: Row,
        pattern: &str,
    ) -> Result<glob::Pattern, glob::PatternError> {
        self.count(row);
        glob::Pattern::new(pattern)
    }

    /// `path` opened as `options` say, counted on `row`: the one function a
    /// file opens through (ADR 0140).
    ///
    /// # Errors
    ///
    /// When the file cannot be opened.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one counted function of a file's opening (ADR 0140); its caller runs it under its blocking policy"
    )]
    pub fn open_file(&self, row: Row, options: &OpenOptions, path: &Path) -> io::Result<File> {
        self.count(row);
        options.open(path)
    }

    /// The folder `path` and those above it created, counted on `row`: the
    /// one function a folder is created through (ADR 0140).
    ///
    /// # Errors
    ///
    /// When a folder cannot be created.
    #[expect(
        clippy::disallowed_methods,
        reason = "the one counted function of a folder's creation (ADR 0140); its caller runs it under its blocking policy"
    )]
    pub fn create_dir_all(&self, row: Row, path: &Path) -> io::Result<()> {
        self.count(row);
        std::fs::create_dir_all(path)
    }
}
