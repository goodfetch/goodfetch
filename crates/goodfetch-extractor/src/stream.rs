//! The streaming path of the Page analysis (ADR 0138): when no reader of a
//! page needs its tree, one lol-html pass reads the elements its readers'
//! selectors match, each with its text and the elements holding it, and
//! builds no tree. Its selectors are parsed once per Run ([`Streaming`],
//! [`StreamSelector`]) and lent to each pass.
//!
//! The pass answers only what the tree would: it keeps its own stack of
//! open elements, beside lol-html's, and answers nothing (`None`) for a
//! document whose tree HTML's tree construction would build otherwise
//! than that stack: no `<!doctype html>` (quirks mode), a `<html>`,
//! `<head>` or `<body>` it would imply, an end tag that closes no element
//! or more than one, an element a start tag would close or move (a `<p>`
//! or `<li>` left open, a table's content outside its cells, a second
//! `<a>` inside one), the elements whose parse differs in lol-html
//! (`<noscript>`, which the tree parses as markup, `<template>`,
//! `<select>`, `<plaintext>`), HTML inside SVG or `MathML`, a NUL, a
//! UTF-8 BOM, or a match inside SVG or `MathML`. Its caller then reads the
//! page's tree.
//! Text and attribute values are decoded as the tokenizer decodes them
//! (the `character_references` module); a selector that tests an
//! attribute's value is not matched on a value lol-html reads undecoded.
//!
//! A pass reads a document whole ([`Streaming::read`]) or in the chunks
//! of its text as they are decoded ([`Streaming::start`]), with the same
//! answer however the chunks cut it (issue 2188).
use std::borrow::Cow;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use lol_html::html_content::TextChunk;
use lol_html::send::{
    DocumentContentHandlers, Element, ElementContentHandlers, HtmlRewriter, Settings,
};
use lol_html::{AsciiCompatibleEncoding, HandlerResult, Selector};

use crate::sync::Mutex;

pub(crate) mod differential;
mod state;
mod tags;

use state::{DOCTYPE, State, WHITESPACE, end_tags_in, locked, started, tested};
use tags::{is_html_whitespace, tag_ended_with_equals};

pub use differential::fuzz_stream_differential;

/// A selector the streaming pass matches, parsed once.
#[derive(Debug)]
pub struct StreamSelector {
    selector: Selector,
    /// The attributes whose value it reads, lower-cased: `class` for a
    /// class, `id` for an id, and each attribute an attribute selector
    /// compares, as its text names them (more, never fewer).
    tested: Vec<String>,
}

impl StreamSelector {
    /// `selector` parsed on `work`, none when lol-html reads no such
    /// selector.
    #[must_use]
    pub fn of(selector: &str, work: &CountedWork) -> Option<Self> {
        let parsed = work.compile_stream_selector(Row::PageSelectorCompilations, selector)?;
        Some(Self {
            selector: parsed,
            tested: tested(selector),
        })
    }
}

/// What a pass is given once per Run: the selector of every element, which
/// keeps the pass's stack.
#[derive(Debug)]
pub struct Streaming {
    every: Selector,
}

impl Streaming {
    /// The pass's own selector, parsed on `work`.
    ///
    /// # Panics
    ///
    /// Never: `*` is a selector lol-html reads, as a test shows.
    #[must_use]
    pub fn new(work: &CountedWork) -> Self {
        Self {
            every: work
                .compile_stream_selector(Row::PageSelectorCompilations, "*")
                .expect("invariant: `*` is a selector lol_html reads"),
        }
    }

