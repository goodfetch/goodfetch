//! The guard's check and arm as the engine sends and reads it: the script
//! the guard's world calls, the argument it takes, and what it answers
//! (ADR 0019). Pure, so the check-and-arm round trip's benchmark builds the
//! very command the guard sends (ADR 0071).

#[path = "compact.rs"]
pub(super) mod compact;

use std::ops::Deref;
use std::time::Duration;

use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::page::actions::SelectOption;
use goodfetch_protocol::page::waits::ElementState;
use goodfetch_protocol::page::{LocatorBy, LocatorStep};
use serde::{Deserialize, Serialize};

use self::compact::{build_compacted_bundle, compact_bundle_into};

/// The check and arm, a function the guard's world calls.
pub(crate) const CHECK: &str = include_str!("check.js");

/// Locator resolution helpers bundled with the guard's scripts.
const RESOLVE_JS: &str = include_str!("../locator/resolve.js");

/// Prototype-safe `document.cookie` / `localStorage` baseline snapshot & diff
/// helpers bundled into `GUARD_BUNDLE` (0 extra `C3.script_sends`; #1615).
/// Fails closed (`true`) when the baseline is absent (`undefined`), unreadable
/// (`null`), or on an opaque origin (`location.origin === "null"`).
pub(crate) const STATE_JS: &str = r#"const _SK=Symbol.for("goodfetch.guard.state");
function _ss(){try{const o=location.origin;if(!o||o==="null")return null;return JSON.stringify([o,document.cookie,Object.entries(localStorage).sort((x,y)=>x[0]<y[0]?-1:1)]);}catch{return null;}}
function _sd(b){if(!arguments.length){b=globalThis[_SK];delete globalThis[_SK];}if(b===null||b===undefined)return true;const c=_ss();return c===null||b!==c;}"#;

/// The disarm source bundled into `GUARD_BUNDLE`.
const DISARM_JS: &str = include_str!("disarm.js");

/// The fill of an input whose value a person picks rather than types.
pub(crate) const SET_VALUE: &str = include_str!("set_value.js");

const BUNDLE_PARTS: [&str; 7] = [
    "(() => {",
    RESOLVE_JS,
    STATE_JS,
    CHECK,
    DISARM_JS,
    SET_VALUE,
    "return {check(arg){return check(arg,resolveLocator);},disarm(){return disarm();},setValue(value){return setValue(value);},settled(){return _sd()?{state_changed:true}:undefined;},resolve:resolveLocator};})()",
];

const GUARD_BUNDLE_LEN: usize = compact_bundle_into(&BUNDLE_PARTS, None);
static GUARD_BUNDLE_BYTES: [u8; GUARD_BUNDLE_LEN] = build_compacted_bundle(&BUNDLE_PARTS);

const STANDALONE_DISARM_PARTS: [&str; 4] =
    ["function(){", STATE_JS, DISARM_JS, "return disarm();}"];
const STANDALONE_DISARM_LEN: usize = compact_bundle_into(&STANDALONE_DISARM_PARTS, None);
static STANDALONE_DISARM_BYTES: [u8; STANDALONE_DISARM_LEN] =
    build_compacted_bundle(&STANDALONE_DISARM_PARTS);

const STANDALONE_SETTLED_PARTS: [&str; 3] = [
    "function(){",
    STATE_JS,
    "return _sd()?{state_changed:true}:undefined;}",
];
const STANDALONE_SETTLED_LEN: usize = compact_bundle_into(&STANDALONE_SETTLED_PARTS, None);
static STANDALONE_SETTLED_BYTES: [u8; STANDALONE_SETTLED_LEN] =
    build_compacted_bundle(&STANDALONE_SETTLED_PARTS);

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

/// Standalone disarm function bundling `STATE_JS` (`_sd`) for
/// `ActiveGuardTarget::Context` calls outside a kept guard bundle (#1615).
pub(crate) static DISARM: GuardBundle =
    GuardBundle(match std::str::from_utf8(&STANDALONE_DISARM_BYTES) {
        Ok(source) => source,
        Err(_) => panic!("invariant: compacted standalone disarm is valid UTF-8"),
    });

