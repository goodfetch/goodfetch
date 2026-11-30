//! Composed locator validation, script wrapping, and caller-surface rendering
//! (ADRs 0079, 0085 and 0099). One canonical JS resolver (`locator/resolve.js`)
//! serves the guard's check, live hiding, and locator page functions so every
//! operation resolves composed chains identically in one page evaluation.

use std::fmt::Write as _;

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Locator, LocatorQuery, LocatorRegex, LocatorStep, LocatorText};

/// Maximum nesting depth accepted for a composed locator chain.
const MAX_DEPTH: usize = 32;

/// Maximum total composition steps across a locator tree.
const MAX_STEPS: usize = 256;

/// Canonical JS resolver shared by `guard/check.js`, `hiding/hidden_by.js`,
/// and `page_functions/targets.js`.
pub(crate) const RESOLVE_JS: &str = include_str!("locator/resolve.js");

/// Borrowed view of a locator's root selector and composed steps (no page ID),
/// avoiding clones on the guard, wait, hiding, and page-function paths.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LocatorRef<'a> {
    /// Root CSS selector.
    pub(crate) selector: &'a str,
    /// Ordered composition steps after `selector`.
    pub(crate) steps: &'a [LocatorStep],
}

impl<'a> LocatorRef<'a> {
    /// Borrows `locator`'s root selector and steps.
    pub(crate) fn of(locator: &'a Locator) -> Self {
        Self {
            selector: &locator.selector,
            steps: &locator.steps,
        }
    }

    /// Borrows a plain selector with no composition steps.
    pub(crate) const fn plain(selector: &'a str) -> Self {
        Self {
            selector,
            steps: &[],
        }
    }

    /// Borrows a `LocatorQuery`.
    fn of_query(query: &'a LocatorQuery) -> Self {
        Self {
            selector: &query.selector,
            steps: &query.steps,
        }
    }
}

/// Wraps a CDP `Runtime.callFunctionOn` function declaration `script` whose
/// signature is `(arg, resolveLocator)` so CDP invokes it with one argument
/// and the canonical `resolveLocator` helper injected.
pub(crate) fn wrap_call_function(script: &str) -> String {
    format!("function(arg) {{ return ({script})(arg, {RESOLVE_JS}); }}")
}

/// Validates structural bounds and regex flags of `locator` before sending it
/// to a page.
///
/// # Errors
///
/// `invalid_params` when nesting exceeds [`MAX_DEPTH`], total steps exceed
/// [`MAX_STEPS`], or a regex carries invalid or duplicate flags.
pub(crate) fn validate(locator: LocatorRef<'_>) -> Result<(), CallError> {
    let mut total_steps = 0;
    validate_query(locator, 0, &mut total_steps)
}

fn validate_query(
    locator: LocatorRef<'_>,
    depth: usize,
    total_steps: &mut usize,
) -> Result<(), CallError> {
    if depth > MAX_DEPTH {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("locator nesting exceeds the maximum depth of {MAX_DEPTH}"),
        ));
    }
    for step in locator.steps {
        *total_steps += 1;
        if *total_steps > MAX_STEPS {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("locator exceeds the maximum of {MAX_STEPS} composition steps"),
            ));
        }
        match step {
            LocatorStep::Filter {
                has_text,
                has_not_text,
                has,
                has_not,
                visible: _,
            } => {
                if let Some(LocatorText::Regex(regex)) = has_text {
                    validate_regex(regex)?;
                }
                if let Some(LocatorText::Regex(regex)) = has_not_text {
                    validate_regex(regex)?;
                }
                if let Some(sub) = has {
                    validate_query(LocatorRef::of_query(sub), depth + 1, total_steps)?;
                }
                if let Some(sub) = has_not {
                    validate_query(LocatorRef::of_query(sub), depth + 1, total_steps)?;
                }
            }
            LocatorStep::And { locator: sub }
            | LocatorStep::Or { locator: sub }
            | LocatorStep::Locator { locator: sub } => {
                validate_query(LocatorRef::of_query(sub), depth + 1, total_steps)?;
            }
            LocatorStep::First | LocatorStep::Last | LocatorStep::Nth { .. } => {}
        }
    }
    Ok(())
}

fn validate_regex(regex: &LocatorRegex) -> Result<(), CallError> {
    if let Some(flags) = &regex.flags {
        let mut seen = [false; 128];
        for byte in flags.bytes() {
            let allowed = matches!(byte, b'd' | b'g' | b'i' | b'm' | b's' | b'u' | b'v' | b'y');
            if !allowed {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid regular expression flags `{flags}`"),
                ));
            }
            if seen[usize::from(byte)] {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("duplicate regular expression flag in `{flags}`"),
                ));
            }
            seen[usize::from(byte)] = true;
        }
    }
    Ok(())
}