    /// The elements of `html` each of `queries` matches, in document
    /// order, the first only for a query that asks for it; `None` when the
    /// tree of `html` could hold other elements (the module's list), its
    /// caller then reading the tree.
    #[must_use]
    pub fn read(&self, html: &str, queries: &[Query<'_>]) -> Option<Vec<Vec<Streamed>>> {
        let mut pass = self.start(queries);
        pass.write(html.as_bytes());
        pass.end()
    }

    /// A pass of `queries` over a document written to it in chunks of its
    /// UTF-8 text as they arrive ([`Pass::write`]), which reads at its end
    /// ([`Pass::end`]) what [`Self::read`] reads of the whole text. It
    /// borrows nothing, and moves between threads.
    #[must_use]
    pub fn start(&self, queries: &[Query<'_>]) -> Pass {
        let mut tested: Vec<String> = queries
            .iter()
            .flat_map(|query| query.selector.tested.iter().cloned())
            .collect();
        tested.sort_unstable();
        tested.dedup();
        let state = Arc::new(Mutex::new(State::new(queries, tested)));
        let mut settings = Settings::new_send()
            .with_strict(false)
            // The document is decoded already: a `<meta charset>` changes nothing.
            .with_adjust_charset_on_meta_tag(false)
            .with_encoding(AsciiCompatibleEncoding::utf_8());
        let every = {
            let state = Arc::clone(&state);
            move |element: &mut Element<'_, '_>| started(&state, element)
        };
        settings = settings.append_element_content_handler((
            Cow::Borrowed(&self.every),
            ElementContentHandlers::default().element(every),
        ));
        for (index, query) in queries.iter().enumerate() {
            let state = Arc::clone(&state);
            settings = settings.append_element_content_handler((
                Cow::Borrowed(&query.selector.selector),
                ElementContentHandlers::default().element(
                    move |_: &mut Element<'_, '_>| -> HandlerResult {
                        locked(&state)?.matched(index)
                    },
                ),
            ));
        }
        let text = {
            let state = Arc::clone(&state);
            move |chunk: &mut TextChunk<'_>| -> HandlerResult { locked(&state)?.text(chunk) }
        };
        let comments = {
            let state = Arc::clone(&state);
            move |comment: &mut lol_html::html_content::Comment<'_>| -> HandlerResult {
                locked(&state)?.comment(&comment.text())
            }
        };
        let doctypes = {
            let state = Arc::clone(&state);
            move |_: &mut lol_html::html_content::Doctype<'_>| -> HandlerResult {
                locked(&state)?.doctype()
            }
        };
        settings = settings.append_document_content_handler(
            DocumentContentHandlers::default()
                .text(text)
                .comments(comments)
                .doctype(doctypes),
        );
        Pass {
            rewriter: Some(Box::new(HtmlRewriter::new(settings, discard as fn(&[u8])))),
            state,
            prefix: Prefix::Leading,
            bom: Bom::None,
            end_tags: EndTags::default(),
            offset: 0,
            prev_non_ws: 0,
        }
    }
}

/// The rewriter a [`Pass`] writes to: its output is discarded.
type Rewriter = HtmlRewriter<'static, fn(&[u8])>;

/// A pass over a document written in chunks ([`Streaming::start`]).
pub struct Pass {
    /// The rewriter, none once the pass knows the tree differs: a
    /// rewriter whose handler failed takes no more input. Boxed: the pass
    /// is held across a body's awaits, and lol-html's rewriter, some
    /// kilobytes, would otherwise sit in every future that holds it.
    rewriter: Option<Box<Rewriter>>,
    state: Arc<Mutex<State>>,
    /// How far the text read so far starts with the doctype.
    prefix: Prefix,
    /// Trailing UTF-8 BOM prefix bytes carried from the previous chunk.
    bom: Bom,
    end_tags: EndTags,
    /// Total bytes already written to `rewriter` before the current chunk.
    offset: usize,
    /// Last non-HTML-whitespace byte seen in chunks before the current chunk.
    prev_non_ws: u8,
}

