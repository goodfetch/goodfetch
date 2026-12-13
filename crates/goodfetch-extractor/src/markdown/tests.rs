//! The Markdown writer's bound on depth: a page nested deeper than a
//! thread's stack holds is written on the engine's stack, a page nested up
//! to the bound is written as it stands, and what lies past it is written
//! flattened, its text kept.
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: a test's own parse, on no Shared path"
)]

use goodfetch_counted_work::{CountedWork, Row};

use super::{MAX_DEPTH, markdown};

/// The stack of the engine's threads: std's default for a thread it starts,
/// as the CPU pool's that run the Page analysis are, and Tokio's for its
/// own; the engine sets neither.
const ENGINE_STACK: usize = 2 * 1024 * 1024;

/// The Markdown of `html`'s body.
fn written(html: &str) -> String {
    let page = CountedWork::default().parse_html(Row::PageParses, html);
    markdown(page.body().unwrap().children_it(false))
}

/// `inner` in `depth` nested `<div>` elements, as a page's body.
fn nested(depth: usize, inner: &str) -> String {
    format!(
        "<body>{}{inner}{}</body>",
        "<div>".repeat(depth),
        "</div>".repeat(depth)
    )
}

/// Covers: story:6-1
#[test]
fn a_page_nested_deeper_than_a_stack_holds_is_written_on_the_engines_stack() {
    #[expect(
        clippy::disallowed_methods,
        reason = "only a thread of the test's own has the engine's stack size; it ends before the test does"
    )]
    let written = std::thread::Builder::new()
        .stack_size(ENGINE_STACK)
        .spawn(|| {
            // The tree is built by hand: a parse of 100,000 nested elements
            // takes minutes, as html5ever scans its stack of open elements
            // for each start tag.
            let page = CountedWork::default().parse_html(Row::PageParses, "<body></body>");
            let body = page.body().unwrap();
            let mut deepest = body;
            for _ in 0..100_000 {
                let div = page.tree.new_element("div");
                deepest.append_child(&div);
                deepest = div;
            }
            deepest.append_child(&page.tree.new_text("The deepest line."));
            markdown(body.children_it(false))
        })
        .unwrap()
        .join()
        .unwrap();

    assert_eq!(written, "The deepest line.\n");
}

/// Covers: story:6-1
#[test]
fn a_page_nested_to_the_bound_is_written_as_it_stands_and_one_level_past_it_flattened() {
    // The `<p>` and the `<em>` take two levels and the emphasized text a
    // third: at `MAX_DEPTH - 2` the `<em>` sits at the bound and holds its
    // text, and one level deeper the `<p>` does, the `<em>` emptied beside it.
    let line = "<p>A line with <em>stress</em>.</p>";

    assert_eq!(
        written(&nested(MAX_DEPTH - 2, line)),
        "A line with *stress*.\n"
    );
    assert_eq!(
        written(&nested(MAX_DEPTH - 1, line)),
        "A line with stress.\n"
    );
}

/// Covers: story:6-1
#[test]
fn a_table_cut_by_the_bound_keeps_its_cells_text() {
    // The table, its row group, its row and its cells take four levels: at
    // `MAX_DEPTH - 4` a cell sits at the bound and holds its text, and one
    // level deeper the row does, which writes only cells, so what lies below
    // it is written after the table.
    let table = "<table><tr><th>Power</th><td>8 W</td></tr></table><p>After the table.</p>";

    assert_eq!(
        written(&nested(MAX_DEPTH - 4, table)),
        "| Power | 8 W |\n| --- | --- |\n\nAfter the table.\n"
    );
    assert_eq!(
        written(&nested(MAX_DEPTH - 3, table)),
        "Power\n\n8 W\n\nAfter the table.\n"
    );
}

