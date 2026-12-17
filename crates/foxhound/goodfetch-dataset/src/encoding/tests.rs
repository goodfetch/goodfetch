use goodfetch_protocol::foxhound::export::{
    CSV_NESTED_VALUES, ExportCompression, ExportFormat, PARQUET_COMPRESSION_VALUES,
};
use rstest::rstest;

use super::{
    Columns, Compressor, CsvHeaderCollision, EncodingError, ExportEncoder, ExportOptions, Exported,
    FeedFields, Nested, OptionRefused, ParquetCodec, csv_delimiter, feed_field, json_indent,
    sheet_name, xml_name,
};

/// When the test's Records were committed: ADR 0059's test `Clock` start.
const COMMITTED_AT: &str = "2026-01-05T09:00:00Z";

/// The bytes of an Export of `records`, each a value and its Wall marker,
/// in `format` with `options`, a table's columns seen first, as
/// `run.export` sees them.
fn bytes_of(
    format: ExportFormat,
    options: &ExportOptions,
    records: &[(&str, Option<&str>)],
) -> Vec<u8> {
    let records: Vec<Exported<'_>> = records
        .iter()
        .zip(1..)
        .map(|(&(value, wall), number)| Exported {
            number,
            value,
            wall,
            committed_at: COMMITTED_AT,
        })
        .collect();
    let mut columns = Columns::new(options.nested(format));
    if format.is_table() {
        for record in &records {
            columns.see(&record.marked().unwrap()).unwrap();
        }
    }
    let mut encoder = ExportEncoder::new(format, options, columns);
    let mut out = Vec::new();
    encoder.begin(&mut out);
    for record in &records {
        encoder.value(record, &mut out).unwrap();
    }
    encoder.end(&mut out).unwrap();
    out
}

/// The text of an Export of `values` in `format` with `options`.
fn encoded_with(format: ExportFormat, options: &ExportOptions, values: &[&str]) -> String {
    let records: Vec<(&str, Option<&str>)> = values.iter().map(|value| (*value, None)).collect();
    String::from_utf8(bytes_of(format, options, &records)).unwrap()
}

fn encoded(format: ExportFormat, values: &[&str]) -> String {
    encoded_with(format, &ExportOptions::of("books"), values)
}

/// Records whose later ones add fields, one a nested object, one an array.
const GROWING: [&str; 3] = [
    r#"{"page":1,"title":"Café"}"#,
    r#"{"page":2,"price":12.5,"title":"Thé, \"vert\""}"#,
    r#"{"author":{"born":{"year":1950},"name":"Zoé"},"in_stock":true,"note":null,"page":3,"tags":["a","b"]}"#,
];

/// A table carries every field seen, in first-seen order, a missing field
/// and `null` as an empty cell, an object and an array as JSON text.
///
/// Covers: `story:6-278`
#[rstest]
#[case::csv(
    ExportFormat::Csv,
    "page,title,price,author,in_stock,note,tags\r\n\
     1,Café,,,,,\r\n\
     2,\"Thé, \"\"vert\"\"\",12.5,,,,\r\n\
     3,,,\"{\"\"born\"\":{\"\"year\"\":1950},\"\"name\"\":\"\"Zoé\"\"}\",true,,\"[\"\"a\"\",\"\"b\"\"]\"\r\n"
)]
#[case::markdown(
    ExportFormat::Markdown,
    "| page | title | price | author | in\\_stock | note | tags |\n\
     | --- | --- | --- | --- | --- | --- | --- |\n\
     | 1 | Café |  |  |  |  |  |\n\
     | 2 | Thé, \"vert\" | 12.5 |  |  |  |  |\n\
     | 3 |  |  | {\"born\":{\"year\":1950},\"name\":\"Zoé\"} | true |  | \\[\"a\",\"b\"\\] |\n"
)]
#[case::html_table(
    ExportFormat::HtmlTable,
    "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>books</title>\n</head>\n<body>\n<table>\n<thead>\n\
     <tr><th>page</th><th>title</th><th>price</th><th>author</th><th>in_stock</th><th>note</th><th>tags</th></tr>\n\
     </thead>\n<tbody>\n\
     <tr><td>1</td><td>Café</td><td></td><td></td><td></td><td></td><td></td></tr>\n\
     <tr><td>2</td><td>Thé, &quot;vert&quot;</td><td>12.5</td><td></td><td></td><td></td><td></td></tr>\n\
     <tr><td>3</td><td></td><td></td><td>{&quot;born&quot;:{&quot;year&quot;:1950},&quot;name&quot;:&quot;Zoé&quot;}</td><td>true</td><td></td><td>[&quot;a&quot;,&quot;b&quot;]</td></tr>\n\
     </tbody>\n</table>\n</body>\n</html>\n"
)]
fn a_table_carries_every_field_seen_in_first_seen_order(
    #[case] format: ExportFormat,
    #[case] expected: &str,
) {
    assert_eq!(encoded(format, &GROWING), expected);
}

