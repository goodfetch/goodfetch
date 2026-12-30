//! Covers: story:6-259
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]

use goodfetch_counted_work::{CountedWork, Row};

use super::{Shown, enabled, shown, visible_in_markup};

/// The markup decides a single matched element's visibility where it hides it
/// itself, and leaves to the browser what needs layout or may be hidden by a
/// stylesheet (strict state wait via [`shown_element`]).
#[rstest::rstest]
#[case::text("<h1>title</h1>", "h1", Some(Shown::Visible))]
#[case::hidden_attribute("<p hidden>a</p>", "p", Some(Shown::Hidden))]
#[case::under_a_hidden_ancestor("<div hidden><p>a</p></div>", "p", Some(Shown::Hidden))]
#[case::display_none(
    "<div style=\"color: red; DISPLAY : none !important\"><p>a</p></div>",
    "p",
    Some(Shown::Hidden)
)]
#[case::display_none_overridden(
    "<p style=\"display: none; display: block\">a</p>",
    "p",
    Some(Shown::Visible)
)]
#[case::visibility_hidden("<p style=\"visibility:hidden\">a</p>", "p", Some(Shown::Hidden))]
#[case::visibility_restored_inside(
    "<div style=\"visibility: hidden\"><p style=\"visibility: visible\">a</p></div>",
    "p",
    Some(Shown::Visible)
)]
#[case::in_the_head("<head><title>a</title></head><p>b</p>", "title", Some(Shown::Hidden))]
#[case::a_hidden_input("<input type=\"Hidden\" value=\"a\">", "input", Some(Shown::Hidden))]
#[case::an_image("<p><img src=\"a.png\"></p>", "p", Some(Shown::Visible))]
#[case::nothing_to_draw("<ul class=\"items\"></ul>", "ul", None)]
#[case::in_closed_details("<details><p>a</p></details>", "p", None)]
#[case::in_open_details("<details open><p>a</p></details>", "p", Some(Shown::Visible))]
#[case::styled_by_a_style_element(
    "<style>.modal { display: none }</style><p class=\"modal\">a</p>",
    "p",
    None
)]
#[case::styled_by_a_stylesheet(
    "<head><link rel=\"Preload StyleSheet\" href=\"a.css\"></head><p>a</p>",
    "p",
    None
)]
#[case::hidden_whatever_its_stylesheet(
    "<link rel=\"stylesheet\" href=\"a.css\"><p hidden>a</p>",
    "p",
    Some(Shown::Hidden)
)]
#[case::a_link_that_is_no_stylesheet(
    "<link rel=\"icon\" href=\"a.png\"><p>a</p>",
    "p",
    Some(Shown::Visible)
)]
#[case::whitespace_padded_hidden_input_is_visible(
    "<input type=\" hidden \" value=\"a\">",
    "input",
    Some(Shown::Visible)
)]
#[case::noscript_in_shown_escalates(
    "<div hidden><noscript></div></noscript><p id=\"b\">Hi</p>",
    "#b",
    None
)]
#[case::svg_hidden_input_is_not_html_hidden_input(
    "<svg><input id=\"i\" type=\"hidden\"></svg>",
    "#i",
    None
)]
#[case::svg_hidden_attr_is_not_html_hidden("<svg><g id=\"g\" hidden>text</g></svg>", "#g", None)]
#[case::svg_drawn_inside_paragraph("<p><svg></svg></p>", "p", Some(Shown::Visible))]
#[case::svg_title_is_not_falsely_visible("<svg><title id=\"t\">hi</title></svg>", "#t", None)]
#[case::html_inside_svg_defs_foreignobject_escalates(
    "<svg><defs><foreignObject><p id=\"p\">hi</p></foreignObject></defs></svg>",
    "#p",
    None
)]
#[case::shown_blocks_disabled_pseudo("<button id=\"b\">Go</button>", "button:not(:disabled)", None)]
#[case::shown_blocks_root_pseudo("<html><body><p>a</p></body></html>", ":root", None)]
#[case::shown_blocks_empty_pseudo("<div> </div>", "div:empty", None)]
#[case::shown_blocks_document_parent_combinator(
    "<html><body><p>a</p></body></html>",
    "* > html",
    None
)]
#[case::shown_quirks_uppercase_id_escalates("<p id=\"Go\">a</p>", "#go", None)]
#[case::shown_no_quirks_uppercase_id_serves(
    "<!doctype html><p id=\"Go\">a</p>",
    "#Go",
    Some(Shown::Visible)
)]
#[case::shown_blocks_attr_modifier_s_lower(
    "<!doctype html><div id=\"a\">Hi</div>",
    "div[id='a' s]",
    None
)]
#[case::shown_blocks_attr_modifier_s_upper(
    "<!doctype html><input type=\"hidden\" value=\"a\">",
    "input[type='hidden' S]",
    None
)]
#[case::shown_blocks_attr_modifier_s_escaped(
    "<!doctype html><div id=\"a\">Hi</div>",
    "div[id=\"a\" \\73]",
    None
)]
#[case::shown_blocks_attr_modifier_s_inside_not(
    "<!doctype html><div id=\"a\">Hi</div>",
    "div:not([id='b' s])",
    None
)]
#[case::shown_allows_attr_modifier_i(
    "<!doctype html><div id=\"A\">Hi</div>",
    "div[id='a' i]",
    Some(Shown::Visible)
)]
#[case::shown_blocks_attr_explicit_no_ns_bar(
    "<!doctype html><input type=\"HIDDEN\" value=\"a\">",
    "input[|type=\"hidden\"]",
    None
)]
#[case::shown_blocks_attr_explicit_no_ns_bar_inside_not(
    "<!doctype html><div dir=\"RTL\">Hi</div>",
    "div:not([|dir=\"rtl\"])",
    None
)]
#[case::shown_svg_not_viewbox_escalates(
    "<!doctype html><svg viewBox=\"0 0 10 10\"></svg>",
    "svg:not([viewbox])",
    None
)]
#[case::shown_svg_not_foreignobject_escalates(
    "<!doctype html><svg><foreignObject><p>hi</p></foreignObject></svg>",
    "svg > :not(foreignobject)",
    None
)]
#[case::shown_svg_uppercase_attr_selector_escalates(
    "<!doctype html><svg data-foo=\"1\"></svg>",
    "[DATA-FOO]",
    None
)]
#[case::shown_svg_wildcard_ns_attr_escalates(
    "<!doctype html><svg><a xlink:href=\"x\"></a></svg>",
    "[*|HREF='x']",
    None
)]
#[case::shown_html_only_uppercase_type_and_attr_serves(
    "<!doctype html><div data-foo=\"1\">Hi</div>",
    "DIV[DATA-FOO='1']",
    Some(Shown::Visible)
)]
fn an_elements_visibility_is_its_markups_or_unknown(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] expected: Option<Shown>,
) {
    let work = CountedWork::default();
    let tree = work.parse_html(Row::PageParses, html);

    assert_eq!(shown((&tree, html), selector, &work), expected);
}

