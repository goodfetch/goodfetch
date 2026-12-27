//! The element-stack state machine, `lol_html` handler callbacks, and selector
//! attribute parser backing [`super::Streaming`] and [`super::Pass`].

use std::borrow::Cow;
use std::sync::Arc;

use lol_html::HandlerResult;
use lol_html::html_content::{TextChunk, TextType};
use lol_html::send::Element;

use crate::character_references::{Place, decode_cow};
use crate::sync::{Mutex, MutexGuard};

use super::tags::{
    is_breakout, is_head_content, is_heading, is_integration_point, is_non_data_text_element,
    is_p_closer, is_refused, is_scope, is_table_context, is_table_part,
};
use super::{Held, Query, Streamed};

/// What the pass reads with: no-quirks mode's doctype.
pub(super) const DOCTYPE: &str = "<!doctype html>";

/// HTML's ASCII whitespace.
pub(super) const WHITESPACE: [char; 5] = ['\t', '\n', '\x0C', '\r', ' '];

/// The error a handler stops the pass with once it knows the tree differs.
#[derive(Debug)]
struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the tree differs from the stream's stack")
    }
}

impl std::error::Error for Refused {}

/// `Err` stopping the pass.
fn refused<T>() -> Result<T, Box<dyn std::error::Error + Send + Sync>> {
    Err(Box::new(Refused))
}

/// The state, locked; a handler that panicked left nothing to read.
pub(super) fn locked(
    state: &Mutex<State>,
) -> Result<MutexGuard<'_, State>, Box<dyn std::error::Error + Send + Sync>> {
    state
        .lock_if_live()
        .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> { Box::new(Refused) })
}

/// Where the document's tree stands, as tree construction's insertion
/// modes the pass follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    BeforeHtml,
    BeforeHead,
    InHead,
    AfterHead,
    InBody,
    AfterBody,
    AfterHtml,
}

/// An open element.
struct Open {
    held: Held,
    /// Whether it is an HTML element, not an SVG or `MathML` one.
    html: bool,
}

/// The pass's state, which every handler shares.
pub(super) struct State {
    /// For each query, whether it reads the first match only.
    first: Vec<bool>,
    /// The attributes a query reads the value of.
    tested: Vec<String>,
    phase: Phase,
    stack: Vec<Open>,
    /// The element whose start tag was read last, when it has no content
    /// and so was not pushed: a void element or a self-closing foreign one.
    childless: Option<(Held, bool)>,
    /// Each query's matches.
    matches: Vec<Vec<Streamed>>,
    /// The matches whose element is open, by query, match and depth.
    open: Vec<(usize, usize, usize)>,
    /// The raw text of the text node being read, and its type.
    text: String,
    text_type: Option<TextType>,
    /// Whether a line feed starting the next text node is dropped, as
    /// after `<pre>`, `<listing>` and `<textarea>`.
    drop_lf: bool,
    /// End tags read, each closing the element on top of the stack.
    end_tags: usize,
    /// What looks like an end tag in text, comments and attribute values.
    accounted: usize,
    doctypes: usize,
    /// Start-tag end offsets for non-data HTML text elements whose last
    /// attribute had no explicit value, verified in `Pass::write` against
    /// `lol_html` 3.0.2's `before_attribute_value_state` `=>` bug (issue 4514).
    pub(super) rawtext_tag_ends: Vec<usize>,
}

