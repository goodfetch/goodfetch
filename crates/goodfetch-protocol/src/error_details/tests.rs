use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use schemars::JsonSchema;
use serde_json::{Value, json};

use crate::catalog::Product;
use crate::entries::MODULES;
use crate::error_code::{ErrorCode, ErrorDetails};
use crate::error_details::{RETRY_AFTER_DURATION, RETRY_AFTER_POINT_IN_TIME, TYPED_IN_SDKS};
use crate::foxhound::error_code as foxhound;
use crate::foxhound::outcomes::ResponseUnavailableDetails;
use crate::hook::HookFailedDetails;
use crate::model::{ModelUnavailableDetails, ModelUnavailableReason};
use crate::page::BlockedDetails;

const ERROR_DETAILS_SOURCE: &str = include_str!("../error_details.rs");

/// `PascalCase` to `snake_case`.
fn snake(pascal: &str) -> String {
    pascal
        .chars()
        .enumerate()
        .fold(String::new(), |mut snake, (at, letter)| {
            if letter.is_ascii_uppercase() && at > 0 {
                snake.push('_');
            }
            snake.push(letter.to_ascii_lowercase());
            snake
        })
}

struct ParsedDetails {
    also: Vec<String>,
    rows: Vec<(String, String)>,
}

/// Parses the `details! { also: [...]; <TypePath> => <CodePath>, ... }` macro
/// invocation strictly: every non-comment entry inside the invocation must
/// parse, so a malformed separator or broken line cannot be silently skipped.
fn parse_details_invocation(source: &str) -> Result<ParsedDetails, String> {
    let start = source
        .find("\ndetails! {\n")
        .ok_or_else(|| "missing `details! {` invocation".to_owned())?
        + "\ndetails! {\n".len();
    let rest = &source[start..];
    let end = rest
        .find("\n}\n")
        .ok_or_else(|| "missing closing `}` for `details!` invocation".to_owned())?;
    let body = &rest[..end];
    let (also_part, rows_part) = body
        .split_once(';')
        .ok_or_else(|| "missing `;` after `also: [...]` in `details!`".to_owned())?;

    let also_open = also_part
        .find('[')
        .ok_or_else(|| "missing `[` in `also:` block".to_owned())?;
    let also_close = also_part
        .rfind(']')
        .ok_or_else(|| "missing `]` in `also:` block".to_owned())?;
    let mut also = Vec::new();
    for raw in also_part[also_open + 1..also_close].lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let path = trimmed
            .strip_suffix(',')
            .unwrap_or(trimmed)
            .trim()
            .to_owned();
        if path.is_empty() {
            return Err(format!("empty `also:` entry in line: {raw:?}"));
        }
        also.push(path);
    }

    let mut rows = Vec::new();
    for raw in rows_part.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let without_comma = trimmed
            .strip_suffix(',')
            .ok_or_else(|| format!("malformed `details!` row missing trailing `,`: {trimmed:?}"))?;
        let (path, code) = without_comma
            .split_once(" => ")
            .ok_or_else(|| format!("malformed `details!` row missing ` => `: {trimmed:?}"))?;
        let path = path.trim();
        let code = code.trim();
        if path.is_empty() || code.is_empty() || code.contains("=>") {
            return Err(format!("malformed `details!` row: {trimmed:?}"));
        }
        rows.push((path.to_owned(), code.to_owned()));
    }
    Ok(ParsedDetails { also, rows })
}

/// Returns the authoritative `(schema_title, code_name)` inventory for every
/// single-code entry registered in [`TYPED_IN_SDKS`] outside `also_types`.
fn runtime_table_inventory(also_types: &BTreeSet<String>) -> BTreeSet<(String, String)> {
    let mut generator = schemars::SchemaGenerator::default();
    let mut entries = BTreeSet::new();
    for typed in TYPED_IN_SDKS {
        let schema = serde_json::to_value((typed.schema)(&mut generator)).unwrap();
        let title = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.rsplit('/').next())
            .or_else(|| schema.get("title").and_then(Value::as_str))
            .unwrap_or_else(|| {
                panic!("typed details schema has neither `$ref` nor `title`: {schema}")
            })
            .to_owned();
        if also_types.contains(&title) {
            continue;
        }
        assert_eq!(
            typed.codes.len(),
            1,
            "{title} is outside `also:` so it must declare exactly one code"
        );
        let inserted = entries.insert((title.clone(), typed.codes[0].as_str().to_owned()));
        assert!(inserted, "duplicate entry in TYPED_IN_SDKS for {title}");
    }
    entries
}