impl std::fmt::Debug for Pass {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Pass")
            .field("refused", &self.rewriter.is_none())
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl Pass {
    /// Reads `chunk`, the next bytes of the document's UTF-8 text, which
    /// may cut a character, a tag or a reference anywhere.
    pub fn write(&mut self, chunk: &[u8]) {
        let Some(rewriter) = self.rewriter.as_mut() else {
            return;
        };
        if self.prefix != Prefix::Declared {
            self.prefix = self.prefix.read(chunk);
        }
        let text = std::str::from_utf8(chunk).ok();
        let has_nul = match text {
            Some(text) => text.contains('\0'),
            None => chunk.contains(&0),
        };
        if self.prefix == Prefix::Other || has_nul || self.bom.read(chunk, text) {
            self.rewriter = None;
            return;
        }
        self.end_tags.read(chunk, text);
        if rewriter.write(chunk).is_err() {
            self.rewriter = None;
            return;
        }
        let refused_rawtext = self.state.lock_if_live().is_none_or(|mut state| {
            state
                .rawtext_tag_ends
                .drain(..)
                .any(|tag_end| tag_ended_with_equals(chunk, self.offset, self.prev_non_ws, tag_end))
        });
        if refused_rawtext {
            self.rewriter = None;
            return;
        }
        if let Some(byte) = chunk
            .iter()
            .rev()
            .copied()
            .find(|&byte| !is_html_whitespace(byte))
        {
            self.prev_non_ws = byte;
        }
        self.offset += chunk.len();
    }

    /// What the document's text, written whole, reads: as [`Streaming::read`]
    /// of that text.
    ///
    /// # Panics
    ///
    /// Never: the handlers holding the state end with the rewriter.
    #[must_use]
    pub fn end(self) -> Option<Vec<Vec<Streamed>>> {
        let rewriter = self.rewriter?;
        if self.prefix != Prefix::Declared {
            return None;
        }
        let ended = rewriter.end();
        let state = Arc::into_inner(self.state)
            .expect("invariant: the handlers holding the state ended with the rewriter")
            .into_inner_if_live()?;
        ended.ok()?;
        if !state.rawtext_tag_ends.is_empty() {
            return None;
        }
        state.finished(self.end_tags.count)
    }
}

/// The rewriter's output, which the pass does not read.
fn discard(_: &[u8]) {}

/// How far a document's text starts with [`DOCTYPE`], after HTML's ASCII
/// white space, ASCII case-insensitively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prefix {
    /// White space only, so far.
    Leading,
    /// The doctype's first bytes, so many.
    Doctype(usize),
    Declared,
    /// Anything else: no-quirks mode is not declared.
    Other,
}

impl Prefix {
    fn read(self, chunk: &[u8]) -> Self {
        let mut prefix = self;
        for &byte in chunk {
            prefix = match prefix {
                Self::Declared | Self::Other => return prefix,
                Self::Leading if WHITESPACE.contains(&char::from(byte)) => Self::Leading,
                Self::Leading => Self::Doctype(0).next(byte),
                Self::Doctype(_) => prefix.next(byte),
            };
        }
        prefix
    }

    /// After `byte`, the doctype's `matched` bytes read.
    fn next(self, byte: u8) -> Self {
        let Self::Doctype(matched) = self else {
            return self;
        };
        if !DOCTYPE.as_bytes()[matched].eq_ignore_ascii_case(&byte) {
            return Self::Other;
        }
        if matched + 1 == DOCTYPE.len() {
            Self::Declared
        } else {
            Self::Doctype(matched + 1)
        }
    }
}

/// Trailing prefix of a UTF-8 BOM (`U+FEFF`: `0xEF 0xBB 0xBF`) carried across
/// chunk boundaries.
///
/// `lol_html` decodes attribute names/values, tag names, comments and doctypes
/// via `encoding_rs::Encoding::decode`, which strips any leading UTF-8 BOM from
/// each slice and diverges from `html5ever`. Refusing any document containing a
/// UTF-8 BOM falls back cleanly to the parsed tree (issue 4462).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bom {
    /// No pending UTF-8 BOM prefix bytes.
    None,
    /// Previous chunk ended with `0xEF`.
    SawEf,
    /// Previous chunk ended with `0xEF 0xBB`.
    SawEfBb,
}