/// Standalone post-input state diff function bundling `STATE_JS` (`_sd`) for
/// `ActiveGuardTarget::Context` calls outside a kept guard bundle (#1615).
pub(crate) static STANDALONE_SETTLED: GuardBundle =
    GuardBundle(match std::str::from_utf8(&STANDALONE_SETTLED_BYTES) {
        Ok(source) => source,
        Err(_) => panic!("invariant: compacted standalone settled is valid UTF-8"),
    });

/// Short invocation stub called on the kept guard bundle handle (`objectId`).
pub(crate) const CALL_CHECK: &str = "function(arg){return this.check(arg)}";

/// Invocation helper resolving a frame owner element (`<iframe>`/`<frame>`)
/// against the current frame's kept guard bundle (`this.resolve`,
/// `returnByValue: false`), keeping multi-match tokens lazily on `this.fm`.
pub(crate) const CALL_FRAME_OWNER: &str = r#"function({selector:s,by,steps:st,test_id_attribute:ta,keep_matches:km}){let f;try{f=this.resolve(document,s,st,void 0,by,ta);}catch(e){return JSON.stringify({state:"invalid",selector:e?.goodfetchSelector??null,message:String(e?.message??e)});}if(!f.length)return null;if(f.length===1)return f[0];const d=e=>`<${e.localName}${[...e.attributes].filter(a=>a.name!=="style").map(a=>a.value?` ${a.name}="${a.value.length>50?a.value.slice(0,49)+"…":a.value}"`:` ${a.name}`).join("")}>`;let k=null;if(km){const m=this.fm||(this.fm=new Map());k=this.ft=(this.ft||0)+1;m.set(k,{f,t:setTimeout(()=>m.delete(k),3e4)});}return JSON.stringify({state:"many",count:f.length,token:k,matches:f.map(d)});}"#;

/// Invocation helper returning one element of a tokenized multi-match
/// `CALL_FRAME_OWNER` call (`returnByValue: false`), releasing the token on
/// the last index.
pub(crate) const CALL_FRAME_MATCH_AT: &str = "function({token:k,index:i,release:r}){const m=this.fm,e=m?.get(k);if(!e)return null;if(r){clearTimeout(e.t);m.delete(k);}return e.f[i]??null;}";

/// The events of a click/dblclick/middle-click/right-click the interception listener checks.
pub(crate) const CLICK_EVENTS: [&str; 8] = [
    "pointerdown",
    "mousedown",
    "pointerup",
    "mouseup",
    "click",
    "auxclick",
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

/// Semantic identity of a verified target control (role, action name, tag, and
/// control type) carried across protected observations so a post-verification
/// substitution (such as Save mutating to Delete) is never activated (ADR 0019).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetIdentity {
    pub(crate) tag: String,
    pub(crate) role: Option<String>,
    pub(crate) r#type: String,
    pub(crate) name: String,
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
    /// Number of files for `locator.set_input_files` (for checking `multiple`
    /// before staging via `DOM.setFileInputFiles`).
    pub(crate) file_count: Option<usize>,
    /// Deterministic normalized truncated 2D Gaussian click-offset candidates
    /// tested inside the single guard check for human-like pointer actions.
    pub(crate) click_offsets: Option<&'a [[f64; 2]]>,
    /// Verified semantic identity locked after the first protected verification
    /// in an action attempt; subsequent checks reject a materially different
    /// substitute (ADR 0019).
    pub(crate) expected_identity: Option<&'a TargetIdentity>,
    /// Return immediately when `step === "attached"` (no element matched in
    /// this isolated root/frame) while still waiting for stability if matched.
    pub(crate) fast_miss: bool,
    /// Preserve an existing pre-scroll state stash (`world[_SK]`) across the
    /// follow-up check after `human::scroll` so `onscroll` mutations stay
    /// visible to the final inline state diff (#1615).
    pub(crate) preserve_stash: bool,
}

/// Borrowed wire payload for `check.js` action checks, serialized directly into
/// CDP JSON without allocating an intermediate `serde_json::Value` tree.
#[derive(Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CDP wire payload mirrors check.js boolean option flags omitted when false"
)]
pub(crate) struct CheckArgument<'a> {
    action: &'a str,
    events: &'static [&'static str],
    slice: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    human_scroll: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    click_offsets: Option<&'a [[f64; 2]]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'a [SelectOption]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_identity: Option<&'a TargetIdentity>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    fast_miss: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    preserve_stash: bool,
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