impl State {
    pub(super) fn new(queries: &[Query<'_>], tested: Vec<String>) -> Self {
        Self {
            first: queries.iter().map(|query| query.first).collect(),
            tested,
            phase: Phase::BeforeHtml,
            stack: Vec::new(),
            childless: None,
            matches: vec![Vec::new(); queries.len()],
            open: Vec::new(),
            text: String::new(),
            text_type: None,
            drop_lf: false,
            end_tags: 0,
            accounted: 0,
            doctypes: 0,
            rawtext_tag_ends: Vec::new(),
        }
    }

    /// Whether the stack's top is an HTML element whose HTML5 tokenizer state
    /// is RCDATA, RAWTEXT, script data, or PLAINTEXT.
    fn in_non_data_text_element(&self) -> bool {
        self.stack
            .last()
            .is_some_and(|open| open.html && is_non_data_text_element(&open.held.name))
    }

    /// Takes in one text chunk, flushing the prior text node when its type
    /// changes and at the end of each text node so text fragments separated by
    /// an unhandled stray end tag are never stitched together.
    pub(super) fn text(&mut self, chunk: &TextChunk<'_>) -> HandlerResult {
        self.flush_if(chunk.text_type())?;
        self.text.push_str(chunk.as_str());
        self.text_type = Some(chunk.text_type());
        if chunk.last_in_text_node() {
            self.flush()?;
        }
        Ok(())
    }

    /// Takes in a comment's text, accounting for any end-tag-like spans
    /// inside it.
    pub(super) fn comment(&mut self, text: &str) -> HandlerResult {
        if self.in_non_data_text_element() {
            return refused();
        }
        self.flush()?;
        self.accounted += end_tags_in(text);
        self.drop_lf = false;
        Ok(())
    }

    /// Notes a doctype token, refusing documents with more than one.
    pub(super) fn doctype(&mut self) -> HandlerResult {
        self.doctypes += 1;
        if self.doctypes > 1 {
            return refused();
        }
        Ok(())
    }

    /// Ends the text node being read when the chunk next read is of
    /// another type.
    fn flush_if(&mut self, next: TextType) -> HandlerResult {
        if self.text_type.is_some_and(|read| read != next) {
            self.flush()?;
        }
        Ok(())
    }

    /// Ends the text node being read: refused where the tree would move
    /// its text, else appended to every open match.
    fn flush(&mut self) -> HandlerResult {
        let Some(kind) = self.text_type.take() else {
            return Ok(());
        };
        let result = (|| -> HandlerResult {
            let raw = self.text.as_str();
            // In HTML5 Data state, `</<letter>` always enters end-tag
            // tokenization rather than character data, so only non-Data text
            // nodes (RCDATA, RAWTEXT, script data, plaintext, CDATA) can hold
            // raw end-tag-like spans that offset `EndTags`.
            if kind == TextType::Data {
                if end_tags_in(raw) > 0 {
                    return refused();
                }
            } else {
                self.accounted += end_tags_in(raw);
            }
            let blank = raw.trim_start_matches(WHITESPACE).is_empty();
            let top = self.stack.last();
            let placed = match self.phase {
                // Tree construction drops white space before `<head>`.
                Phase::BeforeHtml | Phase::BeforeHead => {
                    if !blank {
                        return refused();
                    }
                    self.drop_lf = false;
                    return Ok(());
                }
                Phase::AfterHead | Phase::AfterBody | Phase::AfterHtml => blank,
                Phase::InHead => blank || top.is_some_and(|open| open.held.name != "head"),
                Phase::InBody => {
                    blank || !top.is_some_and(|open| open.html && is_table_context(&open.held.name))
                }
            };
            if !placed {
                return refused();
            }
            let drop_lf = std::mem::take(&mut self.drop_lf);
            if self.open.is_empty() {
                return Ok(());
            }
            let decoded: Cow<'_, str> = match kind {
                TextType::Data | TextType::RCData => decode_cow(raw, Place::Text),
                _ if raw.contains('\r') => {
                    Cow::Owned(raw.replace("\r\n", "\n").replace('\r', "\n"))
                }
                _ => Cow::Borrowed(raw),
            };
            let slice = if drop_lf {
                decoded.strip_prefix('\n').unwrap_or(&decoded)
            } else {
                &decoded
            };
            for &(query, index, _) in &self.open {
                self.matches[query][index].text.push_str(slice);
            }
            Ok(())
        })();
        self.text.clear();
        result
    }

