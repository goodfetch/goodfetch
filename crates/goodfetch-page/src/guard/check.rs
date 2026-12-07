//! The guard's check and arm as the engine sends and reads it: the script
//! the guard's world calls, the argument it takes, and what it answers
//! (ADR 0019). Pure, so the check-and-arm round trip's benchmark builds the
//! very command the guard sends (ADR 0071).

use std::ops::Deref;
use std::time::Duration;

use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::actions::{InputFile, SelectOption};
use goodfetch_protocol::page::waits::ElementState;
use goodfetch_protocol::page::{LocatorBy, LocatorStep};
use serde::{Deserialize, Serialize};

/// The check and arm, a function the guard's world calls.
pub(crate) const CHECK: &str = include_str!("check.js");

/// Locator resolution helpers bundled with the guard's scripts.
const RESOLVE_JS: &str = include_str!("../locator/resolve.js");

/// The disarm, which says where the gesture landed.
pub(crate) const DISARM: &str = include_str!("disarm.js");

/// The fill of an input whose value a person picks rather than types.
pub(crate) const SET_VALUE: &str = include_str!("set_value.js");

const BUNDLE_PARTS: [&str; 6] = [
    "(() => {",
    RESOLVE_JS,
    CHECK,
    DISARM,
    SET_VALUE,
    "return {check(arg){return check(arg,resolveLocator);},disarm(){return disarm();},setValue(value){return setValue(value);},settled(){}};})()",
];

const fn is_ascii_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r')
}

const fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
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
        || slice_eq(bytes, start, end, b"of")
        || slice_eq(bytes, start, end, b"new")
        || slice_eq(bytes, start, end, b"else")
        || slice_eq(bytes, start, end, b"do")
        || slice_eq(bytes, start, end, b"yield")
        || slice_eq(bytes, start, end, b"await")
}

/// Whether the next `/` outside strings, templates, and comments starts a
/// regular expression literal or is a division operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlashRole {
    Regex,
    Division,
}

/// Single-pass JavaScript compactor shared by compile-time length calculation
/// (`out: None`) and static buffer emission (`out: Some(buf)`). Strips comments
/// and redundant whitespace outside string, template, and regex literals while
/// preserving every newline where JavaScript ASI could fire.
struct JsCompactor<'a> {
    out: Option<&'a mut [u8]>,
    len: usize,
    prev: u8,
    prev2: u8,
    pending_space: bool,
    pending_nl: bool,
    slash: SlashRole,
}

impl<'a> JsCompactor<'a> {
    const fn new(out: Option<&'a mut [u8]>) -> Self {
        Self {
            out,
            len: 0,
            prev: 0,
            prev2: 0,
            pending_space: false,
            pending_nl: false,
            slash: SlashRole::Regex,
        }
    }

    const fn push(&mut self, byte: u8) {
        if let Some(ref mut buf) = self.out {
            buf[self.len] = byte;
        }
        self.len += 1;
        self.prev2 = self.prev;
        self.prev = byte;
    }

    const fn flush_sep(&mut self, next: u8) {
        if self.len > 0 {
            if self.pending_nl {
                let no_asi_after = matches!(
                    self.prev,
                    b';' | b'{' | b',' | b'(' | b'[' | b':' | b'?' | b'='
                ) || (self.prev2 == b'&' && self.prev == b'&')
                    || (self.prev2 == b'|' && self.prev == b'|')
                    || (self.prev2 == b'?' && self.prev == b'?')
                    || (self.prev2 == b'=' && self.prev == b'>');
                let no_asi_before = matches!(next, b'}' | b')' | b']');
                if no_asi_after || no_asi_before {
                    if needs_space(self.prev, next) {
                        self.push(b' ');
                    }
                } else {
                    self.push(b'\n');
                }
            } else if self.pending_space && needs_space(self.prev, next) {
                self.push(b' ');
            }
        }
        self.pending_space = false;
        self.pending_nl = false;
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
        cursor
    }

