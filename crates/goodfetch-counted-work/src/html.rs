//! Depth-bounded HTML parsing (#3614): wraps `html5ever`'s tokenizer and tree
//! builder with Blink/WebKit's `maximumHTMLParserDOMTreeDepth` cap (512), so a
//! deeply nested document parses in bounded linear time and produces a DOM tree
//! whose element nesting depth never exceeds [`MAX_HTML_NESTING_DEPTH`], while
//! normal HTML documents within that depth parse identically to
//! `dom_query::Document::from`.

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet};

#[expect(
    clippy::disallowed_types,
    reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
)]
use dom_query::Document;
use dom_query::NodeId;
use html5ever::buffer_queue::BufferQueue;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{
    ElementFlags, NodeOrText, QuirksMode, Tracer, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{Attribute, LocalName, QualName, TokenizerResult, local_name, ns};

/// Maximum HTML element nesting depth from the document root (`<html>` is 1,
/// `<body>` is 2), matching Blink and WebKit's `maximumHTMLParserDOMTreeDepth`.
pub const MAX_HTML_NESTING_DEPTH: usize = 512;

/// Parses `html` into a [`Document`] with element nesting depth capped at
/// [`MAX_HTML_NESTING_DEPTH`].
#[expect(
    clippy::disallowed_types,
    reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
)]
pub(crate) fn parse_html(html: &str) -> Document {
    let sink = DepthCappedTreeSink::new(Document::default());
    let tree_builder = TreeBuilder::new(
        sink,
        TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
    );
    let token_sink = DepthCappedTokenSink::new(tree_builder);
    let tokenizer = Tokenizer::new(token_sink, TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(html));
    loop {
        if matches!(tokenizer.feed(&input), TokenizerResult::Done) {
            break;
        }
    }
    tokenizer.end();
    tokenizer.sink.finish()
}

/// Returns whether `name` is an HTML void element that `TreeBuilder` never
/// pushes onto its open-elements stack.
fn is_void_html_element(name: &LocalName) -> bool {
    matches!(
        *name,
        local_name!("area")
            | local_name!("base")
            | local_name!("basefont")
            | local_name!("bgsound")
            | local_name!("br")
            | local_name!("col")
            | local_name!("embed")
            | local_name!("frame")
            | local_name!("hr")
            | local_name!("img")
            | local_name!("input")
            | local_name!("keygen")
            | local_name!("link")
            | local_name!("meta")
            | local_name!("param")
            | local_name!("source")
            | local_name!("track")
            | local_name!("wbr")
    )
}

/// Raw-text / script / RCDATA state while skipping tags past the depth cap, so
/// tokenizer state transitions stay synchronized and `<script>` / `<style>`
/// bodies never leak as visible text.
enum RawSkip {
    /// Drop tokens until the matching end tag (`script`, `style`, `iframe`,
    /// `noembed`, `noframes`, `title`).
    DropUntil(LocalName),
    /// Forward character tokens until the matching end tag (`textarea`, `xmp`).
    KeepTextUntil(LocalName),
    /// `<plaintext>` runs to EOF, forwarding character tokens.
    Plaintext,
}

/// `TokenSink` wrapper that bounds `TreeBuilder`'s open-elements stack at
/// [`MAX_HTML_NESTING_DEPTH`], avoiding `html5ever`'s quadratic open-element
/// stack scans on deeply nested HTML.
struct DepthCappedTokenSink {
    tree_builder: TreeBuilder<NodeId, DepthCappedTreeSink>,
    /// Open start tags skipped past the depth cap, in nesting order.
    skipped: RefCell<Vec<LocalName>>,
    /// Per-tag multiplicity in `skipped` so mismatched end tags check
    /// membership in O(1) without scanning `skipped`.
    skipped_counts: RefCell<HashMap<LocalName, usize>>,
    /// Tag names currently open in `tree_builder` when `skipped` was entered,
    /// so an ancestor end tag (e.g. `</div>` closing over an unclosed `<p>` at
    /// depth 512) clears `skipped` and forwards to `tree_builder` while stray
    /// unmatched end tags drop in O(1).
    open_at_cap: RefCell<HashSet<LocalName>>,
    raw_skip: RefCell<Option<RawSkip>>,
}