/// Non-waiting questions (`visible_in_markup`) answer directly from static
/// markup without escalating on stylesheets, keep the first `<summary>` of a
/// closed `<details>` visible, and hide the body and any subsequent `<summary>`
/// of a closed `<details>`.
#[rstest::rstest]
#[case::styled_by_style_element_still_visible(
    "<style>.modal { display: none }</style><p class=\"modal\">a</p>",
    "p",
    true
)]
#[case::styled_by_stylesheet_link_still_visible(
    "<head><link rel=\"stylesheet\" href=\"a.css\"></head><p>a</p>",
    "p",
    true
)]
#[case::closed_details_first_summary_visible(
    "<details><summary id=\"s1\">Open</summary><summary id=\"s2\">Second</summary><p id=\"body\">Body</p></details>",
    "#s1",
    true
)]
#[case::closed_details_second_summary_hidden(
    "<details><summary id=\"s1\">Open</summary><summary id=\"s2\">Second</summary><p id=\"body\">Body</p></details>",
    "#s2",
    false
)]
#[case::closed_details_body_hidden(
    "<details><summary id=\"s1\">Open</summary><p id=\"body\">Body</p></details>",
    "#body",
    false
)]
#[case::open_details_body_and_second_summary_visible(
    "<details open><summary id=\"s1\">Open</summary><summary id=\"s2\">Second</summary><p id=\"body\">Body</p></details>",
    "#body",
    true
)]
#[case::open_details_second_summary_visible(
    "<details open><summary id=\"s1\">Open</summary><summary id=\"s2\">Second</summary></details>",
    "#s2",
    true
)]
#[case::nested_inside_first_summary_of_closed_details_visible(
    "<details><summary><span id=\"lbl\">Toggle</span></summary><p>Body</p></details>",
    "#lbl",
    true
)]
#[case::hidden_attribute_still_hidden(
    "<style>p { display: block }</style><p hidden>a</p>",
    "p",
    false
)]
#[case::empty_element_not_visible("<ul class=\"items\"></ul>", "ul", false)]
fn visible_in_markup_answers_stylesheets_and_details(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] expected: bool,
) {
    let work = CountedWork::default();
    let tree = work.parse_html(Row::PageParses, html);
    let matcher = work
        .selector(Row::PageSelectorCompilations, selector)
        .expect("case selector parses");
    let selection = tree.select_matcher(&matcher);
    let [element] = selection.nodes() else {
        panic!("case `{selector}` must match exactly one element");
    };

    assert_eq!(visible_in_markup(element), expected);
}