    const fn copy_template(&mut self, bytes: &[u8], mut cursor: usize) -> usize {
        self.push(b'`');
        cursor += 1;
        let mut expr_depth: usize = 0;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if expr_depth == 0 {
                self.push(byte);
                cursor += 1;
                if byte == b'\\' && cursor < bytes.len() {
                    self.push(bytes[cursor]);
                    cursor += 1;
                } else if byte == b'$' && cursor < bytes.len() && bytes[cursor] == b'{' {
                    self.push(b'{');
                    cursor += 1;
                    expr_depth = 1;
                } else if byte == b'`' {
                    break;
                }
            } else if byte == b'\'' || byte == b'"' {
                cursor = self.copy_quoted(bytes, cursor, byte);
            } else if byte == b'`' {
                cursor = self.copy_template(bytes, cursor);
            } else {
                self.push(byte);
                cursor += 1;
                if byte == b'{' {
                    expr_depth += 1;
                } else if byte == b'}' {
                    expr_depth -= 1;
                }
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
        cursor
    }

    const fn write_part(&mut self, bytes: &[u8]) {
        let mut cursor = 0;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if is_ascii_space(byte) {
                self.pending_space = true;
                cursor += 1;
            } else if byte == b'\n' {
                self.pending_nl = true;
                cursor += 1;
            } else if byte == b'/' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'/' {
                cursor += 2;
                while cursor < bytes.len() && bytes[cursor] != b'\n' {
                    cursor += 1;
                }
            } else if byte == b'/' && cursor + 1 < bytes.len() && bytes[cursor + 1] == b'*' {
                cursor += 2;
                let mut saw_nl = false;
                while cursor + 1 < bytes.len()
                    && !(bytes[cursor] == b'*' && bytes[cursor + 1] == b'/')
                {
                    if bytes[cursor] == b'\n' {
                        saw_nl = true;
                    }
                    cursor += 1;
                }
                if cursor + 1 < bytes.len() {
                    cursor += 2;
                }
                if saw_nl {
                    self.pending_nl = true;
                } else {
                    self.pending_space = true;
                }
            } else if byte == b'\'' || byte == b'"' {
                self.flush_sep(byte);
                cursor = self.copy_quoted(bytes, cursor, byte);
                self.slash = SlashRole::Division;
            } else if byte == b'`' {
                self.flush_sep(byte);
                cursor = self.copy_template(bytes, cursor);
                self.slash = SlashRole::Division;
            } else if byte == b'/' && matches!(self.slash, SlashRole::Regex) {
                self.flush_sep(byte);
                cursor = self.copy_regex(bytes, cursor);
                self.slash = SlashRole::Division;
            } else if is_ident_byte(byte) {
                self.flush_sep(byte);
                let start = cursor;
                while cursor < bytes.len() && is_ident_byte(bytes[cursor]) {
                    self.push(bytes[cursor]);
                    cursor += 1;
                }
                self.slash = if is_regex_prefix_keyword(bytes, start, cursor) {
                    SlashRole::Regex
                } else {
                    SlashRole::Division
                };
            } else if (byte == b'+' || byte == b'-')
                && cursor + 1 < bytes.len()
                && bytes[cursor + 1] == byte
            {
                self.flush_sep(byte);
                self.push(byte);
                self.push(byte);
                cursor += 2;
                self.slash = SlashRole::Division;
            } else {
                self.flush_sep(byte);
                self.push(byte);
                cursor += 1;
                self.slash = if matches!(byte, b')' | b']' | b'}' | b'.') {
                    SlashRole::Division
                } else {
                    SlashRole::Regex
                };
            }
        }
    }
}

pub(super) const fn compact_bundle_into(parts: &[&str], out: Option<&mut [u8]>) -> usize {
    let mut compactor = JsCompactor::new(out);
    let mut part_idx = 0;
    while part_idx < parts.len() {
        if part_idx > 0 {
            compactor.pending_nl = true;
        }
        compactor.write_part(parts[part_idx].as_bytes());
        part_idx += 1;
    }
    compactor.len
}

const fn build_compacted_bundle<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut out = [0u8; N];
    let written = compact_bundle_into(parts, Some(&mut out));
    assert!(written == N);
    out
}