impl DepthCappedTokenSink {
    fn new(tree_builder: TreeBuilder<NodeId, DepthCappedTreeSink>) -> Self {
        Self {
            tree_builder,
            skipped: RefCell::new(Vec::new()),
            skipped_counts: RefCell::new(HashMap::new()),
            open_at_cap: RefCell::new(HashSet::new()),
            raw_skip: RefCell::new(None),
        }
    }

    fn process_raw_skip(&self, token: Token, line_number: u64) -> TokenSinkResult<NodeId> {
        let mut raw_skip = self.raw_skip.borrow_mut();
        let Some(state) = raw_skip.as_ref() else {
            drop(raw_skip);
            return self.tree_builder.process_token(token, line_number);
        };
        match state {
            RawSkip::Plaintext => match token {
                Token::EOFToken => {
                    *raw_skip = None;
                    drop(raw_skip);
                    self.tree_builder.process_token(token, line_number)
                }
                Token::CharacterTokens(_) | Token::NullCharacterToken => {
                    drop(raw_skip);
                    self.tree_builder.process_token(token, line_number)
                }
                _ => TokenSinkResult::Continue,
            },
            RawSkip::DropUntil(expected) => match token {
                Token::TagToken(Tag {
                    kind: TagKind::EndTag,
                    ref name,
                    ..
                }) if name == expected => {
                    *raw_skip = None;
                    TokenSinkResult::Continue
                }
                Token::EOFToken => {
                    *raw_skip = None;
                    drop(raw_skip);
                    self.tree_builder.process_token(token, line_number)
                }
                _ => TokenSinkResult::Continue,
            },
            RawSkip::KeepTextUntil(expected) => match token {
                Token::TagToken(Tag {
                    kind: TagKind::EndTag,
                    ref name,
                    ..
                }) if name == expected => {
                    *raw_skip = None;
                    TokenSinkResult::Continue
                }
                Token::CharacterTokens(_) | Token::NullCharacterToken => {
                    drop(raw_skip);
                    self.tree_builder.process_token(token, line_number)
                }
                Token::EOFToken => {
                    *raw_skip = None;
                    drop(raw_skip);
                    self.tree_builder.process_token(token, line_number)
                }
                _ => TokenSinkResult::Continue,
            },
        }
    }