    /// Reads the start tag of an element named `name`, with `raw`
    /// attributes, which lol-html reads as `read`: an HTML element or not,
    /// self-closing or not, and with content, so pushed on the stack, or
    /// not; answers the depth of the pushed element on the stack.
    fn start(
        &mut self,
        name: String,
        raw: Vec<(String, String)>,
        read: Read,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        if self.in_non_data_text_element() {
            return refused();
        }
        self.flush()?;
        self.drop_lf = false;
        self.childless = None;
        // The element's namespace as the tree reads it: lol-html reads an
        // SVG `<title>` as HTML.
        let html = !matches!(name.as_str(), "svg" | "math")
            && self.stack.last().is_none_or(|open| open.html);
        let pushed = read.content;
        if (html && !read.html) || (!html && pushed == read.self_closing) {
            return refused();
        }
        let attributes: Vec<(String, String)> = if raw.is_empty() {
            Vec::new()
        } else {
            let mut decoded_attrs: Vec<(String, String)> = Vec::with_capacity(raw.len());
            for (attribute, value) in raw {
                self.accounted += end_tags_in(&value);
                if self.tested.iter().any(|tested| tested == &attribute)
                    && (value.contains('&') || value.contains('\r'))
                {
                    return refused();
                }
                if decoded_attrs.iter().all(|(kept, _)| *kept != attribute) {
                    let decoded = match decode_cow(&value, Place::Attribute) {
                        Cow::Borrowed(_) => value,
                        Cow::Owned(decoded) => decoded,
                    };
                    decoded_attrs.push((attribute, decoded));
                }
            }
            decoded_attrs
        };
        match self.phase {
            Phase::BeforeHtml if name == "html" => self.phase = Phase::BeforeHead,
            Phase::BeforeHead if name == "head" => self.phase = Phase::InHead,
            Phase::AfterHead if name == "body" => self.phase = Phase::InBody,
            Phase::InHead
                if self
                    .stack
                    .last()
                    .is_some_and(|open| open.held.name == "head")
                    && is_head_content(&name) => {}
            Phase::InBody => self.in_body(&name, html, &attributes)?,
            _ => return refused(),
        }
        self.drop_lf = html && matches!(name.as_str(), "pre" | "listing" | "textarea");
        if html && let Some(tag_end) = read.rawtext_tag_end {
            self.rawtext_tag_ends.push(tag_end);
        }
        let held = Held { name, attributes };
        if pushed {
            self.stack.push(Open { held, html });
        } else {
            self.childless = Some((held, html));
        }
        Ok(self.stack.len().saturating_sub(1))
    }

    /// Refuses a start tag of `name` in the body that tree construction
    /// would not insert where the stack's top is.
    fn in_body(&self, name: &str, html: bool, attributes: &[(String, String)]) -> HandlerResult {
        let Some(top) = self.stack.last() else {
            return refused();
        };
        if !top.html {
            let font = name == "font"
                && attributes
                    .iter()
                    .any(|(attribute, _)| matches!(attribute.as_str(), "color" | "face" | "size"));
            if is_integration_point(&top.held.name) || is_breakout(name) || font {
                return refused();
            }
            return Ok(());
        }
        let top_name = top.held.name.as_str();
        if html && is_refused(name) {
            return refused();
        }
        if is_table_context(top_name) {
            // SVG or `MathML` in a table is moved before it.
            if !html {
                return refused();
            }
            let allowed = match top_name {
                "table" => matches!(name, "caption" | "colgroup" | "tbody" | "thead" | "tfoot"),
                "tbody" | "thead" | "tfoot" => name == "tr",
                "tr" => matches!(name, "td" | "th"),
                _ => name == "col",
            };
            if !allowed && !matches!(name, "script" | "style") {
                return refused();
            }
            return Ok(());
        }
        if !html {
            return Ok(());
        }
        if is_table_part(name) {
            return refused();
        }
        let open = |named: &str| {
            self.stack
                .iter()
                .any(|open| open.html && open.held.name == named)
        };
        let refuses = match name {
            "a" | "button" | "form" => open(name),
            "li" => self.in_scope(&["li"], &["ol", "ul"]),
            "dd" | "dt" => self.in_scope(&["dd", "dt"], &["dl"]),
            _ if is_heading(name) => is_heading(top_name),
            _ => false,
        };
        if refuses || (is_p_closer(name) && self.in_scope(&["p"], &["button"])) {
            return refused();
        }
        Ok(())
    }

