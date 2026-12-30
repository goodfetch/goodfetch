//! Composed locator resolution on a served document's kept tree (ADR 0085,
//! ADR 0093, ADR 0138, ADR 0140; ticket #1474).
//!
//! Mirrors `crates/goodfetch-page/src/locator/resolve.js` against a
//! `dom_query` [`ParsedHtml`] tree so CSS selectors, `XPath` 1.0 expressions,
//! Playwright semantic constructors (`getByRole`, `getByText`, `getByLabel`,
//! `getByPlaceholder`, `getByAltText`, `getByTitle`, `getByTestId`), and
//! composition steps (`filter`, `and`, `or`, `first`, `last`, `nth`, nested
//! `locator`) resolve identically on document tiers without parsing the HTML
//! again or compiling selectors per page.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dom_query::{NodeId, NodeRef};
use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_engine::CallError;
use goodfetch_page::locator::{LocatorRef, is_xpath, unparsed, validate};
use goodfetch_protocol::page::{
    AriaRole, LocatorBy, LocatorQuery, LocatorRegex, LocatorStep, LocatorText,
};

use super::calls::markup::{self, Shown};
use crate::document;
use crate::xpath;

mod aria;
mod scoped;
#[cfg(test)]
mod tests;

pub(super) use scoped::has_scope_pseudo;

use aria::{
    NAME_FROM_CONTENT_ROLES, SECTIONING_ANCESTORS, checked_state, collect_accessible_subtree_text,
    collect_elements, disabled_state, expanded_state, explicit_role_of, first_labelable_descendant,
    has_ancestor_tag, has_global_aria_or_focusable, heading_level, input_type,
    is_accessibility_hidden, is_labelable, normalize_text, pressed_state, query_by_attr,
    query_by_text, selected_state, static_implicit_role, tag_name, text_of,
};

/// How `filter({ visible })` evaluates visibility on a served document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VisibilityMode {
    /// Non-waiting questions (`count`, `is_visible`, `is_hidden`) and link
    /// reads answer directly from markup without escalating.
    Markup,
    /// State waits (`wait_for`, `wait_for_count`) escalate when markup alone
    /// cannot vouch for visibility (e.g. a document with stylesheets).
    StrictWait,
}

/// Failure during tree evaluation (only possible under [`VisibilityMode::StrictWait`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Uncertain;

/// A validated, compiled locator chain whose CSS matchers, `XPath`
/// expressions, and regular expressions are cached on the engine's
/// [`CountedWork`] so subsequent pages compile nothing (`F1.selector_compilations`).
#[derive(Clone)]
pub(crate) struct CompiledQuery {
    root: CompiledRoot,
    steps: Vec<CompiledStep>,
}

#[derive(Clone)]
enum CompiledRoot {
    Css(dom_query::Matcher),
    ScopedCss(Arc<scoped::ScopedSelector>),
    Xpath(xpath::Expression),
    By(CompiledBy),
}

#[derive(Clone)]
enum CompiledBy {
    Role {
        role: AriaRole,
        name: Option<TextMatcher>,
        checked: Option<bool>,
        disabled: Option<bool>,
        expanded: Option<bool>,
        include_hidden: bool,
        level: Option<u32>,
        pressed: Option<bool>,
        selected: Option<bool>,
    },
    Text(TextMatcher),
    Label(TextMatcher),
    Placeholder(TextMatcher),
    AltText(TextMatcher),
    Title(TextMatcher),
    TestId(TextMatcher),
}

#[derive(Clone)]
enum CompiledStep {
    Filter {
        has_text: Option<TextMatcher>,
        has_not_text: Option<TextMatcher>,
        has: Option<Box<CompiledQuery>>,
        has_not: Option<Box<CompiledQuery>>,
        visible: Option<bool>,
    },
    And(Box<CompiledQuery>),
    Or(Box<CompiledQuery>),
    First,
    Last,
    Nth(i64),
    Locator(Box<CompiledQuery>),
}

#[derive(Clone)]
pub(super) enum TextMatcher {
    Exact(String),
    SubstringLower(String),
    ExactRaw(String),
    Regex(Arc<dyn Fn(&str) -> bool + Send + Sync>),
}