    fn skip_start_tag(&self, tag: Tag) -> TokenSinkResult<NodeId> {
        match tag.name {
            local_name!("script") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::DropUntil(tag.name));
                return TokenSinkResult::RawData(RawKind::ScriptData);
            }
            local_name!("style")
            | local_name!("iframe")
            | local_name!("noembed")
            | local_name!("noframes") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::DropUntil(tag.name));
                return TokenSinkResult::RawData(RawKind::Rawtext);
            }
            local_name!("title") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::DropUntil(tag.name));
                return TokenSinkResult::RawData(RawKind::Rcdata);
            }
            local_name!("textarea") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::KeepTextUntil(tag.name));
                return TokenSinkResult::RawData(RawKind::Rcdata);
            }
            local_name!("xmp") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::KeepTextUntil(tag.name));
                return TokenSinkResult::RawData(RawKind::Rawtext);
            }
            local_name!("plaintext") => {
                *self.raw_skip.borrow_mut() = Some(RawSkip::Plaintext);
                return TokenSinkResult::Plaintext;
            }
            _ => {}
        }

        if is_void_html_element(&tag.name)
            || (tag.self_closing
                && self
                    .tree_builder
                    .adjusted_current_node_present_but_not_in_html_namespace())
        {
            return TokenSinkResult::Continue;
        }

        if self.skipped.borrow().is_empty() {
            let open_names = self.tree_builder.sink.sync_open_depth(&self.tree_builder);
            *self.open_at_cap.borrow_mut() = open_names;
        }
        *self
            .skipped_counts
            .borrow_mut()
            .entry(tag.name.clone())
            .or_default() += 1;
        self.skipped.borrow_mut().push(tag.name);
        TokenSinkResult::Continue
    }

    fn clear_skipped(&self) {
        self.skipped.borrow_mut().clear();
        self.skipped_counts.borrow_mut().clear();
        self.open_at_cap.borrow_mut().clear();
    }

    /// Handles an end tag while `skipped` is non-empty:
    /// - If `tag.name` matches a skipped start tag, pops `skipped` through it.
    /// - Else if `tag.name` closes an open ancestor in `tree_builder` (e.g.
    ///   `</div>` over an unclosed `<p>` at depth 512), clears `skipped` and
    ///   forwards the end tag to `tree_builder` so the rest of the document is
    ///   parsed normally.
    /// - Else drops the stray unmatched end tag in O(1).
    fn skip_end_tag(&self, tag: Tag, line_number: u64) -> TokenSinkResult<NodeId> {
        let mut counts = self.skipped_counts.borrow_mut();
        if counts.get(&tag.name).copied().unwrap_or(0) == 0 {
            drop(counts);
            if self.open_at_cap.borrow().contains(&tag.name) {
                self.clear_skipped();
                let result = self
                    .tree_builder
                    .process_token(Token::TagToken(tag), line_number);
                let _ = self.tree_builder.sink.sync_open_depth(&self.tree_builder);
                return result;
            }
            return TokenSinkResult::Continue;
        }
        let mut skipped = self.skipped.borrow_mut();
        while let Some(popped) = skipped.pop() {
            if let Some(count) = counts.get_mut(&popped) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(&popped);
                }
            }
            if popped == tag.name {
                break;
            }
        }
        let now_empty = skipped.is_empty();
        drop(skipped);
        drop(counts);
        if now_empty {
            self.open_at_cap.borrow_mut().clear();
        }
        TokenSinkResult::Continue
    }

    #[expect(
        clippy::disallowed_types,
        reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
    )]
    fn finish(self) -> Document {
        self.tree_builder.sink.finish()
    }
}

impl TokenSink for DepthCappedTokenSink {
    type Handle = NodeId;

    fn process_token(&self, token: Token, line_number: u64) -> TokenSinkResult<NodeId> {
        if self.raw_skip.borrow().is_some() {
            return self.process_raw_skip(token, line_number);
        }

        if !self.skipped.borrow().is_empty() {
            return match token {
                Token::TagToken(tag) if tag.kind == TagKind::StartTag => self.skip_start_tag(tag),
                Token::TagToken(tag) => self.skip_end_tag(tag, line_number),
                Token::CharacterTokens(_) | Token::NullCharacterToken => {
                    self.tree_builder.process_token(token, line_number)
                }
                Token::EOFToken => {
                    self.clear_skipped();
                    self.tree_builder.process_token(token, line_number)
                }
                Token::CommentToken(_) | Token::DoctypeToken(_) | Token::ParseError(_) => {
                    TokenSinkResult::Continue
                }
            };
        }

        let at_cap = self.tree_builder.sink.is_at_depth_cap();
        match token {
            Token::TagToken(tag) if at_cap && tag.kind == TagKind::StartTag => {
                self.skip_start_tag(tag)
            }
            Token::TagToken(tag) if at_cap && tag.kind == TagKind::EndTag => {
                let result = self
                    .tree_builder
                    .process_token(Token::TagToken(tag), line_number);
                let _ = self.tree_builder.sink.sync_open_depth(&self.tree_builder);
                result
            }
            Token::TagToken(tag) if tag.kind == TagKind::StartTag && tag.self_closing => {
                let in_foreign = self
                    .tree_builder
                    .adjusted_current_node_present_but_not_in_html_namespace();
                self.tree_builder.sink.preserving_depth_if(in_foreign, || {
                    self.tree_builder
                        .process_token(Token::TagToken(tag), line_number)
                })
            }
            other => self.tree_builder.process_token(other, line_number),
        }
    }

