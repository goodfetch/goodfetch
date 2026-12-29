//! Expanded table grid tests (Spec #4756, ticket #4861): verifies cell
//! identity across row/column spans, ordered parent-to-child and row
//! headers, nested table separation, captions, holes, overlapping spans,
//! malformed spans, arithmetic overflow, pre-allocation area refusal,
//! explicit bounded truncation, grid-off parity, Markdown parity, main-content
//! independence, and F1 counted work.

use std::collections::BTreeMap;

use goodfetch_counted_work::{CountedWork, ParsedHtml, Row};
use goodfetch_protocol::page::read::PageField;
use goodfetch_protocol::page::{FormatsRequest, Table};
use serde_json::json;

use super::{
    CellId, CellKind, GridOverflowPolicy, GridPosition, GridSlot, SpanAttribute, TableAnomaly,
    TableGridBounds, TableGridOptions, TableGridOutcome, TableGridRefusal, TableSectionKind,
    TableTruncationReason, read_tables,
};
use crate::fields::{FieldElement, Fields, Found};
use crate::{
    CleanUp, Context, Document, Serialization, formats, resolved_tables, resolved_tables_of,
};

const URL: &str = "https://prices.test/eu/catalog";

fn doc(html: &str) -> Document<'_> {
    Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Served,
    }
}

fn header_texts(slot: &GridSlot) -> Vec<&str> {
    match slot {
        GridSlot::Occupied(cell) => cell
            .headers()
            .into_iter()
            .map(|h| h.text.as_ref())
            .collect(),
        GridSlot::Hole => panic!("expected occupied slot, got hole"),
    }
}

fn col_header_texts(slot: &GridSlot) -> Vec<&str> {
    match slot {
        GridSlot::Occupied(cell) => cell
            .column_headers
            .iter()
            .map(|h| h.text.as_ref())
            .collect(),
        GridSlot::Hole => panic!("expected occupied slot, got hole"),
    }
}

fn row_header_texts(slot: &GridSlot) -> Vec<&str> {
    match slot {
        GridSlot::Occupied(cell) => cell.row_headers.iter().map(|h| h.text.as_ref()).collect(),
        GridSlot::Hole => panic!("expected occupied slot, got hole"),
    }
}

const FRANCE_PRICES_HTML: &str = r#"<!doctype html>
<html>
<body>
  <article>
    <h1>European shipping guide</h1>
    <p>This article explains general delivery rules across European zones without repeating the tariff table below.</p>
    <p>Rates depend on destination zone and whether value-added tax applies to the shipment.</p>
  </article>
  <aside>
    <table>
      <caption>European Pricing</caption>
      <thead>
        <tr>
          <th rowspan="2">Country</th>
          <th colspan="2">Price</th>
        </tr>
        <tr>
          <th>Before tax</th>
          <th>After tax</th>
        </tr>
      </thead>
      <tbody>
        <tr>
          <th rowspan="2" scope="rowgroup">France</th>
          <td>100</td>
          <td>120</td>
        </tr>
        <tr>
          <td>200</td>
          <td>240</td>
        </tr>
      </tbody>
    </table>
  </aside>
</body>
</html>"#;

/// Ticket #4861 Slice 1: France spans two rows under one Price heading with
/// two tax headings (Before tax, After tax). Every covered position traces
/// back to its exact original cell (`CellId`) and ordered headings, without
/// double-counting France, independently of Main content, and with zero
/// readability runs.
#[test]
fn france_rowspan_under_price_and_tax_headings_traces_cells_and_ordered_headers() {
    let work = CountedWork::default();
    let context = Context {
        work: work.clone(),
        ..Context::default()
    };
    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds::default(),
    };

    let resolved = resolved_tables(&doc(FRANCE_PRICES_HTML), &options, &context);
    assert_eq!(resolved.len(), 1);
    let first = &resolved[0];
    assert_eq!(first.table_index, 0);
    assert_eq!(first.parent_table_index, None);
    assert_eq!(first.table.caption.as_deref(), Some("European Pricing"));
    assert_eq!(
        first.table.header_rows,
        vec![
            vec!["Country".to_owned(), "Price".to_owned()],
            vec!["Before tax".to_owned(), "After tax".to_owned()],
        ]
    );
    assert_eq!(
        first.table.body_rows,
        vec![
            vec!["France".to_owned(), "100".to_owned(), "120".to_owned()],
            vec!["200".to_owned(), "240".to_owned()],
        ]
    );

    let TableGridOutcome::Expanded(grid) = first.grid.as_ref().expect("grid requested") else {
        panic!("expected expanded grid");
    };
    assert_eq!((grid.row_count, grid.col_count), (4, 3));
    assert!(grid.anomalies.is_empty(), "{:?}", grid.anomalies);
    assert_eq!(grid.truncated, None);
    assert_eq!(grid.sections.len(), 2);
    assert_eq!(grid.sections[0].kind, TableSectionKind::Head);
    assert_eq!(
        (grid.sections[0].start_row, grid.sections[0].row_count),
        (0, 2)
    );
    assert_eq!(grid.sections[1].kind, TableSectionKind::Body);
    assert_eq!(
        (grid.sections[1].start_row, grid.sections[1].row_count),
        (2, 2)
    );

    // France keeps ONE original cell identity across rows 2 and 3.
    let (GridSlot::Occupied(france_top), GridSlot::Occupied(france_bottom)) =
        (&grid.rows[2][0], &grid.rows[3][0])
    else {
        panic!("France slots should be occupied");
    };
    assert_eq!(france_top.cell_id, france_bottom.cell_id);
    assert!(france_top.is_origin);
    assert!(!france_bottom.is_origin);
    assert_eq!((france_top.row_offset, france_top.col_offset), (0, 0));
    assert_eq!((france_bottom.row_offset, france_bottom.col_offset), (1, 0));
    let france_source = &grid.cells[france_top.cell_id.0];
    assert_eq!(france_source.text, "France");
    assert_eq!(france_source.kind, CellKind::Header);
    assert_eq!(france_source.origin, Some(GridPosition { row: 2, col: 0 }));

    // Row 2 prices: 100 (Before tax) and 120 (After tax)
    let GridSlot::Occupied(price_100) = &grid.rows[2][1] else {
        panic!("expected 100");
    };
    let GridSlot::Occupied(price_120) = &grid.rows[2][2] else {
        panic!("expected 120");
    };
    assert_eq!(grid.cells[price_100.cell_id.0].text, "100");
    assert_eq!(grid.cells[price_120.cell_id.0].text, "120");
    assert_eq!(col_header_texts(&grid.rows[2][1]), ["Price", "Before tax"]);
    assert_eq!(row_header_texts(&grid.rows[2][1]), ["France"]);
    assert_eq!(
        header_texts(&grid.rows[2][1]),
        ["Price", "Before tax", "France"]
    );
    assert_eq!(col_header_texts(&grid.rows[2][2]), ["Price", "After tax"]);
    assert_eq!(row_header_texts(&grid.rows[2][2]), ["France"]);

    // Row 3 prices: 200 (Before tax) and 240 (After tax) still trace to France
    let GridSlot::Occupied(price_200) = &grid.rows[3][1] else {
        panic!("expected 200");
    };
    let GridSlot::Occupied(price_240) = &grid.rows[3][2] else {
        panic!("expected 240");
    };
    assert_eq!(grid.cells[price_200.cell_id.0].text, "200");
    assert_eq!(grid.cells[price_240.cell_id.0].text, "240");
    assert_eq!(col_header_texts(&grid.rows[3][1]), ["Price", "Before tax"]);
    assert_eq!(row_header_texts(&grid.rows[3][1]), ["France"]);
    assert_eq!(col_header_texts(&grid.rows[3][2]), ["Price", "After tax"]);
    assert_eq!(row_header_texts(&grid.rows[3][2]), ["France"]);

    // F1 counted work: 1 parse, 0 readability runs, 0 tree copies, 0 file opens.
    assert_eq!(work.read(Row::PageParses), 1);
    assert_eq!(work.read(Row::PageReadabilityRuns), 0);
    assert_eq!(work.read(Row::PageTreeCopies), 0);
    assert_eq!(work.read(Row::PageFileOpens), 0);
}

