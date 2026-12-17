#![expect(
    clippy::disallowed_methods,
    reason = "a test's own statements, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::foxhound::export::{ExportCompression, ExportFormat};
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::{PartColumns, PartRecord, WriteExportError, write_export};
use crate::encoding::{EncodingError, ExportOptions};

/// A run file in memory holding `pages`' Records 1 through `count`, each
/// its number and a title with accents.
fn run_file(count: u32) -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    for number in 1..=count {
        connection
            .execute(
                "INSERT INTO records VALUES ('pages', ?1, ?1, 'https://shop.test/', '2026-01-05T09:00:00Z', ?2, NULL, '{}')",
                rusqlite::params![
                    number,
                    format!("{{\"n\":{number},\"title\":\"Le Café, tome {number}\"}}")
                ],
            )
            .unwrap();
    }
    connection
}

/// An Export of more Records than a page holds, compressed page after
/// page, gives back the bytes of the same Export uncompressed.
///
/// Covers: `story:6-276`
#[rstest]
#[case::gzip(ExportCompression::Gzip)]
#[case::zstd(ExportCompression::Zstd)]
fn a_compressed_export_of_several_pages_gives_back_its_uncompressed_bytes(
    #[case] compression: ExportCompression,
) {
    let connection = run_file(600);
    let export = |compression| {
        write_export(
            &connection,
            "pages",
            ExportFormat::Json,
            ExportOptions::of("pages"),
            compression,
        )
        .unwrap()
    };

    let bytes = export(compression);

    let mut plain = Vec::new();
    if compression == ExportCompression::Gzip {
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut plain)
            .unwrap();
    } else {
        plain = zstd::decode_all(&bytes[..]).unwrap();
    }
    assert_eq!(plain, export(ExportCompression::None));
}

/// A run file in memory whose Dataset `pages` holds `values`, numbered
/// from 1.
fn run_file_of(values: Vec<String>) -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    for (number, value) in (1_i64..).zip(values) {
        connection
            .execute(
                "INSERT INTO records VALUES ('pages', ?1, ?1, 'https://shop.test/', '2026-01-05T09:00:00Z', ?2, NULL, '{}')",
                rusqlite::params![number, value],
            )
            .unwrap();
    }
    connection
}

/// The Export of `pages` in `format`.
fn export_of(connection: &Connection, format: ExportFormat) -> Result<Vec<u8>, WriteExportError> {
    write_export(
        connection,
        "pages",
        format,
        ExportOptions::of("pages"),
        ExportCompression::None,
    )
}

/// One Record of `count` fields.
fn fields(count: usize) -> Vec<String> {
    let record: serde_json::Map<String, Value> = (0..count)
        .map(|field| (format!("f{field}"), json!(field)))
        .collect();
    vec![Value::Object(record).to_string()]
}

/// One Record whose field `t` holds `text`.
fn holding(text: &str) -> Vec<String> {
    vec![json!({ "t": text }).to_string()]
}