#[test]
fn headings_paragraphs_emphasis_links_and_images_match_expected_markdown() {
    let html = r#"<body>
        <h1>Main<br>Title</h1>
        <h3>Sub</h3>
        <p>Hello <em>world</em> and <strong>bold</strong> plus <em>a</em><i>b</i> and <b>c</b><strong>d</strong>.</p>
        <p><a href="https://example.test/a (1)" title="Line 1&#10;Line &quot;2&quot;">  Link text  </a> and <a>bare</a>.</p>
        <p><img src="https://example.test/p (1).png" alt="An &quot;image&quot;" title="Cap"></p>
        <p>Line one<br>Line two</p>
        <hr>
        <p><span class="math math-inline">x+1</span> and <span class="math math-display">y=2</span> and <span>plain</span></p>
    </body>"#;

    assert_eq!(
        written(html),
        "# Main Title\n\n\
         ### Sub\n\n\
         Hello *world* and **bold** plus *ab* and **cd**.\n\n\
         [Link text](<https://example.test/a \\(1\\)> \"Line 1\nLine \\\"2\\\"\") and bare.\n\n\
         ![An \\\"image\\\"](<https://example.test/p \\(1\\).png> \"Cap\")\n\n\
         Line one  \nLine two\n\n\
         * * *\n\n\
         $x+1$ and $$y=2$$ and plain\n"
    );
}

#[test]
fn lists_blockquotes_code_and_tables_match_expected_markdown() {
    let html = r#"<body>
        <ul>
            <li>First item<p>Continuation</p><ul><li>Nested</li></ul></li>
            <li>Second item</li>
        </ul>
        <ol start="9">
            <li>Nine</li>
            <li>Ten</li>
        </ol>
        <blockquote><p>Quoted one</p><p>Quoted two</p></blockquote>
        <p>Use <code>x + 1</code> and <code>`tick`</code>.</p>
        <pre><code class="foo language-rust">fn main() {
    let s = "```";
}
</code></pre>
        <pre>plain code
line two
</pre>
        <table>
            <caption>Specs</caption>
            <thead><tr><th>Key</th><th>Val | Unit</th></tr></thead>
            <tbody><tr><th>Mass</th><td>42 g</td></tr></tbody>
        </table>
        <table><tr><td>Layout A</td><td>Layout B</td></tr></table>
    </body>"#;

    assert_eq!(
        written(html),
        "- First item\n\n  Continuation\n\n  - Nested\n- Second item\n\n\
         9.  Nine\n10. Ten\n\n\
         > Quoted one\n> \n> Quoted two\n\n\
         Use `x + 1` and `` `tick` ``.\n\n\
         ````rust\nfn main() {\n    let s = \"```\";\n}\n````\n\n\
         ```\nplain code\nline two\n```\n\n\
         Specs\n\n\
         | Key | Val \\| Unit |\n| --- | --- |\n| Mass | 42 g |\n\n\
         Layout A\n\nLayout B\n"
    );
}

#[test]
fn escaping_whitespace_and_nested_table_in_cell_match_expected_markdown() {
    let html = r"<body>
        <p># Not heading</p>
        <p>1. Not list</p>
        <p>- Not bullet</p>
        <p>&gt; Not quote</p>
        <p>*stars* _under_ [brack] `code` \slash &lt;div&gt; &lt;123&gt;</p>
        <table>
            <tr><th>Outer</th><td><table><tr><th>Inner</th><td>Val</td></tr></table></td></tr>
        </table>
    </body>";

    assert_eq!(
        written(html),
        "\\# Not heading\n\n\
         1\\. Not list\n\n\
         \\- Not bullet\n\n\
         \\> Not quote\n\n\
         \\*stars\\* \\_under\\_ \\[brack\\] \\`code\\` \\\\slash \\<div> <123>\n\n\
         | Outer | Inner Val |\n| --- | --- |\n"
    );
}

/// Covers: story:6-1
#[test]
fn ordered_list_with_table_crossing_max_depth_preserves_cell_text() {
    // Place `<ol>` right below `MAX_DEPTH` so its direct `<table>` child
    // crosses `MAX_DEPTH` and pushes flattened descendants into `deferred`.
    let html = nested(
        MAX_DEPTH - 2,
        "<ol><li>first</li><table><tbody><tr><td>deep-table-cell</td></tr></tbody></table></ol>",
    );
    let rendered = written(&html);
    assert!(
        rendered.contains("first"),
        "ordered list item missing: {rendered:?}"
    );
    assert!(
        rendered.contains("deep-table-cell"),
        "deferred table cell text inside <ol> across MAX_DEPTH was dropped: {rendered:?}"
    );
}