/// Grid-off behavior matches ordinary `formats({ tables: true })` and leaves
/// ordinary Markdown unchanged, performing zero grid expansion.
#[test]
fn grid_off_matches_ordinary_tables_and_preserves_markdown() {
    let request: FormatsRequest =
        serde_json::from_value(json!({ "tables": true, "markdown": { "content": "full" } }))
            .unwrap();
    let ordinary = formats(&doc(FRANCE_PRICES_HTML), &request, &Context::default());
    let off = resolved_tables(
        &doc(FRANCE_PRICES_HTML),
        &TableGridOptions::default(),
        &Context::default(),
    );

    let ordinary_tables: Vec<Table> = off.iter().map(|t| t.table.clone()).collect();
    assert_eq!(ordinary.tables.as_deref(), Some(ordinary_tables.as_slice()));
    assert!(off.iter().all(|t| t.grid.is_none()));
    assert!(
        ordinary
            .markdown
            .as_deref()
            .is_some_and(|md| md.contains("| France | 100 | 120 |"))
    );
}

/// Nested tables remain distinct in document order with their own captions
/// and grids, while the enclosing cell links to its child table index and
/// omits nested table text.
#[test]
fn nested_tables_stay_distinct_and_link_parent_and_child_identities() {
    let html = r#"<table>
      <caption>Outer Rates</caption>
      <thead><tr><th>Zone</th><th>Breakdown</th></tr></thead>
      <tbody>
        <tr>
          <th scope="row">EU</th>
          <td>See detail
            <table>
              <caption>VAT Detail</caption>
              <tr><th>Tax</th><td>20%</td></tr>
            </table>
          </td>
        </tr>
      </tbody>
      <tfoot><tr><td>Summary</td><td>Done</td></tr></tfoot>
    </table>"#;

    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds::default(),
    };
    let resolved = resolved_tables(&doc(html), &options, &Context::default());
    assert_eq!(resolved.len(), 2);

    assert_eq!(resolved[0].table_index, 0);
    assert_eq!(resolved[0].parent_table_index, None);
    assert_eq!(resolved[0].table.caption.as_deref(), Some("Outer Rates"));

    assert_eq!(resolved[1].table_index, 1);
    assert_eq!(resolved[1].parent_table_index, Some(0));
    assert_eq!(resolved[1].table.caption.as_deref(), Some("VAT Detail"));

    let TableGridOutcome::Expanded(outer) = resolved[0].grid.as_ref().unwrap() else {
        panic!("outer grid expected");
    };
    let GridSlot::Occupied(detail_slot) = &outer.rows[1][1] else {
        panic!("expected detail slot");
    };
    let detail_cell = &outer.cells[detail_slot.cell_id.0];
    assert_eq!(detail_cell.text, "See detail");
    assert_eq!(detail_cell.nested_table_indices, vec![1]);
    assert_eq!(
        outer.sections.last().map(|s| s.kind),
        Some(TableSectionKind::Foot)
    );

    let TableGridOutcome::Expanded(inner) = resolved[1].grid.as_ref().unwrap() else {
        panic!("inner grid expected");
    };
    assert_eq!((inner.row_count, inner.col_count), (1, 2));
    assert_eq!(row_header_texts(&inner.rows[0][1]), ["Tax"]);
}

