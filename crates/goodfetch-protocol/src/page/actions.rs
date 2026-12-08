//! Playwright's remaining locator actions (ADRs 0019, 0023, 0085 and 0092):
//! `dblclick`, `tap`, `hover`, `check`, `uncheck`, `set_checked`, `drag_to`,
//! `clear`, `press_sequentially`, `select_option`, `select_text`,
//! `set_input_files`, `focus`, `blur` and `scroll_into_view_if_needed`.
//!
//! Together with `locator.click`, `locator.fill` and `locator.press`, these
//! complete the 18-action Playwright locator set. Every action runs through
//! the guard, fails at once with `target_unsupported` on an element of the
//! wrong kind (after following a `<label>` to its control where the action
//! follows it), and supports `force` (`action.force`) to skip actionability
//! checks and replay while keeping uniqueness and marking Provenance unguarded.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::files::UploadId;
use super::input::{MouseButton, input as acted_operation};
use super::{ARRIVED_IN, Locator};
use crate::catalog::{Operation, OperationClass, OperationKind, Reach, Stability, schema_of};

/// What `locator.dblclick` takes: the locator, optional mouse button, optional
/// press/release delay, and `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DblclickParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The mouse button; none for the left button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub button: Option<MouseButton>,
    /// The milliseconds the button stays down at each click and between the
    /// two clicks; none for no wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delay: Option<u64>,
    /// Whether to skip actionability checks and interception replay while
    /// keeping uniqueness, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What a locator action taking only `locator` and optional `force` takes
/// (`tap`, `hover`, `check`, `uncheck`, `clear`, `select_text`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForceLocatorParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// Whether to skip actionability checks and interception replay while
    /// keeping uniqueness, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What `locator.set_checked` takes: the locator, the desired checked state,
/// and optional `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCheckedParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// Whether the control should end checked (`true`) or unchecked (`false`).
    #[schemars(extend("arrived_in" = "0.1"))]
    pub checked: bool,
    /// Whether to skip actionability checks and interception replay while
    /// keeping uniqueness, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What `locator.drag_to` takes: the source locator, the drop target locator
/// on the same page, and optional `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DragToParams {
    /// The source locator to drag.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The destination locator on the same page to drop onto.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub target: Locator,
    /// Whether to skip actionability checks and interception replay while
    /// keeping uniqueness, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What `locator.press_sequentially` takes: the locator, the text or Secret
/// placeholder name to type character by character, optional per-key delay,
/// and optional `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressSequentiallyParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The text typed one character at a time; empty when `secret` is given.
    #[schemars(extend("arrived_in" = "0.1", "secret_field" = "secret"))]
    pub text: String,
    /// A Secret placeholder name bound in `secrets.placeholders` (ADR 0092):
    /// resolved at the moment of use only when the target field's frame is on
    /// the placeholder's bound domains and no other code may read the browser.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1", "catalog_only" = true))]
    pub secret: Option<String>,
    /// The milliseconds between each key going down and coming up; none for
    /// no wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub delay: Option<u64>,
    /// Whether to skip actionability checks while keeping uniqueness, marking
    /// the action unguarded in Provenance (ADRs 0023 and 0085); absent falls
    /// back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// One `<option>` matcher passed to `locator.select_option` (ADR 0085):
/// matches by `value`, visible `label`, or zero-based `index`. Pass at least
/// one field; passing none fails with `invalid_params`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectOption {
    /// Match an `<option>` whose `value` attribute equals this string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub value: Option<String>,
    /// Match an `<option>` whose label equals this string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub label: Option<String>,
    /// Match the `<option>` at this zero-based index in `select.options`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub index: Option<u32>,
}

/// What `locator.select_option` takes: the locator, the options to select,
/// and optional `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectOptionParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The options to select (by `value`, `label`, or `index`); an empty list
    /// clears the selection.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub values: Vec<SelectOption>,
    /// Whether to skip visibility and enabled checks while keeping uniqueness
    /// and target-kind validation, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What `locator.select_option` answers: the `value` strings of every
/// `<option>` selected after the call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectedOptions {
    /// The selected option values, in document order.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub values: Vec<String>,
}

/// One file passed to `locator.set_input_files` or `file_chooser.set_files`
/// (ADRs 0056 and 0085): pass exactly one of `upload_id` (a file streamed into
/// the Run's directory with `run.upload_file`), `path` (a file on the engine's
/// machine, refused on a Daemon with accounts), or `name` + `content_base64`
/// (an in-memory file).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputFile {
    /// Handle of a file streamed into the Run's directory by `run.upload_file`
    /// (works through any engine: Attached, Daemon, Daemon with accounts or
    /// remote).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub upload_id: Option<UploadId>,
    /// Path to a file on the engine's machine (allowed only on an engine
    /// without accounts; refused on a Daemon with accounts or an Exposed
    /// Daemon, ADR 0056).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub path: Option<String>,
    /// The file name exposed on `File.name` (e.g. `"report.txt"`), required
    /// for an in-memory file (`content_base64`) and optional to override the
    /// name of a `path` upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub name: Option<String>,
    /// Optional MIME type metadata (e.g. `"text/plain"`). Chromium's
    /// `DOM.setFileInputFiles` infers `File.type` from the staged file name's
    /// extension rather than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub mime_type: Option<String>,
    /// The file's bytes encoded in standard Base64 (RFC 4648) for an in-memory
    /// file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub content_base64: Option<String>,
}

