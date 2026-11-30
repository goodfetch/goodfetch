//! Composed Playwright-style locator constructors, composition methods, `all()`,
//! closed value list type aliases (`AriaRoleName`, `Permission`), and ergonomic
//! action signatures emitted on Python's `AsyncPage`, `Page`, `AsyncLocator`,
//! and `Locator` handles (ADRs 0085, 0092 and 0099).

use std::fmt::Write as _;

use serde_json::Value;

use super::super::super::handles::Member;
use super::super::super::layer::{Layer, Stability};
use super::super::{deprecated_decorator, docstring, warnings};
use super::{Imports, Mode};

/// Import statement added to `generated/handles.py` when composed locators exist.
pub(super) const IMPORT_LINE: &str = "from goodfetch_collie_client.locator import SelectOptionValue, TextInput, TextMatch, by_role, by_test_id, by_text, locator_by_child, locator_by_on_page, locator_child, locator_combine, locator_filter, locator_first, locator_last, locator_nth, locator_on_page, select_options_on_wire, text_input_on_wire\n";

/// Generates `AriaRoleName` and `Permission` `TypeAlias` definitions from the
/// catalog's closed value lists so no SDK ever hand-copies them (ADR 0085).
pub(super) fn closed_list_aliases(layer: &Layer, imports: &mut Imports) -> String {
    let mut out = String::new();
    imports.typing.insert("Literal");
    imports.typing.insert("TypeAlias");
    if let Some(literals) = closed_enum_literals(layer.definitions.get("AriaRole")) {
        let _ = write!(
            out,
            "\n\nAriaRoleName: TypeAlias = Literal[{}]\n\"\"\"WAI-ARIA 1.2 role names accepted by `get_by_role`, generated from the catalog's closed value list (ADR 0085).\"\"\"\n",
            literals.join(", ")
        );
    }
    let permission_literals = layer
        .definitions
        .get("BrowserPermission")
        .and_then(|schema| closed_enum_literals(Some(schema)))
        .or_else(|| {
            layer
                .settings
                .iter()
                .find(|setting| setting.name == "browser.permissions")
                .and_then(|setting| setting.value.get("items"))
                .and_then(|items| {
                    items
                        .get("$ref")
                        .and_then(Value::as_str)
                        .and_then(|r| r.strip_prefix("#/$defs/"))
                        .and_then(|name| layer.definitions.get(name))
                        .or(Some(items))
                })
                .and_then(|schema| closed_enum_literals(Some(schema)))
        });
    if let Some(literals) = permission_literals {
        let _ = write!(
            out,
            "\n\nPermission: TypeAlias = Literal[{}]\n\"\"\"Browser permissions accepted by `browser.permissions`, generated from the catalog's closed value list (ADRs 0083 and 0085).\"\"\"\n",
            literals.join(", ")
        );
    }
    out
}

fn closed_enum_literals(schema: Option<&Value>) -> Option<Vec<String>> {
    let schema = schema?;
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let literals: Vec<String> = values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| format!("{value:?}"))
            .collect();
        if !literals.is_empty() {
            return Some(literals);
        }
    }
    if let Some(variants) = schema.get("oneOf").and_then(Value::as_array) {
        let literals: Vec<String> = variants
            .iter()
            .filter_map(|variant| variant.get("const").and_then(Value::as_str))
            .map(|value| format!("{value:?}"))
            .collect();
        if !literals.is_empty() {
            return Some(literals);
        }
    }
    None
}

/// Wire extractor helper placed once in `generated/handles.py` so `locator.py`
/// never imports `handles.py` at runtime (zero circular imports).
pub(super) const WIRE_HELPER: &str = "\n\ndef _locator_wire(locator: object) -> models.Locator:\n    \"\"\"Reads the wire `Locator` carried by an `AsyncLocator` or `Locator` handle.\"\"\"\n    if isinstance(locator, (AsyncLocator, Locator)):\n        wire = carried_id(locator)\n        if isinstance(wire, models.Locator):\n            return wire\n    raise TypeError(\"expected a Locator handle\")\n";

