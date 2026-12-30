//! Composed locator validation, script wrapping, and caller-surface rendering
//! (ADRs 0079, 0081, 0085 and 0099). One canonical JS resolver (`locator/resolve.js`)
//! serves the guard's check, live hiding, discovery clicks, link reads, and
//! locator page functions so every operation resolves composed chains
//! identically in one page evaluation.

use std::fmt::Write as _;

use goodfetch_engine::CallError;
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    Locator, LocatorBy, LocatorFrame, LocatorQuery, LocatorRegex, LocatorStep, LocatorText,
    PATTERN_UNSUPPORTED, PatternUnsupportedDetails, SELECTOR_INVALID, SelectorInvalidDetails,
};

use crate::url_pattern;

/// Maximum nesting depth accepted for a composed locator chain.
const MAX_DEPTH: usize = 32;

/// Maximum total composition steps across a locator tree.
const MAX_STEPS: usize = 256;

/// Canonical JS resolver shared by `guard/check.js`, `hiding/hidden_by.js`,
/// `page_functions/targets.js`, `pages/discovery.rs`, and `trap_links/read.js`.
pub(crate) const RESOLVE_JS: &str = include_str!("locator/resolve.js");

/// Canonical per-world singleton `WeakSet`+`WeakRef` shadow-root
/// `MutationObserver` factory shared by `GUARD_BUNDLE` (`guard/check.rs`),
/// `aria_snapshot::locator_script`, and `page_functions::walker_installer`.
///
/// Tracks `document` plus every discovered open and registered closed
/// `ShadowRoot` once per isolated world (`goodfetch.guard.shadowObserver`),
/// exposing `observeRoot`, `onShadowRoot`, `consumeMutated`, and `peekMutated`,
/// and flagging `d = 1` whenever `onRoot` discovers a previously untracked
/// `ShadowRoot` created lazily after install/reset (ADR 0121).
pub(crate) const SHADOW_OBSERVER_JS: &str = "() => { \
    const g=globalThis,S=s=>Symbol.for('goodfetch.guard.'+s),k=S('shadowObserver');if(g[k])return g[k]; \
    let d=0,w=0;const WS=WeakSet,O={childList:true,subtree:true},ts=new WS(),rs=new Set();let ws=new WS(); \
    const D=()=>typeof document!=='undefined'&&document; \
    const o=typeof MutationObserver==='function'&&new MutationObserver(()=>{d=1;w=0;ws=new WS();o.disconnect();}); \
    const ob=r=>{if(!w||!o||ws.has(r))return;ws.add(r);try{o.observe(r,O);}catch(_){}}; \
    const sc=n=>{if(!n||typeof n.querySelectorAll!=='function')return;const c=g[S('closedRoots')],q=[n];while(q.length){const x=q.pop(),el=x.querySelectorAll('*');for(let i=0;i<el.length;i+=1){const sr=el[i].shadowRoot??c?.get(el[i]);if(sr){tr(sr,1,0);q.push(sr);}}}}; \
    const tr=(r,ns,md)=>{if(!r||typeof r!=='object')return;if(!ts.has(r)){ts.add(r);rs.add(new WeakRef(r));if(md)d=1;if(!ns)sc(r);}ob(r);}; \
    const a=()=>{const doc=D();if(!w&&o&&doc){ws=new WS();o.observe(doc,O);for(const rf of rs){const r=rf.deref();if(!r||!r.host?.isConnected){if(r)ts.delete(r);rs.delete(rf);continue;}ws.add(r);try{o.observe(r,O);}catch(_){}}w=1;}}; \
    const peek=()=>{if(o&&o.takeRecords().length>0)d=1;return d;}; \
    const drain=()=>{const p=peek();d=0;a();return p;}; \
    const onRoot=r=>tr(r,0,1); \
    const reset=()=>{drain();const doc=D();if(doc)sc(doc);}; \
    g[S('observeRoot')]=r=>tr(r,0,0);g[S('onShadowRoot')]=onRoot;g[S('consumeMutated')]=drain;g[S('peekMutated')]=peek; \
    a();{const doc=D();if(doc)sc(doc);} \
    return g[k]={drain,peek,onRoot,reset}; \
}";

/// Borrowed view of a locator's root (CSS/XPath selector or `getBy*`
/// constructor), composed steps, and optional frame hops (no page ID),
/// avoiding clones on the guard, wait, hiding, link, and page-function paths.
#[derive(Clone, Copy, Debug)]
pub struct LocatorRef<'a> {
    /// Root CSS selector or XPath expression; empty when `by` is `Some`.
    pub selector: &'a str,
    /// Optional Playwright semantic constructor (`getBy*`).
    pub by: Option<&'a LocatorBy>,
    /// Ordered composition steps after the root.
    pub steps: &'a [LocatorStep],
    /// Ordered frame hops crossed before resolving the root.
    pub frames: &'a [LocatorFrame],
}