    /// Whether an element named one of `named` is open above the nearest
    /// element of the default scope or one of `bounds`.
    fn in_scope(&self, named: &[&str], bounds: &[&str]) -> bool {
        for open in self.stack.iter().rev() {
            let name = open.held.name.as_str();
            if named.contains(&name) {
                return true;
            }
            if !open.html || is_scope(name) || bounds.contains(&name) {
                return false;
            }
        }
        false
    }

    /// Records a match of `query`: the element whose start tag was read
    /// last.
    pub(super) fn matched(&mut self, query: usize) -> HandlerResult {
        if self.first[query] && !self.matches[query].is_empty() {
            return Ok(());
        }
        let (own, html) = match &self.childless {
            Some((held, html)) => (Some(held.clone()), *html),
            None => (None, self.stack.last().is_some_and(|open| open.html)),
        };
        if !html {
            return refused();
        }
        let pushed = own.is_none();
        let mut held = Vec::with_capacity(self.stack.len() + usize::from(own.is_some()));
        if let Some(own) = own {
            held.push(own);
        }
        held.extend(self.stack.iter().rev().map(|open| open.held.clone()));
        self.matches[query].push(Streamed {
            held,
            text: String::new(),
        });
        if pushed {
            let index = self.matches[query].len() - 1;
            self.open.push((query, index, self.stack.len() - 1));
        }
        Ok(())
    }

    /// Reads the end tag `name` that lol-html ended the open element
    /// `own`, at `depth`, with.
    fn end(&mut self, (own, depth): (&str, usize), name: &str) -> HandlerResult {
        self.flush()?;
        self.drop_lf = false;
        if name == "body" || name == "html" {
            return self.body_ended(own, name);
        }
        let top = depth + 1 == self.stack.len();
        if own != name || !top || !matches!(self.phase, Phase::InHead | Phase::InBody) {
            return refused();
        }
        if own == "head" {
            self.phase = Phase::AfterHead;
        }
        self.pop();
        self.end_tags += 1;
        Ok(())
    }

    /// Reads `</body>` or `</html>`, `name`, which lol-html ended the open
    /// element `own` with. The tree keeps every element open after it, and
    /// reads white space after it as the text of the element on top.
    fn body_ended(&mut self, own: &str, name: &str) -> HandlerResult {
        if self.in_non_data_text_element() {
            return refused();
        }
        let in_body = self
            .stack
            .get(1)
            .is_some_and(|open| open.held.name == "body");
        if !in_body {
            return refused();
        }
        if own != name {
            // An element left open, which lol-html ended with the body.
            return Ok(());
        }
        match (name, self.phase) {
            ("body", Phase::InBody) => self.phase = Phase::AfterBody,
            ("html", Phase::InBody | Phase::AfterBody) => self.phase = Phase::AfterHtml,
            _ => return refused(),
        }
        self.end_tags += 1;
        Ok(())
    }

    /// Pops the stack's top, closing its matches.
    fn pop(&mut self) {
        self.stack.pop();
        let depth = self.stack.len();
        while self.open.last().is_some_and(|&(_, _, at)| at >= depth) {
            self.open.pop();
        }
    }

    /// The matches, once the document was read whole with `written` end
    /// tags in its text: none when the document ended before `<body>` (so
    /// HTML tree construction would imply `<html>`, `<head>` or `<body>`),
    /// or when an end tag closed no element, as an end tag that the tree
    /// reads as a start tag (`</p>`, `</br>`) or that closes another element
    /// can.
    pub(super) fn finished(mut self, written: usize) -> Option<Vec<Vec<Streamed>>> {
        self.flush().ok()?;
        let reached_body = matches!(
            self.phase,
            Phase::InBody | Phase::AfterBody | Phase::AfterHtml
        );
        (reached_body && written == self.end_tags + self.accounted).then_some(self.matches)
    }
}