/// The markup decides whether a unique matched element is enabled according to
/// the guard's `:disabled`, `aria-disabled="true"`, and `<label>`-retargeting
/// rules, leaving ambiguous, shadow-DOM, unparsable, or custom-element cases
/// to the browser.
#[rstest::rstest]
#[case::enabled_button("<button id=\"go\">Go</button>", "#go", Some(true))]
#[case::enabled_non_form("<div id=\"box\">Hello</div>", "#box", Some(true))]
#[case::disabled_attr_on_non_form("<div id=\"box\" disabled>Hello</div>", "#box", Some(true))]
#[case::absent("<button id=\"go\">Go</button>", "#missing", Some(false))]
#[case::disabled_button("<button id=\"go\" disabled>Go</button>", "#go", Some(false))]
#[case::disabled_input("<input id=\"name\" disabled>", "#name", Some(false))]
#[case::disabled_select(
    "<select id=\"s\" disabled><option>a</option></select>",
    "#s",
    Some(false)
)]
#[case::disabled_textarea("<textarea id=\"t\" disabled></textarea>", "#t", Some(false))]
#[case::disabled_optgroup(
    "<select><optgroup id=\"g\" disabled><option>a</option></optgroup></select>",
    "#g",
    Some(false)
)]
#[case::disabled_option(
    "<select><option id=\"o\" disabled>a</option></select>",
    "#o",
    Some(false)
)]
#[case::option_in_disabled_optgroup(
    "<select><optgroup disabled><option id=\"o\">a</option></optgroup></select>",
    "#o",
    Some(false)
)]
#[case::disabled_fieldset("<fieldset id=\"f\" disabled><input></fieldset>", "#f", Some(false))]
#[case::input_in_disabled_fieldset(
    "<fieldset disabled><input id=\"i\"></fieldset>",
    "#i",
    Some(false)
)]
#[case::input_in_first_legend_of_disabled_fieldset(
    "<fieldset disabled><legend><input id=\"i\"></legend></fieldset>",
    "#i",
    Some(true)
)]
#[case::input_in_nested_first_legend_of_disabled_fieldset(
    "<fieldset disabled><legend><div><input id=\"i\"></div></legend></fieldset>",
    "#i",
    Some(true)
)]
#[case::input_in_second_legend_of_disabled_fieldset(
    "<fieldset disabled><legend>One</legend><legend><input id=\"i\"></legend></fieldset>",
    "#i",
    Some(false)
)]
#[case::input_in_legend_under_div_in_disabled_fieldset(
    "<fieldset disabled><div><legend><input id=\"i\"></legend></div></fieldset>",
    "#i",
    Some(false)
)]
#[case::input_in_outer_disabled_fieldset_inner_legend(
    "<fieldset disabled><fieldset><legend><input id=\"i\"></legend></fieldset></fieldset>",
    "#i",
    Some(false)
)]
#[case::nested_fieldset_in_disabled_fieldset(
    "<fieldset disabled><fieldset id=\"inner\"><input></fieldset></fieldset>",
    "#inner",
    Some(false)
)]
#[case::nested_fieldset_in_first_legend_of_disabled_fieldset(
    "<fieldset disabled><legend><fieldset id=\"inner\"></fieldset></legend></fieldset>",
    "#inner",
    Some(true)
)]
#[case::nested_fieldset_in_second_legend_of_disabled_fieldset(
    "<fieldset disabled><legend>One</legend><legend><fieldset id=\"inner\"></fieldset></legend></fieldset>",
    "#inner",
    Some(false)
)]
#[case::option_in_disabled_select(
    "<select disabled><option id=\"o\">a</option></select>",
    "#o",
    Some(false)
)]
#[case::optgroup_in_disabled_select(
    "<select disabled><optgroup id=\"g\"><option>a</option></optgroup></select>",
    "#g",
    Some(false)
)]
#[case::option_in_optgroup_in_disabled_select(
    "<select disabled><optgroup><option id=\"o\">a</option></optgroup></select>",
    "#o",
    Some(false)
)]
#[case::option_in_select_in_disabled_fieldset(
    "<fieldset disabled><select><option id=\"o\">a</option></select></fieldset>",
    "#o",
    Some(false)
)]
#[case::optgroup_in_select_in_disabled_fieldset(
    "<fieldset disabled><select><optgroup id=\"g\"><option>a</option></optgroup></select></fieldset>",
    "#g",
    Some(false)
)]
#[case::option_in_select_in_first_legend_of_disabled_fieldset(
    "<fieldset disabled><legend><select><option id=\"o\">a</option></select></legend></fieldset>",
    "#o",
    Some(true)
)]
#[case::option_in_div_inside_disabled_optgroup(
    "<select><optgroup disabled><div><option id=\"o\">a</option></div></optgroup></select>",
    "#o",
    Some(false)
)]
#[case::option_in_datalist_inside_disabled_select(
    "<select disabled><datalist><option id=\"o\">a</option></datalist></select>",
    "#o",
    Some(true)
)]
#[case::button_inside_head_noscript_escalates(
    "<noscript><button id=\"b\">Go</button></noscript>",
    "#b",
    None
)]
#[case::button_inside_body_noscript_escalates(
    "<body><noscript><button id=\"b\">Go</button></noscript></body>",
    "#b",
    None
)]
#[case::noscript_closing_fieldset_escalates(
    "<body><fieldset disabled><noscript></fieldset></noscript><button id=\"b\">Go</button></body>",
    "#b",
    None
)]
#[case::label_with_noscript_control_escalates(
    "<label id=\"l\"><noscript><input type=\"checkbox\" disabled></noscript><button>Go</button></label>",
    "#l",
    None
)]
#[case::label_for_with_noscript_control_escalates(
    "<label id=\"l\" for=\"cb\">Go</label><noscript><input id=\"cb\" type=\"checkbox\"></noscript><input id=\"cb\" type=\"checkbox\" disabled>",
    "#l",
    None
)]
#[case::label_does_not_skip_whitespace_padded_hidden_input(
    "<label id=\"l\"><input type=\" hidden \" disabled><button>Go</button></label>",
    "#l",
    Some(false)
)]
#[case::whitespace_padded_contenteditable_still_retargets_label(
    "<label><span id=\"s\" contenteditable=\" true \">Edit</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(false)
)]
#[case::whitespace_only_contenteditable_still_retargets_label(
    "<label><span id=\"s\" contenteditable=\"   \">Edit</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(false)
)]
#[case::whitespace_padded_contenteditable_false_inherits_true(
    "<div contenteditable=\"true\"><label><span id=\"s\" contenteditable=\" false \">Edit</span><input type=\"checkbox\" disabled></label></div>",
    "#s",
    Some(true)
)]
#[case::empty_contenteditable_does_not_retarget(
    "<label><span id=\"s\" contenteditable=\"\">Edit</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(true)
)]
#[case::aria_disabled_true(
    "<button id=\"go\" aria-disabled=\"true\">Go</button>",
    "#go",
    Some(false)
)]
#[case::aria_disabled_false(
    "<button id=\"go\" aria-disabled=\"false\">Go</button>",
    "#go",
    Some(true)
)]
#[case::aria_disabled_ancestor(
    "<div aria-disabled=\"true\"><button id=\"go\" aria-disabled=\"false\">Go</button></div>",
    "#go",
    Some(false)
)]
#[case::label_for_disabled_control(
    "<label id=\"l\" for=\"cb\">Agree</label><input id=\"cb\" type=\"checkbox\" disabled>",
    "#l",
    Some(false)
)]
#[case::label_for_enabled_control(
    "<label id=\"l\" for=\"cb\">Agree</label><input id=\"cb\" type=\"checkbox\">",
    "#l",
    Some(true)
)]
#[case::label_for_missing_control(
    "<label id=\"l\" for=\"none\"><input type=\"checkbox\" disabled>Agree</label>",
    "#l",
    Some(true)
)]
#[case::label_wrapping_disabled_control(
    "<label id=\"l\"><input type=\"checkbox\" disabled>Agree</label>",
    "#l",
    Some(false)
)]
#[case::label_skips_hidden_input(
    "<label id=\"l\"><input type=\"hidden\" disabled><button>Go</button></label>",
    "#l",
    Some(true)
)]
#[case::span_inside_label_for_retargets_to_disabled_control(
    "<label for=\"cb\"><span id=\"s\">Agree</span></label><input id=\"cb\" type=\"checkbox\" disabled>",
    "#s",
    Some(false)
)]
#[case::span_inside_label_retargets_to_disabled_control(
    "<label><span id=\"s\">Agree</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(false)
)]
#[case::span_inside_label_retargets_to_enabled_control(
    "<label><span id=\"s\">Agree</span><input type=\"checkbox\"></label>",
    "#s",
    Some(true)
)]
#[case::link_inside_label_does_not_retarget(
    "<label><a id=\"a\" href=\"/t\">Terms</a><input type=\"checkbox\" disabled></label>",
    "#a",
    Some(true)
)]
#[case::span_inside_link_inside_label_does_not_retarget(
    "<label><a href=\"/t\"><span id=\"s\">Terms</span></a><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(true)
)]
#[case::role_inside_label_does_not_retarget(
    "<label><span id=\"s\" role=\"button\">Act</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(true)
)]
#[case::contenteditable_inside_label_does_not_retarget(
    "<label><span id=\"s\" contenteditable=\"true\">Edit</span><input type=\"checkbox\" disabled></label>",
    "#s",
    Some(true)
)]
#[case::two_matches("<button>A</button><button>B</button>", "button", None)]
#[case::unparsable_selector("<button>A</button>", "button[", None)]
#[case::declarative_shadow_root(
    "<div><template shadowrootmode=\"open\"><button>A</button></template></div>",
    "div",
    None
)]
#[case::custom_element("<my-button id=\"b\">Go</my-button>", "#b", None)]
#[case::label_wrapping_custom_element(
    "<label id=\"l\"><my-input></my-input>Go</label>",
    "#l",
    None
)]
#[case::svg_input_skipped_by_label_control(
    "<label id=\"l\"><svg><input></svg><button disabled>Go</button></label>",
    "#l",
    Some(false)
)]
#[case::mathml_button_skipped_by_label_control(
    "<label id=\"l\"><math><button></button></math><input disabled></label>",
    "#l",
    Some(false)
)]
#[case::non_html_svg_label_self_has_no_control(
    "<svg><label id=\"l\"><input disabled></label></svg>",
    "#l",
    Some(true)
)]
#[case::non_html_svg_label_nested_inside_html_label_self(
    "<label><svg><label id=\"inner\"></label></svg><input disabled></label>",
    "#inner",
    Some(true)
)]
#[case::non_html_svg_label_nested_inside_html_label_descendant(
    "<label><svg><label><g id=\"g\"></g></label></svg><input disabled></label>",
    "#g",
    Some(true)
)]
#[case::svg_xlink_role_inside_label_still_retargets(
    "<label><svg><g id=\"g\" xlink:role=\"button\"/></svg><input disabled></label>",
    "#g",
    Some(false)
)]
#[case::svg_no_ns_role_inside_label_does_not_retarget(
    "<label><svg><g id=\"g\" role=\"button\"/></svg><input disabled></label>",
    "#g",
    Some(true)
)]
#[case::svg_contenteditable_true_inside_label_still_retargets(
    "<label><svg><g id=\"g\" contenteditable=\"true\"></g></svg><input disabled></label>",
    "#g",
    Some(false)
)]
#[case::html_contenteditable_ancestor_svg_descendant_in_label_still_retargets(
    "<div contenteditable=\"true\"><label><svg><g id=\"g\"></g></svg><input disabled></label></div>",
    "#g",
    Some(false)
)]
#[case::svg_contenteditable_foreignobject_span_in_label_escalates(
    "<label><svg contenteditable=\"true\"><foreignObject><span id=\"s\">Edit</span></foreignObject></svg><input disabled></label>",
    "#s",
    None
)]
#[case::svg_contenteditable_ancestor_foreignobject_label_span_escalates(
    "<svg contenteditable=\"true\"><foreignObject><label><span id=\"s\">Edit</span><input disabled></label></foreignObject></svg>",
    "#s",
    None
)]
#[case::user_modify_style_inside_label_escalates(
    "<div style=\"-webkit-user-modify: read-write\"><label><span id=\"s\">Edit</span><input disabled></label></div>",
    "#s",
    None
)]
#[case::svg_button_disabled_is_not_html_disabled(
    "<svg><button id=\"b\" disabled></button></svg>",
    "#b",
    Some(true)
)]
#[case::mathml_button_disabled_is_not_html_disabled(
    "<math><button id=\"b\" disabled></button></math>",
    "#b",
    Some(true)
)]
#[case::svg_fieldset_disabled_does_not_disable_html_input(
    "<svg><fieldset disabled><foreignObject><input id=\"i\"></foreignObject></fieldset></svg>",
    "#i",
    Some(true)
)]
#[case::svg_legend_does_not_exempt_from_html_disabled_fieldset(
    "<fieldset disabled><svg><legend><foreignObject><input id=\"i\"></foreignObject></legend></svg></fieldset>",
    "#i",
    Some(false)
)]
#[case::optgroup_in_datalist_inside_disabled_select(
    "<select disabled><datalist><optgroup id=\"g\"></optgroup></datalist></select>",
    "#g",
    Some(true)
)]
#[case::svg_aria_disabled_self(
    "<svg><g id=\"g\" aria-disabled=\"true\"></g></svg>",
    "#g",
    Some(false)
)]
#[case::svg_aria_disabled_ancestor(
    "<svg aria-disabled=\"true\"><g id=\"g\"></g></svg>",
    "#g",
    Some(false)
)]
#[case::mathml_aria_disabled_self(
    "<math><mi id=\"m\" aria-disabled=\"true\">x</mi></math>",
    "#m",
    Some(false)
)]
#[case::mathml_aria_disabled_ancestor(
    "<math aria-disabled=\"true\"><mi id=\"m\">x</mi></math>",
    "#m",
    Some(false)
)]
#[case::blocked_pseudo_not_disabled("<button disabled>Off</button>", "button:not(:disabled)", None)]
#[case::blocked_pseudo_disabled("<button disabled>Off</button>", "button:disabled", None)]
#[case::blocked_pseudo_enabled("<button>Go</button>", "button:enabled", None)]
#[case::blocked_pseudo_checked(
    "<input type=\"checkbox\" checked><button>Go</button>",
    "input:not(:checked) + button",
    None
)]
#[case::blocked_pseudo_indeterminate("<input type=\"checkbox\">", "input:indeterminate", None)]
#[case::blocked_pseudo_focus("<button>Go</button>", "button:focus", None)]
#[case::blocked_pseudo_hover("<button>Go</button>", "button:hover", None)]
#[case::blocked_pseudo_active("<button>Go</button>", "button:active", None)]
#[case::blocked_pseudo_visited("<a href=\"/x\">Go</a>", "a:visited", None)]
#[case::blocked_pseudo_root(
    "<html><body><button>Go</button></body></html>",
    "html:not(:root)",
    None
)]
#[case::blocked_pseudo_scope("<html><body><button>Go</button></body></html>", ":scope", None)]
#[case::blocked_pseudo_empty("<div> </div>", "div:empty", None)]
#[case::blocked_pseudo_link("<a href=\"/x\">Go</a>", "a:link", None)]
#[case::blocked_pseudo_any_link("<a href=\"/x\">Go</a>", "a:any-link", None)]
#[case::blocked_pseudo_is_required("<input required>", "input:not(:is(:required))", None)]
#[case::blocked_pseudo_where_valid("<input>", "input:where(:valid)", None)]
#[case::blocked_pseudo_has("<div><button>Go</button></div>", "div:has(button)", None)]
#[case::blocked_pseudo_host("<button>Go</button>", ":host(button)", None)]
#[case::blocked_pseudo_contains("<button>Go</button>", "button:contains(\"Go\")", None)]
#[case::blocked_pseudo_has_text("<button>Go</button>", "button:has-text(\"Go\")", None)]
#[case::blocked_pseudo_only_text("<button>Go</button>", "button:only-text", None)]
#[case::blocked_pseudo_comment_bypass(
    "<button disabled>Off</button>",
    "button:/*c*/disabled",
    None
)]
#[case::blocked_pseudo_escape_bypass("<button disabled>Off</button>", "button:\\64 isabled", None)]
#[case::blocked_pseudo_element_before("<button>Go</button>", "button::before", None)]
#[case::blocked_doc_parent_universal_child(
    "<html><body><button>Go</button></body></html>",
    "* > html",
    None
)]
#[case::blocked_doc_parent_universal_descendant(
    "<html><body><button>Go</button></body></html>",
    "* html",
    None
)]
#[case::blocked_doc_parent_negation_child(
    "<html><body><button>Go</button></body></html>",
    ":not(div) > html",
    None
)]
#[case::blocked_doc_parent_first_child(
    "<html><body><button>Go</button></body></html>",
    ":first-child > html",
    None
)]
#[case::blocked_doc_parent_nested_in_not(
    "<html><body><button>Go</button></body></html>",
    "html:not(* > html)",
    None
)]
#[case::allowed_structural_pseudos_and_combinators(
    "<!doctype html><ul><li><span>a</span></li><li><button id=\"b\">Go</button></li></ul>",
    "ul > li:nth-child(2) > button:first-child",
    Some(true)
)]
#[case::allowed_sibling_after_negation(
    "<!doctype html><div><a>x</a><button>Go</button></div>",
    ":not(div) + button",
    Some(true)
)]
#[case::allowed_attr_containing_colon_disabled(
    "<!doctype html><button data-x=\":disabled\">Go</button>",
    "button[data-x=\":disabled\"]",
    Some(true)
)]
#[case::quirks_uppercase_id_in_doc_escalates("<button id=\"Go\" disabled>Go</button>", "#go", None)]
#[case::quirks_uppercase_id_in_selector_escalates("<button id=\"go\">Go</button>", "#Go", None)]
#[case::quirks_uppercase_class_in_doc_escalates(
    "<button class=\"BTN\" disabled>Go</button>",
    ".btn",
    None
)]
#[case::quirks_uppercase_class_in_selector_escalates(
    "<button class=\"btn\">Go</button>",
    ".BTN",
    None
)]
#[case::quirks_lowercase_id_still_serves("<button id=\"go\">Go</button>", "#go", Some(true))]
#[case::no_quirks_uppercase_id_serves(
    "<!doctype html><button id=\"Go\">Go</button>",
    "#Go",
    Some(true)
)]
#[case::no_quirks_uppercase_class_serves(
    "<!doctype html><button class=\"BTN\">Go</button>",
    ".BTN",
    Some(true)
)]
#[case::blocked_attr_modifier_s_lower(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[id='a' s]",
    None
)]
#[case::blocked_attr_modifier_s_inside_not(
    "<!doctype html><div id=\"a\">Go</div>",
    "div:not([id='b' s])",
    None
)]
#[case::blocked_attr_modifier_s_upper(
    "<!doctype html><input type=\"hidden\">",
    "input[type='hidden' S]",
    None
)]
#[case::blocked_attr_modifier_s_escaped(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[id=\"a\" \\73]",
    None
)]
#[case::blocked_attr_modifier_s_upper_escaped(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[id=\"a\" \\53]",
    None
)]
#[case::blocked_attr_modifier_unknown_ident(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[id='a' x]",
    None
)]
#[case::blocked_attr_wildcard_ns_html(
    "<!doctype html><input type=\"HIDDEN\">",
    "input[*|type='hidden']",
    None
)]
#[case::allowed_attr_modifier_i_lower(
    "<!doctype html><div id=\"A\">Go</div>",
    "div[id='a' i]",
    Some(true)
)]
#[case::allowed_attr_modifier_i_upper(
    "<!doctype html><div id=\"A\">Go</div>",
    "div[id='a' I]",
    Some(true)
)]
#[case::allowed_attr_modifier_i_escaped(
    "<!doctype html><div id=\"A\">Go</div>",
    "div[id=\"a\" \\69]",
    Some(true)
)]
#[case::blocked_attr_explicit_no_ns_bar(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[|id='a']",
    None
)]
#[case::blocked_attr_explicit_no_ns_bar_input_type(
    "<!doctype html><input type=\"HIDDEN\">",
    "input[|type=\"hidden\"]",
    None
)]
#[case::blocked_attr_explicit_no_ns_bar_inside_not(
    "<!doctype html><div dir=\"RTL\">Go</div>",
    "div:not([|dir=\"rtl\"])",
    None
)]
#[case::blocked_attr_explicit_no_ns_bar_with_s(
    "<!doctype html><div id=\"a\">Go</div>",
    "div[|id='a' s]",
    None
)]
#[case::allowed_attr_dash_match(
    "<!doctype html><div lang=\"en-US\">Go</div>",
    "div[lang|='en']",
    Some(true)
)]
#[case::svg_not_viewbox_escalates(
    "<!doctype html><svg viewBox=\"0 0 10 10\"></svg>",
    "svg:not([viewbox])",
    None
)]
#[case::svg_not_foreignobject_escalates(
    "<!doctype html><svg><foreignObject><p>hi</p></foreignObject></svg>",
    "svg > :not(foreignobject)",
    None
)]
#[case::svg_uppercase_foreignobject_escalates(
    "<!doctype html><svg><foreignObject><p>hi</p></foreignObject></svg>",
    "FOREIGNOBJECT",
    None
)]
#[case::svg_uppercase_viewbox_attr_escalates(
    "<!doctype html><svg viewBox=\"0 0 10 10\"></svg>",
    "[VIEWBOX]",
    None
)]
#[case::svg_uppercase_data_attr_escalates(
    "<!doctype html><svg data-foo=\"1\"></svg>",
    "[DATA-FOO]",
    None
)]
#[case::svg_wildcard_ns_href_escalates(
    "<!doctype html><svg><a xlink:href=\"x\"></a></svg>",
    "[*|HREF='x']",
    None
)]
#[case::svg_lineargradient_escalates(
    "<!doctype html><svg><linearGradient id=\"g\"></linearGradient></svg>",
    "svg lineargradient",
    None
)]
#[case::svg_preserve_aspect_ratio_escalates(
    "<!doctype html><svg preserveAspectRatio=\"none\"></svg>",
    "[preserveaspectratio]",
    None
)]
#[case::mathml_definition_url_escalates(
    "<!doctype html><math><csymbol definitionURL=\"x\">a</csymbol></math>",
    "math [definitionurl]",
    None
)]
#[case::svg_uppercase_type_on_lowercase_svg_escalates(
    "<!doctype html><svg><g></g></svg>",
    "SVG",
    None
)]
#[case::svg_wildcard_type_escalates("<!doctype html><svg><g></g></svg>", "*|svg", None)]
#[case::svg_all_lowercase_type_and_attr_serves(
    "<!doctype html><svg data-foo=\"1\"><g id=\"g\"></g></svg>",
    "svg[data-foo='1'] > g",
    Some(true)
)]
#[case::html_only_uppercase_type_and_attr_serves(
    "<!doctype html><button data-foo=\"1\">Go</button>",
    "BUTTON[DATA-FOO='1']",
    Some(true)
)]
fn an_elements_enabled_state_is_its_markups_or_unknown(
    #[case] html: &str,
    #[case] selector: &str,
    #[case] expected: Option<bool>,
) {
    let work = goodfetch_counted_work::CountedWork::default();
    let tree = work.parse_html(goodfetch_counted_work::Row::PageParses, html);

    assert_eq!(enabled((&tree, html), selector, &work), expected);
}