/// What `locator.set_input_files` takes: the locator, the files to attach
/// (empty to clear), and optional `force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInputFilesParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
    /// The files to set on the `<input type="file">`; an empty list clears the
    /// selected files. Passing more than one file to an input without
    /// `multiple` fails at once with `target_unsupported`.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub files: Vec<InputFile>,
    /// Whether to skip the enabled check while keeping uniqueness and
    /// target-kind validation, marking the action unguarded in Provenance
    /// (ADRs 0023 and 0085); absent falls back to `action.force`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("arrived_in" = "0.1"))]
    pub force: Option<bool>,
}

/// What `locator.focus`, `locator.blur` and
/// `locator.scroll_into_view_if_needed` take: the locator alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocatorActionParams {
    /// The locator.
    #[schemars(extend("arrived_in" = "0.1"))]
    pub locator: Locator,
}

/// `locator.dblclick`.
pub const LOCATOR_DBLCLICK: Operation = acted_operation(
    "locator.dblclick",
    "Double-clicks the element the locator matches once it is unique, visible, enabled, stable and receiving the gesture (the guard, ADR 0019), replaying if intercepted until `timeout.action` passes; `force` skips checks and replay while keeping uniqueness (ADR 0085).",
    schema_of::<DblclickParams>,
);

/// `locator.tap`.
pub const LOCATOR_TAP: Operation = acted_operation(
    "locator.tap",
    "Taps the element the locator matches with one touch once it is unique, visible, enabled, stable and receiving the tap (the guard, ADR 0019); `force` skips checks and replay while keeping uniqueness (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.hover`.
pub const LOCATOR_HOVER: Operation = acted_operation(
    "locator.hover",
    "Moves the pointer over the element the locator matches once it is unique, visible, stable and receiving the move (the guard, ADR 0019); `force` skips checks and replay while keeping uniqueness (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.check`.
pub const LOCATOR_CHECK: Operation = acted_operation(
    "locator.check",
    "Checks the checkbox, radio button or ARIA checkable control the locator matches (following a `<label>` to its control), doing nothing if already checked. Fails at once with `target_unsupported` on any other element kind (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.uncheck`.
pub const LOCATOR_UNCHECK: Operation = acted_operation(
    "locator.uncheck",
    "Unchecks the checkbox or ARIA switch the locator matches (following a `<label>` to its control), doing nothing if already unchecked. Fails at once with `target_unsupported` on a radio button or any non-checkable element (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.set_checked`.
pub const LOCATOR_SET_CHECKED: Operation = acted_operation(
    "locator.set_checked",
    "Sets the checked state of the checkbox, radio button or ARIA checkable control the locator matches (following a `<label>` to its control). Fails at once with `target_unsupported` on an unsupported element or when unchecking a radio button (ADR 0085).",
    schema_of::<SetCheckedParams>,
);

/// `locator.drag_to`.
pub const LOCATOR_DRAG_TO: Operation = acted_operation(
    "locator.drag_to",
    "Drags the source element the locator matches and drops it onto `target` on the same page through the guard, sending trusted pointer-down, stepped pointer-move and pointer-up events (ADR 0085).",
    schema_of::<DragToParams>,
);

/// `locator.clear`.
pub const LOCATOR_CLEAR: Operation = acted_operation(
    "locator.clear",
    "Clears the text of the editable field the locator matches (following a `<label>` to its control) once it is unique, visible, enabled and editable. Fails at once with `target_unsupported` on an element that cannot hold text (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.press_sequentially`.
pub const LOCATOR_PRESS_SEQUENTIALLY: Operation = acted_operation(
    "locator.press_sequentially",
    "Focuses the element the locator matches once it is unique, visible and enabled, and types `text` (or a bound `secret` placeholder, ADR 0092) one character at a time as trusted keyboard events (ADR 0085).",
    schema_of::<PressSequentiallyParams>,
);

/// `locator.select_option`.
pub const LOCATOR_SELECT_OPTION: Operation = Operation {
    name: "locator.select_option",
    description: "Selects one or more `<option>` elements on the `<select>` the locator matches (following a `<label>` to its control), waiting until every requested option exists, and answers the selected option values. Fails at once with `target_unsupported` on anything but a `<select>` (ADR 0085).",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<SelectOptionParams>,
    result: schema_of::<SelectedOptions>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: ARRIVED_IN,
};

/// `locator.select_text`.
pub const LOCATOR_SELECT_TEXT: Operation = acted_operation(
    "locator.select_text",
    "Selects the text of the element the locator matches (following a `<label>` to its control) once it is unique and visible (ADR 0085).",
    schema_of::<ForceLocatorParams>,
);

/// `locator.set_input_files`.
pub const LOCATOR_SET_INPUT_FILES: Operation = acted_operation(
    "locator.set_input_files",
    "Sets the files on the `<input type=\"file\">` the locator matches (following a `<label>` to its control), firing `input` and `change`. Fails at once with `target_unsupported` on anything but a file input or when given multiple files without `multiple` (ADR 0085).",
    schema_of::<SetInputFilesParams>,
);

/// `locator.focus`.
pub const LOCATOR_FOCUS: Operation = acted_operation(
    "locator.focus",
    "Focuses the element the locator matches once it is attached and unique (ADR 0085).",
    schema_of::<LocatorActionParams>,
);

/// `locator.blur`.
pub const LOCATOR_BLUR: Operation = acted_operation(
    "locator.blur",
    "Blurs the element the locator matches once it is attached and unique (ADR 0085).",
    schema_of::<LocatorActionParams>,
);

/// `locator.scroll_into_view_if_needed`.
pub const LOCATOR_SCROLL_INTO_VIEW_IF_NEEDED: Operation = acted_operation(
    "locator.scroll_into_view_if_needed",
    "Scrolls the element the locator matches into the viewport if it is not already fully visible, once it is attached, unique and stable (ADR 0085).",
    schema_of::<LocatorActionParams>,
);
