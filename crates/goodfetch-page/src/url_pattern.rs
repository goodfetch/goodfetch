//! The engine's one URL matcher, for waits, routes and kept responses
//! (ADRs 0081 and 0110): a glob read as Playwright 1.64.1 reads one, or a
//! regular expression in the `regex` crate's syntax, so a pattern matches
//! the same URLs whichever SDK passed it. A construct outside that syntax
//! (look-around, a back-reference) is refused when the pattern is compiled,
//! so the call that passed it raises `pattern_unsupported`; a predicate
//! runs in the program instead. Mapping a TypeScript `RegExp`'s or a Python
//! `re.Pattern`'s flags and classes into this syntax is the SDKs' (area 11).

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{PATTERN_UNSUPPORTED, PatternConstruct, PatternUnsupportedDetails};
use regex::Regex;
use url::Url;

/// A compiled URL pattern.
#[derive(Clone, Debug)]
pub struct UrlPattern {
    regex: Regex,
}

impl UrlPattern {
    /// A glob, read as Playwright reads a `string` URL pattern with no base
    /// URL: unless it starts with `*`, resolved as a URL first, so
    /// `http://site.test` matches `http://site.test/` and a host matches in
    /// any case; then `*` matches within one path segment, `**` across
    /// segments, `{a,b}` either, and `\` escapes the next character. `?`
    /// and `[` match themselves. An empty glob matches every URL.
    ///
    /// # Errors
    ///
    /// [`UnsupportedPattern`] for nested or unmatched braces, which
    /// Playwright refuses too.
    pub fn glob(glob: &str) -> Result<Self, UnsupportedPattern> {
        Self::glob_compiled(glob, uncounted)
    }

    /// [`Self::glob`], its expression from the engine's cache, compiled and
    /// counted on `row` only when the cache does not keep it (ADR 0140).
    ///
    /// # Errors
    ///
    /// As [`Self::glob`].
    pub fn cached_glob(
        work: &CountedWork,
        row: Row,
        glob: &str,
    ) -> Result<Self, UnsupportedPattern> {
        Self::glob_compiled(glob, |source| work.regex(row, source))
    }

    /// [`Self::glob`], its expression compiled by `compile`.
    fn glob_compiled(
        glob: &str,
        compile: impl FnOnce(&str) -> Result<Regex, regex::Error>,
    ) -> Result<Self, UnsupportedPattern> {
        if glob.is_empty() {
            return Ok(Self {
                regex: compile("").expect("invariant: the empty expression compiles"),
            });
        }
        let source = glob_source(&resolve(glob)).map_err(|construct| UnsupportedPattern {
            pattern: glob.to_owned(),
            construct,
            description: match construct {
                PatternConstruct::NestedBraces => "a `{` inside a `{…}` group".to_owned(),
                _ => "a `{` or `}` with no match".to_owned(),
            },
        })?;
        let regex = compile(&source).map_err(|error| UnsupportedPattern {
            pattern: glob.to_owned(),
            construct: PatternConstruct::Other,
            description: format!("a glob too large to compile ({error})"),
        })?;
        Ok(Self { regex })
    }

    /// A regular expression in the `regex` crate's syntax, which matches a
    /// URL when it matches anywhere in it, as JavaScript's `test` does.
    ///
    /// # Errors
    ///
    /// [`UnsupportedPattern`] naming the construct, for look-around, a
    /// back-reference or any other construct outside that syntax.
    pub fn regex(source: &str) -> Result<Self, UnsupportedPattern> {
        Self::regex_compiled(source, uncounted)
    }

    /// [`Self::regex`], its expression from the engine's cache, compiled and
    /// counted on `row` only when the cache does not keep it (ADR 0140).
    ///
    /// # Errors
    ///
    /// As [`Self::regex`].
    pub fn cached_regex(
        work: &CountedWork,
        row: Row,
        source: &str,
    ) -> Result<Self, UnsupportedPattern> {
        Self::regex_compiled(source, |source| work.regex(row, source))
    }

