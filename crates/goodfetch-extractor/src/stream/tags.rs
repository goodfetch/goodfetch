//! HTML5 tag predicates and tag-syntax helpers used by the streaming pass's
//! element-stack guard.

/// Whether `byte` is HTML ASCII whitespace (`lol_html`'s `whitespace` arm).
pub(super) const fn is_html_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0C' | b'\r')
}

/// Whether `name` is an HTML element whose start tag switches the HTML5
/// tokenizer out of the data state (RCDATA, RAWTEXT, script data, or
/// PLAINTEXT).
///
/// In `lol_html` 3.0.2, `before_attribute_value_state` transitions to
/// `data_state` instead of `next_text_parsing_state` on `>` (for example
/// `<xmp f=>` or `<script defer= >`), leaving the tokenizer in data state
/// inside these elements and diverging from `html5ever` (issue 4514).
pub(super) fn is_non_data_text_element(name: &str) -> bool {
    matches!(
        name,
        "title"
            | "textarea"
            | "style"
            | "script"
            | "iframe"
            | "xmp"
            | "noembed"
            | "noframes"
            | "noscript"
            | "plaintext"
    )
}

/// Returns `true` when the start tag ending at absolute byte offset `tag_end`
/// (immediately past its closing `>`) has `=` as the last non-HTML-whitespace
/// byte before `>`, or fails closed if `tag_end` lies outside `chunk`.
pub(super) fn tag_ended_with_equals(
    chunk: &[u8],
    chunk_offset: usize,
    prev_non_ws: u8,
    tag_end: usize,
) -> bool {
    let Some(gt_offset) = tag_end.checked_sub(1) else {
        return true;
    };
    let Some(rel) = gt_offset.checked_sub(chunk_offset) else {
        return true;
    };
    if rel >= chunk.len() || chunk[rel] != b'>' {
        return true;
    }
    let last = chunk[..rel]
        .iter()
        .rev()
        .copied()
        .find(|&byte| !is_html_whitespace(byte))
        .unwrap_or(prev_non_ws);
    last == b'='
}

/// Whether `name` is an element a `<head>` holds before `<body>`.
pub(super) fn is_head_content(name: &str) -> bool {
    matches!(
        name,
        "base"
            | "basefont"
            | "bgsound"
            | "link"
            | "meta"
            | "title"
            | "style"
            | "script"
            | "noframes"
    )
}

/// Whether `name` is an element whose parse lol-html does not follow, or that
/// the tree moves, merges, ignores or closes on its own.
pub(super) fn is_refused(name: &str) -> bool {
    matches!(
        name,
        "html"
            | "head"
            | "body"
            | "frameset"
            | "frame"
            | "template"
            | "select"
            | "option"
            | "optgroup"
            | "plaintext"
            | "image"
            | "isindex"
            | "noscript"
            | "rb"
            | "rp"
            | "rt"
            | "rtc"
            | "menuitem"
            | "search"
            | "nobr"
    )
}

/// Whether `name` is an element whose content tree construction reads in a
/// table mode.
pub(super) fn is_table_context(name: &str) -> bool {
    matches!(
        name,
        "table" | "tbody" | "thead" | "tfoot" | "tr" | "colgroup"
    )
}

/// Whether `name` is an element of a table's structure.
pub(super) fn is_table_part(name: &str) -> bool {
    matches!(
        name,
        "caption" | "col" | "colgroup" | "tbody" | "thead" | "tfoot" | "tr" | "td" | "th"
    )
}

/// Whether `name` is an element of the default scope.
pub(super) fn is_scope(name: &str) -> bool {
    matches!(
        name,
        "applet" | "caption" | "html" | "table" | "td" | "th" | "marquee" | "object" | "template"
    )
}

pub(super) fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

/// Whether `name` is a start tag that closes a `<p>` in button scope.
pub(super) fn is_p_closer(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "center"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "header"
            | "hgroup"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "section"
            | "summary"
            | "ul"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "pre"
            | "listing"
            | "form"
            | "table"
            | "hr"
            | "xmp"
            | "li"
            | "dd"
            | "dt"
    )
}

/// Whether `name` is an SVG or `MathML` element whose content is read as HTML.
pub(super) fn is_integration_point(name: &str) -> bool {
    matches!(
        name,
        "foreignobject" | "desc" | "title" | "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
    )
}

/// Whether `name` is a start tag that ends SVG or `MathML` content.
pub(super) fn is_breakout(name: &str) -> bool {
    matches!(
        name,
        "b" | "big"
            | "blockquote"
            | "body"
            | "br"
            | "center"
            | "code"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "hr"
            | "i"
            | "img"
            | "li"
            | "listing"
            | "menu"
            | "meta"
            | "nobr"
            | "ol"
            | "p"
            | "pre"
            | "ruby"
            | "s"
            | "small"
            | "span"
            | "strong"
            | "strike"
            | "sub"
            | "sup"
            | "table"
            | "tt"
            | "u"
            | "ul"
            | "var"
    )
}
