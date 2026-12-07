// Modified by Goodfetch (2026-12-04): `clean_styles` is iterative and
// `clean_conditionally` computes exact bottom-up subtree summaries in one O(N)
// post-order pass instead of O(D^3) repeated subtree walks.
// Modified by Goodfetch (2026-12-07): store `ShortText` inline with no heap
// `String`, short-circuit when already `TooLong`, and check empty `<p>` nodes
// via `MATCHER_P` + `descendants_it` instead of recompiling a CSS selector per
// paragraph (#4439).
use dom_query::{NodeData, NodeRef, Selection};
use flagset::FlagSet;

#[allow(clippy::wildcard_imports)]
use crate::glob::*;
use crate::grab_flags::GrabFlags;
#[allow(clippy::wildcard_imports)]
use crate::helpers::*;
#[allow(clippy::wildcard_imports)]
use crate::matching::*;
use crate::score::get_class_weight;
use crate::Config;

fn clean(root_sel: &Selection) {
    for node in root_sel.select_matcher(&MATCHER_CLEAN).nodes() {
        // Allow youtube and vimeo videos through as people usually want to see those.

        if !node_name_in(node, &EMBED_ELEMENTS) {
            node.remove_from_parent();
            continue;
        }
        let mut should_remove = !node.attrs().iter().any(|attr| is_video_url(&attr.value));

        // For embed with <object> tag, check inner HTML as well.
        if should_remove && node.has_name("object") && is_video_url(&node.inner_html()) {
            should_remove = false;
        }

        if should_remove {
            node.remove_from_parent();
        }
    }
}

fn clean_styles(root: &NodeRef) {
    let mut stack = vec![*root];
    while let Some(n) = stack.pop() {
        if n.has_name("svg") {
            continue;
        }

        n.remove_attrs(PRESENTATIONAL_ATTRIBUTES);

        if node_name_in(&n, &DEPRECATED_SIZE_ATTRIBUTE_ELEMS) {
            n.remove_attrs(&["width", "height"]);
        }

        for child_node in n.children_it(true) {
            if child_node.is_element() {
                stack.push(child_node);
            }
        }
    }
}

/// Monoid matching `dom_query::NodeRef::normalized_char_count` across
/// concatenated text nodes in document order.
#[derive(Clone, Copy, Default)]
struct NormText {
    len: usize,
    leading_ws: bool,
    trailing_ws: bool,
}

impl NormText {
    fn from_str(text: &str) -> Self {
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return Self::default();
        };
        let leading_ws = first.is_whitespace();
        let mut len = usize::from(!leading_ws);
        let mut prev_ws = leading_ws;
        for c in chars {
            let is_ws = c.is_whitespace();
            if !(prev_ws && is_ws) {
                len += 1;
            }
            prev_ws = is_ws;
        }
        if prev_ws && len > 0 {
            len -= 1;
        }
        Self {
            len,
            leading_ws,
            trailing_ws: prev_ws,
        }
    }

    fn extend(&mut self, other: Self) {
        if other.len == 0 {
            let other_ws = other.leading_ws || other.trailing_ws;
            if self.len == 0 {
                self.leading_ws |= other_ws;
                self.trailing_ws |= other_ws;
            } else {
                self.trailing_ws |= other_ws;
            }
            return;
        }
        if self.len == 0 {
            self.leading_ws |= other.leading_ws;
            self.trailing_ws = other.trailing_ws;
            self.len = other.len;
            return;
        }
        let sep = usize::from(self.trailing_ws || other.leading_ws);
        self.len = self.len.saturating_add(sep).saturating_add(other.len);
        self.trailing_ws = other.trailing_ws;
    }
}

/// Every entry in `AD_WORDS` and `LOADING_WORDS` has at most 13 Unicode scalar
/// values and no whitespace, `'.'`, or `'…'`. Tracking up to 16 non-dot chars
/// inline on the stack preserves `AD_WORDS` / `is_loading_word` semantics in
/// O(1) space and time with zero heap allocations.
const MAX_SHORT_TEXT_CHARS: usize = 16;
const MAX_SHORT_TEXT_BYTES: usize = MAX_SHORT_TEXT_CHARS * 4;