/// Irregular short rows produce explicit `GridSlot::Hole` slots and
/// `TableAnomaly::Hole` entries, while overlapping spans flag
/// `TableAnomaly::Overlap` and retain both cell IDs on the colliding slot.
#[test]
fn holes_and_overlapping_spans_are_flagged_explicitly() {
    let html = r#"<table>
      <tr><th>A</th><th>B</th><th>C</th></tr>
      <tr><td>r1c0</td><td rowspan="2">spanB</td><td>r1c2</td></tr>
      <tr><td colspan="2">overlapD</td></tr>
    </table>"#;

    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds::default(),
    };
    let resolved = resolved_tables(&doc(html), &options, &Context::default());
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().unwrap() else {
        panic!("expected expanded grid");
    };

    assert_eq!((grid.row_count, grid.col_count), (3, 3));
    // Slot (2, 1) has spanB (CellId(4)) overlapped by overlapD (CellId(6)).
    let GridSlot::Occupied(colliding) = &grid.rows[2][1] else {
        panic!("expected occupied colliding slot");
    };
    assert_eq!(colliding.cell_id, CellId(4));
    assert_eq!(colliding.overlapping_cells, vec![CellId(6)]);
    assert!(grid.anomalies.contains(&TableAnomaly::Overlap {
        row: 2,
        col: 1,
        existing_cell: CellId(4),
        overlapping_cell: CellId(6),
    }));

    // Slot (2, 2) is an unoccupied hole.
    assert_eq!(grid.rows[2][2], GridSlot::Hole);
    assert!(
        grid.anomalies
            .contains(&TableAnomaly::Hole { row: 2, col: 2 })
    );
}

/// Excessive expanded area and span arithmetic overflow are refused BEFORE
/// grid allocation while keeping the ordinary `Table` intact.
#[test]
fn oversized_area_and_span_overflow_are_refused_before_allocation() {
    let huge_area_html = r#"<table>
      <tr><td colspan="100000" rowspan="100000">Huge</td></tr>
    </table>"#;
    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds {
            max_rows: 100,
            max_cols: 100,
            max_area: 1_000,
            overflow_policy: GridOverflowPolicy::Refuse,
            ..TableGridBounds::default()
        },
    };
    let resolved = resolved_tables(&doc(huge_area_html), &options, &Context::default());
    assert_eq!(resolved[0].table.body_rows, vec![vec!["Huge".to_owned()]]);
    assert!(matches!(
        resolved[0].grid,
        Some(TableGridOutcome::Refused(TableGridRefusal::ExcessiveArea {
            required_rows: 100_000,
            required_cols: 100_000,
            ..
        }))
    ));

    let overflow_html = r#"<table>
      <tr><td colspan="999999999999999999999999999999">Overflow</td></tr>
    </table>"#;
    let overflow_resolved = resolved_tables(&doc(overflow_html), &options, &Context::default());
    assert!(matches!(
        overflow_resolved[0].grid,
        Some(TableGridOutcome::Refused(
            TableGridRefusal::SpanArithmeticOverflow {
                cell_id: CellId(0),
                attribute: SpanAttribute::Colspan,
                ..
            }
        ))
    ));
}

/// Malformed spans (`colspan="0"`, negative, non-numeric) record
/// `TableAnomaly::MalformedSpan` and fall back to 1; `rowspan="0"` spans to
/// the end of its section; `GridOverflowPolicy::Truncate` bounds allocation
/// explicitly and flags `TableAnomaly::Truncated`.
#[test]
fn malformed_spans_rowspan_zero_and_explicit_bounded_truncation() {
    let html = r#"<table>
      <tbody>
        <tr>
          <th rowspan="0" scope="rowgroup">GroupA</th>
          <td colspan="0">badColZero</td>
          <td rowspan="-3">badRowNeg</td>
          <td colspan="abc">badText</td>
        </tr>
        <tr>
          <td>r2c1</td>
          <td>r2c2</td>
          <td>r2c3</td>
        </tr>
      </tbody>
      <tbody>
        <tr><td>nextGroup</td><td>b2</td><td>b3</td><td>b4</td></tr>
      </tbody>
    </table>"#;

    let expanded = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = expanded[0].grid.as_ref().unwrap() else {
        panic!("expected expanded grid");
    };
    assert_eq!((grid.row_count, grid.col_count), (3, 4));
    // GroupA's rowspan="0" stops at the end of its tbody (rows 0..2), not spilling into row 2.
    assert_eq!(grid.cells[0].rowspan, 2);
    let GridSlot::Occupied(r1c0) = &grid.rows[1][0] else {
        panic!("expected GroupA continuation");
    };
    assert_eq!(r1c0.cell_id, CellId(0));
    let GridSlot::Occupied(r2c0) = &grid.rows[2][0] else {
        panic!("expected nextGroup");
    };
    assert_eq!(grid.cells[r2c0.cell_id.0].text, "nextGroup");
    assert_eq!(
        grid.anomalies
            .iter()
            .filter(|a| matches!(a, TableAnomaly::MalformedSpan { .. }))
            .count(),
        3
    );

    // Explicit bounded truncation under Truncate policy.
    let truncated = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_rows: 2,
                max_cols: 3,
                max_area: 4,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(tgrid) = truncated[0].grid.as_ref().unwrap() else {
        panic!("expected truncated grid");
    };
    assert!(tgrid.row_count * tgrid.col_count <= 4);
    assert_eq!((tgrid.row_count, tgrid.col_count), (1, 3));
    let trunc = tgrid.truncated.expect("truncation metadata expected");
    assert_eq!(trunc.reason, TableTruncationReason::MaxArea);
    assert_eq!((trunc.observed_rows, trunc.observed_cols), (3, 4));
    assert_eq!((trunc.kept_rows, trunc.kept_cols), (1, 3));
    assert!(tgrid.anomalies.contains(&TableAnomaly::Truncated(trunc)));
    // Truncated cells beyond kept rows have origin = None.
    assert!(tgrid.cells.iter().any(|cell| cell.origin.is_none()));
}

