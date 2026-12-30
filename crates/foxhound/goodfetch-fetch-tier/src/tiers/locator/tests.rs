//! Unit tests for doc-tier composed locator resolution (ADRs 0085, 0093, 0140).
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_page::locator::LocatorRef;
use goodfetch_protocol::page::{
    AriaRole, Locator, LocatorBy, LocatorQuery, LocatorRegex, LocatorStep, LocatorText, PageId,
};

use super::{CompiledQuery, VisibilityMode, describe_element};

const SAMPLE: &str = r#"<!doctype html>
<html lang="en">
<head><title>Bookstore</title><style>.book { color: black; }</style></head>
<body>
  <header>
    <nav aria-label="Primary">
      <a id="nav-home" href="/">Home</a>
      <a id="nav-books" href="/books">Catalog</a>
    </nav>
  </header>
  <main>
    <h1 id="book-title">The Rust Monograph</h1>
    <h2 id="sub-heading">Details</h2>
    <p id="hidden-p" hidden>Secret note</p>
    <p id="aria-hidden-p" aria-hidden="true">Screen reader hidden</p>
    <div id="outer" class="box">
      <div id="inner" class="box">Inner <span>text</span></div>
    </div>
    <ul id="items">
      <li id="item-1" class="row" data-qa="row-1"><a id="a-1" href="/books/1">First Book</a> <span class="badge">New</span></li>
      <li id="item-2" class="row" data-qa="row-2"><a id="a-2" href="/books/2">Second Book</a> <span class="badge">Sale</span></li>
      <li id="item-3" class="row" data-qa="row-3" style="display: none"><a id="a-3" href="/books/3">Hidden Book</a></li>
    </ul>
    <form aria-label="Checkout">
      <label for="email-input">Email address</label>
      <input id="email-input" type="email" placeholder="you@example.test" title="Contact email">
      <label><span>Subscribe</span> <input id="sub-box" type="checkbox" checked></label>
      <img id="cover" src="/cover.png" alt="Book cover">
      <button id="buy-btn" type="submit" disabled>Buy now</button>
      <button id="save-btn" type="button" aria-pressed="true">Save</button>
    </form>
    <details id="det" open>
      <summary id="sum">More info</summary>
      <p id="det-body">Details body</p>
    </details>
    <template><h1 id="tpl-h1">Template Heading</h1></template>
  </main>
</body>
</html>"#;

fn parse(html: &str) -> (CountedWork, ParsedHtml) {
    let work = CountedWork::default();
    let tree = work.parse_html(Row::PageParses, html);
    (work, tree)
}

fn ids_of(
    tree: &ParsedHtml,
    locator: &Locator,
    work: &CountedWork,
    test_id_attr: &str,
    mode: VisibilityMode,
) -> Vec<String> {
    let compiled = CompiledQuery::compile(LocatorRef::of(locator), work).unwrap();
    compiled
        .resolve(tree, test_id_attr, mode, work)
        .unwrap()
        .into_iter()
        .map(|node| node.attr("id").map(|id| id.to_string()).unwrap_or_default())
        .collect()
}

fn page_id() -> PageId {
    PageId("p1".to_owned())
}