#[test]
fn rejected_selectors_never_compile_in_counted_work() {
    let work = goodfetch_counted_work::CountedWork::default();
    let html = "<!doctype html><button id=\"Go\">Go</button>";
    let tree = work.parse_html(goodfetch_counted_work::Row::PageParses, html);
    for selector in [
        "button:not(:disabled)",
        "button:/*c*/disabled",
        "button:contains(\"Go\")",
        "button:has-text(\"Go\")",
        "* > html",
        ":not(div) > html",
        "button:nth-child(1 of .a)",
        "div[id='a' s]",
        "div:not([id='b' s])",
        "input[type='hidden' S]",
        "div[id=\"a\" \\73]",
        "[*|HREF='x']",
        "div[|id='a']",
        "input[|type=\"hidden\"]",
        "div:not([|dir=\"rtl\"])",
    ] {
        assert_eq!(enabled((&tree, html), selector, &work), None, "{selector}");
        assert_eq!(shown((&tree, html), selector, &work), None, "{selector}");
    }
    let svg_html =
        "<!doctype html><svg viewBox=\"0 0 10 10\"><foreignObject></foreignObject></svg>";
    let svg_tree = work.parse_html(goodfetch_counted_work::Row::PageParses, svg_html);
    for selector in [
        "svg:not([viewbox])",
        "svg > :not(foreignobject)",
        "FOREIGNOBJECT",
        "[VIEWBOX]",
        "[DATA-FOO]",
        "*|svg",
    ] {
        assert_eq!(
            enabled((&svg_tree, svg_html), selector, &work),
            None,
            "{selector}"
        );
        assert_eq!(
            shown((&svg_tree, svg_html), selector, &work),
            None,
            "{selector}"
        );
    }
    assert_eq!(
        work.read(goodfetch_counted_work::Row::PageSelectorCompilations),
        0,
        "exact_matcher must reject unsupported selectors before work.selector"
    );
}