impl TextMatcher {
    fn compile(spec: &LocatorText, exact: bool, work: &CountedWork) -> Result<Self, CallError> {
        match spec {
            LocatorText::Text(text) => {
                if exact {
                    Ok(Self::Exact(normalize_text(text)))
                } else {
                    Ok(Self::SubstringLower(normalize_text(text).to_lowercase()))
                }
            }
            LocatorText::Regex(regex) => Self::compile_regex(regex, work),
        }
    }

    fn compile_test_id(spec: &LocatorText, work: &CountedWork) -> Result<Self, CallError> {
        match spec {
            LocatorText::Text(text) => Ok(Self::ExactRaw(text.clone())),
            LocatorText::Regex(regex) => Self::compile_regex(regex, work),
        }
    }

    fn compile_regex(regex: &LocatorRegex, work: &CountedWork) -> Result<Self, CallError> {
        let mut rust_flags = String::new();
        if let Some(flags) = &regex.flags {
            for flag in ['i', 'm', 's'] {
                if flags.contains(flag) {
                    rust_flags.push(flag);
                }
            }
        }
        let pattern = if rust_flags.is_empty() {
            regex.pattern.clone()
        } else {
            format!("(?{rust_flags}:{})", regex.pattern)
        };
        let compiled = work
            .regex(Row::PageSelectorCompilations, &pattern)
            .map_err(|error| unparsed(None, &error.to_string()))?;
        Ok(Self::Regex(Arc::new(move |text: &str| {
            compiled.is_match(text)
        })))
    }

    pub(super) fn matches(&self, text: &str) -> bool {
        match self {
            Self::Exact(needle) => normalize_text(text) == *needle,
            Self::SubstringLower(needle) => normalize_text(text)
                .to_lowercase()
                .contains(needle.as_str()),
            Self::ExactRaw(needle) => text == needle,
            Self::Regex(predicate) => predicate(&normalize_text(text)),
        }
    }

    pub(super) fn matches_raw(&self, value: &str) -> bool {
        match self {
            Self::ExactRaw(needle) => value == needle,
            Self::Regex(predicate) => predicate(value),
            Self::Exact(_) | Self::SubstringLower(_) => self.matches(value),
        }
    }
}

impl CompiledQuery {
    /// Validates `locator` and compiles every selector, `XPath` expression,
    /// and regular expression across the composed chain through `work`'s cache.
    ///
    /// # Errors
    ///
    /// `selector_invalid`, `pattern_unsupported`, or `invalid_params` matching
    /// the browser tier's validation and pre-validation rules.
    pub(crate) fn compile(locator: LocatorRef<'_>, work: &CountedWork) -> Result<Self, CallError> {
        validate(locator)?;
        Self::compile_unchecked(locator, work)
    }

    fn compile_unchecked(locator: LocatorRef<'_>, work: &CountedWork) -> Result<Self, CallError> {
        let root = if let Some(by) = locator.by {
            CompiledRoot::By(compile_by(by, work)?)
        } else if is_xpath(locator.selector) {
            let trimmed = locator.selector.trim();
            let body = trimmed.strip_prefix("xpath=").unwrap_or(trimmed);
            let expr = xpath::Expression::read(body, work)
                .map_err(|invalid| unparsed(Some(locator.selector), &invalid.to_string()))?;
            CompiledRoot::Xpath(expr)
        } else if scoped::has_scope_pseudo(locator.selector) {
            CompiledRoot::ScopedCss(scoped::ScopedSelector::compile(locator.selector, work)?)
        } else {
            let matcher = document::matcher(locator.selector, work)
                .map_err(|invalid| unparsed(Some(locator.selector), &invalid.to_string()))?;
            CompiledRoot::Css(matcher)
        };
        let mut steps = Vec::with_capacity(locator.steps.len());
        for step in locator.steps {
            steps.push(compile_step(step, work)?);
        }
        Ok(Self { root, steps })
    }

    fn compile_nested(query: &LocatorQuery, work: &CountedWork) -> Result<Box<Self>, CallError> {
        Self::compile_unchecked(LocatorRef::of_query(query), work).map(Box::new)
    }

    /// Evaluates this compiled query against `tree` in document order.
    pub(crate) fn resolve<'a>(
        &self,
        tree: &'a ParsedHtml,
        test_id_attribute: &str,
        visibility: VisibilityMode,
        work: &CountedWork,
    ) -> Result<Vec<NodeRef<'a>>, Uncertain> {
        let mut env = EvalEnv {
            tree,
            test_id_attribute,
            visibility,
            work,
            xpath: None,
            index: None,
        };
        env.eval(self, None)
    }
}