    fn end(&self) {
        self.tree_builder.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.tree_builder
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

/// Traces the `open_elems` prefix of `TreeBuilder::trace_handles` (`doc_handle`,
/// then `open_elems`, before `active_formatting` / `head_elem` / `form_elem`)
/// across both direct parent-child links, `<template>` contents, and
/// foster-parented table siblings (issue 3614).
struct OpenDepthTracer<'a> {
    sink: &'a DepthCappedTreeSink,
    seen: RefCell<HashSet<NodeId>>,
    open_names: RefCell<HashSet<LocalName>>,
    open_len: Cell<usize>,
    max_dom_depth: Cell<usize>,
    stopped: Cell<bool>,
}

impl<'a> OpenDepthTracer<'a> {
    fn new(sink: &'a DepthCappedTreeSink) -> Self {
        Self {
            sink,
            seen: RefCell::new(HashSet::new()),
            open_names: RefCell::new(HashSet::new()),
            open_len: Cell::new(0),
            max_dom_depth: Cell::new(0),
            stopped: Cell::new(false),
        }
    }

    fn finish(self) -> (usize, HashSet<LocalName>) {
        let effective = self.open_len.get().max(self.max_dom_depth.get());
        (effective, self.open_names.into_inner())
    }
}

impl Tracer for OpenDepthTracer<'_> {
    type Handle = NodeId;

    fn trace_handle(&self, node: &NodeId) {
        if self.stopped.get() {
            return;
        }
        let mut seen = self.seen.borrow_mut();
        if seen.is_empty() {
            // First handle from `TreeBuilder::trace_handles` is `doc_handle`.
            seen.insert(*node);
            return;
        }
        // `open_elems` contains distinct, currently-open nodes; hitting a
        // duplicate, a popped node, or `<head>` past `<html>` marks the start
        // of `active_formatting` / `head_elem` / `form_elem`.
        if seen.contains(node)
            || self.sink.was_popped(*node)
            || (self.open_len.get() >= 2 && self.sink.is_html_head(*node))
        {
            self.stopped.set(true);
            return;
        }
        let linked = self
            .sink
            .parent_of(*node)
            .is_some_and(|p| seen.contains(&p));
        if linked {
            seen.insert(*node);
            if let Some(contents) = self.sink.template_contents_of(*node) {
                seen.insert(contents);
            }
            drop(seen);
            if let Some(local) = self.sink.local_name_of(*node) {
                self.open_names.borrow_mut().insert(local);
            }
            self.open_len.set(self.open_len.get() + 1);
            let dom_depth = self.sink.depth_of(*node);
            self.max_dom_depth
                .set(self.max_dom_depth.get().max(dom_depth));
        } else {
            self.stopped.set(true);
        }
    }
}

/// `TreeSink` wrapper around [`Document`] that tracks every node's element
/// depth and guarantees no element is attached deeper than
/// [`MAX_HTML_NESTING_DEPTH`].
#[expect(
    clippy::disallowed_types,
    reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
)]
struct DepthCappedTreeSink {
    inner: Document,
    depths: RefCell<HashMap<NodeId, usize>>,
    popped: RefCell<HashSet<NodeId>>,
    current_depth: Cell<usize>,
}

