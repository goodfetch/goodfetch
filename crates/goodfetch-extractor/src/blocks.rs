//! A document read as blocks of text, on its tree (ADR 0138): the main
//! content's text a paragraph per block, and the main content "fit"
//! (`Crawl4AI`'s meaning, spec #580): without its link-dense blocks, those
//! with more than half their text in links, its image-only blocks and the
//! navigation lists the document repeats, each link compared by its target
//! resolved against the document's base URL. Lengths are counted in
//! characters, white space aside.

use std::collections::HashMap;

use dom_query::{Matcher, NodeData, NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use url::{Position, Url};

use crate::extractor::Article;

/// The elements that hold no text a person reads: `noscript`, and those
/// the HTML Standard's rendering hides that can hold text.
const NOT_TEXT: [&str; 10] = [
    "datalist", "head", "noembed", "noframes", "noscript", "rp", "script", "style", "template",
    "title",
];

/// The elements that end the paragraph before and after them: those the
/// HTML Standard's rendering lays out as blocks, list items, table parts
/// and a list box's rows. Every other element, a phrasing one or one the
/// Standard does not name, runs inside its paragraph.
const BLOCK: [&str; 55] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "html",
    "legend",
    "li",
    "listing",
    "main",
    "menu",
    "nav",
    "ol",
    "optgroup",
    "option",
    "p",
    "plaintext",
    "pre",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "ul",
    "xmp",
];

/// The blocks "fit" may leave out; headings and code are kept whatever
/// their links.
const CANDIDATE: &str = "p, li, ul, ol, menu, dl, dd, dt, table, blockquote, figure, div, \
     section, aside, nav, header, footer, form, details";

/// What shows an image.
const IMAGE: &str = "img, picture, svg, video";

/// The lists a "repeated navigation list" is one of.
const LIST: &str = "ul, ol, menu";

/// The text of `nodes`, in order, each block's text a paragraph, its white
/// space made one space, the paragraphs one blank line apart.
pub(crate) fn text<'a>(nodes: impl IntoIterator<Item = NodeRef<'a>>) -> String {
    let mut blocks = Blocks::default();
    for node in nodes {
        blocks.read(&node);
    }
    blocks.into_text()
}

#[derive(Default)]
struct Blocks {
    done: Vec<String>,
    current: String,
}

impl Blocks {
    fn read(&mut self, root: &NodeRef<'_>) {
        enum Step<'a> {
            Visit(NodeRef<'a>),
            EndBlock,
        }
        let mut stack = vec![Step::Visit(*root)];
        while let Some(step) = stack.pop() {
            match step {
                Step::EndBlock => self.end(),
                Step::Visit(node) => {
                    if node.is_text() {
                        self.current.push_str(&node.text());
                        continue;
                    }
                    if !node.is_element() {
                        continue;
                    }
                    let name = node.node_name().unwrap_or_default();
                    let name = name.as_ref();
                    if NOT_TEXT.contains(&name) {
                        continue;
                    }
                    if name == "br" {
                        self.end();
                        continue;
                    }
                    let block = BLOCK.contains(&name);
                    if block {
                        self.end();
                        stack.push(Step::EndBlock);
                    }
                    for child in node.children_it(true) {
                        stack.push(Step::Visit(child));
                    }
                }
            }
        }
    }

    fn end(&mut self) {
        let block = self
            .current
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !block.is_empty() {
            self.done.push(block);
        }
        self.current.clear();
    }

    fn into_text(mut self) -> String {
        self.end();
        self.done.join("\n\n")
    }
}

/// The lists of a page, each as its links' targets, and the base URL they
/// were resolved against: what "fit" compares the main content's lists to,
/// read from the page's tree before the main-content step consumes it.
pub(crate) struct PageLists {
    base: Option<Url>,
    counts: HashMap<Vec<String>, usize>,
}

/// The matchers "fit" reads with, compiled once for the engine.
struct Matchers {
    candidate: Matcher,
    image: Matcher,
    list: Matcher,
    link: Matcher,
}