fn compile_by(by: &LocatorBy, work: &CountedWork) -> Result<CompiledBy, CallError> {
    Ok(match by {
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
        } => CompiledBy::Role {
            role: *role,
            name: name
                .as_ref()
                .map(|spec| TextMatcher::compile(spec, exact.unwrap_or(false), work))
                .transpose()?,
            checked: *checked,
            disabled: *disabled,
            expanded: *expanded,
            include_hidden: include_hidden.unwrap_or(false),
            level: *level,
            pressed: *pressed,
            selected: *selected,
        },
        LocatorBy::Text { text, exact } => {
            CompiledBy::Text(TextMatcher::compile(text, exact.unwrap_or(false), work)?)
        }
        LocatorBy::Label { text, exact } => {
            CompiledBy::Label(TextMatcher::compile(text, exact.unwrap_or(false), work)?)
        }
        LocatorBy::Placeholder { text, exact } => {
            CompiledBy::Placeholder(TextMatcher::compile(text, exact.unwrap_or(false), work)?)
        }
        LocatorBy::AltText { text, exact } => {
            CompiledBy::AltText(TextMatcher::compile(text, exact.unwrap_or(false), work)?)
        }
        LocatorBy::Title { text, exact } => {
            CompiledBy::Title(TextMatcher::compile(text, exact.unwrap_or(false), work)?)
        }
        LocatorBy::TestId { test_id } => {
            CompiledBy::TestId(TextMatcher::compile_test_id(test_id, work)?)
        }
    })
}

fn compile_step(step: &LocatorStep, work: &CountedWork) -> Result<CompiledStep, CallError> {
    Ok(match step {
        LocatorStep::Filter {
            has_text,
            has_not_text,
            has,
            has_not,
            visible,
        } => CompiledStep::Filter {
            has_text: has_text
                .as_ref()
                .map(|spec| TextMatcher::compile(spec, false, work))
                .transpose()?,
            has_not_text: has_not_text
                .as_ref()
                .map(|spec| TextMatcher::compile(spec, false, work))
                .transpose()?,
            has: has
                .as_deref()
                .map(|sub| CompiledQuery::compile_nested(sub, work))
                .transpose()?,
            has_not: has_not
                .as_deref()
                .map(|sub| CompiledQuery::compile_nested(sub, work))
                .transpose()?,
            visible: *visible,
        },
        LocatorStep::And { locator } => {
            CompiledStep::And(CompiledQuery::compile_nested(locator, work)?)
        }
        LocatorStep::Or { locator } => {
            CompiledStep::Or(CompiledQuery::compile_nested(locator, work)?)
        }
        LocatorStep::First => CompiledStep::First,
        LocatorStep::Last => CompiledStep::Last,
        LocatorStep::Nth { index } => CompiledStep::Nth(*index),
        LocatorStep::Locator { locator } => {
            CompiledStep::Locator(CompiledQuery::compile_nested(locator, work)?)
        }
    })
}

/// Lazily constructed DOM indices for one document evaluation: document-order
/// ranks, `id` lookup table, and `<label>`-to-control associations, built in
/// a single walk with zero CSS selector compilations.
struct DomIndex {
    order: HashMap<NodeId, usize>,
    by_id: HashMap<String, NodeId>,
    labels: HashMap<NodeId, Vec<NodeId>>,
}

impl DomIndex {
    fn build(tree: &ParsedHtml) -> Self {
        let mut order = HashMap::new();
        let mut by_id = HashMap::new();
        let mut label_nodes = Vec::new();
        let mut rank = 0usize;

        let mut stack: Vec<NodeRef<'_>> = tree.root().children_it(false).collect();
        stack.reverse();
        while let Some(node) = stack.pop() {
            if !node.is_element() {
                continue;
            }
            order.insert(node.id, rank);
            rank += 1;
            if let Some(id) = node.attr("id")
                && !id.is_empty()
            {
                by_id.entry(id.to_string()).or_insert(node.id);
            }
            let tag = tag_name(&node);
            if tag == "label" {
                label_nodes.push(node.id);
            }
            if tag != "template" {
                let mut children: Vec<NodeRef<'_>> = node.children_it(false).collect();
                children.reverse();
                stack.extend(children);
            }
        }

        let mut labels: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for label_id in label_nodes {
            let Some(label) = tree.tree.get(&label_id) else {
                continue;
            };
            let control = if let Some(for_id) = label.attr("for") {
                if for_id.is_empty() {
                    None
                } else {
                    by_id
                        .get(for_id.as_ref())
                        .copied()
                        .filter(|id| tree.tree.get(id).is_some_and(|el| is_labelable(&el)))
                }
            } else {
                first_labelable_descendant(label)
            };
            if let Some(control_id) = control {
                labels.entry(control_id).or_default().push(label_id);
            }
        }

        Self {
            order,
            by_id,
            labels,
        }
    }
}