#[derive(Clone, Copy, Default)]
enum ShortText {
    #[default]
    Empty,
    Word {
        buf: [u8; MAX_SHORT_TEXT_BYTES],
        len: u8,
        chars: u8,
        has_trailing_dots: bool,
    },
    TooLong,
}

impl ShortText {
    fn from_str(text: &str) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Self::Empty;
        }
        let mut prefix_bytes = 0usize;
        let mut prefix_chars = 0usize;
        let mut has_trailing_dots = false;
        for c in trimmed.chars() {
            if c.is_whitespace() {
                return Self::TooLong;
            }
            if c == '.' || c == '…' {
                has_trailing_dots = true;
                continue;
            }
            if has_trailing_dots || prefix_chars >= MAX_SHORT_TEXT_CHARS {
                return Self::TooLong;
            }
            prefix_bytes += c.len_utf8();
            prefix_chars += 1;
        }
        let (Ok(len), Ok(chars)) = (u8::try_from(prefix_bytes), u8::try_from(prefix_chars)) else {
            return Self::TooLong;
        };
        let mut buf = [0u8; MAX_SHORT_TEXT_BYTES];
        buf[..prefix_bytes].copy_from_slice(&trimmed.as_bytes()[..prefix_bytes]);
        Self::Word {
            buf,
            len,
            chars,
            has_trailing_dots,
        }
    }

    fn extend(&mut self, other: Self, has_ws_between: bool) {
        match (&mut *self, other) {
            (_, Self::Empty) => {}
            (Self::Empty, rhs) => *self = rhs,
            (Self::TooLong, _) | (_, Self::TooLong) => *self = Self::TooLong,
            (
                Self::Word {
                    buf: lhs_buf,
                    len: lhs_len,
                    chars: lhs_chars,
                    has_trailing_dots: lhs_dots,
                },
                Self::Word {
                    buf: rhs_buf,
                    len: rhs_len,
                    chars: rhs_chars,
                    has_trailing_dots: rhs_dots,
                },
            ) => {
                let lhs_c = usize::from(*lhs_chars);
                let rhs_c = usize::from(rhs_chars);
                let total_c = lhs_c + rhs_c;
                if has_ws_between || (*lhs_dots && rhs_c > 0) || total_c > MAX_SHORT_TEXT_CHARS {
                    *self = Self::TooLong;
                } else {
                    let l = usize::from(*lhs_len);
                    let r = usize::from(rhs_len);
                    let total_b = l + r;
                    let (Ok(new_len), Ok(new_chars)) =
                        (u8::try_from(total_b), u8::try_from(total_c))
                    else {
                        *self = Self::TooLong;
                        return;
                    };
                    lhs_buf[l..total_b].copy_from_slice(&rhs_buf[..r]);
                    *lhs_len = new_len;
                    *lhs_chars = new_chars;
                    *lhs_dots |= rhs_dots;
                }
            }
        }
    }

    fn is_ad_or_loading(&self) -> bool {
        let Self::Word {
            buf,
            len,
            has_trailing_dots,
            ..
        } = *self
        else {
            return false;
        };
        let byte_len = usize::from(len);
        let Ok(prefix) = std::str::from_utf8(&buf[..byte_len]) else {
            return false;
        };
        if prefix.is_ascii() {
            let mut lower_buf = [0u8; MAX_SHORT_TEXT_BYTES];
            for (dst, &src) in lower_buf[..byte_len].iter_mut().zip(&buf[..byte_len]) {
                *dst = src.to_ascii_lowercase();
            }
            let Ok(lower) = std::str::from_utf8(&lower_buf[..byte_len]) else {
                return false;
            };
            (!has_trailing_dots && AD_WORDS.contains(lower)) || is_loading_word(lower)
        } else {
            let lower = prefix.to_lowercase();
            (!has_trailing_dots && AD_WORDS.contains(lower.as_str())) || is_loading_word(&lower)
        }
    }
}

#[derive(Default)]
struct NodeSummary {
    text: NormText,
    short_text: ShortText,
    commas: usize,
    has_data_table: bool,
    embed_count: usize,
    has_video_embed: bool,
    has_inner_video_url: bool,
    img_count: usize,
    p_count: usize,
    li_count: usize,
    input_count: usize,
    ul_ol_chars: usize,
    heading_chars: usize,
    textish_chars: usize,
    link_length: f32,
    direct_element_children: usize,
    has_child_with_multi_elements: bool,
}