/// Renders `locator` (and optional `.nth(index)`) as code in the caller's
/// `form` (ADR 0079 and ADR 0099).
pub(crate) fn render(form: Form, locator: LocatorRef<'_>, nth: Option<usize>) -> String {
    let mut out = String::new();
    write_chain(&mut out, form, locator);
    if let Some(index) = nth {
        let _ = write!(out, ".nth({index})");
    }
    out
}

fn write_chain(out: &mut String, form: Form, locator: LocatorRef<'_>) {
    out.push_str("page.locator(");
    out.push_str(&quote(form, locator.selector));
    out.push(')');
    for step in locator.steps {
        write_step(out, form, step);
    }
}

fn write_step(out: &mut String, form: Form, step: &LocatorStep) {
    match step {
        LocatorStep::Filter {
            has_text,
            has_not_text,
            has,
            has_not,
            visible,
        } => {
            write_filter(
                out,
                form,
                has_text.as_ref(),
                has_not_text.as_ref(),
                has.as_deref(),
                has_not.as_deref(),
                *visible,
            );
        }
        LocatorStep::And { locator } => {
            let method = if form == Form::Python { "and_" } else { "and" };
            let _ = write!(out, ".{method}(");
            write_chain(out, form, LocatorRef::of_query(locator));
            out.push(')');
        }
        LocatorStep::Or { locator } => {
            let method = if form == Form::Python { "or_" } else { "or" };
            let _ = write!(out, ".{method}(");
            write_chain(out, form, LocatorRef::of_query(locator));
            out.push(')');
        }
        LocatorStep::First => out.push_str(".first()"),
        LocatorStep::Last => out.push_str(".last()"),
        LocatorStep::Nth { index } => {
            let _ = write!(out, ".nth({index})");
        }
        LocatorStep::Locator { locator } => {
            out.push_str(".locator(");
            if locator.steps.is_empty() {
                out.push_str(&quote(form, &locator.selector));
            } else {
                write_chain(out, form, LocatorRef::of_query(locator));
            }
            out.push(')');
        }
    }
}

fn write_filter(
    out: &mut String,
    form: Form,
    has_text: Option<&LocatorText>,
    has_not_text: Option<&LocatorText>,
    has: Option<&LocatorQuery>,
    has_not: Option<&LocatorQuery>,
    visible: Option<bool>,
) {
    let mut parts: Vec<String> = Vec::new();
    let (k_has_text, k_has_not_text, k_has, k_has_not, k_visible) = match form {
        Form::Typescript => ("hasText", "hasNotText", "has", "hasNot", "visible"),
        Form::Python | Form::Rust | Form::Cli | Form::Tool | Form::Catalog => {
            ("has_text", "has_not_text", "has", "has_not", "visible")
        }
    };
    let sep = if form == Form::Python { "=" } else { ": " };
    if let Some(text) = has_text {
        parts.push(format!("{k_has_text}{sep}{}", render_text(form, text)));
    }
    if let Some(text) = has_not_text {
        parts.push(format!("{k_has_not_text}{sep}{}", render_text(form, text)));
    }
    if let Some(sub) = has {
        let mut rendered = String::new();
        write_chain(&mut rendered, form, LocatorRef::of_query(sub));
        parts.push(format!("{k_has}{sep}{rendered}"));
    }
    if let Some(sub) = has_not {
        let mut rendered = String::new();
        write_chain(&mut rendered, form, LocatorRef::of_query(sub));
        parts.push(format!("{k_has_not}{sep}{rendered}"));
    }
    if let Some(shown) = visible {
        let value = match (form, shown) {
            (Form::Python, true) => "True",
            (Form::Python, false) => "False",
            (_, true) => "true",
            (_, false) => "false",
        };
        parts.push(format!("{k_visible}{sep}{value}"));
    }
    match form {
        Form::Python => {
            let _ = write!(out, ".filter({})", parts.join(", "));
        }
        _ => {
            if parts.is_empty() {
                out.push_str(".filter({})");
            } else {
                let _ = write!(out, ".filter({{ {} }})", parts.join(", "));
            }
        }
    }
}

fn render_text(form: Form, text: &LocatorText) -> String {
    match text {
        LocatorText::Text(value) => quote(form, value),
        LocatorText::Regex(LocatorRegex { pattern, flags }) => match form {
            Form::Python => {
                let quoted = quote(form, pattern);
                match flags.as_deref().filter(|flags| !flags.is_empty()) {
                    Some(flags) => {
                        let py_flags = python_regex_flags(flags);
                        if py_flags.is_empty() {
                            format!("re.compile({quoted})")
                        } else {
                            format!("re.compile({quoted}, {py_flags})")
                        }
                    }
                    None => format!("re.compile({quoted})"),
                }
            }
            Form::Typescript | Form::Rust | Form::Cli | Form::Tool | Form::Catalog => {
                let body = if pattern.is_empty() {
                    "(?:)".to_owned()
                } else {
                    escape_regex_slashes(pattern)
                };
                format!("/{body}/{}", flags.as_deref().unwrap_or_default())
            }
        },
    }
}