/// Explicit HTML `headers="..."` attributes override implicit header search
/// in their declared order, and clean-up + shadow composition apply before
/// grid resolution without running Main content.
#[test]
fn explicit_headers_clean_up_shadow_composition_and_kept_tree_reuse() {
    struct DropPromo;
    impl CleanUp for DropPromo {
        fn remove(&self, document: &ParsedHtml, _url: &str) -> bool {
            let work = CountedWork::default();
            let matcher = work.literal_selector(Row::PageSelectorCompilations, ".promo");
            let found = document.select_matcher(&matcher);
            let removed = !found.is_empty();
            found.remove();
            removed
        }
    }

    let html = r#"<!doctype html><html><body>
      <div class="promo"><table><tr><td>Ad table</td></tr></table></div>
      <div id="host">
        <template shadowrootmode="open">
          <table>
            <tr><th id="h-net">Net</th><th id="h-cur">EUR</th></tr>
            <tr><td headers="h-cur h-net">42</td><td>ignored</td></tr>
          </table>
        </template>
      </div>
    </body></html>"#;

    let work = CountedWork::default();
    let context = Context {
        clean_up: Some(&DropPromo),
        work: work.clone(),
        ..Context::default()
    };
    let dom_doc = Document {
        html,
        url: URL,
        base_url: URL,
        serialization: Serialization::Dom,
    };
    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds::default(),
    };

    let resolved = resolved_tables(&dom_doc, &options, &context);
    assert_eq!(resolved.len(), 1);
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().unwrap() else {
        panic!("expected expanded grid");
    };
    assert_eq!(header_texts(&grid.rows[1][0]), ["EUR", "Net"]);
    assert_eq!(work.read(Row::PageParses), 1);
    assert_eq!(work.read(Row::PageReadabilityRuns), 0);

    // Reusing an already-parsed kept tree via `resolved_tables_of` adds 0 parses.
    #[expect(
        clippy::disallowed_methods,
        reason = "test creates a kept tree once to verify zero additional parses in resolved_tables_of"
    )]
    let kept = work.parse_html(Row::PageParses, html);
    let parses_before = work.read(Row::PageParses);
    let reused = resolved_tables_of(&dom_doc, &kept, &options, &context);
    assert_eq!(reused, resolved);
    assert_eq!(work.read(Row::PageParses), parses_before);
    assert_eq!(work.read(Row::PageTreeCopies), 1);

    // Direct `read_tables` on an existing tree adds 0 parses and 0 tree copies.
    let direct = read_tables(&kept, &options, &work);
    assert_eq!(direct.len(), 1);
    assert_eq!(work.read(Row::PageParses), parses_before);
    assert_eq!(work.read(Row::PageTreeCopies), 1);
}

/// Ticket #4861 AC: retain one-call 1-field and 20-field `Fields::read`
/// checks including a partial row, with zero extra selector/grid work.
#[test]
fn one_field_and_twenty_field_single_call_reads_preserve_partial_rows() {
    let work = CountedWork::default();
    let one_field_spec: BTreeMap<String, PageField> = BTreeMap::from([(
        "title".to_owned(),
        serde_json::from_value(json!({ "locator": { "kind": "css", "selector": "h1" } })).unwrap(),
    )]);
    let one_read = Fields::of(&one_field_spec, &work).read(
        vec![Found::One(Some(FieldElement {
            tag: "h1".to_owned(),
            text: "Pricing".to_owned(),
            attributes: Vec::new(),
        }))],
        URL,
    );
    assert_eq!(one_read.values["title"], json!("Pricing"));
    assert_eq!(one_read.unread.len(), 0);

    let mut twenty_fields: BTreeMap<String, PageField> = (0..19)
        .map(|i| {
            (
                format!("f{i:02}"),
                serde_json::from_value(
                    json!({ "locator": { "kind": "css", "selector": format!(".f{i}") } }),
                )
                .unwrap(),
            )
        })
        .collect();
    twenty_fields.insert(
        "rows".to_owned(),
        serde_json::from_value(json!({
            "rows": { "kind": "css", "selector": "tr" },
            "fields": {
                "country": { "locator": { "kind": "css", "selector": "th" } },
                "price": { "locator": { "kind": "css", "selector": "td" } }
            }
        }))
        .unwrap(),
    );

    let mut found: Vec<Found> = (0..19)
        .map(|i| {
            Found::One(Some(FieldElement {
                tag: "span".to_owned(),
                text: format!("v{i}"),
                attributes: Vec::new(),
            }))
        })
        .collect();
    // Partial row: second row has country but lacks price.
    found.push(Found::Rows(vec![
        vec![
            Some(FieldElement {
                tag: "th".to_owned(),
                text: "France".to_owned(),
                attributes: Vec::new(),
            }),
            Some(FieldElement {
                tag: "td".to_owned(),
                text: "100".to_owned(),
                attributes: Vec::new(),
            }),
        ],
        vec![
            Some(FieldElement {
                tag: "th".to_owned(),
                text: "Germany".to_owned(),
                attributes: Vec::new(),
            }),
            None,
        ],
    ]));

    let twenty_read = Fields::of(&twenty_fields, &work).read(found, URL);
    assert_eq!(twenty_read.values.len(), 20);
    assert_eq!(
        twenty_read.values["rows"],
        json!([
            { "country": "France", "price": "100" },
            { "country": "Germany", "price": null },
        ])
    );
    assert_eq!(twenty_read.unread.len(), 1);
    assert_eq!(twenty_read.unread[0].field, "/rows/1/price");
    assert_eq!(work.read(Row::PageParses), 0);
    assert_eq!(work.read(Row::PageSelectorCompilations), 0);
}

/// Without `<thead>`, a leading all-`<th>` row whose cell spans into the
/// following data row in the same implicit `<tbody>` preserves ADR 0007's
/// ordinary `header_rows`/`body_rows` split while keeping the expanded grid
/// intact without a phantom row or column shift.
#[test]
fn implicit_tbody_leading_header_rowspan_crossing_into_data_preserves_grid_layout() {
    let html = r#"<table>
      <tr><th rowspan="2">Country</th><th>Price</th></tr>
      <tr><td>100</td></tr>
    </table>"#;

    let options = TableGridOptions {
        expand_grid: true,
        bounds: TableGridBounds::default(),
    };
    let resolved = resolved_tables(&doc(html), &options, &Context::default());
    assert_eq!(resolved.len(), 1);
    // Ordinary rows still match ADR 0007 (#786) unchanged.
    assert_eq!(
        resolved[0].table.header_rows,
        vec![vec!["Country".to_owned(), "Price".to_owned()]]
    );
    assert_eq!(resolved[0].table.body_rows, vec![vec!["100".to_owned()]]);

    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!((grid.row_count, grid.col_count), (2, 2));
    assert!(grid.anomalies.is_empty(), "{:?}", grid.anomalies);

    let (GridSlot::Occupied(top), GridSlot::Occupied(bottom)) =
        (&grid.rows[0][0], &grid.rows[1][0])
    else {
        panic!("Country should occupy rows 0 and 1 at col 0");
    };
    assert_eq!(top.cell_id, bottom.cell_id);
    assert!(top.is_origin);
    assert!(!bottom.is_origin);
    assert_eq!(grid.cells[top.cell_id.0].text, "Country");

    let GridSlot::Occupied(price) = &grid.rows[1][1] else {
        panic!("100 should sit at (1, 1) under Price");
    };
    assert_eq!(grid.cells[price.cell_id.0].text, "100");
    assert_eq!(col_header_texts(&grid.rows[1][1]), ["Price"]);
    assert_eq!(row_header_texts(&grid.rows[1][1]), ["Country"]);
}