impl DepthCappedTreeSink {
    #[expect(
        clippy::disallowed_types,
        reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
    )]
    fn new(inner: Document) -> Self {
        let root_id = inner.get_document();
        let mut depths = HashMap::new();
        depths.insert(root_id, 0);
        Self {
            inner,
            depths: RefCell::new(depths),
            popped: RefCell::new(HashSet::new()),
            current_depth: Cell::new(0),
        }
    }

    fn is_at_depth_cap(&self) -> bool {
        self.current_depth.get() >= MAX_HTML_NESTING_DEPTH
    }

    /// Recomputes `current_depth` from `TreeBuilder`'s live open-elements stack
    /// (both stack length and DOM depth) and returns the set of open tag names
    /// (`html5ever`'s `pop_until_named` / `truncate` pops without calling
    /// `TreeSink::pop`).
    fn sync_open_depth(&self, tree_builder: &TreeBuilder<NodeId, Self>) -> HashSet<LocalName> {
        let tracer = OpenDepthTracer::new(self);
        tree_builder.trace_handles(&tracer);
        let (effective_depth, open_names) = tracer.finish();
        self.current_depth.set(effective_depth);
        open_names
    }

    fn preserving_depth_if<R>(&self, preserve: bool, run: impl FnOnce() -> R) -> R {
        let depth_before = self.current_depth.get();
        let result = run();
        if preserve {
            self.current_depth.set(depth_before);
        }
        result
    }

    fn was_popped(&self, id: NodeId) -> bool {
        self.popped.borrow().contains(&id)
    }

    fn is_html_head(&self, id: NodeId) -> bool {
        self.inner
            .tree
            .get_name(&id)
            .is_some_and(|qual| qual.ns == ns!(html) && qual.local == local_name!("head"))
    }

    fn local_name_of(&self, id: NodeId) -> Option<LocalName> {
        self.inner.tree.get_name(&id).map(|qual| qual.local.clone())
    }

    fn depth_of(&self, id: NodeId) -> usize {
        self.depths.borrow().get(&id).copied().unwrap_or(0)
    }

    fn parent_of(&self, id: NodeId) -> Option<NodeId> {
        self.inner
            .tree
            .get(&id)
            .and_then(|n| n.parent())
            .map(|p| p.id)
    }

    fn template_contents_of(&self, id: NodeId) -> Option<NodeId> {
        self.inner.tree.query_node_or(&id, None, |node| {
            node.as_element().and_then(|elem| elem.template_contents)
        })
    }

    fn is_void_element_node(&self, id: NodeId) -> bool {
        self.inner
            .tree
            .get_name(&id)
            .is_some_and(|qual| qual.ns == ns!(html) && is_void_html_element(&qual.local))
    }

    /// Returns `parent` if its depth is strictly below
    /// [`MAX_HTML_NESTING_DEPTH`], or the nearest ancestor whose depth is
    /// strictly below [`MAX_HTML_NESTING_DEPTH`].
    fn capped_parent(&self, parent: NodeId) -> NodeId {
        let mut cur = parent;
        while self.depth_of(cur) >= MAX_HTML_NESTING_DEPTH {
            let Some(up) = self.parent_of(cur) else {
                break;
            };
            cur = up;
        }
        cur
    }

    fn record_element_depth(&self, child_id: NodeId, depth: usize) {
        let mut depths = self.depths.borrow_mut();
        depths.insert(child_id, depth);
        if let Some(contents) = self.template_contents_of(child_id) {
            depths.insert(contents, depth);
        }
    }

    /// Refreshes recorded depths for descendants under `root` after
    /// `reparent_children`, flattening any subtree pushed past
    /// [`MAX_HTML_NESTING_DEPTH`].
    fn normalize_reparented_subtree(&self, root: NodeId) {
        let root_depth = self.depth_of(root);
        let cap_target = self.capped_parent(root);
        let mut stack = Vec::new();
        if let Some(node) = self.inner.tree.get(&root) {
            for child in node.children_it(false) {
                stack.push((child.id, root_depth));
            }
        }
        while let Some((node_id, parent_depth)) = stack.pop() {
            let is_elem = self.inner.tree.get_name(&node_id).is_some();
            if is_elem && parent_depth >= MAX_HTML_NESTING_DEPTH {
                self.inner.remove_from_parent(&node_id);
                self.inner
                    .append(&cap_target, NodeOrText::AppendNode(node_id));
                let capped_depth = self.depth_of(cap_target) + 1;
                self.record_element_depth(node_id, capped_depth);
                if let Some(node) = self.inner.tree.get(&node_id) {
                    for child in node.children_it(false) {
                        stack.push((child.id, capped_depth));
                    }
                }
            } else {
                let next_depth = if is_elem {
                    let depth = parent_depth + 1;
                    self.record_element_depth(node_id, depth);
                    depth
                } else {
                    parent_depth
                };
                if let Some(node) = self.inner.tree.get(&node_id) {
                    for child in node.children_it(false) {
                        stack.push((child.id, next_depth));
                    }
                }
            }
        }
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
)]
impl TreeSink for DepthCappedTreeSink {
    type Handle = NodeId;
    type Output = Document;
    type ElemName<'a> = Ref<'a, QualName>;