/// An XLSX Export whose sheet would pass what Excel opens, in columns or
/// one cell's length counted in UTF-16 code units, is refused with
/// `sheet_capacity_exceeded`, as `run.export` refuses it, naming the
/// capacity, the Dataset's figure and the most a sheet holds; the same
/// Dataset one short of it is written, and the refused one exports as CSV.
/// The rows' capacity is `write_export`'s test in `tests/it`, as a run file
/// of a million Records outlasts the Quick suite.
///
/// Covers: `error:sheet_capacity_exceeded`, `format:export`
#[rstest]
#[case::columns(fields(16_384), fields(16_385), "columns", 16_385, 16_384)]
#[case::a_string(
    holding(&"a".repeat(32_767)),
    holding(&"a".repeat(32_768)),
    "cell_length",
    32_768,
    32_767
)]
#[case::an_arrays_json_text(
    vec![json!({ "t": ["a".repeat(32_763)] }).to_string()],
    vec![json!({ "t": ["a".repeat(32_764)] }).to_string()],
    "cell_length",
    32_768,
    32_767
)]
#[case::characters_past_the_basic_plane(
    holding(&format!("{}a", "\u{1f600}".repeat(16_383))),
    holding(&"\u{1f600}".repeat(16_384)),
    "cell_length",
    32_768,
    32_767
)]
#[case::a_columns_name(
    vec![json!({ "a".repeat(32_767): 1 }).to_string()],
    vec![json!({ "a".repeat(32_768): 1 }).to_string()],
    "cell_length",
    32_768,
    32_767
)]
fn an_xlsx_sheet_past_what_excel_opens_is_refused(
    #[case] at: Vec<String>,
    #[case] past: Vec<String>,
    #[case] capacity: &str,
    #[case] figure: u64,
    #[case] maximum: u64,
) {
    let at = run_file_of(at);
    let past = run_file_of(past);

    let fitted = export_of(&at, ExportFormat::Xlsx);
    let refused = export_of(&past, ExportFormat::Xlsx);
    let csv = export_of(&past, ExportFormat::Csv);

    assert!(fitted.is_ok(), "{:?}", fitted.err());
    let Err(WriteExportError::Refused(refused)) = refused else {
        panic!("not refused: {refused:?}");
    };
    assert_eq!(refused.code(), "sheet_capacity_exceeded");
    assert_eq!(
        Value::Object(refused.details().unwrap().clone()),
        json!({
            "dataset": "pages",
            "capacity": capacity,
            "figure": figure,
            "maximum": maximum,
            "fix": "Export `pages` as `csv`, `jsonl` or `parquet`, which hold any number of rows, columns and characters.",
        })
    );
    assert!(csv.is_ok(), "{:?}", csv.err());
}

/// Exporting a run file whose committed Record JSON is corrupted returns
/// `WriteExportError::Encode(EncodingError::InvalidRecordJson(_))` instead of
/// panicking across both table-pass and streaming-encode formats.
#[rstest]
#[case::csv(ExportFormat::Csv)]
#[case::xml(ExportFormat::Xml)]
#[case::rss(ExportFormat::Rss)]
fn write_export_returns_typed_error_on_corrupt_record_json(#[case] format: ExportFormat) {
    let connection = run_file_of(vec!["{corrupt".to_owned()]);

    let result = export_of(&connection, format);

    assert!(matches!(
        result,
        Err(WriteExportError::Encode(EncodingError::InvalidRecordJson(
            _
        )))
    ));
}

/// Exporting a run file whose extracted Provenance Wall marker is not valid
/// JSON returns `WriteExportError::Encode(EncodingError::InvalidWallJson(_))`
/// instead of panicking.
#[rstest]
#[case::json(ExportFormat::Json)]
#[case::csv(ExportFormat::Csv)]
fn write_export_returns_typed_error_on_corrupt_wall_json(#[case] format: ExportFormat) {
    let connection = Connection::open_in_memory().unwrap();
    for statement in crate::TABLES.statements {
        connection.execute(statement, []).unwrap();
    }
    connection
        .execute(
            "INSERT INTO records VALUES ('pages', 1, '1', 'https://shop.test/', '2026-01-05T09:00:00Z', '{\"title\":\"T1\"}', NULL, '{\"wall\":\"{corrupt\"}')",
            [],
        )
        .unwrap();

    let result = export_of(&connection, format);

    assert!(matches!(
        result,
        Err(WriteExportError::Encode(EncodingError::InvalidWallJson(_)))
    ));
}

/// `PartColumns::see` and `PartEncoder::write_record` propagate typed
/// `EncodingError::InvalidRecordJson` on malformed JSON input.
#[test]
fn part_columns_and_encoder_return_typed_error_on_malformed_json() {
    let options = ExportOptions::of("pages");
    let bad = PartRecord {
        number: 1,
        value: "{corrupt",
        committed_at: "2026-01-05T09:00:00Z",
    };

    let mut columns = PartColumns::new(ExportFormat::Csv, &options);
    assert!(matches!(
        columns.see(std::slice::from_ref(&bad)),
        Err(EncodingError::InvalidRecordJson(_))
    ));

    let mut encoder = columns
        .begin_part(
            "pages",
            ExportFormat::Xml,
            &options,
            ExportCompression::None,
        )
        .unwrap();
    assert!(matches!(
        encoder.write_record(&bad),
        Err(EncodingError::InvalidRecordJson(_))
    ));
}