/// Reads `element`'s start tag, keeping an end tag handler for one with
/// content.
pub(super) fn started(state: &Arc<Mutex<State>>, element: &mut Element<'_, '_>) -> HandlerResult {
    let name = element.tag_name();
    let html = element.namespace_uri() == "http://www.w3.org/1999/xhtml";
    let self_closing = element.is_self_closing();
    let content = element.can_have_content();
    let raw_attributes = element.attributes();
    let rawtext_tag_end = (html
        && !self_closing
        && is_non_data_text_element(&name)
        && raw_attributes.last().is_some_and(has_no_explicit_value))
    .then(|| element.source_location().bytes().end);
    let read = Read {
        html,
        self_closing,
        content,
        rawtext_tag_end,
    };
    let pushed = read.content;
    let attributes = if raw_attributes.is_empty() {
        Vec::new()
    } else {
        raw_attributes
            .iter()
            .map(|attribute| (attribute.name(), attribute.value()))
            .collect()
    };
    if pushed {
        let depth = locked(state)?.start(name.clone(), attributes, read)?;
        let state = Arc::clone(state);
        element.on_end_tag(Box::new(move |end| {
            locked(&state)?.end((&name, depth), &end.name())
        }))?;
    } else {
        locked(state)?.start(name, attributes, read)?;
    }
    Ok(())
}

/// Whether `attribute` was parsed without an explicit attribute value (neither
/// quoted nor unquoted), matching both boolean attributes (`<script async>`)
/// and trailing-equals attributes (`<xmp f=>`) in `lol_html` 3.0.2.
fn has_no_explicit_value(attribute: &lol_html::html_content::Attribute<'_>) -> bool {
    if !attribute.value().is_empty() {
        return false;
    }
    !matches!(
        (
            attribute.name_source_location(),
            attribute.value_source_location(),
        ),
        (Some(name_loc), Some(val_loc)) if val_loc.bytes().start >= name_loc.bytes().end
    )
}

/// How lol-html read a start tag.
#[derive(Clone, Copy)]
struct Read {
    /// Whether it reads an HTML element.
    html: bool,
    self_closing: bool,
    /// Whether the element has content: an end tag ends it.
    content: bool,
    /// End byte offset of a non-data HTML text element start tag whose last
    /// attribute has no explicit value.
    rawtext_tag_end: Option<usize>,
}

/// How many times `text` holds `</` before an ASCII letter: an end tag's
/// start.
pub(super) fn end_tags_in(text: &str) -> usize {
    let mut count = 0;
    let mut rest = text;
    while let Some(at) = rest.find("</") {
        let after = &rest[at + 2..];
        if after
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        {
            count += 1;
            rest = &after[1..];
        } else {
            rest = after;
        }
    }
    count
}

/// The attributes `selector`'s text compares the value of, lower-cased:
/// each attribute selector with a value, and `class` and `id` for a `.` and
/// a `#` anywhere.
pub(super) fn tested(selector: &str) -> Vec<String> {
    let mut tested = Vec::new();
    if selector.contains('.') {
        tested.push("class".to_owned());
    }
    if selector.contains('#') {
        tested.push("id".to_owned());
    }
    for (at, _) in selector.match_indices('[') {
        let inside = &selector[at + 1..];
        let inside = &inside[..inside.find(']').unwrap_or(inside.len())];
        let Some(operator) = inside.find('=') else {
            continue;
        };
        // `ns|name`: the name after its namespace; `|=`'s own `|` is no part
        // of it.
        let named = inside[..operator].trim_end_matches(['~', '|', '^', '$', '*']);
        let name = named.rsplit('|').next().unwrap_or(named).trim();
        tested.push(name.to_ascii_lowercase());
    }
    tested
}
