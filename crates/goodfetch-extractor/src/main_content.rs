//! The main-content step (ADR 0007): the chosen [`Extractor`], dom-smoothie
//! by default, finds the part of a document a person reads it for and
//! answers it as HTML, or nothing when the document has none. A document
//! has none when
//! no text is left outside its navigation landmarks (its navigation, its
//! asides, and the header and footer of the page rather than of an
//! article): then the answer is empty, never the page's chrome, which
//! Readability falls back to, in its place (pitfall D02).
//!
//! The step reads the page's tree and consumes it (ADR 0138): the text
//! outside the landmarks is read on the tree before it, which removes
//! nothing, and the fallback's HTML, when a reader needs it, from the tree
//! as the step was handed it, which a built-in keeps and any other step
//! copies first (#2639).

use std::ops::ControlFlow;

use dom_query::{Matcher, NodeData, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::MainContentSource;

use crate::extractor::{Article, Extractor, Found, MainText, has_non_whitespace};
use crate::whitespace;

/// What holds no main content: navigation landmarks, and what no person
/// reads.
const NOT_CONTENT: &str = "script, style, noscript, template, [hidden], nav, aside, \
     [role=navigation], [role=banner], [role=contentinfo], [role=complementary]";

/// The sectioning elements whose `<header>` and `<footer>` are their own,
/// not the page's banner and content information (WAI-ARIA's HTML mapping).
const SECTIONING: &str = "article, aside, main, nav, section";

/// Every selector the step matches, which [`compile_selectors`] keeps.
const SELECTORS: [&str; 5] = [
    "head title",
    NOT_CONTENT,
    "header, footer",
    SECTIONING,
    "body",
];

/// Compiles into the engine's cache on `work` every selector the step
/// matches, so that a Run which runs it compiles them before its first page,
/// not on it (ADRs 0138 and 0140).
pub fn compile_selectors(work: &CountedWork) {
    for selector in SELECTORS {
        let _ = work.literal_selector(Row::PageSelectorCompilations, selector);
    }
}

/// The main content `extractor` finds in `tree`, the page at `url`, which
/// it consumes, as the tree it is read from, and the length of its text, as
/// [`main_text_length`] counts it; none when the document has no text a
/// person reads it for. A step that finds no text where the document holds
/// some answers what is left of its body outside those landmarks, read
/// from the tree as the step was handed it
/// ([`Extractor::main_content_or_document`]): a document with text a
/// person reads is never answered as one without (pitfall D02).
pub(crate) fn main_content(
    tree: ParsedHtml,
    url: &str,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> Option<(Article, usize, MainContentSource)> {
    if !has_text_outside_landmarks(&tree, work) {
        return None;
    }
    work.count(Row::PageReadabilityRuns);
    match extractor.main_content_or_document(tree, url, work) {
        Ok(Found { article, text }) => Some((article, length(&text), MainContentSource::Extractor)),
        Err(document) => {
            let remaining_len = text_length_outside_landmarks(&document, work);
            Some((
                outside_landmarks(document, work),
                remaining_len,
                MainContentSource::Fallback,
            ))
        }
    }
}

/// The length of the text of the main content `extractor` finds in `tree`,
/// the page at `url`, which it consumes, white space aside, in characters;
/// 0 when it has none: ADR 0047's exact share, its run counted on
/// `F1.share_readability_runs`, apart from the formats' own.
pub(crate) fn main_text_length(
    tree: ParsedHtml,
    url: &str,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> usize {
    if !has_text_outside_landmarks(&tree, work) {
        return 0;
    }
    work.count(Row::PageShareReadabilityRuns);
    match extractor.try_main_text_keeping(tree, url) {
        MainText::Found(text) => length(&text),
        MainText::Missed(document) => text_length_outside_landmarks(&document, work),
        MainText::ConsumesDocument(document) => {
            let remaining = text_length_outside_landmarks(&document, work);
            extractor
                .main_text(document, url)
                .map(|text| length(&text))
                .filter(|found| *found > 0)
                .unwrap_or(remaining)
        }
    }
}

/// The text of `tree`'s main content, the page at `url`, found by
/// `extractor` (raw, before whitespace collapsing so callers such as
/// [`crate::signature`] can stream words directly into SHA-256), and its
/// title, collapsed as `metadata.title` is (ASCII white space alone, as the
/// HTML Standard reads a title); an empty text when it has no main content.
/// The main-content step consumes the tree, the last reader of the page as
/// it was served (ADR 0138), with its fallback as the formats read it, and
/// no copy: steps that keep the tree answer it on a miss with no copy, and
/// steps that consume it in place read the fallback text first.
pub(crate) fn title_and_main_text_of(
    tree: ParsedHtml,
    url: &str,
    extractor: &dyn Extractor,
    work: &CountedWork,
) -> (String, String) {
    let title = whitespace::collapsed(
        &tree
            .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "head title"))
            .text(),
    );
    if !has_text_outside_landmarks(&tree, work) {
        return (title, String::new());
    }
    work.count(Row::PageReadabilityRuns);
    let text = match extractor.try_main_text_keeping(tree, url) {
        MainText::Found(text) => text,
        MainText::Missed(document) => text_outside_landmarks(&document, work),
        MainText::ConsumesDocument(document) => {
            let remaining = text_outside_landmarks(&document, work);
            extractor
                .main_text(document, url)
                .filter(|text| has_non_whitespace(text))
                .unwrap_or(remaining)
        }
    };
    (title, text)
}

/// The length of `text`, white space aside, in characters.
fn length(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

/// Walks text nodes of `tree`'s body outside its navigation landmarks and
/// what no person reads, in document order, without removing anything.
fn visit_text_outside_landmarks(
    tree: &ParsedHtml,
    work: &CountedWork,
    mut visit: impl FnMut(&str) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let not_content = work.literal_selector(Row::PageSelectorCompilations, NOT_CONTENT);
    let landmarks = work.literal_selector(Row::PageSelectorCompilations, "header, footer");
    let sectioning = work.literal_selector(Row::PageSelectorCompilations, SECTIONING);
    let matchers = LandmarkMatchers {
        not_content: &not_content,
        landmarks: &landmarks,
        sectioning: &sectioning,
    };
    let body = tree.select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "body"));
    // Depth first, by hand: a page's tree can be deeper than a thread's
    // stack allows a recursion.
    let mut next: Vec<NodeRef<'_>> = body.nodes().iter().rev().copied().collect();
    while let Some(node) = next.pop() {
        if node.is_text() {
            let mut stopped = false;
            node.query(|tree_node| {
                if let NodeData::Text { ref contents } = tree_node.data
                    && visit(contents).is_break()
                {
                    stopped = true;
                }
            });
            if stopped {
                return ControlFlow::Break(());
            }
        } else if node.is_element() && !is_landmark(&node, &matchers) {
            next.extend(node.children_it(true));
        }
    }
    ControlFlow::Continue(())
}