/// Multi-page `write_export` with `export.csv.nested: flatten` refuses a
/// literal dotted field colliding with a nested path across page boundaries
/// (both encounter orders) with `csv_header_collision`, distinguishable paths,
/// guidance for default `json`, and zero cell values.
///
/// Covers: `error:csv_header_collision`, `setting:export.csv.nested`
#[rstest]
#[case::literal_then_nested(
    r#"{"a.b":"SECRET_ONE"}"#,
    r#"{"a":{"b":"SECRET_TWO"}}"#,
    json!([["a.b"], ["a", "b"]]),
)]
#[case::nested_then_literal(
    r#"{"a":{"b":"SECRET_TWO"}}"#,
    r#"{"a.b":"SECRET_ONE"}"#,
    json!([["a", "b"], ["a.b"]]),
)]
fn write_export_refuses_cross_page_flattened_csv_collision(
    #[case] page1: &str,
    #[case] page2: &str,
    #[case] expected_paths: Value,
) {
    let mut values = Vec::with_capacity(260);
    values.push(page1.to_owned());
    for i in 2..=258 {
        values.push(format!(r#"{{"other":{i}}}"#));
    }
    values.push(page2.to_owned());
    let connection = run_file_of(values);

    let refused = write_export(
        &connection,
        "pages",
        ExportFormat::Csv,
        ExportOptions::of("pages").with_csv_flatten(),
        ExportCompression::None,
    );
    let Err(WriteExportError::Refused(err)) = refused else {
        panic!("expected Refused(csv_header_collision), got {refused:?}");
    };
    assert_eq!(err.code(), "csv_header_collision");
    let details = Value::Object(err.details().unwrap().clone());
    assert_eq!(details["dataset"], json!("pages"));
    assert_eq!(details["header"], json!("a.b"));
    assert_eq!(details["paths"], expected_paths);
    let fix = details["fix"].as_str().unwrap();
    assert!(fix.contains("export.csv.nested: json"), "{fix}");
    let combined = format!("{} {}", err.message(), details);
    assert!(!combined.contains("SECRET_ONE"), "{combined}");
    assert!(!combined.contains("SECRET_TWO"), "{combined}");

    // Default representation succeeds on the same multi-page selection.
    let ok = export_of(&connection, ExportFormat::Csv);
    assert!(ok.is_ok(), "{:?}", ok.err());
}

/// `PartColumns::see` leaves previously accepted column state intact when a
/// later record in the same slice triggers a flattened CSV header collision.
#[test]
fn part_columns_see_is_atomic_on_collision_error() {
    let opts = ExportOptions::of("pages").with_csv_flatten();
    let mut cols = PartColumns::new(ExportFormat::Csv, &opts);
    let initial = [PartRecord {
        number: 1,
        value: r#"{"id":1}"#,
        committed_at: "2026-01-05T09:00:00Z",
    }];
    cols.see(&initial).unwrap();

    let failing_slice = [
        PartRecord {
            number: 2,
            value: r#"{"id":2,"added_before_collision":"nope","a.b":"v1"}"#,
            committed_at: "2026-01-05T09:00:01Z",
        },
        PartRecord {
            number: 3,
            value: r#"{"id":3,"a":{"b":"v2"}}"#,
            committed_at: "2026-01-05T09:00:02Z",
        },
    ];
    let err = cols.see(&failing_slice).unwrap_err();
    assert!(
        matches!(err, EncodingError::CsvHeaderCollision(_)),
        "{err:?}"
    );

    let encoded = cols
        .encode(
            "pages",
            ExportFormat::Csv,
            &opts,
            ExportCompression::None,
            &initial,
        )
        .unwrap();
    let text = String::from_utf8(encoded).unwrap();
    assert_eq!(text, "id\r\n1\r\n");
}