/// Validates that `source`'s `details!` macro table parses cleanly, matches
/// `TYPED_IN_SDKS`'s exact inventory (no missing or unexpected entries), and
/// follows `<Code>Details => <CODE>` naming on every single-code row.
fn validate_details_inventory(source: &str) -> Result<(), String> {
    let ParsedDetails { also, rows } = parse_details_invocation(source)?;
    let also_types: BTreeSet<String> = also
        .iter()
        .map(|path| {
            path.rsplit("::")
                .next()
                .expect("path has type name")
                .to_owned()
        })
        .collect();
    let expected = runtime_table_inventory(&also_types);

    let mut observed = BTreeSet::new();
    for (path, code) in &rows {
        let type_name = path
            .rsplit("::")
            .next()
            .ok_or_else(|| format!("invalid details path {path:?}"))?;
        let stem = type_name
            .strip_suffix("Details")
            .ok_or_else(|| format!("{path} does not end with `Details`"))?;
        let expected_const = snake(stem).to_uppercase();
        let code_const = code
            .rsplit("::")
            .next()
            .ok_or_else(|| format!("invalid code path {code:?}"))?;
        if code_const != expected_const {
            return Err(format!(
                "{path} maps to {code_const}, expected {expected_const}"
            ));
        }
        let code_snake = code_const.to_ascii_lowercase();
        if !observed.insert((type_name.to_owned(), code_snake)) {
            return Err(format!("duplicate details row for {path}"));
        }
    }

    if observed != expected {
        let missing: Vec<_> = expected.difference(&observed).cloned().collect();
        let unexpected: Vec<_> = observed.difference(&expected).cloned().collect();
        return Err(format!(
            "details! table inventory mismatch (missing={missing:?}, unexpected={unexpected:?})"
        ));
    }
    assert_eq!(
        also.len() + rows.len(),
        TYPED_IN_SDKS.len(),
        "every TYPED_IN_SDKS entry is accounted for by `also:` + `details!` rows"
    );
    Ok(())
}

#[test]
fn each_details_type_names_the_code_it_is_named_for() {
    validate_details_inventory(ERROR_DETAILS_SOURCE)
        .expect("error_details.rs table must exactly match TYPED_IN_SDKS inventory");
}

#[test]
fn details_table_inventory_catches_malformed_missing_and_unexpected_entries() {
    let first_row = "    crate::browser_cache::ArtifactDownloadFailedDetails => ErrorCode::ARTIFACT_DOWNLOAD_FAILED,\n";
    assert!(ERROR_DETAILS_SOURCE.contains(first_row));

    // Counterexample 1: altering row 1's ` => ` separator must fail closed.
    let malformed = ERROR_DETAILS_SOURCE.replacen(first_row, &first_row.replace(" => ", " -> "), 1);
    let err = validate_details_inventory(&malformed)
        .expect_err("malformed separator on row 1 must not be silently skipped");
    assert!(err.contains("malformed `details!` row"), "{err}");

    // Counterexample 2: dropping a row must fail exact-inventory comparison.
    let missing = ERROR_DETAILS_SOURCE.replacen(first_row, "", 1);
    let err = validate_details_inventory(&missing)
        .expect_err("dropping a row must fail exact inventory check");
    assert!(err.contains("missing="), "{err}");

    // Counterexample 3: adding an unexpected row must fail exact-inventory comparison.
    let extra_row = "    crate::fake::UnexpectedGhostDetails => ErrorCode::UNEXPECTED_GHOST,\n";
    let unexpected =
        ERROR_DETAILS_SOURCE.replacen(first_row, &format!("{first_row}{extra_row}"), 1);
    let err = validate_details_inventory(&unexpected)
        .expect_err("unexpected row must fail exact inventory check");
    assert!(err.contains("unexpected="), "{err}");
}

#[test]
fn a_foxhound_code_is_a_value_of_the_same_type() {
    let read = ErrorCode::new("handler_failed").unwrap();

    assert_eq!(read, foxhound::HANDLER_FAILED);
    assert_ne!(read, ErrorCode::HOOK_FAILED);
}