/// Locator constructors emitted on `AsyncPage` and `Page`.
pub(super) fn page_members(locator_doc: &str, mode: Mode) -> String {
    let loc = format!("{}Locator", mode.prefix);
    let mut out = String::new();
    let doc_text = format!("{}\n\nBuilt without a call (ADR 0099).", locator_doc.trim());
    let _ = write!(
        out,
        "\n    def locator(self, selector: str, *, has_text: TextMatch | None = None, has_not_text: TextMatch | None = None, has: {loc} | None = None, has_not: {loc} | None = None, visible: bool | None = None) -> {loc}:\n{}        return {loc}(self._host.child(locator_on_page(self._host.id, selector, has_text=has_text, has_not_text=has_not_text, has=has, has_not=has_not, visible=visible, wire_of=_locator_wire)))\n",
        docstring("        ", &doc_text, Stability::Stable, None),
    );
    emit_semantic_constructors(&mut out, &loc, "locator_by_on_page");
    out
}

/// Nested constructors, composition methods (`filter`, `and_`, `or_`, `first`,
/// `last`, `nth`), and non-waiting `all()` emitted on `AsyncLocator` and `Locator`.
pub(super) fn locator_members(locator_doc: &str, mode: Mode) -> String {
    let loc = format!("{}Locator", mode.prefix);
    let mut out = String::new();
    let doc_text = format!(
        "{}\n\nScoped under this locator. Built without a call (ADR 0099).",
        locator_doc.trim()
    );
    let _ = write!(
        out,
        "\n    def locator(self, selector: str, *, has_text: TextMatch | None = None, has_not_text: TextMatch | None = None, has: {loc} | None = None, has_not: {loc} | None = None, visible: bool | None = None) -> {loc}:\n{}        return {loc}(self._host.child(locator_child(self._host.id, selector, has_text=has_text, has_not_text=has_not_text, has=has, has_not=has_not, visible=visible, wire_of=_locator_wire)))\n",
        docstring("        ", &doc_text, Stability::Stable, None),
    );
    emit_semantic_constructors(&mut out, &loc, "locator_by_child");

    let _ = write!(
        out,
        "\n    def filter(self, *, has_text: TextMatch | None = None, has_not_text: TextMatch | None = None, has: {loc} | None = None, has_not: {loc} | None = None, visible: bool | None = None) -> {loc}:\n{}        return {loc}(self._host.child(locator_filter(self._host.id, has_text=has_text, has_not_text=has_not_text, has=has, has_not=has_not, visible=visible, wire_of=_locator_wire)))\n",
        docstring(
            "        ",
            "Narrows this locator by text, descendant locator, or visibility, resolved in the engine (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let _ = write!(
        out,
        "\n    def and_(self, locator: {loc}) -> {loc}:\n{}        return {loc}(self._host.child(locator_combine(self._host.id, \"and\", locator, _locator_wire)))\n",
        docstring(
            "        ",
            "Keeps only elements matched by both this locator and `locator` (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let _ = write!(
        out,
        "\n    def or_(self, locator: {loc}) -> {loc}:\n{}        return {loc}(self._host.child(locator_combine(self._host.id, \"or\", locator, _locator_wire)))\n",
        docstring(
            "        ",
            "Matches elements from either this locator or `locator`, in document order without duplicates (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let _ = write!(
        out,
        "\n    @property\n    def first(self) -> {loc}:\n{}        return {loc}(self._host.child(locator_first(self._host.id)))\n",
        docstring(
            "        ",
            "Opts out of strictness: picks the first matching element (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let _ = write!(
        out,
        "\n    @property\n    def last(self) -> {loc}:\n{}        return {loc}(self._host.child(locator_last(self._host.id)))\n",
        docstring(
            "        ",
            "Opts out of strictness: picks the last matching element (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let _ = write!(
        out,
        "\n    def nth(self, index: int) -> {loc}:\n{}        return {loc}(self._host.child(locator_nth(self._host.id, index)))\n",
        docstring(
            "        ",
            "Opts out of strictness: picks the zero-based `index`-th matching element, negative counting from the end (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let Mode {
        asynchronous,
        awaits,
        ..
    } = mode;
    let _ = write!(
        out,
        "\n    {asynchronous}def all(self) -> list[{loc}]:\n{}        total = {awaits}self.count()\n        return [self.nth(index) for index in range(total)]\n",
        docstring(
            "        ",
            "Answers immediately, without waiting, one locator per currently matching element (in one `locator.count` round trip). Takes no timeout (ADR 0085).",
            Stability::Stable,
            None,
        ),
    );
    out
}

fn emit_semantic_constructors(out: &mut String, loc: &str, builder_fn: &str) {
    let _ = write!(
        out,
        "\n    def get_by_role(self, role: models.AriaRole | AriaRoleName, *, name: TextMatch | None = None, exact: bool | None = None, checked: bool | None = None, disabled: bool | None = None, expanded: bool | None = None, include_hidden: bool | None = None, level: int | None = None, pressed: bool | None = None, selected: bool | None = None) -> {loc}:\n{}        return {loc}(self._host.child({builder_fn}(self._host.id, by_role(role, name=name, exact=exact, checked=checked, disabled=disabled, expanded=expanded, include_hidden=include_hidden, level=level, pressed=pressed, selected=selected))))\n",
        docstring(
            "        ",
            "Matches elements by explicit or implicit WAI-ARIA role and optional accessible name / state filters (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
    let text_constructors: [(&str, &str, &str); 5] = [
        (
            "get_by_text",
            "text",
            "Matches the deepest elements whose normalized text matches `text` (ADR 0085). Built without a call (ADR 0099).",
        ),
        (
            "get_by_label",
            "label",
            "Matches form controls associated with a `<label>`, `aria-labelledby`, or `aria-label` matching `text` (ADR 0085). Built without a call (ADR 0099).",
        ),
        (
            "get_by_placeholder",
            "placeholder",
            "Matches elements whose `placeholder` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
        ),
        (
            "get_by_alt_text",
            "alt_text",
            "Matches elements whose `alt` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
        ),
        (
            "get_by_title",
            "title",
            "Matches elements whose `title` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
        ),
    ];
    for (method, kind, text) in text_constructors {
        let _ = write!(
            out,
            "\n    def {method}(self, text: TextMatch, *, exact: bool | None = None) -> {loc}:\n{}        return {loc}(self._host.child({builder_fn}(self._host.id, by_text({kind:?}, text, exact=exact))))\n",
            docstring("        ", text, Stability::Stable, None),
        );
    }
    let _ = write!(
        out,
        "\n    def get_by_test_id(self, test_id: TextMatch) -> {loc}:\n{}        return {loc}(self._host.child({builder_fn}(self._host.id, by_test_id(test_id))))\n",
        docstring(
            "        ",
            "Matches elements whose configured `locator.test_id_attribute` (`data-testid` by default) matches `test_id` (ADR 0085). Built without a call (ADR 0099).",
            Stability::Stable,
            None,
        ),
    );
}

/// Overrides ergonomic parameter types on generated `AsyncLocator` and `Locator`
/// operations (`drag_to`, `fill`, `press_sequentially`, `select_option`,
/// `set_checked`).
pub(super) fn override_member(
    member: &Member<'_>,
    mode: Mode,
    imports: &mut Imports,
) -> Option<String> {
    let op = member.operation;
    let loc = format!("{}Locator", mode.prefix);
    let Mode {
        asynchronous,
        awaits,
        ..
    } = mode;
    let doc = docstring(
        "        ",
        &op.description,
        op.stability,
        op.deprecated.as_ref(),
    );
    let warn = warnings(
        &op.name,
        op.stability,
        op.deprecated.as_ref(),
        &mut imports.markers,
    );
    let dep = op
        .deprecated
        .as_ref()
        .map_or_else(String::new, |deprecated| {
            imports.deprecated = true;
            deprecated_decorator(deprecated)
        });
    match op.name.as_str() {
        "locator.drag_to" => {
            imports.handle.insert("NotGiven");
            imports.handle.insert("not_given");
            imports.models = true;
            Some(format!(
                "{dep}    {asynchronous}def drag_to(self, target: {loc}, *, force: bool | None | NotGiven = not_given) -> models.Acted:\n{doc}{warn}        params = models.DragToParams(locator=self._host.id, target=_locator_wire(target))\n        if not isinstance(force, NotGiven):\n            params.force = force\n        return result_of(models.Acted, {awaits}self._host.call(\"locator.drag_to\", params))\n"
            ))
        }
        "locator.fill" => {
            imports.handle.insert("NotGiven");
            imports.handle.insert("not_given");
            imports.models = true;
            Some(format!(
                "{dep}    {asynchronous}def fill(self, value: TextInput, *, force: bool | None | NotGiven = not_given) -> models.Acted:\n{doc}{warn}        text, secret = text_input_on_wire(value)\n        params = models.FillParams(locator=self._host.id, value=text)\n        if secret is not None:\n            params.secret = secret\n        if not isinstance(force, NotGiven):\n            params.force = force\n        return result_of(models.Acted, {awaits}self._host.call(\"locator.fill\", params))\n"
            ))
        }
        "locator.press_sequentially" => {
            imports.handle.insert("NotGiven");
            imports.handle.insert("not_given");
            imports.models = true;
            Some(format!(
                "{dep}    {asynchronous}def press_sequentially(self, text: TextInput, *, delay: int | None | NotGiven = not_given, force: bool | None | NotGiven = not_given) -> models.Acted:\n{doc}{warn}        raw_text, secret = text_input_on_wire(text)\n        params = models.PressSequentiallyParams(locator=self._host.id, text=raw_text)\n        if secret is not None:\n            params.secret = secret\n        if not isinstance(delay, NotGiven):\n            params.delay = delay\n        if not isinstance(force, NotGiven):\n            params.force = force\n        return result_of(models.Acted, {awaits}self._host.call(\"locator.press_sequentially\", params))\n"
            ))
        }
        "locator.select_option" => {
            imports.handle.insert("NotGiven");
            imports.handle.insert("not_given");
            imports.models = true;
            Some(format!(
                "{dep}    {asynchronous}def select_option(self, value: SelectOptionValue | Sequence[SelectOptionValue] | None = None, *, index: int | Sequence[int] | None = None, label: str | Sequence[str] | None = None, force: bool | None | NotGiven = not_given) -> list[str]:\n{doc}{warn}        params = models.SelectOptionParams(locator=self._host.id, values=select_options_on_wire(value, index=index, label=label))\n        if not isinstance(force, NotGiven):\n            params.force = force\n        return result_of(models.SelectedOptions, {awaits}self._host.call(\"locator.select_option\", params)).values\n"
            ))
        }
        "locator.set_checked" => {
            imports.handle.insert("NotGiven");
            imports.handle.insert("not_given");
            imports.models = true;
            Some(format!(
                "{dep}    {asynchronous}def set_checked(self, checked: bool, *, force: bool | None | NotGiven = not_given) -> models.Acted:\n{doc}{warn}        params = models.SetCheckedParams(locator=self._host.id, checked=checked)\n        if not isinstance(force, NotGiven):\n            params.force = force\n        return result_of(models.Acted, {awaits}self._host.call(\"locator.set_checked\", params))\n"
            ))
        }
        _ => None,
    }
}