    #[expect(
        clippy::disallowed_types,
        reason = "the one counted HTML parser builds dom_query::Document (ADR 0140)"
    )]
    fn finish(self) -> Document {
        self.inner.finish()
    }

    fn parse_error(&self, msg: Cow<'static, str>) {
        self.inner.parse_error(msg);
    }

    fn get_document(&self) -> NodeId {
        self.inner.get_document()
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Self::ElemName<'a> {
        self.inner.elem_name(target)
    }

    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> NodeId {
        self.inner.create_element(name, attrs, flags)
    }

    fn create_comment(&self, text: StrTendril) -> NodeId {
        self.inner.create_comment(text)
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> NodeId {
        self.inner.create_pi(target, data)
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        match child {
            NodeOrText::AppendNode(child_id) => {
                let is_elem = self.inner.tree.get_name(&child_id).is_some();
                if is_elem {
                    let target = self.capped_parent(*parent);
                    let target_depth = self.depth_of(target);
                    let child_depth = target_depth + 1;
                    self.record_element_depth(child_id, child_depth);
                    if self.is_void_element_node(child_id) {
                        self.current_depth.set(target_depth);
                    } else {
                        self.current_depth.set(child_depth);
                    }
                    self.inner.append(&target, NodeOrText::AppendNode(child_id));
                } else {
                    self.inner.append(parent, NodeOrText::AppendNode(child_id));
                }
            }
            NodeOrText::AppendText(text) => {
                self.inner.append(parent, NodeOrText::AppendText(text));
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        prev_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        if self.parent_of(*element).is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        self.inner
            .append_doctype_to_document(name, public_id, system_id);
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        self.inner.get_template_contents(target)
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        self.inner.same_node(x, y)
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.inner.set_quirks_mode(mode);
    }

    fn append_before_sibling(&self, sibling: &NodeId, child: NodeOrText<NodeId>) {
        if let NodeOrText::AppendNode(child_id) = child
            && self.inner.tree.get_name(&child_id).is_some()
        {
            let depth = self.depth_of(*sibling);
            self.record_element_depth(child_id, depth);
            self.inner
                .append_before_sibling(sibling, NodeOrText::AppendNode(child_id));
            self.normalize_reparented_subtree(child_id);
            return;
        }
        self.inner.append_before_sibling(sibling, child);
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        self.inner.add_attrs_if_missing(target, attrs);
    }

    fn remove_from_parent(&self, target: &NodeId) {
        self.inner.remove_from_parent(target);
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        let target = self.capped_parent(*new_parent);
        self.inner.reparent_children(node, &target);
        self.normalize_reparented_subtree(target);
    }

    fn pop(&self, elem: &NodeId) {
        self.popped.borrow_mut().insert(*elem);
        self.current_depth
            .set(self.depth_of(*elem).saturating_sub(1));
        self.inner.pop(elem);
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &NodeId) -> bool {
        self.inner
            .is_mathml_annotation_xml_integration_point(handle)
    }
}