/// Covers: story:11-28, story:11-37, story:11-190
#[test]
fn every_code_of_each_product_has_its_constant() {
    let declared = |product: Product| -> BTreeSet<&str> {
        MODULES
            .into_iter()
            .filter(|entries| Product::of_module(entries.defined_in) == product)
            .flat_map(|entries| entries.error_codes)
            .map(|code| code.name)
            .collect()
    };
    let constants = |codes: &[ErrorCode]| -> BTreeSet<String> {
        codes.iter().map(|code| code.as_str().to_owned()).collect()
    };

    assert_eq!(
        constants(ErrorCode::COLLIE),
        declared(Product::Collie)
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    assert_eq!(
        constants(foxhound::ALL),
        declared(Product::Foxhound)
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
}

#[test]
fn a_details_type_names_its_code() {
    assert_eq!(HookFailedDetails::CODES, [ErrorCode::HOOK_FAILED]);
}

/// The `format` of `D`'s `retry_after` in its schema.
fn retry_after_format<D: JsonSchema>() -> Option<Value> {
    let schema = serde_json::to_value(schemars::schema_for!(D)).unwrap();
    schema["properties"]["retry_after"].get("format").cloned()
}

#[test]
fn the_codes_with_a_point_in_time_retry_after_are_those_whose_details_declare_one() {
    let declaring = [<BlockedDetails>::CODES, ResponseUnavailableDetails::CODES].concat();

    assert_eq!(RETRY_AFTER_POINT_IN_TIME, declaring.as_slice());
    assert_eq!(
        [
            retry_after_format::<BlockedDetails>(),
            retry_after_format::<ResponseUnavailableDetails>(),
        ],
        [Some(json!("date-time")), Some(json!("date-time"))]
    );
}

/// The `type` of `D`'s `retry_after` in its schema.
fn retry_after_type<D: JsonSchema>() -> Value {
    let schema = serde_json::to_value(schemars::schema_for!(D)).unwrap();
    schema["properties"]["retry_after"]["type"].clone()
}

#[test]
fn the_codes_with_a_duration_retry_after_are_those_whose_details_declare_one() {
    assert_eq!(RETRY_AFTER_DURATION, ModelUnavailableDetails::CODES);
    assert_eq!(
        (
            retry_after_type::<ModelUnavailableDetails>(),
            retry_after_format::<ModelUnavailableDetails>(),
        ),
        (json!(["integer", "null"]), Some(json!("uint64")))
    );
}

/// A Model provider's wait is a duration in whole milliseconds both ways,
/// and a provider that asked for none reads as none, left out or `null`.
#[test]
fn model_unavailable_details_read_retry_after_as_a_duration_in_milliseconds() {
    let sent = json!({ "reason": "rate_limited", "retry_after": 1500 });
    let read: ModelUnavailableDetails = serde_json::from_value(sent.clone()).unwrap();
    let none: ModelUnavailableDetails =
        serde_json::from_value(json!({ "reason": "server_error" })).unwrap();

    assert_eq!(
        read,
        ModelUnavailableDetails {
            reason: ModelUnavailableReason::RateLimited,
            retry_after: Some(Duration::from_millis(1500)),
        }
    );
    assert_eq!(serde_json::to_value(&read).unwrap(), sent);
    assert_eq!(none.retry_after, None);
}

#[test]
fn response_unavailable_details_read_retry_after_as_a_point_in_time_in_any_offset() {
    let read: ResponseUnavailableDetails = serde_json::from_value(json!({
        "url": "https://a.test/",
        "status": 503,
        "retry_after": "2026-11-21T10:00:00+02:00",
        "fix": "Re-admit the request once the site is back.",
    }))
    .unwrap();
    let held: ResponseUnavailableDetails = serde_json::from_value(json!({
        "url": "https://a.test/",
        "status": null,
    }))
    .unwrap();

    assert_eq!(
        read,
        ResponseUnavailableDetails {
            url: Some("https://a.test/".to_owned()),
            status: Some(503),
            // 2026-11-21T08:00:00Z.
            retry_after: Some(SystemTime::UNIX_EPOCH + Duration::from_hours(498_680)),
            fix: Some("Re-admit the request once the site is back.".to_owned()),
        }
    );
    assert_eq!((held.status, held.retry_after), (None, None));
}

/// A request Politeness holds unsent past `politeness.retry_after.max`
/// fails with no URL in its details, only the time the site asked for.
#[test]
fn response_unavailable_details_read_a_request_held_unsent_with_no_url() {
    let read: ResponseUnavailableDetails = serde_json::from_value(json!({
        "status": null,
        "retry_after": "2026-11-21T08:00:00Z",
        "fix": "Re-admit the request once the site is back.",
    }))
    .unwrap();

    assert_eq!(
        (read.url, read.retry_after),
        (
            None,
            Some(SystemTime::UNIX_EPOCH + Duration::from_hours(498_680))
        )
    );
}