    /// Compiles a tagged [`UrlMatcher`] (glob or `regex`-crate expression).
    ///
    /// # Errors
    ///
    /// [`UnsupportedPattern`] when the matcher's pattern cannot be compiled.
    pub fn from_matcher(matcher: &UrlMatcher) -> Result<Self, UnsupportedPattern> {
        match matcher {
            UrlMatcher::Glob { pattern } => Self::glob(pattern),
            UrlMatcher::Regex { pattern } => Self::regex(pattern),
        }
    }

    /// Compiles a tagged [`UrlMatcher`] through `work`'s cache on `row`
    /// (ADR 0140).
    ///
    /// # Errors
    ///
    /// As [`Self::from_matcher`].
    pub fn cached_matcher(
        work: &CountedWork,
        row: Row,
        matcher: &UrlMatcher,
    ) -> Result<Self, UnsupportedPattern> {
        match matcher {
            UrlMatcher::Glob { pattern } => Self::cached_glob(work, row, pattern),
            UrlMatcher::Regex { pattern } => Self::cached_regex(work, row, pattern),
        }
    }

    /// [`Self::regex`], compiled by `compile`.
    fn regex_compiled(
        source: &str,
        compile: impl FnOnce(&str) -> Result<Regex, regex::Error>,
    ) -> Result<Self, UnsupportedPattern> {
        let unsupported = |construct, description| UnsupportedPattern {
            pattern: source.to_owned(),
            construct,
            description,
        };
        match compile(source) {
            Ok(regex) => Ok(Self { regex }),
            Err(error) => {
                if let Err(syntax_error) = regex_syntax::Parser::new().parse(source) {
                    let (construct, description) = construct_of(&syntax_error);
                    return Err(unsupported(construct, description));
                }
                Err(unsupported(
                    PatternConstruct::Other,
                    format!("a regular expression too large to compile ({error})"),
                ))
            }
        }
    }

    /// Whether `url` matches.
    pub fn matches(&self, url: &str) -> bool {
        self.regex.is_match(url)
    }
}

/// `source` compiled on no counted row: a pattern of a path with no row yet.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a selector or pattern compiled on no counted row yet; the Shared paths audit moves it onto its counted function"
)]
fn uncounted(source: &str) -> Result<Regex, regex::Error> {
    Regex::new(source)
}

/// A glob's `**`: Playwright's `.*`, any characters but a line
/// terminator, as JavaScript's `.` reads them.
const ANYTHING: &str = r"[^\n\r\x{2028}\x{2029}]*";

/// A glob's `**/` after anything but a `/`: Playwright's `.*/`.
const ANYTHING_THEN_SLASH: &str = r"[^\n\r\x{2028}\x{2029}]*/";

/// A glob's `/**/`'s `**/`: Playwright's `((.+/)|)`, so that `/**/` also
/// matches a single `/`.
const NO_SEGMENT_OR_SEGMENTS: &str = r"(?:[^\n\r\x{2028}\x{2029}]+/|)";

/// The schemes of the globs Playwright matches as written, never resolved.
const UNRESOLVED_SCHEMES: [&str; 5] = ["about:", "data:", "chrome:", "edge:", "file:"];