const GUARD_BUNDLE_LEN: usize = compact_bundle_into(&BUNDLE_PARTS, None);
static GUARD_BUNDLE_BYTES: [u8; GUARD_BUNDLE_LEN] = build_compacted_bundle(&BUNDLE_PARTS);

/// Compile-time compacted guard installer script stored in static read-only
/// memory so bundle installation allocates zero heap memory for the source.
pub(crate) struct GuardBundle(&'static str);

impl Deref for GuardBundle {
    type Target = str;

    fn deref(&self) -> &str {
        self.0
    }
}

/// One-time installer expression evaluated once per guard world context
/// (`Runtime.evaluate`, `returnByValue: false`), returning a remote-object
/// bundle holding `check`, `disarm`, `setValue`, and `settled` so no action
/// check, disarm, picked fill, or press resends script source (ADR 0140's
/// C3, #1893, cases C3-1..C3-5).
pub(crate) static GUARD_BUNDLE: GuardBundle =
    GuardBundle(match std::str::from_utf8(&GUARD_BUNDLE_BYTES) {
        Ok(source) => source,
        Err(_) => panic!("invariant: compacted guard bundle is valid UTF-8"),
    });

/// Short invocation stub called on the kept guard bundle handle (`objectId`).
pub(crate) const CALL_CHECK: &str = "function(arg){return this.check(arg)}";

/// The events of a click/dblclick/right-click the interception listener checks.
pub(crate) const CLICK_EVENTS: [&str; 7] = [
    "pointerdown",
    "mousedown",
    "pointerup",
    "mouseup",
    "click",
    "dblclick",
    "contextmenu",
];

/// The events of a hover the interception listener checks.
pub(crate) const HOVER_EVENTS: [&str; 4] =
    ["pointermove", "mousemove", "pointerenter", "mouseenter"];

/// The events of a touch tap the interception listener checks.
pub(crate) const TAP_EVENTS: [&str; 5] = [
    "touchstart",
    "touchend",
    "pointerdown",
    "pointerup",
    "click",
];

/// The events of a drag start the interception listener checks.
pub(crate) const DRAG_SOURCE_EVENTS: [&str; 2] = ["pointerdown", "mousedown"];

/// What a check looks at.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target<'a> {
    /// A locator (root selector, optional `getBy*` constructor, and optional ordered steps).
    Locator(&'a str, Option<&'a LocatorBy>, &'a [LocatorStep]),
    /// The element another engine script put in the world's registry of
    /// guard targets under this handle.
    Handle(u64),
}

/// Optional extra payload carried on a guard check argument.
#[derive(Clone, Copy, Default)]
pub(crate) struct CheckExtras<'a> {
    /// Whether `force` (`action.force`) skips actionability checks and replay
    /// while keeping uniqueness and target-kind checks.
    pub(crate) force: bool,
    /// Events the interception listener watches for pointer actions.
    pub(crate) events: &'static [&'static str],
    /// Option matchers for `locator.select_option`.
    pub(crate) options: Option<&'a [SelectOption]>,
    /// Files for `locator.set_input_files`.
    pub(crate) files: Option<&'a [InputFile]>,
}

/// Borrowed wire payload for `check.js` action checks, serialized directly into
/// CDP JSON without allocating an intermediate `serde_json::Value` tree.
#[derive(Serialize)]
pub(crate) struct CheckArgument<'a> {
    action: &'a str,
    events: &'static [&'static str],
    slice: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    human_scroll: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'a [SelectOption]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<&'a [InputFile]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_id_attribute: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selector: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'a LocatorBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<&'a [LocatorStep]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<u64>,
}

/// Borrowed wire payload for `check.js` locator wait and non-waiting question
/// checks, serialized directly into CDP JSON without an intermediate
/// `serde_json::Value`.
#[derive(Serialize)]
pub(crate) struct WaitArgument<'a> {
    selector: &'a str,
    action: &'a str,
    slice: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'a LocatorBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<&'a [LocatorStep]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_id_attribute: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<u64>,
}

