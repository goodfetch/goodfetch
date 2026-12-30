//! Static-markup disabled-state evaluation (`:disabled`, `aria-disabled="true"`,
//! `<fieldset disabled>` outside its first `<legend>`, and `<option>` /
//! `<optgroup>` inside `<select>` / `<datalist>`), matching `check.js`'s
//! `disabled(el)`.

use dom_query::NodeRef;

use super::{
    DISABLEABLE, FIELDSET_DISABLEABLE, has_no_ns_attr, is_html_custom_element, is_html_element,
    is_html_tag, with_local_name, with_no_ns_attr,
};

/// Whether `node` (assumed to be an HTML element in [`FIELDSET_DISABLEABLE`])
/// is disabled by an ancestor HTML `<fieldset disabled>` outside that
/// fieldset's first direct HTML child `<legend>`.
fn is_disabled_by_fieldset(node: NodeRef<'_>) -> bool {
    let mut prev_child = node;
    for ancestor in node.ancestors_it(None) {
        if !ancestor.is_element() {
            continue;
        }
        if is_html_tag(&ancestor, "fieldset") && has_no_ns_attr(&ancestor, "disabled") {
            let first_legend = ancestor
                .children_it(false)
                .find(|child| is_html_tag(child, "legend"));
            let in_first_legend = first_legend.is_some_and(|legend| legend.id == prev_child.id);
            if !in_first_legend {
                return true;
            }
        }
        prev_child = ancestor;
    }
    false
}

/// Whether `control` matches `:disabled` or has an `aria-disabled="true"`
/// ancestor or self attribute, matching `check.js`'s `disabled(el)`; `None`
/// for HTML custom elements whose form-associated disabled state requires JS.
pub(super) fn is_disabled(control: NodeRef<'_>) -> Option<bool> {
    if std::iter::once(control)
        .chain(control.ancestors_it(None))
        .filter(NodeRef::is_element)
        .any(|node| with_no_ns_attr(&node, "aria-disabled", |v| v == "true").unwrap_or(false))
    {
        return Some(true);
    }
    if !is_html_element(&control) {
        return Some(false);
    }
    if is_html_custom_element(&control) {
        return None;
    }
    let own_disableable = with_local_name(&control, false, |name| DISABLEABLE.contains(&name));
    if own_disableable && has_no_ns_attr(&control, "disabled") {
        return Some(true);
    }
    let is_option = is_html_tag(&control, "option");
    let is_optgroup = is_html_tag(&control, "optgroup");
    if is_option || is_optgroup {
        for ancestor in control
            .ancestors_it(None)
            .filter(|node| is_html_element(node))
        {
            if is_html_tag(&ancestor, "datalist") {
                break;
            }
            if is_option
                && is_html_tag(&ancestor, "optgroup")
                && has_no_ns_attr(&ancestor, "disabled")
            {
                return Some(true);
            }
            if is_html_tag(&ancestor, "select") {
                if has_no_ns_attr(&ancestor, "disabled") || is_disabled_by_fieldset(ancestor) {
                    return Some(true);
                }
                break;
            }
        }
    }
    let fieldset_disableable =
        with_local_name(&control, false, |name| FIELDSET_DISABLEABLE.contains(&name));
    if fieldset_disableable && is_disabled_by_fieldset(control) {
        return Some(true);
    }
    Some(false)
}