/// `glob` resolved as a URL, as Playwright's `resolveGlobBase` resolves it
/// with no base URL: each path segment holding a glob character is set
/// aside behind a placeholder, the rest parsed as a WHATWG URL (so an
/// origin gains its `/`, a default port goes and a host is lowercased),
/// and the segments put back, lowercased when they sit in the origin. A
/// glob that is no absolute URL stays as written.
fn resolve(glob: &str) -> String {
    if glob.starts_with('*') {
        return glob.to_owned();
    }
    let glob = glob.replace(r"\\?", "?");
    if UNRESOLVED_SCHEMES
        .iter()
        .any(|scheme| glob.starts_with(scheme))
    {
        return glob;
    }
    let mut placeholders = Placeholders::default();
    let relative: Vec<String> = glob
        .split('/')
        .enumerate()
        .map(|(index, segment)| {
            if matches!(segment, "." | ".." | "") {
                return segment.to_owned();
            }
            if index == 0 && segment.ends_with(':') {
                if segment.contains(['*', '{']) {
                    return placeholders.set_aside(segment, "http:".to_owned());
                }
                return segment.to_owned();
            }
            if !segment.contains(['*', '?', '{', '}', '\\']) {
                return segment.to_owned();
            }
            match segment.find('?') {
                None => placeholders.set_aside(segment, format!("$_{index}_$")),
                Some(query) => {
                    placeholders.set_aside(&segment[..query], format!("$_{index}_$"))
                        + &placeholders.set_aside(&segment[query..], format!("?$_{index}_$"))
                }
            }
        })
        .collect();
    let relative = relative.join("/");
    let (mut resolved, origin) = match Url::parse(&relative) {
        Ok(url) => (
            url.as_str().to_owned(),
            Some(url.origin().ascii_serialization()),
        ),
        Err(_) => (relative, None),
    };
    for (placeholder, original) in placeholders.0 {
        let original = if origin
            .as_deref()
            .is_some_and(|origin| origin.contains(&placeholder))
        {
            original.to_lowercase()
        } else {
            original
        };
        resolved = resolved.replacen(&placeholder, &original, 1);
    }
    resolved
}

/// The glob segments [`resolve`] set aside, by placeholder, in the order
/// they were first set aside.
#[derive(Default)]
struct Placeholders(Vec<(String, String)>);

impl Placeholders {
    /// Sets `original` aside behind `placeholder`, which it returns; an
    /// empty segment needs none.
    fn set_aside(&mut self, original: &str, placeholder: String) -> String {
        if original.is_empty() {
            return String::new();
        }
        match self.0.iter_mut().find(|(kept, _)| *kept == placeholder) {
            Some(entry) => original.clone_into(&mut entry.1),
            None => self.0.push((placeholder.clone(), original.to_owned())),
        }
        placeholder
    }
}

/// The regular expression of a resolved glob, as Playwright's
/// `globToRegexPattern` writes it: `*` within one path segment, `**`
/// across them (`/**/` matching a single `/` too), `{a,b}` either, `\`
/// escaping the next character, and every other character itself.
///
/// # Errors
///
/// The construct, for nested or unmatched braces.
fn glob_source(glob: &str) -> Result<String, PatternConstruct> {
    let characters: Vec<char> = glob.chars().collect();
    let mut source = String::from("^");
    let mut in_group = false;
    let mut index = 0;
    while let Some(&character) = characters.get(index) {
        let before = index
            .checked_sub(1)
            .and_then(|before| characters.get(before));
        index += 1;
        match character {
            '\\' if index < characters.len() => {
                source.push_str(&regex::escape(&characters[index].to_string()));
                index += 1;
            }
            '*' => {
                let mut stars = 1;
                while characters.get(index) == Some(&'*') {
                    stars += 1;
                    index += 1;
                }
                if stars == 1 {
                    source.push_str("[^/]*");
                } else if characters.get(index) == Some(&'/') {
                    index += 1;
                    if before == Some(&'/') {
                        source.push_str(NO_SEGMENT_OR_SEGMENTS);
                    } else {
                        source.push_str(ANYTHING_THEN_SLASH);
                    }
                } else {
                    source.push_str(ANYTHING);
                }
            }
            '{' if in_group => return Err(PatternConstruct::NestedBraces),
            '{' => {
                in_group = true;
                source.push_str("(?:");
            }
            '}' if !in_group => return Err(PatternConstruct::UnmatchedBrace),
            '}' => {
                in_group = false;
                source.push(')');
            }
            ',' if in_group => source.push('|'),
            _ => source.push_str(&regex::escape(&character.to_string())),
        }
    }
    if in_group {
        return Err(PatternConstruct::UnmatchedBrace);
    }
    source.push('$');
    Ok(source)
}

/// How a back-reference by name opens: JavaScript's and Python's.
const NAMED_BACK_REFERENCES: [&str; 2] = ["\\k<", "(?P="];