/// The check's argument: its target, the kind of action, which decides the
/// conditions (`pointer`, `text`, `fill`, `clear`, `hover`, `tap`, `check`,
/// `uncheck`, `select_option`, `select_text`, `set_input_files`, `focus`,
/// `blur`, `scroll_into_view_if_needed`, `drag_source`, `drag_target`, or
/// `scroll`), how long it may wait in the page before it answers, whether an
/// off-screen target should ask the engine to scroll with wheel notches
/// instead of teleporting into view, the page's configured
/// `locator.test_id_attribute`, and action-specific options.
pub(crate) fn argument<'a>(
    target: Target<'a>,
    kind: &'a str,
    slice: Duration,
    human_scroll: bool,
    test_id_attribute: &'a str,
    extras: CheckExtras<'a>,
) -> CheckArgument<'a> {
    let events = if extras.events.is_empty() {
        &CLICK_EVENTS[..]
    } else {
        extras.events
    };
    let (selector, by, steps, handle) = match target {
        Target::Locator(selector, by, steps) => (
            Some(selector),
            by,
            (!steps.is_empty()).then_some(steps),
            None,
        ),
        Target::Handle(handle) => (None, None, None, Some(handle)),
    };
    CheckArgument {
        action: kind,
        events,
        slice: u64::try_from(slice.as_millis()).unwrap_or(u64::MAX),
        human_scroll,
        force: extras.force,
        options: extras.options,
        files: extras.files,
        test_id_attribute: (test_id_attribute
            != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
            .then_some(test_id_attribute),
        selector,
        by,
        steps,
        handle,
    }
}

/// A locator wait's check's argument: the locator, the state its matches are
/// waited for in (`attached`, `detached`, `visible`, `hidden` or `count`
/// within `min` and `max`), how long it may wait in the page before it
/// answers, and the page's configured `locator.test_id_attribute`.
pub(crate) fn wait_argument<'a>(
    (selector, by, steps): (&'a str, Option<&'a LocatorBy>, &'a [LocatorStep]),
    state: &'a str,
    (min, max): (Option<u64>, Option<u64>),
    slice: Duration,
    test_id_attribute: &'a str,
) -> WaitArgument<'a> {
    WaitArgument {
        selector,
        action: state,
        slice: u64::try_from(slice.as_millis()).unwrap_or(u64::MAX),
        by,
        steps: (!steps.is_empty()).then_some(steps),
        test_id_attribute: (test_id_attribute
            != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
            .then_some(test_id_attribute),
        min,
        max,
    }
}

const fn default_width() -> f64 {
    1280.0
}

const fn default_height() -> f64 {
    720.0
}