impl Matchers {
    fn of(work: &CountedWork) -> Self {
        let compiled = |selector| work.literal_selector(Row::PageSelectorCompilations, selector);
        Self {
            candidate: compiled(CANDIDATE),
            image: compiled(IMAGE),
            list: compiled(LIST),
            link: compiled(LINK),
        }
    }
}

/// A link with a target.
const LINK: &str = "a[href]";

impl PageLists {
    /// The lists of `page`, the tree of the whole page, whose base URL is
    /// `base_url`.
    pub(crate) fn of(page: &ParsedHtml, base_url: &str, work: &CountedWork) -> Self {
        let base = Url::parse(base_url).ok();
        let matchers = Matchers::of(work);
        let mut counts = HashMap::new();
        for list in page.select_matcher(&matchers.list).nodes() {
            let own = targets(list, base.as_ref(), &matchers);
            if !own.is_empty() {
                *counts.entry(own).or_insert(0) += 1;
            }
        }
        Self { base, counts }
    }
}

/// Precomputed subtree counts for one node in an article, gathered in one
/// bottom-up pass so [`prune`] decides each candidate in O(1) without
/// re-walking its subtree.
#[derive(Clone, Copy, Default)]
struct BlockStats {
    /// Non-whitespace characters in this node's subtree.
    text_len: usize,
    /// Whether any strict descendant matches [`IMAGE`].
    has_image: bool,
    /// Non-whitespace characters inside strict descendant `a[href]` elements
    /// that have no `a[href]` ancestor strictly inside this node.
    top_link_text_len: usize,
    /// Whether this node or any ancestor matches `a[href]`.
    in_link: bool,
}