/// A table takes a Record's fields, and an object's, in the order its
/// committed text holds them, not sorted, under either
/// `export.csv.nested`.
#[rstest]
#[case::json(
    Nested::Json,
    "title,price,author\r\n\
     Dune,9,\"{\"\"name\"\":\"\"Frank\"\",\"\"born\"\":1920}\"\r\n"
)]
#[case::flatten(
    Nested::Flatten,
    "title,price,author.name,author.born\r\nDune,9,Frank,1920\r\n"
)]
fn a_table_takes_a_records_fields_in_the_order_committed(
    #[case] csv_nested: Nested,
    #[case] expected: &str,
) {
    let options = ExportOptions {
        csv_nested,
        ..ExportOptions::of("books")
    };

    assert_eq!(
        encoded_with(
            ExportFormat::Csv,
            &options,
            &[r#"{"title":"Dune","price":9,"author":{"name":"Frank","born":1920}}"#]
        ),
        expected
    );
}

/// `export.csv.bom`, `export.csv.delimiter` and `export.csv.nested:
/// flatten` shape a CSV Export: a BOM first, `;` between fields, and an
/// object's fields in dotted columns at any depth.
///
/// Covers: `setting:export.csv.bom`, `setting:export.csv.delimiter`, `setting:export.csv.nested`
#[test]
fn csv_options_put_a_bom_another_delimiter_and_dotted_columns() {
    let options = ExportOptions {
        csv_bom: true,
        csv_delimiter: ';',
        csv_nested: Nested::Flatten,
        ..ExportOptions::of("books")
    };

    assert_eq!(
        encoded_with(ExportFormat::Csv, &options, &GROWING),
        "\u{feff}page;title;price;author.born.year;author.name;in_stock;note;tags\r\n\
         1;Café;;;;;;\r\n\
         2;\"Thé, \"\"vert\"\"\";12.5;;;;;\r\n\
         3;;;1950;Zoé;true;;\"[\"\"a\"\",\"\"b\"\"]\"\r\n"
    );
}

/// A CSV field holding a line break is quoted, and a one-column row whose
/// field is empty is `""`, so a reader never skips it as a blank line.
#[test]
fn csv_quotes_line_breaks_and_a_lone_empty_field() {
    assert_eq!(
        encoded(
            ExportFormat::Csv,
            &[
                r#"{"text":"one\ntwo"}"#,
                r#"{"text":""}"#,
                r#"{"text":null}"#
            ]
        ),
        "text\r\n\"one\ntwo\"\r\n\"\"\r\n\"\"\r\n"
    );
}

/// Markdown escapes what would start inline markup or end a cell, and
/// writes a line break as `<br>`.
#[test]
fn markdown_escapes_markup_and_writes_line_breaks_as_br() {
    assert_eq!(
        encoded(
            ExportFormat::Markdown,
            &[r#"{"text":"a|b *c* `d` <e> [f](g) \\ ~h~ &amp; one\r\ntwo\nthree"}"#]
        ),
        "| text |\n| --- |\n\
         | a\\|b \\*c\\* \\`d\\` \\<e\\> \\[f\\](g) \\\\ \\~h\\~ \\&amp; one<br>two<br>three |\n"
    );
}

/// A table of Records holding no field writes no row in CSV or Markdown.
#[rstest]
#[case::csv(ExportFormat::Csv)]
#[case::markdown(ExportFormat::Markdown)]
fn a_table_of_no_field_writes_nothing(#[case] format: ExportFormat) {
    assert_eq!(encoded(format, &["{}", "{}"]), "");
}

/// `export.csv.delimiter` is one character a CSV field never quotes for.
#[rstest]
#[case::comma(",", Ok(','))]
#[case::tab("\t", Ok('\t'))]
#[case::a_letter_beyond_ascii("§", Ok('§'))]
#[case::empty("", Err(OptionRefused::NotOneCharacter))]
#[case::two("ab", Err(OptionRefused::NotOneCharacter))]
#[case::a_quote("\"", Err(OptionRefused::DelimiterACsvFieldHolds))]
#[case::a_line_feed("\n", Err(OptionRefused::DelimiterACsvFieldHolds))]
fn a_delimiter_is_one_character_a_field_does_not_hold(
    #[case] text: &str,
    #[case] expected: Result<char, OptionRefused>,
) {
    assert_eq!(csv_delimiter(text), expected);
}

/// `export.xlsx.sheet` names a sheet only as a spreadsheet allows; the
/// built-in names it after the Dataset, made fit.
#[test]
fn a_sheet_name_is_checked_and_the_built_in_one_made_fit() {
    assert_eq!(
        (
            sheet_name("Livres 2026"),
            sheet_name(""),
            sheet_name(&"x".repeat(32)),
            sheet_name("a/b"),
            sheet_name("'quoted'"),
            ExportOptions::of("books[2026]/fr").xlsx_sheet,
            ExportOptions::of(&"y".repeat(40)).xlsx_sheet,
        ),
        (
            Ok("Livres 2026".to_owned()),
            Err(OptionRefused::Empty),
            Err(OptionRefused::SheetNameTooLong),
            Err(OptionRefused::SheetNameCharacter),
            Err(OptionRefused::SheetNameQuoted),
            "books_2026__fr".to_owned(),
            "y".repeat(31),
        )
    );
}

#[rstest]
#[case::json_of_none(ExportFormat::Json, &[], "[]")]
#[case::jsonl_of_none(ExportFormat::Jsonl, &[], "")]
#[case::json_of_two(
    ExportFormat::Json,
    &[r#"{"title":"Café"}"#, r#"{"title":"Ünïcode"}"#],
    r#"[{"title":"Café"},{"title":"Ünïcode"}]"#
)]
#[case::jsonl_of_two(
    ExportFormat::Jsonl,
    &[r#"{"title":"Café"}"#, r#"{"title":"Ünïcode"}"#],
    "{\"title\":\"Café\"}\n{\"title\":\"Ünïcode\"}\n"
)]
fn an_export_writes_each_value_as_committed_in_its_format(
    #[case] format: ExportFormat,
    #[case] values: &[&str],
    #[case] expected: &str,
) {
    assert_eq!(encoded(format, values), expected);
}