/// What one check saw.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Seen {
    /// A pointer action's target is ready, the interception listener
    /// armed (unless `forced` is true), at the point to press.
    Armed {
        /// The point's distance from the viewport's left, in CSS pixels.
        x: f64,
        /// Its distance from the viewport's top.
        y: f64,
        /// The viewport's width, in CSS pixels.
        #[serde(default = "default_width")]
        width: f64,
        /// The viewport's height, in CSS pixels.
        #[serde(default = "default_height")]
        height: f64,
        /// Whether the action ran under `force` (or is a drop target) so no
        /// interception listener was armed and no disarm/replay runs.
        #[serde(default)]
        forced: bool,
    },
    /// A pointer action's target lies outside the viewport under
    /// human-like input: scroll by `(dx, dy)` using wheel notches first.
    Scroll {
        dx: f64,
        dy: f64,
        #[serde(default = "default_width")]
        width: f64,
        #[serde(default = "default_height")]
        height: f64,
    },
    /// A text action's target is ready and has the focus, its text
    /// selected for `fill`/`clear`.
    Focused {
        /// For `fill`/`clear`, whether the target is an input whose value a
        /// person picks rather than types, which the guard sets.
        #[serde(default)]
        set_value: bool,
        /// For `fill`/`press_sequentially`, whether the target is a password
        /// input (`<input type="password">`), read from the same check with no
        /// extra CDP command (ADR 0006, ticket #2447).
        #[serde(default)]
        password: bool,
        /// The URL of the frame that owns the focused element, read from the
        /// same check with no extra CDP command so a Secret placeholder checks
        /// its bound domains against the target frame's origin (ADR 0092).
        #[serde(default)]
        frame_url: String,
    },
    /// A scroll's target, the last match, is visible and was scrolled to
    /// the top of the view.
    Scrolled,
    /// An in-page action (`focus`, `blur`, `scroll_into_view_if_needed`,
    /// `select_text`, `set_input_files`, or idempotent `check`/`uncheck`)
    /// completed inside the check call.
    Done,
    /// `select_option` selected its requested options and returned the values
    /// of every currently selected option.
    Selected {
        /// Selected `<option>` values in document order.
        values: Vec<String>,
    },
    /// The matched element (after following `<label>` when the action follows
    /// it) is of the wrong kind for this action: fails at once with
    /// `target_unsupported` (ADR 0085).
    Unsupported {
        /// What element kind the action accepts.
        accepts: String,
        /// The element that matched, described as its opening tag and text start.
        found: String,
    },
    /// A locator wait's matches are in the state it waits for.
    Ready {
        /// For `count`, how many elements matched.
        count: Option<u64>,
    },
    /// A non-waiting boolean question's immediate answer (`is_visible`,
    /// `is_hidden`).
    Answer {
        /// The boolean answer.
        value: bool,
    },
    /// A non-waiting count question's immediate answer (`count_now`).
    Count {
        /// How many elements matched.
        count: u64,
    },
    /// It is not, at the step `step`.
    Waiting {
        /// The condition that did not hold, such as `visible` or `unique`.
        step: Step,
        /// What the page showed instead.
        observed: String,
        /// Every element that matched, when there were several.
        #[serde(default)]
        matches: Vec<String>,
    },
    /// A selector or pattern in the locator could not be parsed by the page.
    Invalid {
        /// The selector that failed to parse, when the failure came from CSS.
        #[serde(default)]
        selector: Option<String>,
        /// The page's own words.
        message: String,
    },
}

impl Seen {
    /// A wait at `step`, the page showing `observed`, listing no matches.
    pub(crate) fn waiting(step: Step, observed: impl Into<String>) -> Self {
        Self::Waiting {
            step,
            observed: observed.into(),
            matches: Vec::new(),
        }
    }
}

/// A condition the check waits on, by the name `check.js` gives it: a step
/// it names otherwise does not read, so the script and the guard cannot
/// part on a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    /// A count wait's matches are not as many as its bounds allow.
    Count,
    /// A `detached` wait still matches.
    Detached,
    /// More than one element matches.
    Unique,
    /// A `hidden` wait's match is visible.
    Hidden,
    /// Nothing matches.
    Attached,
    /// The match is not visible.
    Visible,
    /// The match is disabled.
    Enabled,
    /// The match is not editable.
    Editable,
    /// The match is moving.
    Stable,
    /// Another element would receive the event.
    ReceivesEvents,
}

impl Step {
    /// The step a locator's wait for `state` waits at.
    pub(crate) fn waiting_for(state: ElementState) -> Self {
        match state {
            ElementState::Attached => Self::Attached,
            ElementState::Detached => Self::Detached,
            ElementState::Visible => Self::Visible,
            ElementState::Hidden => Self::Hidden,
        }
    }

    /// Its name, as `check.js` gives it.
    pub(crate) fn as_str(self) -> &'static str {
        goodfetch_protocol::wire_name::of(&self)
    }

    /// What a call that waited for this check to pass waited for, as its
    /// `deadline_exceeded` names it.
    pub(crate) fn waited_for(self) -> WaitedFor {
        match self {
            Self::Count => WaitedFor::TARGET_COUNT,
            Self::Detached => WaitedFor::TARGET_DETACHED,
            Self::Unique => WaitedFor::TARGET_UNIQUE,
            Self::Hidden => WaitedFor::TARGET_HIDDEN,
            Self::Attached => WaitedFor::TARGET_ATTACHED,
            Self::Visible => WaitedFor::TARGET_VISIBLE,
            Self::Enabled => WaitedFor::TARGET_ENABLED,
            Self::Editable => WaitedFor::TARGET_EDITABLE,
            Self::Stable => WaitedFor::TARGET_STABLE,
            Self::ReceivesEvents => WaitedFor::TARGET_RECEIVES_EVENTS,
        }
    }
}