/// Gathers [`BlockStats`] for `root` and every element descendant iteratively
/// in O(N) time.
fn collect_stats(root: &NodeRef<'_>, matchers: &Matchers) -> HashMap<NodeId, BlockStats> {
    struct Frame<'a> {
        node: NodeRef<'a>,
        next_child: Option<NodeRef<'a>>,
        is_link: bool,
        stats: BlockStats,
    }

    let root_is_link = root.is_match(&matchers.link);
    let root_under_link = root_is_link
        || root
            .ancestors_it(None)
            .any(|up| up.is_match(&matchers.link));
    let mut stats = HashMap::new();
    let mut stack = vec![Frame {
        node: *root,
        next_child: root.first_child(),
        is_link: root_is_link,
        stats: BlockStats {
            in_link: root_under_link,
            ..BlockStats::default()
        },
    }];

    while let Some(top) = stack.last_mut() {
        if let Some(child) = top.next_child.take() {
            top.next_child = child.next_sibling();
            if child.is_text() {
                let len = child
                    .query(|tree_node| {
                        if let NodeData::Text { ref contents } = tree_node.data {
                            length(contents)
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);
                top.stats.text_len += len;
            } else if child.is_element() {
                let child_is_link = child.is_match(&matchers.link);
                let child_under_link = top.stats.in_link || child_is_link;
                stack.push(Frame {
                    node: child,
                    next_child: child.first_child(),
                    is_link: child_is_link,
                    stats: BlockStats {
                        in_link: child_under_link,
                        ..BlockStats::default()
                    },
                });
            }
            continue;
        }

        let Some(frame) = stack.pop() else {
            break;
        };
        stats.insert(frame.node.id, frame.stats);
        if let Some(parent) = stack.last_mut() {
            let child_is_image = frame.node.is_match(&matchers.image);
            parent.stats.text_len += frame.stats.text_len;
            parent.stats.has_image |= child_is_image || frame.stats.has_image;
            parent.stats.top_link_text_len += if frame.is_link {
                frame.stats.text_len
            } else {
                frame.stats.top_link_text_len
            };
        }
    }

    stats
}

/// Takes out of `article`, the main content, its link-dense blocks, its
/// image-only blocks and the lists whose links another list of the page,
/// `lists`, repeats, in order; whether anything of it is left.
pub(crate) fn fit(article: &Article, lists: &PageLists, work: &CountedWork) -> bool {
    let matchers = Matchers::of(work);
    let root = article.root();
    let stats = collect_stats(&root, &matchers);
    if article.whole
        && root.is_match(&matchers.candidate)
        && left_out(&root, &stats, lists, &matchers)
    {
        return false;
    }
    prune(&root, &stats, lists, &matchers);
    true
}

/// Takes out of `root`'s descendants, from the outermost, each candidate
/// block "fit" leaves out.
fn prune(
    root: &NodeRef<'_>,
    stats: &HashMap<NodeId, BlockStats>,
    lists: &PageLists,
    matchers: &Matchers,
) {
    let mut stack = vec![*root];
    while let Some(node) = stack.pop() {
        for child in node.element_children() {
            if child.is_match(&matchers.candidate) && left_out(&child, stats, lists, matchers) {
                child.remove_from_parent();
            } else {
                stack.push(child);
            }
        }
    }
}

fn left_out(
    block: &NodeRef<'_>,
    stats: &HashMap<NodeId, BlockStats>,
    lists: &PageLists,
    matchers: &Matchers,
) -> bool {
    let block_stats = stats.get(&block.id).copied().unwrap_or_default();
    if block_stats.text_len == 0 {
        return block_stats.has_image;
    }
    let linked = if block_stats.in_link {
        0
    } else {
        block_stats.top_link_text_len
    };
    if linked * 2 > block_stats.text_len {
        return true;
    }
    block.is_match(&matchers.list) && repeated(block, lists, matchers)
}

/// Whether the list `list`'s link targets, in order, are those of at least
/// two lists of the page: itself, and another it repeats.
fn repeated(list: &NodeRef<'_>, lists: &PageLists, matchers: &Matchers) -> bool {
    let own = targets(list, lists.base.as_ref(), matchers);
    !own.is_empty() && lists.counts.get(&own).copied().unwrap_or(0) >= 2
}

/// The targets of `list`'s links, each resolved against `base` and read as
/// its path, query and fragment, so that an absolute target and a relative
/// one to the same page compare equal; a target that does not resolve is
/// read as written.
fn targets(list: &NodeRef<'_>, base: Option<&Url>, matchers: &Matchers) -> Vec<String> {
    list.descendants_it()
        .filter(|node| node.is_match(&matchers.link))
        .filter_map(|link| link.attr("href"))
        .map(|href| {
            base.and_then(|base| base.join(&href).ok()).map_or_else(
                || href.to_string(),
                |url| url[Position::BeforePath..].to_owned(),
            )
        })
        .collect()
}

/// The characters of `text`, white space aside.
fn length(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deeply nested blocks run both [`text`] and [`fit`] iteratively without
    /// overflowing the thread stack or going quadratic.
    #[test]
    fn deeply_nested_blocks_read_and_fit_without_stack_overflow() {
        let page = ParsedHtml::default();
        let body = page.tree.new_element("body");
        page.tree.root().append_child(&body);
        let mut deepest = body;
        for _ in 0..20_000 {
            let div = page.tree.new_element("div");
            deepest.append_child(&div);
            deepest = div;
        }
        let kept = page.tree.new_element("p");
        kept.append_child(&page.tree.new_text("Kept paragraph with real prose."));
        deepest.append_child(&kept);

        let linked = page.tree.new_element("p");
        let anchor = page.tree.new_element("a");
        anchor.set_attr("href", "/spam");
        anchor.append_child(&page.tree.new_text("all linked text here"));
        linked.append_child(&anchor);
        deepest.append_child(&linked);

        let figure = page.tree.new_element("figure");
        let img = page.tree.new_element("img");
        img.set_attr("src", "/x.png");
        figure.append_child(&img);
        deepest.append_child(&figure);

        let work = CountedWork::default();
        let lists = PageLists::of(&page, "https://example.test/", &work);
        let body_id = body.id;
        let article = Article::children_of(page, body_id);

        assert!(fit(&article, &lists, &work));
        let out = text(article.nodes());
        assert_eq!(out, "Kept paragraph with real prose.");
    }
}