/// The Export profile's corpus files (ADR 0066), as `xtask compat write`
/// wrote them.
const HEAD_JSON: &str = include_str!("../../../../../compat/export/head/books.json");
const HEAD_JSONL: &str = include_str!("../../../../../compat/export/head/books.jsonl");

/// The corpus's Exports read back as a consumer reads them, each line of
/// the JSONL file one value, and written again, give the same bytes in
/// both formats: the profile holds each value as JSON writes it, in order,
/// with no BOM.
///
/// Covers: `format:export`
#[test]
fn the_export_profiles_head_set_reads_back_and_writes_the_same_bytes() {
    let values: Vec<String> = HEAD_JSONL
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .unwrap()
                .to_string()
        })
        .collect();
    let read: Vec<&str> = values.iter().map(String::as_str).collect();
    let array: Vec<serde_json::Value> = serde_json::from_str(HEAD_JSON).unwrap();

    assert_eq!(
        (
            encoded(ExportFormat::Json, &read),
            encoded(ExportFormat::Jsonl, &read),
            array.len(),
        ),
        (HEAD_JSON.to_owned(), HEAD_JSONL.to_owned(), 3)
    );
}

/// An XML Export writes each Record as an element of its fields: an
/// object's as elements inside it, an array's values as `item`s, `null` as
/// `xsi:nil`, and a name XML cannot take as `field` with a `name`.
///
/// Covers: `story:6-276`
#[test]
fn xml_writes_each_record_as_an_element_of_its_fields() {
    assert_eq!(
        encoded(
            ExportFormat::Xml,
            &[
                r#"{"page":1,"title":"Café"}"#,
                r#"{"author":{"name":"Zoé"},"note":null,"tags":["a","b"],"x y":"<&>\r\u0001"}"#,
            ]
        ),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <records xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n\
         <record><page>1</page><title>Café</title></record>\n\
         <record><author><name>Zoé</name></author><note xsi:nil=\"true\"/>\
         <tags><item>a</item><item>b</item></tags><field name=\"x y\">&lt;&amp;&gt;&#13;\u{fffd}</field></record>\n\
         </records>\n"
    );
}