/// Unavailable DOM markers are redacted identically by `resolved_tables` and
/// `formats({ tables: true })` so ordinary rows stay identical across both
/// entry points.
#[test]
fn resolved_tables_matches_formats_when_unavailable_markers_are_present() {
    let html = r#"<!doctype html><html><body>
      <table>
        <thead><tr><th>Item</th><th>Value</th></tr></thead>
        <tbody>
          <tr><td>Visible</td><td>10</td></tr>
          <tr data-goodfetch-unavailable="redacted"><td>Secret</td><td>99</td></tr>
        </tbody>
      </table>
    </body></html>"#;

    let request: FormatsRequest = serde_json::from_value(json!({ "tables": true })).unwrap();
    let ordinary = formats(&doc(html), &request, &Context::default());
    let resolved = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let resolved_ordinary: Vec<Table> = resolved.iter().map(|t| t.table.clone()).collect();
    assert_eq!(
        ordinary.tables.as_deref(),
        Some(resolved_ordinary.as_slice())
    );
    assert_eq!(
        resolved[0].table.body_rows,
        vec![vec!["Visible".to_owned(), "10".to_owned()]]
    );
}

fn assert_three_page_f1_counts_stay_bounded(expand_grid: bool) {
    let pages = [
        "<table><tr><th>A</th></tr><tr><td>1</td></tr></table>",
        "<table><tr><th>B</th><th>C</th></tr><tr><td colspan=\"2\">2</td></tr></table>",
        FRANCE_PRICES_HTML,
    ];
    let work = CountedWork::default();
    let context = Context {
        work: work.clone(),
        ..Context::default()
    };
    let options = TableGridOptions {
        expand_grid,
        bounds: TableGridBounds::default(),
    };
    let mut compiles_after_first = 0u64;
    for (idx, html) in pages.iter().enumerate() {
        let out = resolved_tables(&doc(html), &options, &context);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].grid.is_some(), expand_grid);
        if idx == 0 {
            compiles_after_first = work.read(Row::PageSelectorCompilations);
        }
    }
    assert_eq!(work.read(Row::PageParses), 3);
    assert_eq!(work.read(Row::PageTreeCopies), 0);
    assert_eq!(work.read(Row::PageReadabilityRuns), 0);
    assert_eq!(work.read(Row::PageFileOpens), 0);
    assert_eq!(
        work.read(Row::PageSelectorCompilations),
        compiles_after_first,
        "marginal selector compilations on pages 2..3 must be 0"
    );
}

/// Across three distinct pages sharing one `CountedWork`, `resolved_tables`
/// with grid expansion off adds 1 parse per page, 0 readability runs, 0 tree
/// copies, 0 file opens, and caches its `table` selector after the first page.
#[test]
fn three_page_f1_counts_stay_bounded_with_grid_off() {
    assert_three_page_f1_counts_stay_bounded(false);
}

/// Across three distinct pages sharing one `CountedWork`, `resolved_tables`
/// with grid expansion on adds 1 parse per page, 0 readability runs, 0 tree
/// copies, 0 file opens, and caches its `table` selector after the first page.
#[test]
fn three_page_f1_counts_stay_bounded_with_grid_on() {
    assert_three_page_f1_counts_stay_bounded(true);
}

/// Regression (R1 Disp-B4a): when an implicit-`<tbody>` leading all-`<th>` row
/// has a `rowspan` crossing into data rows, its column headers remain table-wide
/// for subsequent `<tbody>` sections instead of disappearing.
#[test]
fn crossing_rowspan_leading_header_row_remains_table_wide_for_later_tbodies() {
    let html = r#"<table>
      <tbody>
        <tr><th rowspan="2">Country</th><th>Price</th></tr>
        <tr><td>100</td></tr>
      </tbody>
      <tbody>
        <tr><th>Germany</th><td>200</td></tr>
      </tbody>
    </table>"#;

    let resolved = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    assert_eq!(
        resolved[0].table.header_rows,
        vec![vec!["Country".to_owned(), "Price".to_owned()]]
    );
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!(col_header_texts(&grid.rows[1][1]), ["Price"]);
    assert_eq!(row_header_texts(&grid.rows[1][1]), ["Country"]);
    assert_eq!(col_header_texts(&grid.rows[2][0]), ["Country"]);
    assert_eq!(col_header_texts(&grid.rows[2][1]), ["Price"]);
    assert_eq!(row_header_texts(&grid.rows[2][1]), ["Germany"]);
}

/// Regression (R1 Disp-B4b): a prior whole all-`<th>` `<tbody>` stays promoted
/// as `Head` even when a following `<tbody>` has a crossing-`rowspan` leading
/// header row, so both header levels apply to data cells below.
#[test]
fn prior_all_header_tbody_stays_promoted_when_next_tbody_crosses_rowspan() {
    let html = r#"<table>
      <tbody>
        <tr><th>Group</th><th>Price</th></tr>
      </tbody>
      <tbody>
        <tr><th rowspan="2">Country</th><th>Sub</th></tr>
        <tr><td>100</td></tr>
      </tbody>
    </table>"#;

    let resolved = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!(grid.sections[0].kind, TableSectionKind::Head);
    assert_eq!(col_header_texts(&grid.rows[2][1]), ["Price", "Sub"]);
    assert_eq!(row_header_texts(&grid.rows[2][1]), ["Country"]);
}