struct EvalEnv<'a, 'b> {
    tree: &'a ParsedHtml,
    test_id_attribute: &'b str,
    visibility: VisibilityMode,
    work: &'b CountedWork,
    xpath: Option<xpath::Document>,
    index: Option<DomIndex>,
}

impl<'a> EvalEnv<'a, '_> {
    fn index(&mut self) -> &DomIndex {
        let tree = self.tree;
        self.index.get_or_insert_with(|| DomIndex::build(tree))
    }

    fn sort_and_dedup(&mut self, nodes: Vec<NodeRef<'a>>) -> Vec<NodeRef<'a>> {
        if nodes.len() <= 1 {
            return nodes;
        }
        let mut seen = HashSet::with_capacity(nodes.len());
        let mut unique: Vec<NodeRef<'a>> = nodes
            .into_iter()
            .filter(|node| seen.insert(node.id))
            .collect();
        if unique.len() <= 1 {
            return unique;
        }
        let order = &self.index().order;
        unique.sort_by_key(|node| order.get(&node.id).copied().unwrap_or(usize::MAX));
        unique
    }

    fn eval(
        &mut self,
        query: &CompiledQuery,
        scope: Option<NodeRef<'a>>,
    ) -> Result<Vec<NodeRef<'a>>, Uncertain> {
        let mut current = self.eval_root(&query.root, scope);
        for step in &query.steps {
            current = self.eval_step(current, step, scope)?;
        }
        Ok(current)
    }

    fn eval_root(&mut self, root: &CompiledRoot, scope: Option<NodeRef<'a>>) -> Vec<NodeRef<'a>> {
        match root {
            CompiledRoot::Css(matcher) => match scope {
                None => self.tree.select_matcher(matcher).nodes().to_vec(),
                Some(element) => dom_query::Selection::from(element)
                    .select_matcher(matcher)
                    .nodes()
                    .iter()
                    .copied()
                    .filter(|node| node.id != element.id)
                    .collect(),
            },
            CompiledRoot::ScopedCss(selector) => selector.select(self.tree, scope),
            CompiledRoot::Xpath(expression) => {
                let tree = self.tree;
                let ids = self
                    .xpath
                    .get_or_insert_with(|| xpath::Document::of(tree))
                    .elements(expression, scope.map(|el| el.id));
                ids.into_iter()
                    .filter_map(|id| tree.tree.get(&id))
                    .collect()
            }
            CompiledRoot::By(by) => self.eval_by(by, scope),
        }
    }

    fn eval_step(
        &mut self,
        current: Vec<NodeRef<'a>>,
        step: &CompiledStep,
        scope: Option<NodeRef<'a>>,
    ) -> Result<Vec<NodeRef<'a>>, Uncertain> {
        match step {
            CompiledStep::Filter {
                has_text,
                has_not_text,
                has,
                has_not,
                visible,
            } => {
                let mut kept = Vec::with_capacity(current.len());
                for element in current {
                    if let Some(want_visible) = *visible {
                        let is_visible = self.check_visible(&element)?;
                        if is_visible != want_visible {
                            continue;
                        }
                    }
                    if has_text.is_some() || has_not_text.is_some() {
                        let text = text_of(element, None);
                        if let Some(matcher) = has_text
                            && !matcher.matches(&text)
                        {
                            continue;
                        }
                        if let Some(matcher) = has_not_text
                            && matcher.matches(&text)
                        {
                            continue;
                        }
                    }
                    if let Some(sub) = has
                        && self.eval(sub, Some(element))?.is_empty()
                    {
                        continue;
                    }
                    if let Some(sub) = has_not
                        && !self.eval(sub, Some(element))?.is_empty()
                    {
                        continue;
                    }
                    kept.push(element);
                }
                Ok(kept)
            }
            CompiledStep::And(other) => {
                let other_ids: HashSet<NodeId> = self
                    .eval(other, scope)?
                    .into_iter()
                    .map(|node| node.id)
                    .collect();
                Ok(current
                    .into_iter()
                    .filter(|node| other_ids.contains(&node.id))
                    .collect())
            }
            CompiledStep::Or(other) => {
                let mut combined = current;
                combined.extend(self.eval(other, scope)?);
                Ok(self.sort_and_dedup(combined))
            }
            CompiledStep::First => Ok(current.into_iter().next().into_iter().collect()),
            CompiledStep::Last => Ok(current.into_iter().next_back().into_iter().collect()),
            CompiledStep::Nth(index) => {
                let len = i64::try_from(current.len()).unwrap_or(i64::MAX);
                let resolved = if *index < 0 { len + *index } else { *index };
                Ok(usize::try_from(resolved)
                    .ok()
                    .and_then(|pos| current.into_iter().nth(pos))
                    .into_iter()
                    .collect())
            }
            CompiledStep::Locator(nested) => {
                let mut found = Vec::new();
                for element in current {
                    found.extend(self.eval(nested, Some(element))?);
                }
                Ok(self.sort_and_dedup(found))
            }
        }
    }

    fn check_visible(&self, element: &NodeRef<'a>) -> Result<bool, Uncertain> {
        match self.visibility {
            VisibilityMode::Markup => Ok(markup::visible_in_markup(element)),
            VisibilityMode::StrictWait => {
                match markup::shown_element(self.tree, *element, self.work) {
                    Some(Shown::Visible) => Ok(true),
                    Some(Shown::Hidden | Shown::Absent) => Ok(false),
                    None => Err(Uncertain),
                }
            }
        }
    }

    fn eval_by(&mut self, by: &CompiledBy, scope: Option<NodeRef<'a>>) -> Vec<NodeRef<'a>> {
        match by {
            CompiledBy::Role {
                role,
                name,
                checked,
                disabled,
                expanded,
                include_hidden,
                level,
                pressed,
                selected,
            } => {
                let _ = self.index();
                let target_role = role.as_str();
                let elements = collect_elements(self.tree, scope);
                let mut found = Vec::new();
                for element in elements {
                    if !*include_hidden && is_accessibility_hidden(&element) {
                        continue;
                    }
                    let Some(actual_role) = self.role_of(&element) else {
                        continue;
                    };
                    if actual_role != target_role {
                        continue;
                    }
                    if let Some(want) = *level
                        && heading_level(&element) != Some(want)
                    {
                        continue;
                    }
                    if let Some(want) = *checked
                        && checked_state(&element) != Some(want)
                    {
                        continue;
                    }
                    if let Some(want) = *disabled
                        && disabled_state(&element) != want
                    {
                        continue;
                    }
                    if let Some(want) = *expanded
                        && expanded_state(&element) != Some(want)
                    {
                        continue;
                    }
                    if let Some(want) = *pressed
                        && pressed_state(&element) != Some(want)
                    {
                        continue;
                    }
                    if let Some(want) = *selected
                        && selected_state(&element) != Some(want)
                    {
                        continue;
                    }
                    if let Some(name_matcher) = name {
                        let actual_name =
                            self.accessible_name(&element, actual_role, *include_hidden);
                        if !name_matcher.matches(&actual_name) {
                            continue;
                        }
                    }
                    found.push(element);
                }
                found
            }
            CompiledBy::Text(matcher) => query_by_text(self.tree, scope, matcher),
            CompiledBy::Label(matcher) => {
                let _ = self.index();
                let elements = collect_elements(self.tree, scope);
                let mut found = Vec::new();
                for element in elements {
                    if self.label_matches(&element, matcher) {
                        found.push(element);
                    }
                }
                found
            }
            CompiledBy::Placeholder(matcher) => {
                query_by_attr(self.tree, scope, "placeholder", matcher, false)
            }
            CompiledBy::AltText(matcher) => query_by_attr(self.tree, scope, "alt", matcher, false),
            CompiledBy::Title(matcher) => query_by_attr(self.tree, scope, "title", matcher, false),
            CompiledBy::TestId(matcher) => {
                query_by_attr(self.tree, scope, self.test_id_attribute, matcher, true)
            }
        }
    }

    fn label_matches(&self, element: &NodeRef<'a>, matcher: &TextMatcher) -> bool {
        if let Some(index) = self.index.as_ref()
            && let Some(label_ids) = index.labels.get(&element.id)
        {
            for label_id in label_ids {
                if let Some(label) = self.tree.tree.get(label_id) {
                    let mut parts = String::new();
                    collect_accessible_subtree_text(label, &mut parts, false, Some(element.id));
                    if matcher.matches(&parts) {
                        return true;
                    }
                }
            }
        }
        if let Some(by_id) = self.labelled_by_text(element)
            && matcher.matches(&by_id)
        {
            return true;
        }
        element
            .attr("aria-label")
            .is_some_and(|label| matcher.matches(&label))
    }

    fn role_of(&self, element: &NodeRef<'a>) -> Option<&'static str> {
        if let Some(explicit) = explicit_role_of(element) {
            if matches!(explicit, "presentation" | "none") && has_global_aria_or_focusable(element)
            {
                return self.implicit_role_of(element);
            }
            return Some(explicit);
        }
        self.implicit_role_of(element)
    }

    fn implicit_role_of(&self, element: &NodeRef<'a>) -> Option<&'static str> {
        let tag = tag_name(element);
        if let Some(role) = static_implicit_role(&tag) {
            return Some(role);
        }
        match tag.as_str() {
            "a" | "area" => element.has_attr("href").then_some("link"),
            "footer" => {
                (!has_ancestor_tag(element, &SECTIONING_ANCESTORS)).then_some("contentinfo")
            }
            "form" => {
                (!self.accessible_name_raw(element, false, false).is_empty()).then_some("form")
            }
            "header" => (!has_ancestor_tag(element, &SECTIONING_ANCESTORS)).then_some("banner"),
            "img" => {
                let empty_alt = element.attr("alt").as_deref() == Some("");
                if empty_alt
                    && !element.has_attr("aria-label")
                    && !element.has_attr("aria-labelledby")
                    && !element.has_attr("title")
                {
                    Some("presentation")
                } else {
                    Some("img")
                }
            }
            "input" => {
                let kind = input_type(element);
                match kind.as_str() {
                    "button" | "submit" | "reset" | "image" => Some("button"),
                    "checkbox" => Some("checkbox"),
                    "radio" => Some("radio"),
                    "range" => Some("slider"),
                    "number" => Some("spinbutton"),
                    "search" => Some(if element.has_attr("list") {
                        "combobox"
                    } else {
                        "searchbox"
                    }),
                    "" | "text" | "email" | "tel" | "url" => Some(if element.has_attr("list") {
                        "combobox"
                    } else {
                        "textbox"
                    }),
                    _ => None,
                }
            }
            "li" => element
                .parent()
                .filter(NodeRef::is_element)
                .map(|parent| tag_name(&parent))
                .filter(|parent| matches!(parent.as_str(), "ul" | "ol" | "menu"))
                .map(|_| "listitem"),
            "section" => {
                (!self.accessible_name_raw(element, false, false).is_empty()).then_some("region")
            }
            "select" => {
                let multiple = element.has_attr("multiple");
                let size_gt_one = element
                    .attr("size")
                    .and_then(|value| value.trim().parse::<i32>().ok())
                    .is_some_and(|size| size > 1);
                Some(if multiple || size_gt_one {
                    "listbox"
                } else {
                    "combobox"
                })
            }
            "td" => {
                let in_grid = element.ancestors_it(None).any(|ancestor| {
                    ancestor.is_element()
                        && matches!(ancestor.attr("role").as_deref(), Some("grid" | "treegrid"))
                });
                Some(if in_grid { "gridcell" } else { "cell" })
            }
            "th" => match element.attr("scope").as_deref() {
                Some("row" | "rowgroup") => Some("rowheader"),
                _ => Some("columnheader"),
            },
            _ => None,
        }
    }

    fn accessible_name(&self, element: &NodeRef<'a>, role: &str, include_hidden: bool) -> String {
        self.accessible_name_raw(
            element,
            NAME_FROM_CONTENT_ROLES.contains(&role),
            include_hidden,
        )
    }

    fn accessible_name_raw(
        &self,
        element: &NodeRef<'a>,
        allow_content: bool,
        include_hidden: bool,
    ) -> String {
        if let Some(by_id) = self.labelled_by_text(element) {
            return by_id;
        }
        if let Some(aria_label) = element.attr("aria-label")
            && !aria_label.trim().is_empty()
        {
            return normalize_text(&aria_label);
        }
        if let Some(index) = self.index.as_ref()
            && let Some(label_ids) = index.labels.get(&element.id)
        {
            let mut parts = Vec::new();
            for label_id in label_ids {
                if let Some(label) = self.tree.tree.get(label_id) {
                    let mut sub = String::new();
                    collect_accessible_subtree_text(
                        label,
                        &mut sub,
                        include_hidden,
                        Some(element.id),
                    );
                    let trimmed = normalize_text(&sub);
                    if !trimmed.is_empty() {
                        parts.push(trimmed);
                    }
                }
            }
            if !parts.is_empty() {
                return normalize_text(&parts.join(" "));
            }
        }

        let tag = tag_name(element);
        if matches!(tag.as_str(), "img" | "area")
            && let Some(alt) = element.attr("alt")
        {
            return normalize_text(&alt);
        }
        if tag == "input" {
            let kind = input_type(element);
            if kind == "image"
                && let Some(alt) = element.attr("alt")
                && !alt.is_empty()
            {
                return normalize_text(&alt);
            }
            if matches!(kind.as_str(), "button" | "submit" | "reset") {
                if let Some(value) = element.attr("value") {
                    return normalize_text(&value);
                }
                if kind == "submit" {
                    return "Submit".to_owned();
                }
                if kind == "reset" {
                    return "Reset".to_owned();
                }
            }
        }
        let child_tag = match tag.as_str() {
            "fieldset" => Some("legend"),
            "table" => Some("caption"),
            "figure" => Some("figcaption"),
            _ => None,
        };
        if let Some(child_tag) = child_tag {
            for child in element.children_it(false) {
                if child.is_element() && tag_name(&child) == child_tag {
                    return text_of(child, None);
                }
            }
        }
        if allow_content {
            let mut sub = String::new();
            collect_accessible_subtree_text(*element, &mut sub, include_hidden, None);
            let content = normalize_text(&sub);
            if !content.is_empty() {
                return content;
            }
        }
        if matches!(tag.as_str(), "input" | "textarea")
            && let Some(placeholder) = element.attr("placeholder")
            && !placeholder.trim().is_empty()
        {
            return normalize_text(&placeholder);
        }
        if let Some(title) = element.attr("title")
            && !title.trim().is_empty()
        {
            return normalize_text(&title);
        }
        String::new()
    }

    fn labelled_by_text(&self, element: &NodeRef<'a>) -> Option<String> {
        let attr = element.attr("aria-labelledby")?;
        let index = self.index.as_ref()?;
        let mut parts = Vec::new();
        for id in attr.split_whitespace() {
            let Some(target_id) = index.by_id.get(id) else {
                continue;
            };
            let Some(target) = self.tree.tree.get(target_id) else {
                continue;
            };
            if let Some(aria_label) = target.attr("aria-label")
                && !aria_label.trim().is_empty()
            {
                parts.push(aria_label.trim().to_owned());
            } else {
                let mut sub = String::new();
                collect_accessible_subtree_text(target, &mut sub, true, None);
                let joined = normalize_text(&sub);
                if !joined.is_empty() {
                    parts.push(joined);
                }
            }
        }
        (!parts.is_empty()).then(|| normalize_text(&parts.join(" ")))
    }
}

/// Formats `element` for `target_not_unique` error details, matching
/// `crates/goodfetch-page/src/guard/check.js`'s `describe`.
pub(crate) fn describe_element(element: &NodeRef<'_>) -> String {
    const VOID: [&str; 14] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
        "track", "wbr", "param",
    ];
    let tag = tag_name(element);
    let mut open = format!("<{tag}");
    for attr in element.attrs() {
        let name = attr.name.local.as_ref();
        if name == "style" {
            continue;
        }
        let value = attr.value.as_ref();
        if value.is_empty() {
            open.push(' ');
            open.push_str(name);
        } else {
            open.push(' ');
            open.push_str(name);
            open.push_str("=\"");
            open.push_str(&clip(value, 50));
            open.push('"');
        }
    }
    open.push('>');
    if VOID.contains(&tag.as_str()) {
        return open;
    }
    let raw = element.text();
    let sample: String = raw.chars().take(200).collect();
    let text = clip(&normalize_text(&sample), 50);
    format!("{open}{text}</{tag}>")
}

fn clip(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut truncated: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        truncated.push('…');
        truncated
    } else {
        prefix
    }
}