/// `export.xml.root` and `export.xml.record` name the XML elements, and a
/// name XML cannot take is refused.
///
/// Covers: `setting:export.xml.root`, `setting:export.xml.record`
#[test]
fn the_xml_elements_take_the_names_set_and_only_xml_names() {
    let options = ExportOptions {
        xml_root: "livres".to_owned(),
        xml_record: "livre".to_owned(),
        ..ExportOptions::of("books")
    };

    assert_eq!(
        (
            encoded_with(ExportFormat::Xml, &options, &[r#"{"a":1}"#]),
            xml_name("livre_2.x").as_deref(),
            xml_name("2livres").is_err(),
            xml_name("a:b").is_err(),
            xml_name("").is_err(),
        ),
        (
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <livres xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n\
             <livre><a>1</a></livre>\n</livres>\n"
                .to_owned(),
            Ok("livre_2.x"),
            true,
            true,
            true,
        )
    );
}

/// `export.json.indent` writes the array as a pretty printer does, each
/// level indented by that many spaces; above 8 it is refused.
///
/// Covers: `setting:export.json.indent`
#[test]
fn json_indent_writes_the_array_pretty_printed() {
    let values = [r#"{"a":1,"b":[1,2]}"#, r#"{"c":"Ünï"}"#];
    let options = ExportOptions {
        json_indent: 2,
        ..ExportOptions::of("books")
    };
    let parsed: Vec<serde_json::Value> = values
        .iter()
        .map(|value| serde_json::from_str(value).unwrap())
        .collect();

    assert_eq!(
        (
            encoded_with(ExportFormat::Json, &options, &values),
            encoded_with(ExportFormat::Json, &options, &[]),
            json_indent(8),
            json_indent(9),
        ),
        (
            serde_json::to_string_pretty(&parsed).unwrap(),
            "[]".to_owned(),
            Ok(8),
            Err(OptionRefused::IndentTooLarge),
        )
    );
}

/// Records with a feed's fields, the second read past a paywall.
const FEED: [(&str, Option<&str>); 2] = [
    (
        r#"{"published":"2026-03-01T10:00:00+01:00","summary":"S & s","title":"T1","url":"https://shop.test/1?a=1&b=2"}"#,
        None,
    ),
    (
        r#"{"title":"T2"}"#,
        Some(r#"{"kind":"paywall","vendor":"v"}"#),
    ),
];

/// RSS writes one item per Record from the fields `export.feed.*` name, a
/// Wall marker as a category.
///
/// Covers: `story:6-276`, `story:6-274`
#[test]
fn rss_writes_one_item_per_record_from_the_feed_fields() {
    assert_eq!(
        String::from_utf8(bytes_of(
            ExportFormat::Rss,
            &ExportOptions::of("books"),
            &FEED
        ))
        .unwrap(),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<rss version=\"2.0\">\n<channel>\n\
         <title>books</title>\n<link>urn:goodfetch:dataset:books</link>\n<description>books</description>\n\
         <item><title>T1</title><link>https://shop.test/1?a=1&amp;b=2</link><description>S &amp; s</description>\
         <pubDate>Sun, 1 Mar 2026 09:00:00 +0000</pubDate><guid isPermaLink=\"true\">https://shop.test/1?a=1&amp;b=2</guid></item>\n\
         <item><title>T2</title><guid isPermaLink=\"false\">urn:goodfetch:dataset:books:2</guid>\
         <category domain=\"urn:goodfetch:wall\">paywall</category></item>\n\
         </channel>\n</rss>\n"
    );
}

/// Atom writes one entry per Record, `updated` from its date or when it
/// was committed, and the feed's `updated` its latest entry's.
///
/// Covers: `story:6-276`, `story:6-274`
#[test]
fn atom_writes_one_entry_per_record_and_the_latest_update() {
    assert_eq!(
        String::from_utf8(bytes_of(
            ExportFormat::Atom,
            &ExportOptions::of("books"),
            &FEED
        ))
        .unwrap(),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<feed xmlns=\"http://www.w3.org/2005/Atom\">\n\
         <title>books</title>\n<id>urn:goodfetch:dataset:books</id>\n<author><name>books</name></author>\n\
         <entry><id>https://shop.test/1?a=1&amp;b=2</id><title>T1</title><link href=\"https://shop.test/1?a=1&amp;b=2\"/>\
         <published>2026-03-01T09:00:00Z</published><updated>2026-03-01T09:00:00Z</updated><summary>S &amp; s</summary></entry>\n\
         <entry><id>urn:goodfetch:dataset:books:2</id><title>T2</title><updated>2026-01-05T09:00:00Z</updated>\
         <category scheme=\"urn:goodfetch:wall\" term=\"paywall\"/></entry>\n\
         <updated>2026-03-01T09:00:00Z</updated>\n</feed>\n"
    );
}

/// `export.feed.*` name other fields; an empty name is refused.
///
/// Covers: `setting:export.feed.title`, `setting:export.feed.link`, `setting:export.feed.published`, `setting:export.feed.summary`
#[test]
fn the_feed_fields_are_those_the_settings_name() {
    let options = ExportOptions {
        feed: FeedFields {
            title: "name".to_owned(),
            link: "href".to_owned(),
            published: "date".to_owned(),
            summary: "text".to_owned(),
        },
        ..ExportOptions::of("books")
    };
    let rss = encoded_with(
        ExportFormat::Rss,
        &options,
        &[
            r#"{"date":"Tue, 3 Mar 2026 08:00:00 +0000","href":"https://a.test/","name":"N","text":"X","title":"no"}"#,
        ],
    );

    assert_eq!(
        (rss.lines().nth(6), feed_field("")),
        (
            Some(
                "<item><title>N</title><link>https://a.test/</link><description>X</description>\
                 <pubDate>Tue, 3 Mar 2026 08:00:00 +0000</pubDate><guid isPermaLink=\"true\">https://a.test/</guid></item>"
            ),
            Err(OptionRefused::Empty),
        )
    );
}

/// A Record read past a Wall carries its marker as a `#wall` field: in
/// JSON beside its own fields, in a table as a column of its own; one
/// that met no Wall is written as committed.
///
/// Covers: `story:6-274`
#[rstest]
#[case::json(
    ExportFormat::Json,
    r##"[{"title":"T1"},{"#wall":{"kind":"paywall","vendor":"v"},"title":"T2"}]"##
)]
#[case::jsonl(
    ExportFormat::Jsonl,
    "{\"title\":\"T1\"}\n{\"#wall\":{\"kind\":\"paywall\",\"vendor\":\"v\"},\"title\":\"T2\"}\n"
)]
#[case::csv(
    ExportFormat::Csv,
    "title,#wall\r\nT1,\r\nT2,\"{\"\"kind\"\":\"\"paywall\"\",\"\"vendor\"\":\"\"v\"\"}\"\r\n"
)]
#[case::xml(
    ExportFormat::Xml,
    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <records xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n\
     <record><title>T1</title></record>\n\
     <record><field name=\"#wall\"><kind>paywall</kind><vendor>v</vendor></field><title>T2</title></record>\n\
     </records>\n"
)]
fn a_record_read_past_a_wall_carries_its_marker(
    #[case] format: ExportFormat,
    #[case] expected: &str,
) {
    let records = [
        (r#"{"title":"T1"}"#, None),
        (
            r#"{"title":"T2"}"#,
            Some(r#"{"kind":"paywall","vendor":"v"}"#),
        ),
    ];

    assert_eq!(
        String::from_utf8(bytes_of(format, &ExportOptions::of("books"), &records)).unwrap(),
        expected
    );
}

/// gzip and zstd compress the whole file, written in parts, so that their
/// readers give back its bytes; the same bytes give the same file.
///
/// Covers: `story:6-276`
#[rstest]
#[case::gzip(ExportCompression::Gzip)]
#[case::zstd(ExportCompression::Zstd)]
fn compression_gives_back_the_bytes_written_in_parts(#[case] compression: ExportCompression) {
    let compressed = || {
        let mut compressor = Compressor::new(compression);
        compressor.input().extend_from_slice(b"one ");
        let mut out = compressor.take();
        out.append(&mut compressor.take());
        compressor
            .input()
            .extend_from_slice("ünï ".repeat(1000).as_bytes());
        out.append(&mut compressor.take());
        out.append(&mut compressor.finish());
        out
    };
    let bytes = compressed();
    let mut plain = Vec::new();
    if compression == ExportCompression::Gzip {
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut plain)
            .unwrap();
    } else {
        plain = zstd::decode_all(&bytes[..]).unwrap();
    }

    assert_eq!(
        (plain, bytes == compressed()),
        (
            [b"one ".to_vec(), "ünï ".repeat(1000).into_bytes()].concat(),
            true
        )
    );
}

/// Each choice the catalog gives `export.csv.nested` and
/// `export.parquet.compression` names a way of its own, so none falls back
/// to another.
#[test]
fn each_choice_of_the_catalog_names_its_own_way() {
    let nested: Vec<_> = CSV_NESTED_VALUES
        .iter()
        .map(|choice| Nested::of(choice))
        .collect();
    let codecs: Vec<_> = PARQUET_COMPRESSION_VALUES
        .iter()
        .map(|choice| ParquetCodec::of(choice))
        .collect();

    assert_eq!(
        (nested, codecs),
        (
            vec![Some(Nested::Json), Some(Nested::Flatten)],
            vec![
                Some(ParquetCodec::Zstd),
                Some(ParquetCodec::Snappy),
                Some(ParquetCodec::None)
            ],
        )
    );
}

/// Malformed Wall marker JSON or malformed Record JSON in `Exported::marked`
/// returns a typed `EncodingError` instead of panicking.
#[test]
fn marked_returns_typed_error_on_malformed_json() {
    let bad_wall = Exported {
        number: 1,
        value: r#"{"title":"T1"}"#,
        wall: Some("{not-json"),
        committed_at: COMMITTED_AT,
    };
    let bad_record = Exported {
        number: 2,
        value: "{not-json",
        wall: Some(r#"{"kind":"paywall"}"#),
        committed_at: COMMITTED_AT,
    };

    assert!(matches!(
        bad_wall.marked(),
        Err(EncodingError::InvalidWallJson(_))
    ));
    assert!(matches!(
        bad_record.marked(),
        Err(EncodingError::InvalidRecordJson(_))
    ));
}

/// Malformed Record JSON returns a typed `EncodingError::InvalidRecordJson`
/// across formats that parse JSON without panicking or advancing the count.
#[rstest]
#[case::indented_json(ExportFormat::Json, 2)]
#[case::xml(ExportFormat::Xml, 0)]
#[case::rss(ExportFormat::Rss, 0)]
#[case::atom(ExportFormat::Atom, 0)]
#[case::csv(ExportFormat::Csv, 0)]
fn encoder_returns_typed_error_on_malformed_record_json(
    #[case] format: ExportFormat,
    #[case] json_indent: usize,
) {
    let options = ExportOptions {
        json_indent,
        ..ExportOptions::of("books")
    };
    let columns = Columns::new(options.nested(format));
    let mut encoder = ExportEncoder::new(format, &options, columns);
    let mut out = Vec::new();
    encoder.begin(&mut out);
    let before_len = out.len();
    let corrupt = Exported {
        number: 1,
        value: "{not-json",
        wall: None,
        committed_at: COMMITTED_AT,
    };

    let result = encoder.value(&corrupt, &mut out);

    assert!(matches!(result, Err(EncodingError::InvalidRecordJson(_))));
    assert_eq!(encoder.values(), 0);
    assert_eq!(out.len(), before_len);
}

/// Malformed Record JSON handed to `Columns::see` returns a typed
/// `EncodingError::InvalidRecordJson` without panicking or advancing count.
#[rstest]
#[case::corrupt_object("{not-json")]
#[case::corrupt_nested(r#"{"a": not-json}"#)]
#[case::corrupt_non_object("not-json")]
fn columns_see_returns_typed_error_on_malformed_json(#[case] json: &str) {
    let mut columns = Columns::new(Nested::Flatten);

    let result = columns.see(json);

    assert!(matches!(result, Err(EncodingError::InvalidRecordJson(_))));
    assert_eq!(columns.records(), 0);
}

/// Flattening refuses a literal dotted field colliding with a nested path in
/// one Record, across Records, in reverse order, and at deeper nesting,
/// reporting distinguishable segment paths without leaking cell values and
/// leaving `Columns` unmutated on error.
///
/// Covers: `error:csv_header_collision`, `setting:export.csv.nested`
#[rstest]
#[case::same_record(
    &[r#"{"a.b":"SECRET_LITERAL","a":{"b":"SECRET_NESTED"}}"#],
    "a.b",
    &["a.b"],
    &["a", "b"],
)]
#[case::across_records(
    &[r#"{"a.b":"SECRET_LITERAL"}"#, r#"{"a":{"b":"SECRET_NESTED"}}"#],
    "a.b",
    &["a.b"],
    &["a", "b"],
)]
#[case::reverse_order(
    &[r#"{"a":{"b":"SECRET_NESTED"}}"#, r#"{"a.b":"SECRET_LITERAL"}"#],
    "a.b",
    &["a", "b"],
    &["a.b"],
)]
#[case::deep_collision(
    &[r#"{"a.b":{"c":"SECRET_LITERAL"}}"#, r#"{"a":{"b.c":"SECRET_NESTED"}}"#],
    "a.b.c",
    &["a.b", "c"],
    &["a", "b.c"],
)]
fn flattened_csv_refuses_colliding_paths_without_leaking_values(
    #[case] records: &[&str],
    #[case] expected_header: &str,
    #[case] expected_first: &[&str],
    #[case] expected_second: &[&str],
) {
    let mut columns = Columns::new(Nested::Flatten);
    let mut err = None;
    let mut accepted = 0_u64;
    for record in records {
        match columns.see(record) {
            Ok(()) => accepted += 1,
            Err(error) => {
                err = Some(error);
                break;
            }
        }
    }
    let Some(EncodingError::CsvHeaderCollision(collision)) = err else {
        panic!("expected CsvHeaderCollision, got {err:?}");
    };
    assert_eq!(
        collision,
        CsvHeaderCollision {
            header: expected_header.to_owned(),
            first: expected_first.iter().map(|s| (*s).to_owned()).collect(),
            second: expected_second.iter().map(|s| (*s).to_owned()).collect(),
        }
    );
    let rendered = collision.to_string();
    assert!(!rendered.contains("SECRET_LITERAL"), "{rendered}");
    assert!(!rendered.contains("SECRET_NESTED"), "{rendered}");
    assert_eq!(columns.records(), accepted);
}