impl Bom {
    /// Advances across `chunk`, returning `true` when `0xEF 0xBB 0xBF` occurs
    /// within `chunk` or completes a prefix from an earlier chunk.
    fn read(&mut self, chunk: &[u8], utf8: Option<&str>) -> bool {
        if chunk.is_empty() {
            return false;
        }
        match *self {
            Self::None => {}
            Self::SawEf => match chunk {
                [0xBB] => {
                    *self = Self::SawEfBb;
                    return false;
                }
                [0xBB, 0xBF, ..] => return true,
                _ => *self = Self::None,
            },
            Self::SawEfBb => {
                if chunk[0] == 0xBF {
                    return true;
                }
                *self = Self::None;
            }
        }
        // Valid UTF-8 cannot end mid-codepoint (`0xEF` or `0xEF 0xBB`), and
        // UTF-8 is self-synchronizing so `0xEF 0xBB 0xBF` matches `U+FEFF`.
        if let Some(text) = utf8 {
            *self = Self::None;
            return text.contains('\u{FEFF}');
        }
        if chunk.windows(3).any(|window| window == [0xEF, 0xBB, 0xBF]) {
            return true;
        }
        *self = if chunk.ends_with(&[0xEF, 0xBB]) {
            Self::SawEfBb
        } else if chunk.ends_with(&[0xEF]) {
            Self::SawEf
        } else {
            Self::None
        };
        false
    }
}

/// The end tags' starts written so far ([`end_tags_in`]), however the
/// chunks cut them.
#[derive(Debug, Default)]
struct EndTags {
    count: usize,
    /// The bytes read of a start: 1 after `<`, 2 after `</`.
    read: u8,
}

impl EndTags {
    fn read(&mut self, mut chunk: &[u8], utf8: Option<&str>) {
        if chunk.is_empty() {
            return;
        }
        let mut sliced = false;
        if self.read == 1 {
            if chunk[0] == b'/' {
                self.read = 2;
                chunk = &chunk[1..];
                sliced = true;
            } else {
                self.read = 0;
            }
        }
        if self.read == 2 {
            let Some(&first) = chunk.first() else {
                return;
            };
            if first == b'<' {
                self.read = 0;
            } else {
                if first.is_ascii_alphabetic() {
                    self.count += 1;
                }
                self.read = 0;
                chunk = &chunk[1..];
                sliced = true;
            }
        }
        // Fast path for UTF-8 chunks: delegate scanning to `libstd`'s
        // pre-optimized `str::find` instead of an unoptimized byte loop.
        let text = if sliced {
            std::str::from_utf8(chunk).ok()
        } else {
            utf8
        };
        if let Some(text) = text {
            self.count += end_tags_in(text);
            self.read = if text.ends_with("</") {
                2
            } else {
                u8::from(text.ends_with('<'))
            };
            return;
        }
        let mut i = 0;
        while i < chunk.len() {
            let Some(rel) = chunk[i..].iter().position(|&b| b == b'<') else {
                self.read = 0;
                return;
            };
            let at = i + rel;
            if at + 1 == chunk.len() {
                self.read = 1;
                return;
            }
            if chunk[at + 1] == b'/' {
                if at + 2 == chunk.len() {
                    self.read = 2;
                    return;
                }
                if chunk[at + 2].is_ascii_alphabetic() {
                    self.count += 1;
                    i = at + 3;
                } else if chunk[at + 2] == b'<' {
                    i = at + 2;
                } else {
                    i = at + 3;
                }
            } else {
                i = at + 1;
            }
        }
        self.read = 0;
    }
}

/// One selector a pass matches: every element it matches, or the first.
#[derive(Clone, Copy, Debug)]
pub struct Query<'a> {
    pub selector: &'a StreamSelector,
    pub first: bool,
}

/// One element of the document as the tree holds it: its tag name,
/// lower-cased, and its attributes, decoded, in document order, the first
/// of a name kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub name: String,
    pub attributes: Vec<(String, String)>,
}

impl Held {
    /// The value of its attribute `name`, as the tree's `attr` reads it.
    #[must_use]
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value.as_str())
    }
}

/// An element a query matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Streamed {
    /// The element, then each element holding it outward, to the root.
    pub held: Vec<Held>,
    /// Its text content, as the tree's `text` reads it.
    pub text: String,
}

#[cfg(test)]
mod tests;
