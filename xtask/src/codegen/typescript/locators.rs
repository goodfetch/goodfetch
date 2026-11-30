//! Composed Playwright-style locator constructors, composition methods, `all()`,
//! and ergonomic action signatures emitted on TypeScript's `Page` and `Locator`
//! handles (ADRs 0085, 0092 and 0099).

use std::fmt::Write as _;

use super::super::handles::Member;
use super::super::layer::Stability;
use super::{doc, warnings};

/// Import line added to `generated/handles.ts` when composed locators are present.
pub(super) const IMPORT_LINE: &str = "import { byRole, byTestId, byText, locatorByChild, locatorByOnPage, locatorChild, locatorCombine, locatorFilter, locatorOnPage, locatorPick, selectOptionsOnWire, textInputOnWire, type FilterOptions, type GetByRoleOptions, type SelectOptionValue, type TextInput, type TextMatch, type TextOptions } from \"../locator.ts\";\n";

/// Locator constructors emitted on `Page`.
pub(super) fn page_members(locator_doc: &str) -> String {
    let mut out = String::new();
    out.push('\n');
    out.push_str(&doc(
        "  ",
        &format!("{}\n\nBuilt without a call (ADR 0099).", locator_doc.trim()),
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  locator(selector: string, options?: FilterOptions): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorOnPage(this.#host.id, selector, options, idOfLocator)));\n  }\n",
    );
    let constructors: [(&str, &str, &str, &str); 7] = [
        (
            "getByRole",
            "role: types.AriaRole, options?: GetByRoleOptions",
            "Matches elements by explicit or implicit WAI-ARIA role and optional accessible name / state filters (ADR 0085). Built without a call (ADR 0099).",
            "byRole(role, options)",
        ),
        (
            "getByText",
            "text: TextMatch, options?: TextOptions",
            "Matches the deepest elements whose normalized text matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"text\", text, options)",
        ),
        (
            "getByLabel",
            "text: TextMatch, options?: TextOptions",
            "Matches form controls associated with a `<label>`, `aria-labelledby`, or `aria-label` matching `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"label\", text, options)",
        ),
        (
            "getByPlaceholder",
            "text: TextMatch, options?: TextOptions",
            "Matches elements whose `placeholder` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"placeholder\", text, options)",
        ),
        (
            "getByAltText",
            "text: TextMatch, options?: TextOptions",
            "Matches elements whose `alt` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"alt_text\", text, options)",
        ),
        (
            "getByTitle",
            "text: TextMatch, options?: TextOptions",
            "Matches elements whose `title` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"title\", text, options)",
        ),
        (
            "getByTestId",
            "testId: TextMatch",
            "Matches elements whose configured `locator.test_id_attribute` (`data-testid` by default) matches `testId` (ADR 0085). Built without a call (ADR 0099).",
            "byTestId(testId)",
        ),
    ];
    for (name, params, text, by) in constructors {
        out.push('\n');
        out.push_str(&doc("  ", text, Stability::Stable, None));
        let _ = write!(
            out,
            "  {name}({params}): Locator {{\n    return new Locator(this.#host.child<types.Locator>(locatorByOnPage(this.#host.id, {by})));\n  }}\n"
        );
    }
    out
}

/// Nested constructors, composition methods (`filter`, `and`, `or`, `first`,
/// `last`, `nth`), and non-waiting `all()` emitted on `Locator`.
pub(super) fn locator_members(locator_doc: &str) -> String {
    let mut out = String::new();
    out.push('\n');
    out.push_str(&doc(
        "  ",
        &format!(
            "{}\n\nScoped under this locator. Built without a call (ADR 0099).",
            locator_doc.trim()
        ),
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  locator(selector: string, options?: FilterOptions): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorChild(this.#host.id, selector, options, idOfLocator)));\n  }\n",
    );
    let constructors: [(&str, &str, &str, &str); 7] = [
        (
            "getByRole",
            "role: types.AriaRole, options?: GetByRoleOptions",
            "Matches descendant elements by explicit or implicit WAI-ARIA role and optional accessible name / state filters (ADR 0085). Built without a call (ADR 0099).",
            "byRole(role, options)",
        ),
        (
            "getByText",
            "text: TextMatch, options?: TextOptions",
            "Matches descendant elements whose normalized text matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"text\", text, options)",
        ),
        (
            "getByLabel",
            "text: TextMatch, options?: TextOptions",
            "Matches descendant form controls associated with a label matching `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"label\", text, options)",
        ),
        (
            "getByPlaceholder",
            "text: TextMatch, options?: TextOptions",
            "Matches descendant elements whose `placeholder` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"placeholder\", text, options)",
        ),
        (
            "getByAltText",
            "text: TextMatch, options?: TextOptions",
            "Matches descendant elements whose `alt` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"alt_text\", text, options)",
        ),
        (
            "getByTitle",
            "text: TextMatch, options?: TextOptions",
            "Matches descendant elements whose `title` attribute matches `text` (ADR 0085). Built without a call (ADR 0099).",
            "byText(\"title\", text, options)",
        ),
        (
            "getByTestId",
            "testId: TextMatch",
            "Matches descendant elements whose configured `locator.test_id_attribute` matches `testId` (ADR 0085). Built without a call (ADR 0099).",
            "byTestId(testId)",
        ),
    ];
    for (name, params, text, by) in constructors {
        out.push('\n');
        out.push_str(&doc("  ", text, Stability::Stable, None));
        let _ = write!(
            out,
            "  {name}({params}): Locator {{\n    return new Locator(this.#host.child<types.Locator>(locatorByChild(this.#host.id, {by})));\n  }}\n"
        );
    }

    locator_composition_members(&mut out);
    out
}

fn locator_composition_members(out: &mut String) {
    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Narrows this locator by text, descendant locator, or visibility, resolved in the engine (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  filter(options: FilterOptions): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorFilter(this.#host.id, options, idOfLocator)));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Keeps only elements matched by both this locator and `locator` (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  and(locator: Locator): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorCombine(this.#host.id, \"and\", locator, idOfLocator)));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Matches elements from either this locator or `locator`, in document order without duplicates (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  or(locator: Locator): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorCombine(this.#host.id, \"or\", locator, idOfLocator)));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Opts out of strictness: picks the first matching element (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  first(): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorPick(this.#host.id, { kind: \"first\" })));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Opts out of strictness: picks the last matching element (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  last(): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorPick(this.#host.id, { kind: \"last\" })));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Opts out of strictness: picks the zero-based `index`-th matching element, negative counting from the end (ADR 0085). Built without a call (ADR 0099).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  nth(index: number): Locator {\n    return new Locator(this.#host.child<types.Locator>(locatorPick(this.#host.id, { kind: \"nth\", index })));\n  }\n",
    );

    out.push('\n');
    out.push_str(&doc(
        "  ",
        "Answers immediately, without waiting, one `Locator` per currently matching element (in one `locator.count` round trip). Takes no timeout (ADR 0085).",
        Stability::Stable,
        None,
    ));
    out.push_str(
        "  async all(options: { readonly signal?: AbortSignal | undefined } = {}): Promise<Locator[]> {\n    const total = await this.count(options);\n    return Array.from({ length: total }, (_, index) => this.nth(index));\n  }\n",
    );
}

/// Overrides ergonomic parameter types on generated `Locator` operations
/// (`dragTo`, `fill`, `pressSequentially`, `selectOption`, `setChecked`).
pub(super) fn override_member(member: &Member<'_>) -> Option<String> {
    let op = member.operation;
    let header = doc("  ", &op.description, op.stability, op.deprecated.as_ref());
    let warn = warnings(op);
    match op.name.as_str() {
        "locator.drag_to" => Some(format!(
            "{header}  async dragTo(target: Locator, options: {{ readonly force?: types.DragToParams[\"force\"] | undefined; readonly signal?: AbortSignal | undefined }} = {{}}): Promise<types.Acted> {{\n{warn}    return this.#host.call(\"locator.drag_to\", defined({{ locator: this.#host.id, target: idOfLocator(target), force: options.force }}), {{ signal: options.signal }});\n  }}\n"
        )),
        "locator.fill" => Some(format!(
            "{header}  async fill(value: TextInput, options: {{ readonly force?: types.FillParams[\"force\"] | undefined; readonly signal?: AbortSignal | undefined }} = {{}}): Promise<types.Acted> {{\n{warn}    const [text, secret] = textInputOnWire(value);\n    return this.#host.call(\"locator.fill\", defined({{ locator: this.#host.id, value: text, force: options.force, secret }}), {{ signal: options.signal }});\n  }}\n"
        )),
        "locator.press_sequentially" => Some(format!(
            "{header}  async pressSequentially(text: TextInput, options: {{ readonly delay?: types.PressSequentiallyParams[\"delay\"] | undefined; readonly force?: types.PressSequentiallyParams[\"force\"] | undefined; readonly signal?: AbortSignal | undefined }} = {{}}): Promise<types.Acted> {{\n{warn}    const [value, secret] = textInputOnWire(text);\n    return this.#host.call(\"locator.press_sequentially\", defined({{ locator: this.#host.id, text: value, delay: options.delay, force: options.force, secret }}), {{ signal: options.signal }});\n  }}\n"
        )),
        "locator.select_option" => Some(format!(
            "{header}  async selectOption(values: SelectOptionValue | readonly SelectOptionValue[], options: {{ readonly force?: types.SelectOptionParams[\"force\"] | undefined; readonly signal?: AbortSignal | undefined }} = {{}}): Promise<types.SelectedOptions[\"values\"]> {{\n{warn}    return (await this.#host.call(\"locator.select_option\", defined({{ locator: this.#host.id, values: selectOptionsOnWire(values), force: options.force }}), {{ signal: options.signal }})).values;\n  }}\n"
        )),
        "locator.set_checked" => Some(format!(
            "{header}  async setChecked(checked: boolean, options: {{ readonly force?: types.SetCheckedParams[\"force\"] | undefined; readonly signal?: AbortSignal | undefined }} = {{}}): Promise<types.Acted> {{\n{warn}    return this.#host.call(\"locator.set_checked\", defined({{ locator: this.#host.id, checked, force: options.force }}), {{ signal: options.signal }});\n  }}\n"
        )),
        _ => None,
    }
}