/// Flattening allows an unambiguous dotted field, repeats of the same path,
/// late columns in first-seen order, JSON arrays, and empty objects; default
/// JSON nesting decodes both colliding values without error; and leading
/// whitespace before a JSON object is still parsed for flattening collisions.
///
/// Covers: `setting:export.csv.nested`
#[test]
fn flattened_csv_allows_unambiguous_paths_and_default_preserves_both_values() {
    let flatten = ExportOptions::of("books").with_csv_flatten();
    let unambiguous = [
        r#"{"a.b":"first","tags":["x","y"]}"#,
        r#"{"a.b":"second","author":{"name":"Zoé"},"empty":{}}"#,
        r#"{"author":{"name":"Ada"},"late":42}"#,
    ];
    let csv = encoded_with(ExportFormat::Csv, &flatten, &unambiguous);
    assert_eq!(
        csv,
        concat!(
            "a.b,tags,author.name,empty,late\r\n",
            "first,\"[\"\"x\"\",\"\"y\"\"]\",,,\r\n",
            "second,,Zoé,{},\r\n",
            ",,Ada,,42\r\n",
        )
    );

    // Default nesting keeps both colliding fields distinct and decodable.
    let colliding = [r#"{"a.b":"lit","a":{"b":"nested"}}"#];
    let default_csv = encoded(ExportFormat::Csv, &colliding);
    assert_eq!(
        default_csv,
        "a.b,a\r\nlit,\"{\"\"b\"\":\"\"nested\"\"}\"\r\n"
    );

    // Leading whitespace before an object still detects flattened collisions.
    let mut spaced = Columns::new(Nested::Flatten);
    let err = spaced
        .see(r#"  {"a":{"b":"SECRET1"},"a.b":"SECRET2"}"#)
        .unwrap_err();
    assert!(
        matches!(err, EncodingError::CsvHeaderCollision(_)),
        "{err:?}"
    );
}

/// Unrelated Export formats ignore `export.csv.nested: flatten` even when a
/// Record has both a dotted field and a nested object of the same dotted name.
///
/// Covers: `setting:export.csv.nested`
#[rstest]
#[case::json(ExportFormat::Json)]
#[case::jsonl(ExportFormat::Jsonl)]
#[case::xlsx(ExportFormat::Xlsx)]
#[case::html_table(ExportFormat::HtmlTable)]
#[case::markdown(ExportFormat::Markdown)]
#[case::parquet(ExportFormat::Parquet)]
#[case::avro(ExportFormat::Avro)]
#[case::arrow_ipc(ExportFormat::ArrowIpc)]
fn unrelated_formats_ignore_csv_flatten(#[case] format: ExportFormat) {
    let flatten = ExportOptions::of("books").with_csv_flatten();
    let colliding_rows = [(r#"{"a.b":"lit","a":{"b":"nested"}}"#, None)];
    let out = bytes_of(format, &flatten, &colliding_rows);
    assert!(!out.is_empty(), "{format:?} must ignore CSV flatten");
}

/// Exact-in-`f64` check matches IEEE 754 binary64 integer precision boundaries,
/// including powers of two, `2^53`, `2^53 + 1`, `2^53 + 2`, `i64::MIN`, and `i64::MAX`.
#[test]
fn exact_f64_i64_boundaries() {
    use super::columns::is_exact_f64_i64;

    assert!(is_exact_f64_i64(0));
    assert!(is_exact_f64_i64(1));
    assert!(is_exact_f64_i64(-1));
    assert!(is_exact_f64_i64(9_007_199_254_740_992)); // 2^53
    assert!(is_exact_f64_i64(-9_007_199_254_740_992)); // -2^53
    assert!(!is_exact_f64_i64(9_007_199_254_740_993)); // 2^53 + 1
    assert!(!is_exact_f64_i64(-9_007_199_254_740_993)); // -(2^53 + 1)
    assert!(is_exact_f64_i64(9_007_199_254_740_994)); // 2^53 + 2 (even -> 53 bits)
    assert!(is_exact_f64_i64(i64::MIN)); // -2^63
    assert!(!is_exact_f64_i64(i64::MAX)); // 2^63 - 1
}

/// Column kind discovery keeps integer-only columns integral (`LossyFloatInteger` /
/// `ExactFloatInteger`), promotes exact mixed integers + floats to `Float`, demotes
/// lossy mixed integers + floats to `Text` in either encounter order (even when an
/// exact integer intervenes before the first fraction), and represents non-`i64`
/// integer literals as `Text` without rounding.
#[test]
fn columns_kind_preserves_exact_integers_in_mixed_numeric_columns() {
    use super::columns::Kind;

    let mut cols = Columns::new(Nested::Json);
    let records = [
        r#"{"lossy_first":9007199254740993,"float_first":0.5,"neg_lossy":-9007199254740993,"exact_mix":9007199254740992,"int_only":9007199254740993,"u64_big":18446744073709551615,"neg_big":-9223372036854775809}"#,
        r#"{"lossy_first":42,"float_first":null,"neg_lossy":null,"exact_mix":-9007199254740992,"int_only":-9007199254740993}"#,
        r#"{"lossy_first":0.5,"float_first":9007199254740993,"neg_lossy":0.5,"exact_mix":0.5,"int_only":42}"#,
        r#"{"lossy_first":null,"float_first":42,"neg_lossy":-1,"exact_mix":null,"int_only":null}"#,
    ];
    for record in records {
        cols.see(record).unwrap();
    }
    let schema: Vec<(&str, Kind)> = cols.schema().collect();
    assert_eq!(
        schema,
        vec![
            ("lossy_first", Kind::Text),
            ("float_first", Kind::Text),
            ("neg_lossy", Kind::Text),
            ("exact_mix", Kind::Float),
            ("int_only", Kind::LossyFloatInteger),
            ("u64_big", Kind::Text),
            ("neg_big", Kind::Text),
        ]
    );
    // Verify negative integer below i64::MIN preserved exact digits in its cell.
    let row0 = cols.row(records[0]).unwrap();
    assert_eq!(row0[5].text(), "18446744073709551615");
    assert_eq!(row0[6].text(), "-9223372036854775809");
}

/// JSON `-0` stays numeric (`Kind::Float`, exact IEEE 754 `-0.0`) alone, with
/// exact integers, and with floats, while still demoting to `Kind::Text` when
/// mixed with a lossy integer (`2^53 + 1`).
#[test]
fn json_negative_zero_stays_numeric_and_demotes_only_with_lossy_integers() {
    use super::columns::Kind;

    let mut cols = Columns::new(Nested::Json);
    let records = [
        r#"{"neg_zero_only":-0,"neg_zero_with_int":-0,"neg_zero_with_float":-0,"neg_zero_with_lossy":-0}"#,
        r#"{"neg_zero_only":-0,"neg_zero_with_int":1,"neg_zero_with_float":0.5,"neg_zero_with_lossy":9007199254740993}"#,
    ];
    for record in records {
        cols.see(record).unwrap();
    }
    let schema: Vec<(&str, Kind)> = cols.schema().collect();
    assert_eq!(
        schema,
        vec![
            ("neg_zero_only", Kind::Float),
            ("neg_zero_with_int", Kind::Float),
            ("neg_zero_with_float", Kind::Float),
            ("neg_zero_with_lossy", Kind::Text),
        ]
    );
    let row0 = cols.row(records[0]).unwrap();
    assert_eq!(row0[0].text(), "-0.0");
    assert_eq!(
        row0[0].text().parse::<f64>().unwrap().is_sign_negative(),
        true
    );
}