impl<'a> LocatorRef<'a> {
    /// Borrows `locator`'s root, steps, and frame hops.
    #[must_use]
    pub fn of(locator: &'a Locator) -> Self {
        Self {
            selector: &locator.selector,
            by: locator.by.as_ref(),
            steps: &locator.steps,
            frames: &locator.frames,
        }
    }

    /// Borrows a plain selector with no composition steps or frame hops.
    #[must_use]
    pub const fn plain(selector: &'a str) -> Self {
        Self {
            selector,
            by: None,
            steps: &[],
            frames: &[],
        }
    }

    /// Borrows a `LocatorQuery` (with no frame hops).
    #[must_use]
    pub fn of_query(query: &'a LocatorQuery) -> Self {
        Self {
            selector: &query.selector,
            by: query.by.as_ref(),
            steps: &query.steps,
            frames: &[],
        }
    }
}

/// Wraps a CDP `Runtime.callFunctionOn` function declaration `script` whose
/// signature is `(arg, resolveLocator)` so CDP invokes it with one argument
/// and the canonical `resolveLocator` helper injected.
#[must_use]
pub fn wrap_call_function(script: &str) -> String {
    format!("function(arg) {{ return ({script})(arg, {RESOLVE_JS}); }}")
}

/// Whether `selector` uses one of ADR 0085's XPath prefixes (`//`, `..`, or
/// `xpath=`) after trimming surrounding whitespace.
#[must_use]
pub fn is_xpath(selector: &str) -> bool {
    let trimmed = selector.trim();
    trimmed.starts_with("//") || trimmed.starts_with("..") || trimmed.starts_with("xpath=")
}

/// Whether `locator` and all nested sub-locators in its steps use only XPath
/// (which never pierces open or closed shadow roots per ADR 0121).
#[must_use]
pub(crate) fn is_pure_xpath(locator: LocatorRef<'_>) -> bool {
    if locator.by.is_some() || !is_xpath(locator.selector) {
        return false;
    }
    locator.steps.iter().all(|step| match step {
        LocatorStep::Filter {
            has,
            has_not,
            has_text,
            has_not_text,
            visible: _,
        } => {
            has_text.is_none()
                && has_not_text.is_none()
                && has
                    .as_deref()
                    .is_none_or(|sub| is_pure_xpath(LocatorRef::of_query(sub)))
                && has_not
                    .as_deref()
                    .is_none_or(|sub| is_pure_xpath(LocatorRef::of_query(sub)))
        }
        LocatorStep::And { locator: sub }
        | LocatorStep::Or { locator: sub }
        | LocatorStep::Locator { locator: sub } => is_pure_xpath(LocatorRef::of_query(sub)),
        LocatorStep::First | LocatorStep::Last | LocatorStep::Nth { .. } => true,
    })
}

/// `invalid_params` for an unparsed CSS selector, XPath expression, or invalid
/// locator pattern.
#[must_use]
pub fn unparsed(selector: Option<&str>, message: &str) -> CallError {
    let detail = match selector {
        Some(selector) if is_xpath(selector) => {
            format!("`{selector}` is no XPath expression the page parses: {message}")
        }
        Some(selector) => format!("`{selector}` is no CSS selector the page parses: {message}"),
        None => format!("invalid locator pattern: {message}"),
    };
    CallError::protocol(ProtocolFailure::InvalidParams, detail)
}

