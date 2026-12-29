//! Compile-time JavaScript compactor for the guard's static script bundle.
//!
//! Strips comments and redundant whitespace outside string, template, and
//! regex literals while preserving ASI-sensitive newlines and tracking
//! delimiter context so statement-header `)`, block `}`, and template
//! `${...}` interpolations classify `/` accurately.

/// Maximum delimiter nesting depth tracked during compile-time compaction.
const MAX_DEPTH: usize = 64;

const fn is_ascii_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r')
}

const fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

const fn is_compact_punct(byte: u8) -> bool {
    matches!(
        byte,
        b';' | b'{'
            | b'}'
            | b','
            | b'('
            | b')'
            | b'['
            | b']'
            | b':'
            | b'?'
            | b'='
            | b'&'
            | b'|'
            | b'<'
            | b'>'
            | b'!'
            | b'*'
            | b'%'
            | b'^'
            | b'~'
            | b'"'
            | b'\''
    )
}

/// Returns `true` when omitting a space between `prev` and `next` could merge
/// adjacent tokens or alter JavaScript lexing.
const fn needs_space(prev: u8, next: u8) -> bool {
    if !is_compact_punct(prev) && !is_compact_punct(next) {
        return true;
    }
    if matches!(prev, b'+' | b'-' | b'/') || matches!(next, b'+' | b'-' | b'/') {
        return true;
    }
    if prev == b'*' && next == b'*' {
        return true;
    }
    if prev == b'=' && matches!(next, b'=' | b'>') {
        return true;
    }
    if matches!(prev, b'!' | b'&' | b'|' | b'^' | b'*' | b'%') && next == b'=' {
        return true;
    }
    if prev == b'<' && matches!(next, b'<' | b'=' | b'!') {
        return true;
    }
    if prev == b'>' && matches!(next, b'>' | b'=') {
        return true;
    }
    if (prev == b'&' && next == b'&') || (prev == b'|' && next == b'|') {
        return true;
    }
    prev == b'?' && matches!(next, b'?' | b'.')
}

const fn slice_eq(bytes: &[u8], start: usize, end: usize, literal: &[u8]) -> bool {
    if end - start != literal.len() {
        return false;
    }
    let mut i = 0;
    while i < literal.len() {
        if bytes[start + i] != literal[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Keywords whose following parenthesized header (`(...)`) introduces a
/// statement where a leading `/` starts a regular expression literal (excluding
/// `for`, which uses [`NextParen::ForHeader`] so contextual `of` is classified
/// only inside `for (...)` headers).
const fn is_header_paren_keyword(bytes: &[u8], start: usize, end: usize) -> bool {
    slice_eq(bytes, start, end, b"if")
        || slice_eq(bytes, start, end, b"while")
        || slice_eq(bytes, start, end, b"with")
}

/// Keywords after which a `/` starts a regular expression literal rather than
/// division.
const fn is_regex_prefix_keyword(bytes: &[u8], start: usize, end: usize) -> bool {
    slice_eq(bytes, start, end, b"return")
        || slice_eq(bytes, start, end, b"case")
        || slice_eq(bytes, start, end, b"throw")
        || slice_eq(bytes, start, end, b"typeof")
        || slice_eq(bytes, start, end, b"void")
        || slice_eq(bytes, start, end, b"delete")
        || slice_eq(bytes, start, end, b"in")
        || slice_eq(bytes, start, end, b"instanceof")
        || slice_eq(bytes, start, end, b"new")
        || slice_eq(bytes, start, end, b"else")
        || slice_eq(bytes, start, end, b"do")
        || slice_eq(bytes, start, end, b"yield")
        || slice_eq(bytes, start, end, b"await")
}

/// Regex-prefix keywords whose following `{` opens a block statement rather
/// than an object literal.
const fn is_block_prefix_keyword(bytes: &[u8], start: usize, end: usize) -> bool {
    slice_eq(bytes, start, end, b"else")
        || slice_eq(bytes, start, end, b"do")
        || slice_eq(bytes, start, end, b"case")
}

/// Whether the next `/` outside strings, templates, and comments starts a
/// regular expression literal or is a division operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlashRole {
    Regex,
    Division,
}

/// Role of an immediately following `(`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NextParen {
    Expr,
    Header,
    ForHeader,
    FuncExpr,
}

/// Role of an immediately following `{`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NextBrace {
    Block,
    Arrow,
    Expr,
}