/// Position immediately after `[` inside a character class, where `^` may
/// negate the class once and `]` is a literal character rather than a closing
/// delimiter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassStart {
    /// Past the opening `[` (and any single leading `^`).
    None,
    /// Immediately after `[`: a `^` negates the class and `]` is literal.
    AfterOpen,
    /// Immediately after `[^`: `]` is still literal, while another `^` is literal.
    AfterNegate,
}

/// Parsed inline flag toggle `(?flags)` or scoped flag group `(?flags:`.
struct FlagGroup {
    x_change: Option<bool>,
    scoped: bool,
    consumed: usize,
}

/// Parses an inline flag toggle `(?flags)` or scoped flag group `(?flags:` at
/// the start of `rest`.
fn parse_flag_group(rest: &str) -> Option<FlagGroup> {
    let bytes = rest.as_bytes();
    if bytes.get(..2) != Some(b"(?") {
        return None;
    }
    let mut index = 2;
    let mut negated = false;
    let mut saw_flag = false;
    let mut saw_negated_flag = false;
    let mut x_change = None;
    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'i' | b'm' | b's' | b'u' | b'U' | b'R' => {
                saw_flag = true;
                if negated {
                    saw_negated_flag = true;
                }
                index += 1;
            }
            b'x' => {
                saw_flag = true;
                if negated {
                    saw_negated_flag = true;
                }
                x_change = Some(!negated);
                index += 1;
            }
            b'-' if !negated => {
                negated = true;
                index += 1;
            }
            b')' if saw_flag && (!negated || saw_negated_flag) => {
                return Some(FlagGroup {
                    x_change,
                    scoped: false,
                    consumed: index + 1,
                });
            }
            b':' if !negated || saw_negated_flag => {
                return Some(FlagGroup {
                    x_change,
                    scoped: true,
                    consumed: index + 1,
                });
            }
            _ => return None,
        }
    }
    None
}