/// Validates selector syntax (ADR 0085), structural bounds, regex syntax
/// (ADR 0081), and regex flags of `locator` before sending it to a page.
///
/// # Errors
///
/// `selector_invalid` when a root or nested selector is empty, has an empty
/// `xpath=` body, uses a `>>` chain, a non-CSS/XPath Playwright selector engine
/// (`text=`, `role=`, `internal:`, etc.), or a Playwright CSS pseudo-class
/// extension (`:has-text()`, `:visible`, `:nth-match()`, etc.);
/// `invalid_params` when both `selector` and `by` are set, nesting exceeds
/// [`MAX_DEPTH`], total steps exceed [`MAX_STEPS`], or a regex carries
/// unsupported or duplicate flags;
/// `pattern_unsupported` when a regex uses syntax outside the `regex` crate's
/// subset (such as look-around or back-references).
pub fn validate(locator: LocatorRef<'_>) -> Result<(), CallError> {
    if locator.frames.len() > MAX_DEPTH {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            format!("frame locator nesting exceeds the maximum depth of {MAX_DEPTH}"),
        ));
    }
    let mut total_steps = 0;
    for frame in locator.frames {
        total_steps += 1;
        if total_steps > MAX_STEPS {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("locator exceeds the maximum of {MAX_STEPS} composition steps"),
            ));
        }
        match frame {
            LocatorFrame::Owner { locator: owner } => {
                validate_query(LocatorRef::of_query(owner), 1, &mut total_steps)?;
            }
            LocatorFrame::Any => {}
        }
    }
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
    if let Some(by) = locator.by {
        if !locator.selector.is_empty() {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "locator cannot carry both a `selector` and a `by` constructor",
            ));
        }
        validate_by(by)?;
    } else {
        validate_selector(locator.selector)?;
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

fn selector_invalid(
    selector: &str,
    reason: impl Into<String>,
    fix: impl Into<String>,
) -> CallError {
    let reason = reason.into();
    let fix = fix.into();
    CallError::new(
        &SELECTOR_INVALID,
        format!("selector `{selector}` is not accepted: {reason}. {fix}"),
        &SelectorInvalidDetails {
            selector: selector.to_owned(),
            reason,
            fix,
        },
    )
}

/// Validates a CSS or XPath selector string against ADR 0085's selector rules
/// via a direct zero-allocation scan, rejecting Playwright's other selector
/// engines (`text=`, `role=`, `internal:`, etc.), `>>` chains, and Playwright
/// CSS extensions (`:has-text()`, `:visible`, `:nth-match()`, etc.) with
/// `selector_invalid`.
fn validate_selector(selector: &str) -> Result<(), CallError> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Err(selector_invalid(
            selector,
            "the selector is empty",
            "pass a CSS selector or an XPath expression (`//`, `..`, or `xpath=`) to `locator()`",
        ));
    }

    // Check for `>>` chain combinator anywhere outside quotes and `[...]` brackets
    // (Playwright lets `>>` chain any engines, even after XPath).
    if has_playwright_chain(trimmed) {
        return Err(selector_invalid(
            selector,
            "Playwright `>>` selector chains are not accepted",
            "chain `.locator(...)`, `.filter(...)`, or `.nth()` calls instead of `>>`",
        ));
    }

    // XPath forms accepted by ADR 0085: `//`, `..`, `xpath=`.
    if trimmed.starts_with("//") || trimmed.starts_with("..") {
        return Ok(());
    }
    if let Some(rest) = trimmed.strip_prefix("xpath=") {
        if rest.trim().is_empty() {
            return Err(selector_invalid(
                selector,
                "`xpath=` requires an XPath expression after the prefix",
                "pass an XPath expression such as `xpath=//button` or `//button`",
            ));
        }
        return Ok(());
    }

    // Playwright `internal:` engine (e.g., `internal:role=button`, `internal:text=...`).
    if trimmed.starts_with("internal:") {
        return Err(selector_invalid(
            selector,
            "Playwright's `internal:` selector engine is not accepted",
            "use `getByRole`, `getByText`, `getByLabel`, `getByPlaceholder`, `getByAltText`, `getByTitle`, `getByTestId`, or `filter()` instead",
        ));
    }

    // Leading `<engine>=` prefix (Playwright's other selector engines).
    if let Some(engine) = leading_engine_prefix(trimmed) {
        let fix = match engine {
            "text" => "use `getByText(...)` instead of `text=`",
            "role" => "use `getByRole(...)` instead of `role=`",
            "css" => "pass the CSS selector directly to `locator(...)` without the `css=` prefix",
            "id" => "use a CSS ID selector (`#id` or `[id=\"...\"]`) with `locator(...)`",
            "data-testid" | "data-test-id" | "data-test" => {
                "use `getByTestId(...)` (configured by `locator.test_id_attribute`) instead"
            }
            "nth" => "use `.nth(...)` instead of `nth=`",
            _ => {
                "pass a standard CSS selector or XPath expression to `locator(...)`, or use a `getBy*` method"
            }
        };
        return Err(selector_invalid(
            selector,
            format!("Playwright's `{engine}=` selector engine is not accepted"),
            fix,
        ));
    }

    // Playwright CSS pseudo-class extensions outside quotes and attribute brackets.
    if let Some((ext, fix)) = find_playwright_css_extension(trimmed) {
        return Err(selector_invalid(
            selector,
            format!("Playwright CSS extension `{ext}` is not standard CSS"),
            fix,
        ));
    }

    Ok(())
}

/// Returns the leading Playwright engine name when `selector` begins with
/// `<ident>=` (ASCII letters, digits, `-`, `_`, starting with a letter or `_`).
fn leading_engine_prefix(selector: &str) -> Option<&str> {
    let bytes = selector.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'=' {
            return Some(&selector[..index]);
        }
        if !(byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
            return None;
        }
        index += 1;
    }
    None
}