/// Enclosing delimiter kind tracked on the compactor's nesting stack.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Delim {
    HeaderParen,
    ForHeaderParen,
    FuncExprParen,
    ExprParen,
    BlockBrace,
    ArrowBrace,
    ExprBrace,
    TemplateBrace,
    Bracket,
}

/// Buffered separator observed between tokens (newline dominates space).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingSep {
    None,
    Space,
    Newline,
}

/// Single-pass JavaScript compactor shared by compile-time length calculation
/// (`out: None`) and static buffer emission (`out: Some(buf)`).
struct JsCompactor<'a> {
    out: Option<&'a mut [u8]>,
    len: usize,
    prev: u8,
    prev2: u8,
    pending_sep: PendingSep,
    after_block_brace: bool,
    slash: SlashRole,
    after_dot: bool,
    next_paren: NextParen,
    next_brace: NextBrace,
    stack: [Delim; MAX_DEPTH],
    depth: usize,
    /// Open conditional `?` count at each delimiter nesting depth.
    ternary: [u16; MAX_DEPTH + 1],
    /// Open `class` expression headers (name and optional `extends` heritage)
    /// awaiting their `{` body at each delimiter nesting depth.
    class_expr_head: [u16; MAX_DEPTH + 1],
}

impl<'a> JsCompactor<'a> {
    const fn new(out: Option<&'a mut [u8]>) -> Self {
        Self {
            out,
            len: 0,
            prev: 0,
            prev2: 0,
            pending_sep: PendingSep::None,
            after_block_brace: false,
            slash: SlashRole::Regex,
            after_dot: false,
            next_paren: NextParen::Expr,
            next_brace: NextBrace::Block,
            stack: [Delim::BlockBrace; MAX_DEPTH],
            depth: 0,
            ternary: [0; MAX_DEPTH + 1],
            class_expr_head: [0; MAX_DEPTH + 1],
        }
    }

    const fn push(&mut self, byte: u8) {
        if let Some(ref mut buf) = self.out {
            buf[self.len] = byte;
        }
        self.len += 1;
        self.prev2 = self.prev;
        self.prev = byte;
        self.after_block_brace = false;
    }

    const fn push_delim(&mut self, delim: Delim) {
        assert!(
            self.depth < MAX_DEPTH,
            "invariant: JS nesting depth exceeds compactor stack limit"
        );
        self.stack[self.depth] = delim;
        self.depth += 1;
        self.ternary[self.depth] = 0;
        self.class_expr_head[self.depth] = 0;
    }

    const fn pop_delim(&mut self) -> Option<Delim> {
        if self.depth == 0 {
            None
        } else {
            self.ternary[self.depth] = 0;
            self.class_expr_head[self.depth] = 0;
            self.depth -= 1;
            Some(self.stack[self.depth])
        }
    }

    const fn top_delim(&self) -> Option<Delim> {
        if self.depth == 0 {
            None
        } else {
            Some(self.stack[self.depth - 1])
        }
    }

    const fn flush_sep(&mut self, next: u8) {
        if self.len > 0 {
            match self.pending_sep {
                PendingSep::Newline => {
                    let no_asi_after = self.after_block_brace
                        || matches!(
                            self.prev,
                            b';' | b'{' | b',' | b'(' | b'[' | b':' | b'?' | b'='
                        )
                        || (self.prev2 == b'&' && self.prev == b'&')
                        || (self.prev2 == b'|' && self.prev == b'|')
                        || (self.prev2 == b'?' && self.prev == b'?')
                        || (self.prev2 == b'=' && self.prev == b'>');
                    let no_asi_before = matches!(
                        next,
                        b'}' | b')' | b']' | b'.' | b',' | b'?' | b':' | b';' | b'&' | b'|'
                    );
                    let in_expr_delim = matches!(
                        self.top_delim(),
                        Some(
                            Delim::ExprParen
                                | Delim::HeaderParen
                                | Delim::ForHeaderParen
                                | Delim::FuncExprParen
                                | Delim::Bracket
                        )
                    );
                    if no_asi_after || no_asi_before || in_expr_delim {
                        if needs_space(self.prev, next) {
                            self.push(b' ');
                        }
                    } else {
                        self.push(b'\n');
                    }
                }
                PendingSep::Space if needs_space(self.prev, next) => {
                    self.push(b' ');
                }
                PendingSep::None | PendingSep::Space => {}
            }
        }
        self.pending_sep = PendingSep::None;
        self.after_block_brace = false;
    }