/// Whether byte offset `target` in `pattern` lies outside any `[...]`
/// character class, outside any `(?x)` `#...\n` comment, and is not
/// backslash-escaped.
fn outside_class_and_unescaped(pattern: &str, target: usize) -> bool {
    let mut class_depth: usize = 0;
    let mut escaped = false;
    let mut class_start = ClassStart::None;
    let mut ignore_whitespace = false;
    let mut in_comment = false;
    let mut group_stack: Vec<bool> = Vec::new();
    let mut index = 0;

    while let Some(rest) = pattern.get(index..) {
        if index >= target {
            return class_depth == 0 && !escaped && !in_comment;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if in_comment {
            if ch == '\n' {
                in_comment = false;
            }
            index += ch.len_utf8();
            continue;
        }
        if escaped {
            escaped = false;
            class_start = ClassStart::None;
            index += ch.len_utf8();
            continue;
        }
        if ignore_whitespace {
            if ch == '#' {
                in_comment = true;
                index += 1;
                continue;
            }
            if ch.is_whitespace() {
                index += ch.len_utf8();
                continue;
            }
        }
        match ch {
            '\\' => {
                escaped = true;
                class_start = ClassStart::None;
                index += 1;
            }
            '(' if class_depth == 0 => {
                if let Some(group) = parse_flag_group(rest) {
                    if group.scoped {
                        group_stack.push(ignore_whitespace);
                    }
                    if let Some(next_x) = group.x_change {
                        ignore_whitespace = next_x;
                    }
                    index += group.consumed;
                } else {
                    group_stack.push(ignore_whitespace);
                    index += 1;
                }
            }
            ')' if class_depth == 0 => {
                if let Some(previous) = group_stack.pop() {
                    ignore_whitespace = previous;
                }
                index += 1;
            }
            '[' => {
                class_depth += 1;
                class_start = ClassStart::AfterOpen;
                index += 1;
            }
            '^' if class_start == ClassStart::AfterOpen => {
                class_start = ClassStart::AfterNegate;
                index += 1;
            }
            ']' if class_depth > 0 => {
                if class_start == ClassStart::None {
                    class_depth -= 1;
                } else {
                    class_start = ClassStart::None;
                }
                index += 1;
            }
            _ => {
                class_start = ClassStart::None;
                index += ch.len_utf8();
            }
        }
    }
    class_depth == 0 && !escaped && !in_comment
}

/// The byte offset in the pattern where the parser's `error` points, or, for a
/// `(?P=...)` group, the group's opening offset.
fn refused_start(error: &regex_syntax::ast::Error) -> usize {
    let pattern = error.pattern();
    let start = error.span().start.offset;
    // The parser points inside `(?P=name)`, past its opening (`(`/`?`/`P`/`=`).
    let within = pattern.ceil_char_boundary(start.saturating_add("(?P=".len()));
    pattern
        .get(..within)
        .and_then(|before| before.rfind("(?P="))
        .filter(|&opened| {
            start <= opened + "(?P=".len() && outside_class_and_unescaped(pattern, opened)
        })
        .unwrap_or(start)
}

/// The construct of a regular expression the `regex` crate's parser
/// refused, and how the message names it.
pub(crate) fn construct_of(error: &regex_syntax::Error) -> (PatternConstruct, String) {
    match error {
        regex_syntax::Error::Parse(error) => {
            let start = refused_start(error);
            let text = error.pattern().get(start..).unwrap_or_default();
            match error.kind() {
                regex_syntax::ast::ErrorKind::UnsupportedLookAround => (
                    PatternConstruct::LookAround,
                    "look-around (a look-ahead or look-behind)".to_owned(),
                ),
                // JavaScript's `\0` is the null character, never a group.
                regex_syntax::ast::ErrorKind::UnsupportedBackreference
                    if text.starts_with("\\0") =>
                {
                    (
                        PatternConstruct::Other,
                        "`\\0`, JavaScript's null character, which the `regex` crate writes `\\x00`"
                            .to_owned(),
                    )
                }
                regex_syntax::ast::ErrorKind::UnsupportedBackreference => (
                    PatternConstruct::Backreference,
                    "a back-reference".to_owned(),
                ),
                // A back-reference by name, JavaScript's `\k<name>` or Python's
                // `(?P=name)`, which the parser reads as another construct.
                _ if NAMED_BACK_REFERENCES
                    .iter()
                    .any(|opening| text.starts_with(opening))
                    && outside_class_and_unescaped(error.pattern(), start) =>
                {
                    (
                        PatternConstruct::Backreference,
                        "a back-reference by name".to_owned(),
                    )
                }
                kind => (
                    PatternConstruct::Other,
                    format!("a construct outside the `regex` crate's syntax ({kind})"),
                ),
            }
        }
        regex_syntax::Error::Translate(error) => (
            PatternConstruct::Other,
            format!(
                "a construct outside the `regex` crate's syntax ({})",
                error.kind()
            ),
        ),
        error => (
            PatternConstruct::Other,
            format!("a construct outside the `regex` crate's syntax ({error})"),
        ),
    }
}

/// A URL pattern the matcher cannot read, which the call that passed it
/// raises as `pattern_unsupported`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the URL pattern {pattern:?} uses {description}, which the engine cannot match")]
#[non_exhaustive]
pub struct UnsupportedPattern {
    pattern: String,
    construct: PatternConstruct,
    description: String,
}

impl UnsupportedPattern {
    /// The construct it uses.
    pub fn construct(&self) -> PatternConstruct {
        self.construct
    }
}

impl From<UnsupportedPattern> for CallError {
    fn from(unsupported: UnsupportedPattern) -> Self {
        let message = unsupported.to_string();
        Self::new(
            &PATTERN_UNSUPPORTED,
            message,
            &PatternUnsupportedDetails {
                pattern: unsupported.pattern,
                construct: unsupported.construct,
                fix: "match the URL with a predicate, which runs in the program".to_owned(),
            },
        )
    }
}

#[cfg(test)]
mod tests;