/// Walks each byte of `selector` outside quoted strings and `[...]` attribute
/// selectors, returning the first `Some` produced by `visit`.
fn scan_top_level<T>(selector: &str, mut visit: impl FnMut(usize, u8) -> Option<T>) -> Option<T> {
    let bytes = selector.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    let mut bracket_depth: usize = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            if byte == b'\\' && index + 1 < bytes.len() {
                index += 2;
                continue;
            }
            if byte == active {
                quote = None;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if bracket_depth == 0 => {
                if let Some(found) = visit(index, byte) {
                    return Some(found);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Returns true when `selector` contains Playwright's `>>` chain combinator
/// outside quoted strings and `[...]` attribute selectors.
fn has_playwright_chain(selector: &str) -> bool {
    let bytes = selector.as_bytes();
    scan_top_level(selector, |index, byte| {
        (byte == b'>' && index + 1 < bytes.len() && bytes[index + 1] == b'>').then_some(())
    })
    .is_some()
}

/// Scans for Playwright's non-standard CSS pseudo-class extensions outside
/// quoted strings and `[...]` attribute selectors.
fn find_playwright_css_extension(selector: &str) -> Option<(&'static str, &'static str)> {
    const FUNCTIONAL: &[(&str, &str)] = &[
        (
            ":has-text(",
            "use `.filter({ hasText: ... })` instead of `:has-text()`",
        ),
        (
            ":text-is(",
            "use `getByText(..., { exact: true })` instead of `:text-is()`",
        ),
        (
            ":text-matches(",
            "use `getByText(/.../)` or `.filter({ hasText: /.../ })` instead of `:text-matches()`",
        ),
        (
            ":text(",
            "use `getByText(...)` or `.filter({ hasText: ... })` instead of `:text()`",
        ),
        (":nth-match(", "use `.nth(...)` instead of `:nth-match()`"),
        (
            ":light(",
            "pass a standard CSS selector to `locator(...)` instead of `:light()`",
        ),
        (
            ":left-of(",
            "use standard CSS selectors with `locator(...)` and `.filter(...)` instead of `:left-of()`",
        ),
        (
            ":right-of(",
            "use standard CSS selectors with `locator(...)` and `.filter(...)` instead of `:right-of()`",
        ),
        (
            ":above(",
            "use standard CSS selectors with `locator(...)` and `.filter(...)` instead of `:above()`",
        ),
        (
            ":below(",
            "use standard CSS selectors with `locator(...)` and `.filter(...)` instead of `:below()`",
        ),
        (
            ":near(",
            "use standard CSS selectors with `locator(...)` and `.filter(...)` instead of `:near()`",
        ),
    ];
    let bytes = selector.as_bytes();
    scan_top_level(selector, |index, byte| {
        if byte != b':' {
            return None;
        }
        let tail = &selector[index..];
        for &(prefix, fix) in FUNCTIONAL {
            if tail.len() >= prefix.len() && tail[..prefix.len()].eq_ignore_ascii_case(prefix) {
                return Some((prefix, fix));
            }
        }
        if tail.len() >= ":visible".len()
            && tail[..":visible".len()].eq_ignore_ascii_case(":visible")
        {
            let next = bytes.get(index + ":visible".len()).copied();
            let continues_ident =
                next.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !continues_ident {
                return Some((
                    ":visible",
                    "use `.filter({ visible: true })` instead of `:visible`",
                ));
            }
        }
        None
    })
}

fn validate_by(by: &LocatorBy) -> Result<(), CallError> {
    match by {
        LocatorBy::Role {
            name: Some(LocatorText::Regex(regex)),
            ..
        }
        | LocatorBy::Text {
            text: LocatorText::Regex(regex),
            ..
        }
        | LocatorBy::Label {
            text: LocatorText::Regex(regex),
            ..
        }
        | LocatorBy::Placeholder {
            text: LocatorText::Regex(regex),
            ..
        }
        | LocatorBy::AltText {
            text: LocatorText::Regex(regex),
            ..
        }
        | LocatorBy::Title {
            text: LocatorText::Regex(regex),
            ..
        }
        | LocatorBy::TestId {
            test_id: LocatorText::Regex(regex),
        } => validate_regex(regex),
        LocatorBy::Role { .. }
        | LocatorBy::Text { .. }
        | LocatorBy::Label { .. }
        | LocatorBy::Placeholder { .. }
        | LocatorBy::AltText { .. }
        | LocatorBy::Title { .. }
        | LocatorBy::TestId { .. } => Ok(()),
    }
}

fn validate_regex(regex: &LocatorRegex) -> Result<(), CallError> {
    if let Err(error) = regex_syntax::Parser::new().parse(&regex.pattern) {
        let (construct, description) = url_pattern::construct_of(&error);
        return Err(CallError::new(
            &PATTERN_UNSUPPORTED,
            format!(
                "the locator pattern {:?} uses {description}, which the engine cannot match",
                regex.pattern
            ),
            &PatternUnsupportedDetails {
                pattern: regex.pattern.clone(),
                construct,
                fix: "use a regular expression in the `regex` crate's syntax without look-around or back-references"
                    .to_owned(),
            },
        ));
    }
    if let Some(flags) = &regex.flags {
        let mut seen = [false; 128];
        for byte in flags.bytes() {
            let allowed = matches!(byte, b'i' | b'm' | b's' | b'u');
            if !allowed {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!(
                        "unsupported regular expression flags `{flags}`: supported flags are `i`, `m`, `s`, `u`"
                    ),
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
#[must_use]
pub fn render(form: Form, locator: LocatorRef<'_>, nth: Option<usize>) -> String {
    let mut out = String::new();
    write_chain(&mut out, form, locator);
    if let Some(index) = nth {
        let _ = write!(out, ".nth({index})");
    }
    out
}

fn write_chain(out: &mut String, form: Form, locator: LocatorRef<'_>) {
    out.push_str("page");
    for frame in locator.frames {
        write_frame(out, form, frame);
    }
    write_root(out, form, locator.selector, locator.by);
    for step in locator.steps {
        write_step(out, form, step);
    }
}

fn write_frame(out: &mut String, form: Form, frame: &LocatorFrame) {
    let frame_method = if form == Form::Typescript {
        "frameLocator"
    } else {
        "frame_locator"
    };
    let content_frame = if form == Form::Typescript {
        "contentFrame"
    } else {
        "content_frame"
    };
    match frame {
        LocatorFrame::Any => {
            if form == Form::Rust {
                out.push_str(".frame_locator(None)");
            } else {
                let _ = write!(out, ".{frame_method}()");
            }
        }
        LocatorFrame::Owner { locator } => {
            if locator.by.is_none() && locator.steps.is_empty() {
                let _ = write!(out, ".{frame_method}({})", quote(form, &locator.selector));
            } else {
                write_root(out, form, &locator.selector, locator.by.as_ref());
                for step in &locator.steps {
                    write_step(out, form, step);
                }
                let _ = write!(out, ".{content_frame}()");
            }
        }
    }
}

fn write_root(out: &mut String, form: Form, selector: &str, by: Option<&LocatorBy>) {
    if let Some(by) = by {
        write_by(out, form, by);
    } else {
        out.push_str(".locator(");
        out.push_str(&quote(form, selector));
        out.push(')');
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "renders all 7 LocatorBy constructor variants across every client language form"
)]
fn write_by(out: &mut String, form: Form, by: &LocatorBy) {
    let ts = form == Form::Typescript;
    let py = form == Form::Python;
    let sep = if py { "=" } else { ": " };
    let render_bool = |value: bool| match (py, value) {
        (true, true) => "True",
        (true, false) => "False",
        (false, true) => "true",
        (false, false) => "false",
    };
    let push_exact = |out: &mut String, method: &str, text: &LocatorText, exact: Option<bool>| {
        let _ = write!(out, ".{method}({}", render_text(form, text));
        if let Some(exact) = exact {
            if py {
                let _ = write!(out, ", exact={}", render_bool(exact));
            } else {
                let _ = write!(out, ", {{ exact: {} }}", render_bool(exact));
            }
        }
        out.push(')');
    };
    match by {
        LocatorBy::Role {
            role,
            name,
            exact,
            checked,
            disabled,
            expanded,
            include_hidden,
            level,
            pressed,
            selected,
        } => {
            let method = if ts { "getByRole" } else { "get_by_role" };
            let _ = write!(out, ".{method}({}", quote(form, role.as_str()));
            let mut opts: Vec<String> = Vec::new();
            if let Some(name) = name {
                opts.push(format!("name{sep}{}", render_text(form, name)));
            }
            if let Some(exact) = exact {
                opts.push(format!("exact{sep}{}", render_bool(*exact)));
            }
            if let Some(checked) = checked {
                opts.push(format!("checked{sep}{}", render_bool(*checked)));
            }
            if let Some(disabled) = disabled {
                opts.push(format!("disabled{sep}{}", render_bool(*disabled)));
            }
            if let Some(expanded) = expanded {
                opts.push(format!("expanded{sep}{}", render_bool(*expanded)));
            }
            if let Some(include_hidden) = include_hidden {
                let key = if ts {
                    "includeHidden"
                } else {
                    "include_hidden"
                };
                opts.push(format!("{key}{sep}{}", render_bool(*include_hidden)));
            }
            if let Some(level) = level {
                opts.push(format!("level{sep}{level}"));
            }
            if let Some(pressed) = pressed {
                opts.push(format!("pressed{sep}{}", render_bool(*pressed)));
            }
            if let Some(selected) = selected {
                opts.push(format!("selected{sep}{}", render_bool(*selected)));
            }
            if !opts.is_empty() {
                if py {
                    let _ = write!(out, ", {}", opts.join(", "));
                } else {
                    let _ = write!(out, ", {{ {} }}", opts.join(", "));
                }
            }
            out.push(')');
        }
        LocatorBy::Text { text, exact } => {
            push_exact(
                out,
                if ts { "getByText" } else { "get_by_text" },
                text,
                *exact,
            );
        }
        LocatorBy::Label { text, exact } => {
            push_exact(
                out,
                if ts { "getByLabel" } else { "get_by_label" },
                text,
                *exact,
            );
        }
        LocatorBy::Placeholder { text, exact } => {
            push_exact(
                out,
                if ts {
                    "getByPlaceholder"
                } else {
                    "get_by_placeholder"
                },
                text,
                *exact,
            );
        }
        LocatorBy::AltText { text, exact } => {
            push_exact(
                out,
                if ts {
                    "getByAltText"
                } else {
                    "get_by_alt_text"
                },
                text,
                *exact,
            );
        }
        LocatorBy::Title { text, exact } => {
            push_exact(
                out,
                if ts { "getByTitle" } else { "get_by_title" },
                text,
                *exact,
            );
        }
        LocatorBy::TestId { test_id } => {
            let method = if ts { "getByTestId" } else { "get_by_test_id" };
            let _ = write!(out, ".{method}({})", render_text(form, test_id));
        }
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
        LocatorStep::First => {
            out.push_str(if form == Form::Python {
                ".first"
            } else {
                ".first()"
            });
        }
        LocatorStep::Last => {
            out.push_str(if form == Form::Python {
                ".last"
            } else {
                ".last()"
            });
        }
        LocatorStep::Nth { index } => {
            let _ = write!(out, ".nth({index})");
        }
        LocatorStep::Locator { locator } => {
            if locator.steps.is_empty() {
                write_root(out, form, &locator.selector, locator.by.as_ref());
            } else {
                out.push_str(".locator(");
                write_chain(out, form, LocatorRef::of_query(locator));
                out.push(')');
            }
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
        AriaRole, FrameLocator, Locator, LocatorBy, LocatorFrame, LocatorQuery, LocatorRegex,
        LocatorStep, LocatorText, PageId,
    };
    use rstest::rstest;

    use super::{LocatorRef, MAX_STEPS, render, validate};

    /// A locator renders as the code its caller's form writes, quotes and
    /// escapes included, so an ambiguous target's matches read as that
    /// caller's own code.
    #[rstest]
    #[case::typescript(Form::Typescript, "page.locator('a[title=\"it\\'s\"]').nth(1)")]
    #[case::python(Form::Python, "page.locator(\"a[title=\\\"it's\\\"]\").nth(1)")]
    #[case::rust(Form::Rust, "page.locator(\"a[title=\\\"it's\\\"]\").nth(1)")]
    #[case::cli(Form::Cli, "page.locator(\"a[title=\\\"it's\\\"]\").nth(1)")]
    fn a_target_renders_in_its_callers_form(#[case] form: Form, #[case] rendered: &str) {
        assert_eq!(
            render(form, LocatorRef::plain("a[title=\"it's\"]"), Some(1)),
            rendered
        );
    }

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
    #[case::python_first_last_properties(
        Form::Python,
        vec![LocatorStep::First, LocatorStep::Last],
        None,
        "page.locator(\"li\").first.last"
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
            by: None,
            steps,
            frames: Vec::new(),
        };
        assert_eq!(render(form, LocatorRef::of(&locator), nth), expected);
    }

    #[rstest]
    #[case::ts_role_with_options(
        Form::Typescript,
        LocatorBy::Role {
            role: AriaRole::Button,
            name: Some(LocatorText::Text("Save".to_owned())),
            exact: Some(true),
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: Some(true),
            level: None,
            pressed: None,
            selected: None,
        },
        "page.getByRole('button', { name: 'Save', exact: true, includeHidden: true })"
    )]
    #[case::py_role_with_options(
        Form::Python,
        LocatorBy::Role {
            role: AriaRole::Button,
            name: Some(LocatorText::Text("Save".to_owned())),
            exact: Some(true),
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: Some(true),
            level: None,
            pressed: None,
            selected: None,
        },
        "page.get_by_role(\"button\", name=\"Save\", exact=True, include_hidden=True)"
    )]
    #[case::ts_test_id(
        Form::Typescript,
        LocatorBy::TestId {
            test_id: LocatorText::Text("submit".to_owned()),
        },
        "page.getByTestId('submit')"
    )]
    #[case::py_text_exact(
        Form::Python,
        LocatorBy::Text {
            text: LocatorText::Text("Hello".to_owned()),
            exact: Some(true),
        },
        "page.get_by_text(\"Hello\", exact=True)"
    )]
    fn semantic_constructors_render_in_each_surface_form(
        #[case] form: Form,
        #[case] by: LocatorBy,
        #[case] expected: &str,
    ) {
        let locator = Locator::by(PageId("p1".to_owned()), by);
        assert_eq!(render(form, LocatorRef::of(&locator), None), expected);
    }

    #[test]
    fn validate_rejects_both_selector_and_by() {
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "#btn".to_owned(),
            by: Some(LocatorBy::TestId {
                test_id: LocatorText::Text("btn".to_owned()),
            }),
            steps: Vec::new(),
            frames: Vec::new(),
        };
        let error = validate(LocatorRef::of(&locator)).unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[rstest]
    #[case::unknown_flag("z")]
    #[case::duplicate_flag("ii")]
    #[case::sticky_flag("y")]
    #[case::global_flag("g")]
    #[case::indices_flag("d")]
    #[case::unicode_sets_flag("v")]
    #[case::conflicting_uv("uv")]
    #[case::verbose_flag("x")]
    #[case::ascii_flag("a")]
    #[case::locale_flag("L")]
    fn validate_rejects_invalid_and_duplicate_regex_flags(#[case] flags: &str) {
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            by: None,
            frames: Vec::new(),
            steps: vec![LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "abc".to_owned(),
                    flags: Some(flags.to_owned()),
                })),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: None,
            }],
        };
        let error = validate(LocatorRef::of(&locator)).unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[rstest]
    #[case::look_ahead("(?=abc)")]
    #[case::back_reference("(a)\\1")]
    #[case::invalid_syntax("[unclosed")]
    fn validate_rejects_unsupported_regex_syntax(#[case] pattern: &str) {
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            by: None,
            frames: Vec::new(),
            steps: vec![LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: pattern.to_owned(),
                    flags: Some("i".to_owned()),
                })),
                has_not_text: None,
                has: None,
                has_not: None,
                visible: None,
            }],
        };
        let error = validate(LocatorRef::of(&locator)).unwrap_err();
        assert_eq!(error.code(), "pattern_unsupported");
    }

    #[test]
    fn validate_rejects_excessive_nesting_depth() {
        let mut query = LocatorQuery::new("span");
        for _ in 0..40 {
            query = LocatorQuery {
                selector: "div".to_owned(),
                by: None,
                steps: vec![LocatorStep::Locator {
                    locator: Box::new(query),
                }],
            };
        }
        let locator = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "div".to_owned(),
            by: None,
            steps: query.steps,
            frames: Vec::new(),
        };
        let error = validate(LocatorRef::of(&locator)).unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[test]
    fn validate_enforces_max_steps_boundary() {
        let at_limit = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            by: None,
            steps: vec![LocatorStep::First; MAX_STEPS],
            frames: Vec::new(),
        };
        assert!(validate(LocatorRef::of(&at_limit)).is_ok());

        let over_limit = Locator {
            page_id: PageId("p1".to_owned()),
            selector: "li".to_owned(),
            by: None,
            steps: vec![LocatorStep::First; MAX_STEPS + 1],
            frames: Vec::new(),
        };
        let error = validate(LocatorRef::of(&over_limit)).unwrap_err();
        assert_eq!(error.code(), "invalid_params");
    }

    #[rstest]
    #[case::text_engine("text=Save", "getByText")]
    #[case::role_engine("role=button[name='Save']", "getByRole")]
    #[case::internal_engine("internal:role=button", "getByRole")]
    #[case::css_prefix("css=button.primary", "locator(")]
    #[case::id_prefix("id=submit", "locator(")]
    #[case::testid_prefix("data-testid=submit", "getByTestId")]
    #[case::nth_prefix("nth=0", "nth(")]
    #[case::chain_combinator("div >> button", ".locator(")]
    #[case::chain_with_nth("li >> nth=1", ".locator(")]
    #[case::has_text("button:has-text('Save')", "hasText")]
    #[case::text_pseudo("button:text('Save')", "getByText")]
    #[case::text_is_pseudo("button:text-is('Save')", "exact: true")]
    #[case::visible_pseudo("button:visible", "visible: true")]
    #[case::nth_match_pseudo(":nth-match(button, 1)", "nth(")]
    #[case::light_pseudo("div:light(span)", "locator(")]
    #[case::empty_selector("   ", "locator()")]
    #[case::empty_xpath("xpath=", "xpath=")]
    fn validate_rejects_playwright_selector_engines_chains_and_extensions(
        #[case] selector: &str,
        #[case] expected_fix_fragment: &str,
    ) {
        let error = validate(LocatorRef::plain(selector)).unwrap_err();
        assert_eq!(error.code(), "selector_invalid", "selector={selector}");
        let details = error.details().expect("selector_invalid carries details");
        let fix = details["fix"].as_str().expect("fix string");
        assert!(
            fix.contains(expected_fix_fragment),
            "expected fix for `{selector}` to mention `{expected_fix_fragment}`, got `{fix}`"
        );
    }

    #[rstest]
    #[case::standard_css("button.primary > span")]
    #[case::standard_has("ul li:has(> .badge)")]
    #[case::standard_is(":is(h1, h2).title")]
    #[case::quoted_engine_in_attr("[data-expr=\"text=Save >> :has-text(x)\"]")]
    #[case::quoted_single_in_attr("a[title='role=button >> :visible']")]
    #[case::xpath_double_slash("//button[@id='save-btn']")]
    #[case::xpath_leading_space("  //button[@id='save-btn']")]
    #[case::xpath_parent("..")]
    #[case::xpath_prefix("xpath=//div[text()='Save']")]
    #[case::xpath_prefix_leading_space(" xpath=//div[text()='Save']")]
    fn validate_accepts_standard_css_and_xpath(#[case] selector: &str) {
        assert!(
            validate(LocatorRef::plain(selector)).is_ok(),
            "expected `{selector}` to be accepted"
        );
    }

    #[test]
    fn unparsed_names_xpath_or_css_accurately() {
        let css = super::unparsed(Some("div["), "syntax error");
        assert!(css.message().contains("no CSS selector"));
        let xpath = super::unparsed(Some(" //div["), "invalid xpath");
        assert!(xpath.message().contains("no XPath expression"));
        let xpath_prefix = super::unparsed(Some("xpath=//div["), "invalid xpath");
        assert!(xpath_prefix.message().contains("no XPath expression"));
    }

    #[rstest]
    #[case::ts_plain_frame(
        Form::Typescript,
        vec![LocatorFrame::selector("#frame")],
        "page.frameLocator('#frame').locator('#confirm')"
    )]
    #[case::py_plain_frame(
        Form::Python,
        vec![LocatorFrame::selector("#frame")],
        "page.frame_locator(\"#frame\").locator(\"#confirm\")"
    )]
    #[case::rust_plain_frame(
        Form::Rust,
        vec![LocatorFrame::selector("#frame")],
        "page.frame_locator(\"#frame\").locator(\"#confirm\")"
    )]
    #[case::ts_any_frame(
        Form::Typescript,
        vec![LocatorFrame::Any],
        "page.frameLocator().locator('#confirm')"
    )]
    #[case::py_any_frame(
        Form::Python,
        vec![LocatorFrame::Any],
        "page.frame_locator().locator(\"#confirm\")"
    )]
    #[case::rust_any_frame(
        Form::Rust,
        vec![LocatorFrame::Any],
        "page.frame_locator(None).locator(\"#confirm\")"
    )]
    #[case::ts_composed_content_frame(
        Form::Typescript,
        vec![LocatorFrame::owner(LocatorQuery::by(LocatorBy::Title {
            text: LocatorText::Text("Payment".to_owned()),
            exact: None,
        }))],
        "page.getByTitle('Payment').contentFrame().locator('#confirm')"
    )]
    #[case::py_nested_frames(
        Form::Python,
        vec![LocatorFrame::selector("#outer"), LocatorFrame::selector("#inner")],
        "page.frame_locator(\"#outer\").frame_locator(\"#inner\").locator(\"#confirm\")"
    )]
    fn frame_locators_render_in_each_surface_form(
        #[case] form: Form,
        #[case] frames: Vec<LocatorFrame>,
        #[case] expected: &str,
    ) {
        let locator =
            FrameLocator::from_frames(PageId("p1".to_owned()), frames).locator("#confirm");
        assert_eq!(render(form, LocatorRef::of(&locator), None), expected);
    }

    #[test]
    fn validate_checks_frame_owner_selectors_and_depth() {
        let bad_frame = FrameLocator::new(PageId("p1".to_owned()), "text=Frame").locator("#btn");
        let error = validate(LocatorRef::of(&bad_frame)).unwrap_err();
        assert_eq!(error.code(), "selector_invalid");

        let too_deep = FrameLocator::from_frames(
            PageId("p1".to_owned()),
            vec![LocatorFrame::selector("iframe"); super::MAX_DEPTH + 1],
        )
        .locator("#btn");
        let error = validate(LocatorRef::of(&too_deep)).unwrap_err();
        assert_eq!(error.code(), "invalid_params");

        let valid = FrameLocator::new(PageId("p1".to_owned()), None).locator("#btn");
        assert!(validate(LocatorRef::of(&valid)).is_ok());
    }
}