#[test]
fn resolves_semantic_constructors_css_xpath_and_steps_with_zero_extra_parses() {
    let (work, tree) = parse(SAMPLE);
    let parses_before = work.read(Row::PageParses);

    // getByRole heading level 1 + accessible name
    let h1 = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Heading,
            name: Some(LocatorText::Text("rust monograph".to_owned())),
            exact: Some(false),
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: Some(1),
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(&tree, &h1, &work, "data-testid", VisibilityMode::Markup),
        vec!["book-title"]
    );
    // Semantic queries compile zero CSS selectors or regexes.
    assert_eq!(work.read(Row::PageSelectorCompilations), 0);

    // getByRole button with disabled & pressed states
    let disabled_btn = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Button,
            name: None,
            exact: None,
            checked: None,
            disabled: Some(true),
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &disabled_btn,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["buy-btn"]
    );

    let pressed_btn = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Button,
            name: None,
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: Some(true),
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &pressed_btn,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["save-btn"]
    );

    // getByRole checkbox checked + summary expanded
    let checked_box = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Checkbox,
            name: Some(LocatorText::Text("Subscribe".to_owned())),
            exact: Some(true),
            checked: Some(true),
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &checked_box,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["sub-box"]
    );

    let expanded_sum = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Button,
            name: Some(LocatorText::Text("More info".to_owned())),
            exact: None,
            checked: None,
            disabled: None,
            expanded: Some(true),
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &expanded_sum,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["sum"]
    );

    // Hidden link excluded unless include_hidden=true
    let links_visible = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Link,
            name: Some(LocatorText::Text("Book".to_owned())),
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &links_visible,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["a-1", "a-2"]
    );
    let links_all = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Link,
            name: Some(LocatorText::Text("Book".to_owned())),
            exact: None,
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: Some(true),
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &links_all,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["a-1", "a-2", "a-3"]
    );

    // getByText (deepest match), getByLabel, getByPlaceholder, getByAltText, getByTitle, getByTestId
    let by_text = Locator::by(
        page_id(),
        LocatorBy::Text {
            text: LocatorText::Text("First Book".to_owned()),
            exact: Some(true),
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &by_text,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["a-1"]
    );

    let by_label = Locator::by(
        page_id(),
        LocatorBy::Label {
            text: LocatorText::Text("email".to_owned()),
            exact: Some(false),
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &by_label,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["email-input"]
    );

    let by_placeholder = Locator::by(
        page_id(),
        LocatorBy::Placeholder {
            text: LocatorText::Text("you@example.test".to_owned()),
            exact: Some(true),
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &by_placeholder,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["email-input"]
    );

    let by_alt = Locator::by(
        page_id(),
        LocatorBy::AltText {
            text: LocatorText::Text("cover".to_owned()),
            exact: None,
        },
    );
    assert_eq!(
        ids_of(&tree, &by_alt, &work, "data-testid", VisibilityMode::Markup),
        vec!["cover"]
    );

    let by_title = Locator::by(
        page_id(),
        LocatorBy::Title {
            text: LocatorText::Text("Contact email".to_owned()),
            exact: Some(true),
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &by_title,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["email-input"]
    );

    let by_test_id = Locator::by(
        page_id(),
        LocatorBy::TestId {
            test_id: LocatorText::Text("row-2".to_owned()),
        },
    );
    assert_eq!(
        ids_of(&tree, &by_test_id, &work, "data-qa", VisibilityMode::Markup),
        vec!["item-2"]
    );

    // Nested CSS locator must match only descendants, never the scope element itself
    let nested_box = Locator {
        page_id: page_id(),
        selector: ".box".to_owned(),
        by: None,
        steps: vec![
            LocatorStep::First,
            LocatorStep::Locator {
                locator: Box::new(LocatorQuery::new(".box")),
            },
        ],
        frames: Vec::new(),
    };
    assert_eq!(
        ids_of(
            &tree,
            &nested_box,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["inner"]
    );

    // Composed filter + has + visible + regex + nth(-1) + or + and + XPath
    let filtered = Locator {
        page_id: page_id(),
        selector: "li.row".to_owned(),
        by: None,
        steps: vec![
            LocatorStep::Filter {
                has_text: Some(LocatorText::Regex(LocatorRegex {
                    pattern: "^(first|second)".to_owned(),
                    flags: Some("i".to_owned()),
                })),
                has_not_text: Some(LocatorText::Text("Sale".to_owned())),
                has: Some(Box::new(LocatorQuery::new(".badge"))),
                has_not: None,
                visible: Some(true),
            },
            LocatorStep::Or {
                locator: Box::new(LocatorQuery::new("xpath=//h1")),
            },
        ],
        frames: Vec::new(),
    };
    assert_eq!(
        ids_of(
            &tree,
            &filtered,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["book-title", "item-1"]
    );

    // Repeating the same compiled locator compiles zero additional selectors/regexes/XPaths.
    let compilations_after_first = work.read(Row::PageSelectorCompilations);
    assert_eq!(
        ids_of(
            &tree,
            &filtered,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["book-title", "item-1"]
    );
    assert_eq!(
        work.read(Row::PageSelectorCompilations),
        compilations_after_first
    );
    assert_eq!(work.read(Row::PageParses), parses_before);

    // Negative nth & parent XPath `..`
    let nth_last = Locator {
        page_id: page_id(),
        selector: "li.row".to_owned(),
        by: None,
        steps: vec![LocatorStep::Nth { index: -1 }],
        frames: Vec::new(),
    };
    assert_eq!(
        ids_of(
            &tree,
            &nth_last,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["item-3"]
    );
    let parent_xpath = Locator {
        page_id: page_id(),
        selector: "#a-2".to_owned(),
        by: None,
        steps: vec![LocatorStep::Locator {
            locator: Box::new(LocatorQuery::new("..")),
        }],
        frames: Vec::new(),
    };
    assert_eq!(
        ids_of(
            &tree,
            &parent_xpath,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["item-2"]
    );
}

#[test]
fn strict_wait_visible_filter_is_uncertain_on_styled_document() {
    let (work, tree) = parse(SAMPLE);
    let visible_rows = Locator {
        page_id: page_id(),
        selector: "li.row".to_owned(),
        by: None,
        steps: vec![LocatorStep::Filter {
            has_text: None,
            has_not_text: None,
            has: None,
            has_not: None,
            visible: Some(true),
        }],
        frames: Vec::new(),
    };
    let compiled = CompiledQuery::compile(LocatorRef::of(&visible_rows), &work).unwrap();
    assert!(
        compiled
            .resolve(&tree, "data-testid", VisibilityMode::StrictWait, &work)
            .is_err()
    );
    assert_eq!(
        compiled
            .resolve(&tree, "data-testid", VisibilityMode::Markup, &work)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn describe_element_omits_style_and_formats_text() {
    let (_, tree) = parse("<button id=\"b1\" style=\"color:red\" disabled>  Save   now </button>");
    let node = tree.select("button").nodes()[0];
    assert_eq!(
        describe_element(&node),
        "<button id=\"b1\" disabled>Save now</button>"
    );
}

#[test]
fn treeitem_role_computes_accessible_name_from_content() {
    let (work, tree) = parse(
        r#"<div role="tree">
            <div role="treeitem" id="ti-1">Inbox</div>
            <div role="treeitem" id="ti-2">Archive</div>
        </div>"#,
    );
    let locator = Locator::by(
        page_id(),
        LocatorBy::Role {
            role: AriaRole::Treeitem,
            name: Some(LocatorText::Text("Inbox".to_owned())),
            exact: Some(true),
            checked: None,
            disabled: None,
            expanded: None,
            include_hidden: None,
            level: None,
            pressed: None,
            selected: None,
        },
    );
    assert_eq!(
        ids_of(
            &tree,
            &locator,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["ti-1"]
    );
}

#[test]
fn scoped_css_pseudo_class_matches_strict_descendants_and_caches_compilations() {
    let html = r#"<!doctype html>
    <html>
    <body id="doc-body">
      <div class="wrap">
        <div class="card active" id="c1">
          <span class="title" id="t1">Direct</span>
          <span class="badge" id="b1">New</span>
          <div class="inner"><span class="title" id="t-nested">Nested</span></div>
        </div>
        <span class="sib" id="sib-1">Sibling</span>
        <div class="card" id="c2">
          <span class="title" id="t2">Other</span>
          <div class="inner"><span class="badge" id="b-nested">Deep</span></div>
        </div>
      </div>
      <div class="card active" id="c3">
        <span class="title" id="t3">Outside wrap</span>
      </div>
    </body>
    </html>"#;
    let (work, tree) = parse(html);

    let scoped = |root: &str, nested: &str| Locator {
        page_id: page_id(),
        selector: root.to_owned(),
        by: None,
        steps: vec![LocatorStep::Locator {
            locator: Box::new(LocatorQuery::new(nested)),
        }],
        frames: Vec::new(),
    };

    // `:scope > .title` matches only direct `.title` children, never nested ones.
    let direct_titles = scoped(".card", ":scope > .title");
    assert_eq!(
        ids_of(
            &tree,
            &direct_titles,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["t1", "t2", "t3"]
    );

    // Repeating the same `:scope` query compiles zero additional selectors.
    let comps_after = work.read(Row::PageSelectorCompilations);
    assert_eq!(
        ids_of(
            &tree,
            &direct_titles,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["t1", "t2", "t3"]
    );
    assert_eq!(work.read(Row::PageSelectorCompilations), comps_after);

    // `:scope` alone matches nothing inside a scoped element (DOM querySelectorAll is strict descendants).
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ":scope"),
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        Vec::<String>::new()
    );

    // `:scope + .sib` matches nothing inside a scoped element (siblings are not descendants).
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ":scope + .sib"),
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        Vec::<String>::new()
    );

    // Ancestor qualifier `.wrap :scope > .title` excludes `#c3` outside `.wrap`.
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ".wrap :scope > .title"),
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["t1", "t2"]
    );

    // Compound `:scope.active > .title` excludes `#c2` lacking `.active`.
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ":scope.active > .title"),
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["t1", "t3"]
    );

    // `filter(has: :scope > .badge)` matches only `#c1` (direct badge), not `#c2` (nested badge).
    let with_direct_badge = Locator {
        page_id: page_id(),
        selector: ".card".to_owned(),
        by: None,
        steps: vec![LocatorStep::Filter {
            has_text: None,
            has_not_text: None,
            has: Some(Box::new(LocatorQuery::new(":scope > .badge"))),
            has_not: None,
            visible: None,
        }],
        frames: Vec::new(),
    };
    assert_eq!(
        ids_of(
            &tree,
            &with_direct_badge,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["c1"]
    );

    // Document-level `:scope > body` resolves `:scope` to the root element `<html>`.
    let root_body = Locator::new(page_id(), ":scope > body");
    assert_eq!(
        ids_of(
            &tree,
            &root_body,
            &work,
            "data-testid",
            VisibilityMode::Markup
        ),
        vec!["doc-body"]
    );
}

#[test]
fn scoped_css_inside_functional_pseudo_classes_matches_with_trailing_tokens() {
    let html = r#"<!doctype html>
    <html id="doc-html">
    <body id="doc-body">
      <div class="card" id="c-outer">
        <span class="title" id="t-outer">Outer Title</span>
        <span class="badge" id="b-outer">Outer Badge</span>
        <div class="inner">
          <span class="title" id="t-nested">Nested Title</span>
          <span class="badge" id="b-nested">Nested Badge</span>
        </div>
      </div>
      <div class="card" id="c-second">
        <span class="title" id="t-second">Second Title</span>
      </div>
    </body>
    </html>"#;
    let (work, tree) = parse(html);

    let scoped = |root: &str, nested: &str| Locator {
        page_id: page_id(),
        selector: root.to_owned(),
        by: None,
        steps: vec![LocatorStep::Locator {
            locator: Box::new(LocatorQuery::new(nested)),
        }],
        frames: Vec::new(),
    };

    // `:is(:scope > .title, :scope > .badge)` has trailing tokens inside `:is(...)`.
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ":is(:scope > .title, :scope > .badge)"),
            &work,
            "data-testid",
            VisibilityMode::Markup,
        ),
        vec!["t-outer", "b-outer", "t-second"]
    );

    // `:where(:scope > .title)` has trailing tokens inside `:where(...)`.
    assert_eq!(
        ids_of(
            &tree,
            &scoped(".card", ":where(:scope > .title)"),
            &work,
            "data-testid",
            VisibilityMode::Markup,
        ),
        vec!["t-outer", "t-second"]
    );

    // `span:not(:scope > .badge)` excludes only the direct `.badge` child `#b-outer`,
    // keeping direct `.title` and nested spans (including nested `.badge`).
    assert_eq!(
        ids_of(
            &tree,
            &scoped("#c-outer", "span:not(:scope > .badge)"),
            &work,
            "data-testid",
            VisibilityMode::Markup,
        ),
        vec!["t-outer", "t-nested", "b-nested"]
    );

    // Document-level `:is(:scope, .nope)` resolves `:scope` to `<html>` despite trailing `, .nope`.
    assert_eq!(
        ids_of(
            &tree,
            &Locator::new(page_id(), ":is(:scope, .nope)"),
            &work,
            "data-testid",
            VisibilityMode::Markup,
        ),
        vec!["doc-html"]
    );
}
