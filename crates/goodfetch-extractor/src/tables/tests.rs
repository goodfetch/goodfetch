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
        GridSlot::Occupied(cell) => cell.headers.iter().map(|h| h.text.as_str()).collect(),
        GridSlot::Hole => panic!("expected occupied slot, got hole"),
    }
}

fn col_header_texts(slot: &GridSlot) -> Vec<&str> {
    match slot {
        GridSlot::Occupied(cell) => cell
            .column_headers
            .iter()
            .map(|h| h.text.as_str())
            .collect(),
        GridSlot::Hole => panic!("expected occupied slot, got hole"),
    }
}

fn row_header_texts(slot: &GridSlot) -> Vec<&str> {
    match slot {
        GridSlot::Occupied(cell) => cell.row_headers.iter().map(|h| h.text.as_str()).collect(),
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