/// Regression (R1 Disp-N3a): zero-dimension truncation normalizes symmetrically
/// to `(0, 0)` with empty `rows` and `sections` for both `max_rows: 0` and
/// `max_cols: 0`.
#[test]
fn zero_dimension_truncation_normalizes_symmetrically_to_empty_grid() {
    let html = "<table><tr><td>A</td><td>B</td></tr><tr><td>C</td><td>D</td></tr></table>";

    let zero_rows = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_rows: 0,
                max_cols: 10,
                max_area: 100,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(zr) = zero_rows[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!((zr.row_count, zr.col_count), (0, 0));
    assert_eq!(zr.rows.len(), 0);
    assert_eq!(zr.sections.len(), 0);

    let zero_cols = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_rows: 10,
                max_cols: 0,
                max_area: 100,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(zc) = zero_cols[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!((zc.row_count, zc.col_count), (0, 0));
    assert_eq!(zc.rows.len(), 0);
    assert_eq!(zc.sections.len(), 0);
}

/// Regression (R1 Disp-N3b): `<th scope="rowgroup">` without `rowspan` applies
/// to later rows in the same `<tbody>` and stops at the next `<tbody>`.
#[test]
fn scope_rowgroup_without_rowspan_applies_to_later_rows_in_same_tbody() {
    let html = r#"<table>
      <tbody>
        <tr><th scope="rowgroup">GroupA</th><td>100</td></tr>
        <tr><td>Sub1</td><td>200</td></tr>
      </tbody>
      <tbody>
        <tr><td>GroupB</td><td>300</td></tr>
      </tbody>
    </table>"#;

    let resolved = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!(row_header_texts(&grid.rows[0][1]), ["GroupA"]);
    assert_eq!(row_header_texts(&grid.rows[1][0]), ["GroupA"]);
    assert_eq!(row_header_texts(&grid.rows[1][1]), ["GroupA"]);
    assert_eq!(row_header_texts(&grid.rows[2][1]), Vec::<&str>::new());
}

/// Regression (R1 Disp-B3): staggered `rowspan` intervals under `Truncate`
/// complete in near-linear time instead of O(K^3) cubic blowup.
#[test]
fn staggered_rowspans_under_truncate_avoid_cubic_blowup() {
    use std::fmt::Write as _;

    let mut html = String::from("<table><tbody>");
    // 600 staggered reverse-ordered active spans + 400 trailing rows.
    for row in 0..600usize {
        let prefix = 600 - row;
        let _ = write!(html, "<tr><td colspan=\"{prefix}\">p</td>");
        html.push_str("<td rowspan=\"2000\">s</td></tr>");
    }
    for _ in 0..400 {
        html.push_str("<tr><td>x</td></tr>");
    }
    html.push_str("</tbody></table>");

    let resolved = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_rows: 10,
                max_cols: 10,
                max_area: 100,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected truncated grid");
    };
    assert_eq!((grid.row_count, grid.col_count), (10, 10));
    let trunc = grid.truncated.expect("truncation metadata expected");
    assert_eq!(trunc.observed_rows, 2_599);
    assert_eq!(trunc.observed_cols, 601);
}

/// Regression (R1 Std-BLOCKING-1a): header-heavy tables passing `max_area` are
/// refused before allocating millions of `HeaderRef` entries under `Refuse`,
/// and header text is shared via `Arc<str>` across slots.
#[test]
fn header_heavy_table_within_max_area_is_refused_before_header_allocation() {
    let label = "H".repeat(1024);
    let mut html = String::from("<table><thead>");
    for _ in 0..100 {
        html.push_str("<tr><th colspan=\"250\">");
        html.push_str(&label);
        html.push_str("</th></tr>");
    }
    html.push_str("</thead><tbody>");
    for _ in 0..100 {
        html.push_str("<tr><td colspan=\"250\">x</td></tr>");
    }
    html.push_str("</tbody></table>");

    let resolved = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    assert!(matches!(
        resolved[0].grid,
        Some(TableGridOutcome::Refused(
            TableGridRefusal::ExcessiveHeaderRefs {
                required_header_refs: Some(3_737_500),
                max_header_refs: 200_000,
            }
        ))
    ));
}

/// Regression (R1 Std-BLOCKING-1b): explicit `headers="..."` amplification
/// within `max_area` is refused under `Refuse` and capped cleanly under
/// `Truncate` with shared `Arc<str>` text.
#[test]
fn explicit_header_amplification_is_refused_or_bounded_under_truncate() {
    use std::fmt::Write as _;

    let mut html = String::from("<table><thead><tr>");
    let mut ids = String::new();
    for i in 0..100 {
        let _ = write!(html, "<th id=\"h{i}\">Header{i}</th>");
        if i > 0 {
            ids.push(' ');
        }
        let _ = write!(ids, "h{i}");
    }
    html.push_str("</tr></thead><tbody><tr><td colspan=\"250\" rowspan=\"199\" headers=\"");
    html.push_str(&ids);
    html.push_str("\">val</td></tr></tbody></table>");

    let refused = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    assert!(matches!(
        refused[0].grid,
        Some(TableGridOutcome::Refused(
            TableGridRefusal::ExcessiveHeaderRefs { .. }
        ))
    ));

    let truncated = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_header_refs: 250,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = truncated[0].grid.as_ref().expect("grid expected")
    else {
        panic!("expected truncated grid");
    };
    let stored_refs: usize = grid
        .rows
        .iter()
        .flatten()
        .map(|slot| match slot {
            GridSlot::Occupied(cell) => {
                cell.explicit_headers.len() + cell.column_headers.len() + cell.row_headers.len()
            }
            GridSlot::Hole => 0,
        })
        .sum();
    assert!(
        stored_refs <= 250,
        "stored header refs exceeded cap: {stored_refs}"
    );
    assert!(
        grid.anomalies
            .iter()
            .any(|a| matches!(a, TableAnomaly::HeaderRefsTruncated { limit: 250, .. }))
    );

    // Verify Arc<str> sharing between two slots referencing the same header.
    let (GridSlot::Occupied(a), GridSlot::Occupied(b)) = (&grid.rows[1][0], &grid.rows[1][1])
    else {
        panic!("expected occupied spanned slots");
    };
    assert!(std::sync::Arc::ptr_eq(
        &a.explicit_headers[0].text,
        &b.explicit_headers[0].text
    ));
}

/// Regression (R1 Std-BLOCKING-2): hostile overlapping spans within `max_area`
/// are refused under `Refuse` (`ExcessiveOverlaps`) and bounded in both memory
/// and CPU under `Truncate` (`OverlapsTruncated`).
#[test]
fn hostile_overlapping_spans_within_max_area_are_refused_or_capped() {
    use std::fmt::Write as _;

    let mut html = String::from("<table><tbody>");
    for k in 0..=100usize {
        html.push_str("<tr>");
        for _ in 0..(100 - k) {
            html.push_str("<td>a</td>");
        }
        let _ = write!(
            html,
            "<td colspan=\"{}\" rowspan=\"{}\">s</td></tr>",
            150 + k,
            200 - k
        );
    }
    html.push_str("</tbody></table>");

    let refused = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    assert_eq!(
        refused[0].grid,
        Some(TableGridOutcome::Refused(
            TableGridRefusal::ExcessiveOverlaps {
                max_overlaps: 1_024,
            }
        ))
    );

    let truncated = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_overlaps: 64,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = truncated[0].grid.as_ref().expect("grid expected")
    else {
        panic!("expected truncated grid");
    };
    let overlap_anomalies = grid
        .anomalies
        .iter()
        .filter(|a| matches!(a, TableAnomaly::Overlap { .. }))
        .count();
    let stored_overlap_ids: usize = grid
        .rows
        .iter()
        .flatten()
        .map(|slot| match slot {
            GridSlot::Occupied(cell) => cell.overlapping_cells.len(),
            GridSlot::Hole => 0,
        })
        .sum();
    assert_eq!(overlap_anomalies, 64);
    assert_eq!(stored_overlap_ids, 64);
    assert!(
        grid.anomalies
            .contains(&TableAnomaly::OverlapsTruncated { limit: 64 })
    );
}

/// Regression (R2-B2): `1000×50` all-`<th scope="rowgroup">` grid completes in
/// `O(R * C)` during exact dry-run counting (`638_087_500` refs -> `Refuse`)
/// and `O(R * C + max_header_refs)` under `Truncate(max_header_refs = 10)`.
#[test]
fn large_rowgroup_grid_counts_and_truncates_in_linear_time_with_exact_refs() {
    let mut row_html = String::with_capacity(50 * 27 + 9);
    row_html.push_str("<tr>");
    for _ in 0..50 {
        row_html.push_str("<th scope=\"rowgroup\">H</th>");
    }
    row_html.push_str("</tr>");

    let mut html = String::with_capacity(1_000 * row_html.len() + 32);
    html.push_str("<table><tbody>");
    for _ in 0..1_000 {
        html.push_str(&row_html);
    }
    html.push_str("</tbody></table>");

    let refused = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    assert_eq!(
        refused[0].grid,
        Some(TableGridOutcome::Refused(
            TableGridRefusal::ExcessiveHeaderRefs {
                required_header_refs: Some(638_087_500),
                max_header_refs: 200_000,
            }
        ))
    );

    let truncated = resolved_tables(
        &doc(&html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds {
                max_header_refs: 10,
                overflow_policy: GridOverflowPolicy::Truncate,
                ..TableGridBounds::default()
            },
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = truncated[0].grid.as_ref().expect("grid expected")
    else {
        panic!("expected truncated grid");
    };
    assert_eq!((grid.row_count, grid.col_count), (1_000, 50));
    let emitted_refs: usize = grid
        .rows
        .iter()
        .flatten()
        .map(|slot| match slot {
            GridSlot::Occupied(cell) => {
                cell.explicit_headers.len() + cell.column_headers.len() + cell.row_headers.len()
            }
            GridSlot::Hole => 0,
        })
        .sum();
    assert_eq!(emitted_refs, 10);
    assert!(grid.anomalies.contains(&TableAnomaly::HeaderRefsTruncated {
        limit: 10,
        observed: Some(638_087_500),
    }));
}

/// Regression (R2-B2): multi-`tbody` tables with `<th scope="rowgroup" rowspan="2">`
/// neither underflow self-exclusion counts nor leak rowgroup headers across
/// section boundaries.
#[test]
fn multi_tbody_rowgroup_with_rowspan_isolates_sections_without_underflow() {
    let html = r#"<table>
      <tbody>
        <tr><th scope="rowgroup" rowspan="2" colspan="2">GroupA</th><td>a1</td></tr>
        <tr><td>a2</td></tr>
      </tbody>
      <tbody>
        <tr><th scope="rowgroup" rowspan="2">GroupB</th><td>b1</td></tr>
      </tbody>
      <tbody>
        <tr><td>c1</td><td>c2</td><td>c3</td></tr>
      </tbody>
    </table>"#;

    let resolved = resolved_tables(
        &doc(html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = resolved[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!(grid.row_count, 5);
    // tbody 0: GroupA covers (0..=1, 0..=1); never self-references, applies to a1 and a2.
    assert_eq!(row_header_texts(&grid.rows[0][0]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[0][1]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[0][2]), ["GroupA"]);
    assert_eq!(row_header_texts(&grid.rows[1][0]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[1][1]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[1][2]), ["GroupA"]);
    // tbody 1: GroupB starts fresh without GroupA leaking in.
    assert_eq!(row_header_texts(&grid.rows[2][0]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[2][1]), ["GroupB"]);
    assert_eq!(row_header_texts(&grid.rows[3][0]), Vec::<&str>::new());
    // tbody 2: neither GroupA nor GroupB leaks across the section boundary.
    assert_eq!(row_header_texts(&grid.rows[4][0]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[4][1]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[4][2]), Vec::<&str>::new());
}

/// Regression (R2-N1): row headers are emitted left-to-right by column, with
/// prior-row `scope="rowgroup"` preceding same-row headers on equal column.
#[test]
fn row_headers_preserve_left_to_right_column_order_for_offset_rowgroups() {
    let offset_html = r#"<table>
      <tbody>
        <tr><td>Pad</td><th scope="rowgroup">GroupCol1</th><td>v1</td></tr>
        <tr><th scope="row">RowCol0</th><td>v2</td><td>v3</td></tr>
      </tbody>
    </table>"#;
    let offset = resolved_tables(
        &doc(offset_html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(grid) = offset[0].grid.as_ref().expect("grid expected") else {
        panic!("expected expanded grid");
    };
    assert_eq!(row_header_texts(&grid.rows[0][2]), ["GroupCol1"]);
    assert_eq!(row_header_texts(&grid.rows[1][0]), Vec::<&str>::new());
    assert_eq!(row_header_texts(&grid.rows[1][1]), ["RowCol0", "GroupCol1"]);
    assert_eq!(row_header_texts(&grid.rows[1][2]), ["RowCol0", "GroupCol1"]);

    let standard_html = r#"<table>
      <tbody>
        <tr><th scope="rowgroup">GroupCol0</th><th scope="row">RowCol1a</th><td>v1</td></tr>
        <tr><td>Pad</td><th scope="row">RowCol1b</th><td>v2</td></tr>
      </tbody>
    </table>"#;
    let standard = resolved_tables(
        &doc(standard_html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(std_grid) = standard[0].grid.as_ref().expect("grid expected")
    else {
        panic!("expected expanded grid");
    };
    assert_eq!(
        row_header_texts(&std_grid.rows[1][2]),
        ["GroupCol0", "RowCol1b"]
    );

    let same_col_html = r#"<table>
      <tbody>
        <tr><th scope="rowgroup">GroupCol0</th><td>v1</td></tr>
        <tr><th scope="row">RowCol0</th><td>v2</td></tr>
      </tbody>
    </table>"#;
    let same_col = resolved_tables(
        &doc(same_col_html),
        &TableGridOptions {
            expand_grid: true,
            bounds: TableGridBounds::default(),
        },
        &Context::default(),
    );
    let TableGridOutcome::Expanded(eq_grid) = same_col[0].grid.as_ref().expect("grid expected")
    else {
        panic!("expected expanded grid");
    };
    assert_eq!(
        row_header_texts(&eq_grid.rows[1][1]),
        ["GroupCol0", "RowCol0"]
    );
}

/// Regression (`disp` B3): caller-supplied `u32::MAX` bounds on `TablesOptions`
/// are clamped to `TableGridBounds::HARD_MAX_*` so a 60-byte hostile span
/// cannot allocate unbounded memory under either `refuse` or `truncate`.
#[test]
fn oversized_protocol_table_grid_bounds_are_capped_against_oom_dos() {
    use goodfetch_protocol::page::tables::{
        GridOverflowPolicy as ProtoPolicy, TablesFormat, TablesOptions,
    };

    let huge_refuse = super::table_grid_options(TablesFormat::Options(TablesOptions {
        expand_grid: true,
        max_rows: Some(u32::MAX),
        max_cols: Some(u32::MAX),
        max_area: Some(u32::MAX),
        max_header_refs: Some(u32::MAX),
        max_overlaps: Some(u32::MAX),
        overflow_policy: Some(ProtoPolicy::Refuse),
    }));
    assert_eq!(huge_refuse.bounds.max_rows, TableGridBounds::HARD_MAX_ROWS);
    assert_eq!(huge_refuse.bounds.max_cols, TableGridBounds::HARD_MAX_COLS);
    assert_eq!(huge_refuse.bounds.max_area, TableGridBounds::HARD_MAX_AREA);
    assert_eq!(
        huge_refuse.bounds.max_header_refs,
        TableGridBounds::HARD_MAX_HEADER_REFS
    );
    assert_eq!(
        huge_refuse.bounds.max_overlaps,
        TableGridBounds::HARD_MAX_OVERLAPS
    );

    let hostile_html = r#"<table><tr><td rowspan="65535" colspan="65535">x</td></tr></table>"#;
    let refused = resolved_tables(&doc(hostile_html), &huge_refuse, &Context::default());
    assert!(
        matches!(
            refused[0].grid,
            Some(TableGridOutcome::Refused(TableGridRefusal::ExcessiveArea {
                required_rows: 65_535,
                required_cols: 65_535,
                max_rows: TableGridBounds::HARD_MAX_ROWS,
                max_cols: TableGridBounds::HARD_MAX_COLS,
                max_area: TableGridBounds::HARD_MAX_AREA,
                ..
            }))
        ),
        "hostile 65535x65535 span with u32::MAX bounds must refuse before allocation: {:?}",
        refused[0].grid
    );

    let huge_truncate = super::table_grid_options(TablesFormat::Options(TablesOptions {
        expand_grid: true,
        max_rows: Some(65_535),
        max_cols: Some(65_535),
        max_area: Some(u32::MAX),
        max_header_refs: Some(u32::MAX),
        max_overlaps: Some(u32::MAX),
        overflow_policy: Some(ProtoPolicy::Truncate),
    }));
    let truncated = resolved_tables(&doc(hostile_html), &huge_truncate, &Context::default());
    let TableGridOutcome::Expanded(grid) = truncated[0].grid.as_ref().expect("truncated grid")
    else {
        panic!("expected bounded truncated grid");
    };
    assert!(grid.row_count <= TableGridBounds::HARD_MAX_ROWS);
    assert!(grid.col_count <= TableGridBounds::HARD_MAX_COLS);
    assert!(
        grid.row_count * grid.col_count <= TableGridBounds::HARD_MAX_AREA,
        "allocated area {} must stay within HARD_MAX_AREA",
        grid.row_count * grid.col_count
    );
}