impl NodeSummary {
    fn merge_text(&mut self, text: NormText, short_text: ShortText, commas: usize) {
        let has_ws_between = self.text.trailing_ws || text.leading_ws;
        self.short_text.extend(short_text, has_ws_between);
        self.text.extend(text);
        self.commas = self.commas.saturating_add(commas);
    }

    fn merge_kept_element(&mut self, child: &NodeRef, cs: Self, in_object: bool) {
        let has_ws_between = self.text.trailing_ws || cs.text.leading_ws;
        self.short_text.extend(cs.short_text, has_ws_between);
        self.text.extend(cs.text);
        self.commas = self.commas.saturating_add(cs.commas);
        self.has_data_table |= cs.has_data_table;
        self.embed_count += cs.embed_count;
        self.has_video_embed |= cs.has_video_embed;
        if in_object && !self.has_inner_video_url {
            self.has_inner_video_url = cs.has_inner_video_url
                || child.attrs().iter().any(|attr| is_video_url(&attr.value));
        }
        self.img_count += cs.img_count;
        self.p_count += cs.p_count;
        self.li_count += cs.li_count;
        self.input_count += cs.input_count;
        self.ul_ol_chars = self.ul_ol_chars.saturating_add(cs.ul_ol_chars);
        self.heading_chars = self.heading_chars.saturating_add(cs.heading_chars);
        self.textish_chars = self.textish_chars.saturating_add(cs.textish_chars);
        self.link_length += cs.link_length;
        self.direct_element_children += 1;
        self.has_child_with_multi_elements |= cs.direct_element_children > 1;

        let Some(qual_name) = child.qual_name_ref() else {
            return;
        };
        let tag = qual_name.local.as_ref();
        match tag {
            "img" => self.img_count += 1,
            "p" => self.p_count += 1,
            "li" => self.li_count += 1,
            "input" => self.input_count += 1,
            "ul" | "ol" => {
                self.ul_ol_chars = self.ul_ol_chars.saturating_add(cs.text.len);
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.heading_chars = self.heading_chars.saturating_add(cs.text.len);
            }
            "a" => {
                let href = child.attr_or("href", "");
                let coeff = if href.len() > 1 && href.starts_with('#') {
                    0.3
                } else {
                    1.0
                };
                self.link_length += cs.text.len as f32 * coeff;
            }
            "object" | "embed" | "iframe" => {
                let is_video = if self.has_video_embed {
                    true
                } else {
                    child.attrs().iter().any(|attr| is_video_url(&attr.value))
                        || (tag == "object" && cs.has_inner_video_url)
                };
                if is_video {
                    self.has_video_embed = true;
                } else {
                    self.embed_count += 1;
                }
            }
            _ => {}
        }
        if TEXTISH_TAGS.contains(tag) {
            self.textish_chars = self.textish_chars.saturating_add(cs.text.len);
        }
    }
}

fn density_ratio(children_chars: usize, char_count: usize) -> f32 {
    let children_length = children_chars as f32;
    if children_length == 0.0 {
        return 0.0;
    }
    let text_length = char_count as f32;
    if text_length == 0.0 {
        return 0.0;
    }
    children_length / text_length
}

fn link_density_ratio(link_length: f32, char_count: usize) -> f32 {
    if link_length == 0.0 {
        return 0.0;
    }
    let text_length = char_count as f32;
    if text_length == 0.0 {
        return 0.0;
    }
    link_length / text_length
}

fn is_data_table(n: &NodeRef) -> bool {
    n.has_name("table") && n.has_attr("data-readability-table")
}