/// Borrowed wire payload for `frameOwner` on the guard bundle.
#[derive(Serialize)]
pub(crate) struct FrameOwnerArgument<'a> {
    selector: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'a LocatorBy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<&'a [LocatorStep]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_id_attribute: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keep_matches: bool,
}

/// Wire payload for `frameMatchAt` on the guard bundle.
#[derive(Serialize)]
pub(crate) struct FrameMatchAtArgument {
    pub(crate) token: u64,
    pub(crate) index: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) release: bool,
}

/// Borrowed selector, optional `getBy*` constructor, and chained steps
/// targeting elements inside a single frame.
#[derive(Clone, Copy)]
pub(crate) struct LocatorQueryRef<'a> {
    pub(crate) selector: &'a str,
    pub(crate) by: Option<&'a LocatorBy>,
    pub(crate) steps: &'a [LocatorStep],
}

impl<'a> LocatorQueryRef<'a> {
    pub(crate) const fn new(
        selector: &'a str,
        by: Option<&'a LocatorBy>,
        steps: &'a [LocatorStep],
    ) -> Self {
        Self {
            selector,
            by,
            steps,
        }
    }
}

/// Inclusive match-count bounds for a `count` locator wait.
#[derive(Clone, Copy, Default)]
pub(crate) struct WaitBounds {
    pub(crate) min: Option<u64>,
    pub(crate) max: Option<u64>,
}

impl WaitBounds {
    pub(crate) const fn new(min: Option<u64>, max: Option<u64>) -> Self {
        Self { min, max }
    }
}

/// Builds the argument for resolving a frame owner element (`LocatorQuery`) in
/// the current frame's guard bundle.
pub(crate) fn frame_owner_argument<'a>(
    locator: LocatorQueryRef<'a>,
    test_id_attribute: &'a str,
    keep_matches: bool,
) -> FrameOwnerArgument<'a> {
    FrameOwnerArgument {
        selector: locator.selector,
        by: locator.by,
        steps: (!locator.steps.is_empty()).then_some(locator.steps),
        test_id_attribute: (test_id_attribute
            != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
            .then_some(test_id_attribute),
        keep_matches,
    }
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
        click_offsets: extras.click_offsets,
        force: extras.force,
        options: extras.options,
        file_count: extras.file_count,
        expected_identity: extras.expected_identity,
        fast_miss: extras.fast_miss,
        preserve_stash: extras.preserve_stash,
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
    locator: LocatorQueryRef<'a>,
    state: &'a str,
    bounds: WaitBounds,
    slice: Duration,
    test_id_attribute: &'a str,
) -> WaitArgument<'a> {
    WaitArgument {
        selector: locator.selector,
        action: state,
        slice: u64::try_from(slice.as_millis()).unwrap_or(u64::MAX),
        by: locator.by,
        steps: (!locator.steps.is_empty()).then_some(locator.steps),
        test_id_attribute: (test_id_attribute
            != goodfetch_protocol::page::DEFAULT_TEST_ID_ATTRIBUTE)
            .then_some(test_id_attribute),
        min: bounds.min,
        max: bounds.max,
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
        /// Verified semantic identity captured when armed in protected mode.
        #[serde(default)]
        identity: Option<TargetIdentity>,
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
        /// Main-viewport wheel anchor `(x, y)` when scrolling inside a child
        /// frame; when `None`, `wheel_plan` chooses the cursor-anchored
        /// main-viewport position.
        #[serde(skip)]
        anchor: Option<(f64, f64)>,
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
    /// `select_text`, or idempotent `check`/`uncheck`) completed inside the
    /// check call.
    Done {
        /// Whether `document.cookie` or `localStorage` mutated during the action.
        #[serde(default)]
        state_changed: bool,
    },
    /// `set_input_files` verified its `<input type="file">` control is unique,
    /// kind-compatible and enabled (unless forced), and stashed it in the
    /// guard world for `DOM.setFileInputFiles`.
    FileInputReady,
    /// `select_option` selected its requested options and returned the values
    /// of every currently selected option.
    Selected {
        /// Selected `<option>` values in document order.
        values: Vec<String>,
        /// Whether `document.cookie` or `localStorage` mutated during `change`.
        #[serde(default)]
        state_changed: bool,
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