fn python_regex_flags(flags: &str) -> String {
    let mut parts = Vec::new();
    for ch in flags.chars() {
        match ch {
            'i' => parts.push("re.IGNORECASE"),
            'm' => parts.push("re.MULTILINE"),
            's' => parts.push("re.DOTALL"),
            _ => {}
        }
    }
    parts.join(" | ")
}

fn escape_regex_slashes(pattern: &str) -> String {
    let mut escaped = String::with_capacity(pattern.len());
    let mut backslash = false;
    for ch in pattern.chars() {
        if ch == '/' && !backslash {
            escaped.push('\\');
        }
        escaped.push(ch);
        backslash = ch == '\\' && !backslash;
    }
    escaped
}

fn quote(form: Form, text: &str) -> String {
    match form {
        Form::Typescript => single_quoted(text),
        Form::Rust => format!("{text:?}"),
        Form::Python | Form::Cli | Form::Tool | Form::Catalog => {
            serde_json::to_string(text).expect("invariant: a string encodes as JSON")
        }
    }
}

/// A JavaScript string literal in single quotes.
fn single_quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::connection::Form;
    use goodfetch_protocol::page::{
        Locator, LocatorQuery, LocatorRegex, LocatorStep, LocatorText, PageId,
    };
    use rstest::rstest;

    use super::{LocatorRef, render, validate};

    #[rstest]
    #[case::typescript_filter_nth(
        Form::Typescript,
        vec![
            LocatorStep::Filter {
                has_text: Some(LocatorText::Text("Second".to_owned())),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: None,
            },
            LocatorStep::Nth { index: 0 },
        ],
        None,
        "page.locator('li').filter({ hasText: 'Second' }).nth(0)"
    )]
    #[case::python_filter_nth(
        Form::Python,
        vec![
            LocatorStep::Filter {
                has_text: Some(LocatorText::Text("Second".to_owned())),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: Some(true),
            },
            LocatorStep::Nth { index: 0 },
        ],
        None,
        "page.locator(\"li\").filter(has_text=\"Second\", visible=True).nth(0)"
    )]
    #[case::typescript_or_with_match_nth(
        Form::Typescript,
        vec![LocatorStep::Or {
            locator: Box::new(LocatorQuery::new("#second-b")),
        }],
        Some(1),
        "page.locator('li').or(page.locator('#second-b')).nth(1)"
    )]
    #[case::python_and_or_escaped(
        Form::Python,
        vec![
            LocatorStep::And {
                locator: Box::new(LocatorQuery::new(".active")),
            },
            LocatorStep::Or {
                locator: Box::new(LocatorQuery::new("#alt")),
            },
        ],
        Some(0),
        "page.locator(\"li\").and_(page.locator(\".active\")).or_(page.locator(\"#alt\")).nth(0)"
    )]
    #[case::nested_locator_first_last_regex(
        Form::Typescript,
        vec![
            LocatorStep::Locator {
                locator: Box::new(LocatorQuery::new("span")),
            },
            LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "a/b".to_owned(),
                    flags: Some("i".to_owned()),
                })),
                has_not_text: None,
                has: Some(Box::new(LocatorQuery::new(".badge"))),
                has_not: None,
                visible: None,
            },
            LocatorStep::First,
            LocatorStep::Last,
        ],
        None,
        "page.locator('li').locator('span').filter({ hasText: /a\\/b/i, has: page.locator('.badge') }).first().last()"
    )]
    fn composed_locators_render_in_each_surface_form(
        #[case] form: Form,
        #[case] steps: Vec<LocatorStep>,
        #[case] nth: Option<usize>,
        #[case] expected: &str,
    ) {
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            steps,
        };
        assert_eq!(render(form, LocatorRef::of(&locator), nth), expected);
    }

    #[test]
    fn validate_rejects_invalid_and_duplicate_regex_flags() {
        let bad_flag = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            steps: vec![LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "abc".to_owned(),
                    flags: Some("z".to_owned()),
                })),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: None,
            }],
        };
        assert!(validate(LocatorRef::of(&bad_flag)).is_err());

        let dup_flag = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            steps: vec![LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "abc".to_owned(),
                    flags: Some("ii".to_owned()),
                })),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: None,
            }],
        };
        assert!(validate(LocatorRef::of(&dup_flag)).is_err());
    }

    #[test]
    fn validate_rejects_excessive_nesting_depth() {
        let mut query = LocatorQuery::new("span");
        for _ in 0..40 {
            query = LocatorQuery {
                selector: "div".to_owned(),
                steps: vec![LocatorStep::Locator {
                    locator: Box::new(query),
                }],
            };
        }
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "div".to_owned(),
            steps: query.steps,
        };
        assert!(validate(LocatorRef::of(&locator)).is_err());
    }
}