fn should_clean_conditionally(
    node: &NodeRef,
    summary: &NodeSummary,
    in_data_table: bool,
    in_figure: bool,
    flags: &FlagSet<GrabFlags>,
) -> bool {
    // keep element if it is or contains a data table, or is inside one
    if summary.has_data_table || in_data_table {
        return false;
    }

    // TODO: This is a rare case, probably it should be `pre` instead of `code`.
    if has_ancestor(node, Some(0), |n| n.has_name("code")) {
        return false;
    }

    let weight = get_class_weight(node, flags.contains(GrabFlags::WeightClasses));

    if weight < 0.0 {
        return true;
    }

    if summary.commas < 10 {
        // If there are not very many commas, and the number of
        // non-paragraph elements is more than paragraphs or other
        // ominous signs, remove the element.
        if summary.has_video_embed {
            return false;
        }
        let embed_count = summary.embed_count;

        if summary.short_text.is_ad_or_loading() {
            return true;
        }

        let char_count = summary.text.len;
        let Some(qual_name) = node.qual_name_ref() else {
            return false;
        };
        let tag = qual_name.local.as_ref();
        let mut is_list = matches!(tag, "ul" | "ol");
        if !is_list {
            let list_density = density_ratio(summary.ul_ol_chars, char_count);
            is_list = list_density > 0.9;
        }

        let img = summary.img_count;
        let img_f32 = img as f32;
        let should_remove = || {
            let is_figure_child = in_figure;
            let p = summary.p_count as f32;

            if !is_figure_child && img_f32 > 1.0 && p / img_f32 < 0.5 {
                return true;
            }

            // TODO: this check can probably be removed.
            // If this is a large menu block, article_content will likely not include it,
            // because it contains too little meaningful content.
            // Otherwise, the magic number '100' seems way too high; the flow usually works fine with 10–20.
            let li = summary.li_count as f32 - 100.0;
            if !is_list && li > p {
                return true;
            }

            let input = summary.input_count as f32;
            if input > (p / 3.0).floor() {
                return true;
            }

            let link_density = link_density_ratio(summary.link_length, char_count);

            if !is_list
                && !is_figure_child
                && char_count < 25
                && (img == 0 || img > 2)
                && link_density > 0.0
                && density_ratio(summary.heading_chars, char_count) < 0.9
            {
                return true;
            }
            if !is_list && weight < 25.0 && link_density > 0.2 {
                return true;
            }

            if weight >= 25.0 && link_density > 0.5 {
                return true;
            }

            if (embed_count == 1 && char_count < 75) || embed_count > 1 {
                return true;
            }

            if img == 0 && density_ratio(summary.textish_chars, char_count) == 0.0 {
                return true;
            }
            false
        };
        let have_to_remove = should_remove();

        if is_list && have_to_remove {
            if summary.has_child_with_multi_elements {
                return have_to_remove;
            }
            return img != summary.li_count;
        }

        return have_to_remove;
    }
    false
}

fn clean_conditionally(root: &NodeRef, tags: &[&str], flags: &FlagSet<GrabFlags>) {
    if !flags.contains(GrabFlags::CleanConditionally) {
        return;
    }

    struct Frame<'a> {
        node: NodeRef<'a>,
        next_child: Option<NodeRef<'a>>,
        in_data_table: bool,
        in_figure: bool,
        in_object: bool,
        is_root: bool,
        summary: NodeSummary,
    }

    let root_in_data_table = has_ancestor(root, None, is_data_table);
    let root_in_figure = has_ancestor(root, None, |n| n.has_name("figure"));
    let root_in_object =
        root.has_name("object") || has_ancestor(root, None, |n| n.has_name("object"));
    let mut stack = vec![Frame {
        node: *root,
        next_child: root.first_child(),
        in_data_table: root_in_data_table,
        in_figure: root_in_figure,
        in_object: root_in_object,
        is_root: true,
        summary: NodeSummary::default(),
    }];

    while let Some(top) = stack.last_mut() {
        if let Some(child) = top.next_child.take() {
            top.next_child = child.next_sibling();
            if child.is_text() {
                let check_video = top.in_object && !top.summary.has_inner_video_url;
                let need_short = !matches!(top.summary.short_text, ShortText::TooLong);
                if let Some((norm, short, commas, has_video)) = child.query(|tree_node| {
                    if let NodeData::Text { ref contents } = tree_node.data {
                        (
                            NormText::from_str(contents),
                            if need_short {
                                ShortText::from_str(contents)
                            } else {
                                ShortText::TooLong
                            },
                            contents.matches(',').count(),
                            check_video && is_video_url(contents),
                        )
                    } else {
                        (NormText::default(), ShortText::default(), 0, false)
                    }
                }) {
                    top.summary.merge_text(norm, short, commas);
                    top.summary.has_inner_video_url |= has_video;
                }
            } else if child.is_element() {
                let child_in_data_table = top.in_data_table || is_data_table(&top.node);
                let child_in_figure = top.in_figure || top.node.has_name("figure");
                let child_in_object = top.in_object || child.has_name("object");
                stack.push(Frame {
                    node: child,
                    next_child: child.first_child(),
                    in_data_table: child_in_data_table,
                    in_figure: child_in_figure,
                    in_object: child_in_object,
                    is_root: false,
                    summary: NodeSummary::default(),
                });
            } else if top.in_object && !top.summary.has_inner_video_url {
                if let Some(has_video) = child.query(|tree_node| {
                    if let NodeData::Comment { ref contents } = tree_node.data {
                        is_video_url(contents)
                    } else {
                        false
                    }
                }) {
                    top.summary.has_inner_video_url |= has_video;
                }
            }
            continue;
        }

        let Some(mut frame) = stack.pop() else {
            break;
        };
        if frame.is_root {
            break;
        }

        frame.summary.has_data_table |= is_data_table(&frame.node);
        let is_target_tag = frame
            .node
            .qual_name_ref()
            .is_some_and(|name| tags.contains(&name.local.as_ref()));
        if is_target_tag
            && should_clean_conditionally(
                &frame.node,
                &frame.summary,
                frame.in_data_table,
                frame.in_figure,
                flags,
            )
        {
            frame.node.remove_from_parent();
            continue;
        }

        if let Some(parent) = stack.last_mut() {
            parent
                .summary
                .merge_kept_element(&frame.node, frame.summary, parent.in_object);
        }
    }
}