/// Whether `tree`'s body holds any non-whitespace text outside its
/// navigation landmarks, exiting on the first non-whitespace character
/// without allocating a string.
fn has_text_outside_landmarks(tree: &ParsedHtml, work: &CountedWork) -> bool {
    visit_text_outside_landmarks(tree, work, |chunk| {
        if has_non_whitespace(chunk) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// The non-whitespace character count of `tree`'s body outside its
/// navigation landmarks, computed without allocating a string.
fn text_length_outside_landmarks(tree: &ParsedHtml, work: &CountedWork) -> usize {
    let mut total = 0;
    let _ = visit_text_outside_landmarks(tree, work, |chunk| {
        total += length(chunk);
        ControlFlow::Continue(())
    });
    total
}

/// The text of `tree`'s body outside its navigation landmarks and what no
/// person reads, in document order, read without removing anything.
fn text_outside_landmarks(tree: &ParsedHtml, work: &CountedWork) -> String {
    let mut text = String::new();
    let _ = visit_text_outside_landmarks(tree, work, |chunk| {
        text.push_str(chunk);
        ControlFlow::Continue(())
    });
    text
}

/// Compiled CSS matchers used by [`is_landmark`].
struct LandmarkMatchers<'a> {
    not_content: &'a Matcher,
    landmarks: &'a Matcher,
    sectioning: &'a Matcher,
}

/// Whether `node` is what [`outside_landmarks`] removes: what holds no main
/// content, or a header or footer of the page, not of a sectioning element.
fn is_landmark(node: &NodeRef<'_>, matchers: &LandmarkMatchers<'_>) -> bool {
    node.is_match(matchers.not_content)
        || (node.is_match(matchers.landmarks)
            && !node
                .ancestors_it(None)
                .any(|ancestor| ancestor.is_match(matchers.sectioning)))
}

/// `document`'s body without its navigation landmarks and what no person
/// reads, which it removes from the tree it takes.
fn outside_landmarks(document: ParsedHtml, work: &CountedWork) -> Article {
    document
        .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, NOT_CONTENT))
        .remove();
    let sectioning = work.literal_selector(Row::PageSelectorCompilations, SECTIONING);
    for landmark in document
        .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "header, footer"))
        .nodes()
    {
        if !landmark
            .ancestors_it(None)
            .any(|ancestor| ancestor.is_match(&sectioning))
        {
            landmark.remove_from_parent();
        }
    }
    let body = document
        .select_matcher(&work.literal_selector(Row::PageSelectorCompilations, "body"))
        .nodes()
        .first()
        .map_or_else(|| document.root().id, |body| body.id);
    Article::children_of(document, body)
}