    const fn skip_block_comment(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        cursor += 2;
        let mut saw_nl = false;
        while cursor + 1 < bytes.len() && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/') {
            if bytes[cursor] == b'\n' {
                saw_nl = true;
            }
            cursor += 1;
        }
        if cursor + 1 < bytes.len() {
            cursor += 2;
        } else {
            cursor = bytes.len();
        }
        if saw_nl {
            self.pending_sep = PendingSep::Newline;
        } else if matches!(self.pending_sep, PendingSep::None) {
            self.pending_sep = PendingSep::Space;
        }
        cursor
    }

    const fn copy_quoted(&mut self, bytes: &[u8], mut cursor: usize, quote: u8) -> usize {
        self.push(quote);
        cursor += 1;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            self.push(byte);
            cursor += 1;
            if byte == b'\\' && cursor < bytes.len() {
                self.push(bytes[cursor]);
                cursor += 1;
            } else if byte == quote {
                break;
            }
        }
        self.slash = SlashRole::Division;
        self.after_dot = false;
        self.next_paren = NextParen::Expr;
        self.next_brace = NextBrace::Block;
        cursor
    }

    const fn copy_template_chunk(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            self.push(byte);
            cursor += 1;
            if byte == b'\\' && cursor < bytes.len() {
                self.push(bytes[cursor]);
                cursor += 1;
            } else if byte == b'$' && cursor < bytes.len() && bytes[cursor] == b'{' {
                self.push(b'{');
                cursor += 1;
                self.push_delim(Delim::TemplateBrace);
                self.slash = SlashRole::Regex;
                self.after_dot = false;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Expr;
                return cursor;
            } else if byte == b'`' {
                self.slash = SlashRole::Division;
                self.after_dot = false;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Block;
                return cursor;
            }
        }
        cursor
    }

    const fn copy_regex(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        self.push(b'/');
        cursor += 1;
        let mut in_class = false;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            self.push(byte);
            cursor += 1;
            if byte == b'\\' && cursor < bytes.len() {
                self.push(bytes[cursor]);
                cursor += 1;
            } else if byte == b'[' {
                in_class = true;
            } else if byte == b']' {
                in_class = false;
            } else if byte == b'/' && !in_class {
                break;
            }
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
            self.push(bytes[cursor]);
            cursor += 1;
        }
        self.slash = SlashRole::Division;
        self.after_dot = false;
        self.next_paren = NextParen::Expr;
        self.next_brace = NextBrace::Block;
        cursor
    }

    const fn write_ident(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        self.flush_sep(bytes[cursor]);
        let start = cursor;
        while cursor < bytes.len() && is_ident_byte(bytes[cursor]) {
            self.push(bytes[cursor]);
            cursor += 1;
        }
        let after_dot = self.after_dot;
        let prev_paren = self.next_paren;
        let prev_brace = self.next_brace;
        self.after_dot = false;
        self.next_paren = NextParen::Expr;
        self.next_brace = NextBrace::Block;
        self.slash = SlashRole::Division;
        if after_dot {
            return cursor;
        }
        if slice_eq(bytes, start, cursor, b"for") {
            self.next_paren = NextParen::ForHeader;
        } else if is_header_paren_keyword(bytes, start, cursor) {
            self.next_paren = NextParen::Header;
        } else if matches!(prev_paren, NextParen::ForHeader)
            && slice_eq(bytes, start, cursor, b"await")
        {
            self.slash = SlashRole::Regex;
            self.next_paren = NextParen::ForHeader;
            self.next_brace = NextBrace::Expr;
        } else if slice_eq(bytes, start, cursor, b"function") {
            if matches!(prev_brace, NextBrace::Expr) {
                self.next_paren = NextParen::FuncExpr;
            }
        } else if matches!(prev_paren, NextParen::FuncExpr) {
            self.next_paren = NextParen::FuncExpr;
        } else if slice_eq(bytes, start, cursor, b"async") && matches!(prev_brace, NextBrace::Expr)
        {
            self.next_brace = NextBrace::Expr;
        } else if slice_eq(bytes, start, cursor, b"class") && matches!(prev_brace, NextBrace::Expr)
        {
            self.class_expr_head[self.depth] = self.class_expr_head[self.depth].saturating_add(1);
            self.next_brace = NextBrace::Expr;
        } else if slice_eq(bytes, start, cursor, b"extends") {
            self.next_brace = NextBrace::Expr;
        } else if is_regex_prefix_keyword(bytes, start, cursor)
            || (slice_eq(bytes, start, cursor, b"of")
                && matches!(self.top_delim(), Some(Delim::ForHeaderParen)))
        {
            self.slash = SlashRole::Regex;
            if !is_block_prefix_keyword(bytes, start, cursor) {
                self.next_brace = NextBrace::Expr;
            }
        }
        cursor
    }

    const fn open_brace(&mut self, prev_brace: NextBrace) {
        let is_class_expr = self.class_expr_head[self.depth] > 0;
        if is_class_expr {
            self.class_expr_head[self.depth] -= 1;
        }
        let delim = if is_class_expr {
            Delim::ExprBrace
        } else {
            match prev_brace {
                NextBrace::Expr => Delim::ExprBrace,
                NextBrace::Arrow => Delim::ArrowBrace,
                NextBrace::Block => Delim::BlockBrace,
            }
        };
        self.push_delim(delim);
        self.slash = SlashRole::Regex;
        self.next_brace = NextBrace::Block;
    }

    const fn close_brace(&mut self, bytes: &[u8], cursor: usize) -> usize {
        match self.pop_delim() {
            Some(Delim::TemplateBrace) => self.copy_template_chunk(bytes, cursor),
            Some(Delim::ExprBrace) => {
                self.slash = SlashRole::Division;
                self.next_brace = NextBrace::Block;
                cursor
            }
            Some(Delim::ArrowBrace) => {
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Block;
                cursor
            }
            _ => {
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Block;
                self.after_block_brace = true;
                cursor
            }
        }
    }

    const fn write_colon(&mut self) {
        self.slash = SlashRole::Regex;
        if self.ternary[self.depth] > 0 {
            self.ternary[self.depth] -= 1;
            self.next_brace = NextBrace::Expr;
        } else {
            self.next_brace = match self.top_delim() {
                Some(
                    Delim::ExprBrace | Delim::ExprParen | Delim::Bracket | Delim::TemplateBrace,
                ) => NextBrace::Expr,
                _ => NextBrace::Block,
            };
        }
    }

    const fn write_punct(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        let byte = bytes[cursor];
        self.flush_sep(byte);
        self.push(byte);
        cursor += 1;
        let prev_paren = self.next_paren;
        let prev_brace = self.next_brace;
        self.after_dot = false;
        self.next_paren = NextParen::Expr;
        match byte {
            b'(' => {
                let delim = match prev_paren {
                    NextParen::Header => Delim::HeaderParen,
                    NextParen::ForHeader => Delim::ForHeaderParen,
                    NextParen::FuncExpr => Delim::FuncExprParen,
                    NextParen::Expr => Delim::ExprParen,
                };
                self.push_delim(delim);
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Expr;
            }
            b')' => match self.pop_delim() {
                Some(Delim::HeaderParen | Delim::ForHeaderParen) => {
                    self.slash = SlashRole::Regex;
                    self.next_brace = NextBrace::Block;
                }
                Some(Delim::FuncExprParen) => {
                    self.slash = SlashRole::Division;
                    self.next_brace = NextBrace::Expr;
                }
                _ => {
                    self.slash = SlashRole::Division;
                    self.next_brace = NextBrace::Block;
                }
            },
            b'{' => self.open_brace(prev_brace),
            b'}' => return self.close_brace(bytes, cursor),
            b'[' => {
                self.push_delim(Delim::Bracket);
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Expr;
            }
            b']' => {
                let _ = self.pop_delim();
                self.slash = SlashRole::Division;
                self.next_brace = NextBrace::Block;
            }
            b'.' => {
                self.slash = SlashRole::Division;
                self.after_dot = true;
                self.next_brace = NextBrace::Block;
            }
            b';' => {
                self.ternary[self.depth] = 0;
                self.class_expr_head[self.depth] = 0;
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Block;
            }
            b'?' => {
                self.ternary[self.depth] = self.ternary[self.depth].saturating_add(1);
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Expr;
            }
            b':' => self.write_colon(),
            b'*' if matches!(prev_paren, NextParen::FuncExpr) => {
                self.slash = SlashRole::Regex;
                self.next_paren = NextParen::FuncExpr;
                self.next_brace = NextBrace::Expr;
            }
            _ => {
                self.slash = SlashRole::Regex;
                self.next_brace = NextBrace::Expr;
            }
        }
        cursor
    }

    const fn write_part(&mut self, bytes: &[u8]) {
        let mut cursor = 0;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if is_ascii_space(byte) {
                if matches!(self.pending_sep, PendingSep::None) {
                    self.pending_sep = PendingSep::Space;
                }
                cursor += 1;
            } else if byte == b'\n' {
                self.pending_sep = PendingSep::Newline;
                cursor += 1;
            } else if byte == b'/' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'/' {
                cursor += 2;
                while cursor < bytes.len() && bytes[cursor] != b'\n' {
                    cursor += 1;
                }
            } else if byte == b'/' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'*' {
                cursor = self.skip_block_comment(bytes, cursor);
            } else if byte == b'\'' || byte == b'"' {
                self.flush_sep(byte);
                cursor = self.copy_quoted(bytes, cursor, byte);
            } else if byte == b'`' {
                self.flush_sep(byte);
                self.push(b'`');
                cursor = self.copy_template_chunk(bytes, cursor + 1);
            } else if byte == b'/' && matches!(self.slash, SlashRole::Regex) {
                self.flush_sep(byte);
                cursor = self.copy_regex(bytes, cursor);
            } else if is_ident_byte(byte) {
                cursor = self.write_ident(bytes, cursor);
            } else if (byte == b'+' || byte == b'-')
                && cursor + 1 < bytes.len()
                && bytes[cursor + 1] == byte
            {
                self.flush_sep(byte);
                self.push(byte);
                self.push(byte);
                cursor += 2;
                self.slash = SlashRole::Division;
                self.after_dot = false;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Block;
            } else if byte == b'=' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'>' {
                self.flush_sep(byte);
                self.push(b'=');
                self.push(b'>');
                cursor += 2;
                self.slash = SlashRole::Regex;
                self.after_dot = false;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Arrow;
            } else if byte == b'?' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'?' {
                self.flush_sep(b'?');
                self.push(b'?');
                self.push(b'?');
                cursor += 2;
                self.slash = SlashRole::Regex;
                self.after_dot = false;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Expr;
            } else if byte == b'?'
                && cursor + 1 < bytes.len()
                && bytes[cursor + 1] == b'.'
                && !(cursor + 2 < bytes.len() && bytes[cursor + 2].is_ascii_digit())
            {
                self.flush_sep(b'?');
                self.push(b'?');
                self.push(b'.');
                cursor += 2;
                self.slash = SlashRole::Division;
                self.after_dot = true;
                self.next_paren = NextParen::Expr;
                self.next_brace = NextBrace::Block;
            } else {
                cursor = self.write_punct(bytes, cursor);
            }
        }
    }
}

/// Compacts `parts` separated by ASI-safe boundaries into `out` (or measures
/// the compacted byte length when `out` is `None`).
pub(crate) const fn compact_bundle_into(parts: &[&str], out: Option<&mut [u8]>) -> usize {
    let mut compactor = JsCompactor::new(out);
    let mut part_idx = 0;
    while part_idx < parts.len() {
        if part_idx > 0 {
            compactor.pending_sep = PendingSep::Newline;
        }
        compactor.write_part(parts[part_idx].as_bytes());
        part_idx += 1;
    }
    compactor.len
}

/// Builds a fixed-size compacted byte buffer for `parts` at compile time.
pub(super) const fn build_compacted_bundle<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut out = [0u8; N];
    let written = compact_bundle_into(parts, Some(&mut out));
    assert!(written == N);
    out
}