fn set_data_readability_table(n: &NodeRef, is_data_table: bool) {
    if is_data_table {
        n.set_attr("data-readability-table", "true");
    } else {
        n.remove_attr("data-readability-table");
    }
}

fn get_row_and_col_count(table: &Selection) -> (usize, usize) {
    let mut rows = 0usize;
    let mut cols = 0usize;
    for tr in &table.select("tr") {
        // No need to adjust row count by the `row span` at all
        rows += 1;

        //Now look for column-related info
        let mut columns_in_this_row = 0;

        for cell in &tr.select("td") {
            let colspan = cell.attr_or("colspan", "1");
            columns_in_this_row += colspan.parse::<usize>().unwrap_or(1);
        }
        cols = std::cmp::max(cols, columns_in_this_row);
    }

    (rows, cols)
}

fn mark_data_tables(base_sel: &Selection) {
    for table_node in base_sel.select_matcher(&MATCHER_TABLE).nodes() {
        if MINI_PRESENTATION.match_node(table_node) {
            set_data_readability_table(table_node, false);
            continue;
        }

        // TODO: Pretty rare case (not covered by tests). Probably should be removed.
        if MINI_AINT_DATA_TABLE.match_node(table_node) {
            set_data_readability_table(table_node, false);
            continue;
        }

        if table_node.has_attr("summary") {
            set_data_readability_table(table_node, true);
            continue;
        }

        let sel = Selection::from(*table_node);

        if sel.select_single_matcher(&MATCHER_TABLE_MEMBERS).exists() {
            set_data_readability_table(table_node, true);
            continue;
        }

        // nested tables indicate a layout table
        if sel.select_single_matcher(&MATCHER_TABLE).exists() {
            set_data_readability_table(table_node, false);
            continue;
        }

        let (rows, cols) = get_row_and_col_count(&sel);
        if rows == 1 || cols == 1 {
            set_data_readability_table(table_node, false);
            continue;
        }

        if rows >= 10 || cols > 4 {
            set_data_readability_table(table_node, true);
            continue;
        }
        set_data_readability_table(table_node, (rows * cols) > 10);
    }
}

/// Checks if the image address may be a placeholder that other attributes are
/// allowed to replace. A `lazy` class always means so, as in `Readability.js`;
/// `loading="lazy"` is only a rendering hint, so it counts while the node has
/// no usable address of its own -- otherwise an attribute that merely looks
/// like an image path (Wikipedia's `resource`) overwrites a working `src`.
fn is_lazy_image(node: &NodeRef) -> bool {
    node.is_match(&MATCHER_LAZY_CLASS)
        || (node.is_match(&MATCHER_LAZY_LOADING) && !has_image_address(node))
}

fn fix_lazy_images(sel: &Selection) {
    for node in sel.select("img,picture,figure").nodes() {
        // In some sites (e.g. Kotaku), they put 1px square image as base64 data uri in the src attribute.
        // So, here we check if the data uri is too short, just might as well remove it.
        if let Some(src) = node.attr("src") {
            if let Some((image_type, base64_data)) = split_base64_url(&src) {
                if image_type == "image/svg+xml" {
                    continue;
                }

                // Make sure this element has other attributes which contains image.
                // If it doesn't, then this src is important and shouldn't be removed.
                let mut src_could_be_removed = false;

                for attr in &node.attrs() {
                    if &attr.name.local == "src" {
                        continue;
                    }

                    if IMG_EXT.iter().any(|p| attr.value.contains(p)) {
                        src_could_be_removed = true;
                        break;
                    }
                }
                // Here we assume if image is less than 100 bytes (or 133 after encoded to base64)
                // it will be too small, therefore it might be placeholder image.
                if src_could_be_removed && base64_data.len() < 133 {
                    node.remove_attr("src");
                }
            }
        }

        if (node.has_attr("src") || node.has_attr("srcset")) && !is_lazy_image(node) {
            continue;
        }

        for attr in &node.attrs() {
            if matches!(attr.name.local.as_ref(), "src" | "srcset" | "alt") {
                continue;
            }

            let mut copy_to: Option<&str> = None;
            let val = attr.value.to_ascii_lowercase();
            if is_img_attr_to_srcset(&val) {
                copy_to = Some("srcset");
            } else if is_img_attr_to_src(&val) {
                copy_to = Some("src");
            }

            if let Some(copy_to) = copy_to {
                //if this is an img or picture, set the attribute directly
                let Some(tag_name) = node.node_name() else {
                    continue;
                };
                if matches!(tag_name.as_ref(), "img" | "picture") {
                    node.set_attr(copy_to, &attr.value);
                } else if tag_name.as_ref() == "figure" {
                    let figure_sel = Selection::from(*node);
                    if !figure_sel.select("img, picture").exists() {
                        //if the item is a <figure> that does not contain an image or picture,
                        //create one and place it inside the figure
                        //see the nytimes-3 testcase for an example
                        let img_node = node.tree.new_element("img");
                        img_node.set_attr(copy_to, &attr.value);
                        node.append_child(&img_node.id);
                    }
                }
            }
        }
    }
}

fn clean_headers(sel: &Selection, flags: &FlagSet<GrabFlags>) {
    for h_node in sel.select_matcher(&MATCHER_HEADING).nodes() {
        if get_class_weight(h_node, flags.contains(GrabFlags::WeightClasses)) < 0.0 {
            h_node.remove_from_parent();
        }
    }
}

pub(crate) fn prep_article(article_node: &NodeRef, flags: &FlagSet<GrabFlags>, cfg: &Config) {
    let article_sel = Selection::from(*article_node);
    // *Important*: Currently the order of calling 'cleaning' functions is matters.
    // It shouldn't be but it is.

    // Clean out elements with little content that have "share" in their id/class combinations from final top candidates,
    // which means we don't remove the top candidates even they have "share".
    remove_share_elements(&article_sel, cfg.char_threshold);

    // Check for data tables before we continue, to avoid removing items in
    // those tables, which will often be isolated even though they're
    // visually linked to other content-ful elements (text, images, etc.).
    mark_data_tables(&article_sel);

    fix_lazy_images(&article_sel);

    clean_conditionally(article_node, &["form", "fieldset"], flags);

    // Clean out junk from the article content
    clean(&article_sel);

    clean_headers(&article_sel, flags);

    // Do these last as the previous stuff may have removed junk
    // that will affect these
    clean_conditionally(article_node, &["table", "ul", "div"], flags);

    // replace H1 with H2 as H1 should be only title that is displayed separately
    article_sel.select("h1").rename("h2");
    // remove all presentational attributes
    clean_styles(article_node);

    // Remove extra paragraphs

    // At this point, nasty iframes have been removed; only embedded video
    // ones remain.
    for p_node in article_sel.select_matcher(&MATCHER_P).nodes() {
        let has_content = p_node.descendants_it().any(|desc| {
            desc.is_nonempty_text()
                || desc.qual_name_ref().is_some_and(|name| {
                    matches!(name.local.as_ref(), "img" | "object" | "embed" | "iframe")
                })
        });
        if !has_content {
            p_node.remove_from_parent();
        }
    }

    for br_node in article_node.find_descendants("br") {
        if let Some(next_node) = br_node.next_element_sibling() {
            if next_node.has_name("p") {
                br_node.remove_from_parent();
            }
        }
    }

    fix_single_cell_tables(&article_sel);
}

fn fix_single_cell_tables(sel: &Selection) {
    // Remove single-cell tables
    for table_node in sel.select("table").nodes() {
        let tbody = single_child_element(table_node, "tbody").unwrap_or(*table_node);

        if let Some(row) = single_child_element(&tbody, "tr") {
            if let Some(cell) = single_child_element(&row, "td") {
                let new_name = if cell.children_it(false).all(|c| is_phrasing_content(&c)) {
                    "p"
                } else {
                    "div"
                };
                cell.rename(new_name);
                table_node.replace_with(&cell);
            }
        }
    }
}

fn remove_share_elements(root_sel: &Selection, share_element_threshold: usize) {
    for child in root_sel.select("*[class],*[id]").nodes() {
        let mut has_share_sign: bool;
        {
            let Some(el) = child.element_ref() else {
                continue;
            };
            let attrs = &el.attrs;
            has_share_sign = attrs
                .iter()
                .find(|a| a.name.local.as_ref() == "class")
                .is_some_and(|s| contains_share_elements(&s.value));
            if !has_share_sign {
                has_share_sign = attrs
                    .iter()
                    .find(|a| a.name.local.as_ref() == "id")
                    .is_some_and(|s| contains_share_elements(&s.value));
            }
        }

        if has_share_sign && child.normalized_char_count() < share_element_threshold {
            child.remove_from_parent();
        }
    }
}

#[cfg(test)]
mod tests {

    use dom_query::Document;

    use super::*;

    #[test]
    fn test_fix_lazy_images() {
        struct TestCase<'a> {
            fragment: String,
            expected_attr_name: &'a str,
        }

        // Long enough to survive the base64 length check in `fix_lazy_images`.
        let stub = format!("data:image/gif;base64,{}", "R0lGODlhAQABAAAA".repeat(9));
        let real = "https://example.com/real.jpg";
        let cases = [
            // `loading="lazy"` alone is no sign of a placeholder: wikipedia sets it on
            // images with a working `src`, next to a `resource` attribute pointing at
            // the file description page.
            TestCase {
                fragment: format!(r#"loading="lazy" src="{real}" resource="./File:Real.jpg""#),
                expected_attr_name: "src",
            },
            TestCase {
                fragment: format!(r#"loading="lazy" srcset="{real}" resource="./File:Real.jpg""#),
                expected_attr_name: "srcset",
            },
            // With no usable address of its own the hint still works.
            TestCase {
                fragment: format!(r#"loading="lazy" src="{stub}" data-src="{real}""#),
                expected_attr_name: "src",
            },
            TestCase {
                fragment: format!(r#"loading="lazy" srcset="{stub}" data-srcset="{real}""#),
                expected_attr_name: "src",
            },
            TestCase {
                fragment: format!(r#"loading="lazy" src=" {stub}" data-src="{real}""#),
                expected_attr_name: "src",
            },
            // Whitespace is not an address either.
            TestCase {
                fragment: format!(r#"loading="lazy" src="   " data-src="{real}""#),
                expected_attr_name: "src",
            },
            TestCase {
                fragment: format!(r#"loading="lazy" srcset="   " data-srcset="{real}""#),
                expected_attr_name: "src",
            },
            // A `lazy` class means a placeholder even when `src` looks usable.
            TestCase {
                fragment: format!(
                    r#"class="lazyload" src="https://example.com/ph.png" data-src="{real}""#
                ),
                expected_attr_name: "src",
            },
            // No lazy hint at all: the address stays as it is.
            TestCase {
                fragment: format!(r#"src="{real}" data-src="https://example.com/other.jpg""#),
                expected_attr_name: "src",
            },
        ];

        for case in cases {
            let attrs = case.fragment;
            let contents = format!("<html><body><img {attrs}></body></html>");
            let doc = Document::from(contents.as_str());
            fix_lazy_images(&doc.select("body"));
            assert_eq!(
                doc.select("img")
                    .attr_or(case.expected_attr_name, "")
                    .to_string(),
                real,
                "<img {attrs}>"
            );
        }
    }
}
