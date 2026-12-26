#![expect(
    clippy::disallowed_methods,
    reason = "unit tests write temporary fixtures and seed Entropy directly (ADR 0059)"
)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use goodfetch_engine::browser_cache::content_digest;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::pinned_download::Digest;
use goodfetch_protocol::browser_cache::ArtifactKind;
use proptest::prelude::*;
use rstest::rstest;
use serde_json::json;

use super::bogazici::{MAX_BOGAZICI_SEGMENT_SAMPLES, parse_bogazici_csv};
use super::recordings::{
    BOGAZICI_FILE, BOGAZICI_VERSION, RecordingSource, RecordingsError, bogazici_pin_with_digest,
    bogazici_replacement_path, is_valid_optional_digest_env, is_valid_sha256_digest,
};
use super::{
    BOGAZICI_NAME, EVENTS_PER_GESTURE, HumanInput, InputStyle, Point, Recordings, Shapes, Viewport,
    bogazici_pin,
};

const VIEWPORT: Viewport = Viewport {
    width: 1280.0,
    height: 720.0,
};

pub(super) fn gzip_bytes(payload: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(payload).unwrap();
    encoder.finish().unwrap()
}

/// Appends one Boğaziçi arc (from `origin` horizontally by `length`, bowing
/// `bow` pixels) in PMC8141654 7-column CSV format, sampled over
/// `(start_time_secs, step_secs)`.
fn push_bogazici_arc(
    csv: &mut String,
    origin: (f64, f64),
    (length, bow): (f64, f64),
    samples: u32,
    (start_time_secs, step_secs): (f64, f64),
    window: &str,
) {
    for step in 0..=samples {
        let t = f64::from(step) / f64::from(samples);
        let x = origin.0 + length * t;
        let y = origin.1 + bow * (std::f64::consts::PI * t).sin();
        let ts = start_time_secs + step_secs * f64::from(step);
        writeln!(csv, "Move,{ts:.6},{x:.3},{y:.3},None,Move,{window}").unwrap();
    }
}

/// Builds a multi-arc Boğaziçi gzip-CSV fixture with several lengths (including
/// one arc exceeding `EVENTS_PER_GESTURE` samples).
pub(super) fn bogazici_sample_gzip() -> Vec<u8> {
    let mut csv = String::from("Action Type,Timestamp,X,Y,Button,State,Window Name\n");
    push_bogazici_arc(
        &mut csv,
        (10.0, 20.0),
        (120.0, 18.0),
        20,
        (1_700_000_000.0, 0.016),
        "Browser",
    );
    csv.push_str("Click,1700000000.340,130.0,20.0,Left,Pressed,Browser\n");
    csv.push_str("Click,1700000000.410,130.0,20.0,Left,Released,Browser\n");
    push_bogazici_arc(
        &mut csv,
        (130.0, 20.0),
        (350.0, -45.0),
        40,
        (1_700_000_000.500, 0.016),
        "Browser",
    );
    // Idle gap (> 0.5 s) starts a new segment with 160 samples (> EVENTS_PER_GESTURE).
    push_bogazici_arc(
        &mut csv,
        (480.0, 20.0),
        (720.0, 85.0),
        160,
        (1_700_000_005.000, 0.012),
        "Browser",
    );
    gzip_bytes(csv.as_bytes())
}

/// Builds a Cursory gzip-JSON fixture with a distinctive long vertical arc.
pub(super) fn cursory_vertical_gzip() -> Vec<u8> {
    let samples = 40_u32;
    let points: Vec<[f64; 2]> = (0..=samples)
        .map(|step| {
            let t = f64::from(step) / f64::from(samples);
            [80.0 * (std::f64::consts::PI * t).sin(), 900.0 * t]
        })
        .collect();
    let timing: Vec<f64> = (0..=samples)
        .map(|step| 1000.0 + 16.0 * f64::from(step))
        .collect();
    let payload = json!([{
        "start": points[0],
        "end": points[points.len() - 1],
        "points": points,
        "timing": timing,
        "dx": 0.0,
        "dy": 900.0,
        "length": 900.0,
    }])
    .to_string();
    gzip_bytes(payload.as_bytes())
}

/// Maximum perpendicular distance of `points` from the straight line connecting
/// `from` and `points.last()`.
fn max_bow(from: Point, points: &[Point]) -> f64 {
    let to = points[points.len() - 1];
    let length = from.distance(to);
    points
        .iter()
        .map(|point| {
            ((to.x - from.x) * (from.y - point.y) - (from.x - point.x) * (to.y - from.y)).abs()
                / length
        })
        .fold(0.0, f64::max)
}

/// Boğaziçi's pinned artifact is a runtime Browser cache download of kind
/// `mouse_movements` targeting `v2`, carrying `None` archive digest when
/// unpinned, matching `GOODFETCH_BOGAZICI_ARCHIVE_DIGEST` when set at build
/// time, computing the matching Browser cache tree digest when pinned, and
/// resolving its replacement path inside the cache.
#[test]
fn bogazici_pin_targets_mouse_movements_cache_entry_and_computes_tree_digest() {
    let unpinned = bogazici_pin_with_digest(None);
    assert_eq!(unpinned.id.kind, ArtifactKind::MouseMovements);
    assert_eq!(unpinned.id.name, BOGAZICI_NAME);
    assert_eq!(unpinned.id.build, BOGAZICI_VERSION);
    assert_eq!(unpinned.platform, None);
    assert!(unpinned.url.starts_with("https://"));
    assert!(!unpinned.url.contains('?'));
    assert!(unpinned.url.ends_with(BOGAZICI_FILE));
    assert_eq!(unpinned.archive_digest, None);
    assert_eq!(unpinned.digest, Digest::of(&[]));
    assert!(unpinned.application_settings.is_empty());

    let expected_env_digest = option_env!("GOODFETCH_BOGAZICI_ARCHIVE_DIGEST")
        .filter(|text| !text.is_empty())
        .map(|text| text.parse::<Digest>().expect("validated env digest"));
    let default_pin = bogazici_pin();
    assert_eq!(default_pin, bogazici_pin_with_digest(expected_env_digest));

    let sample_bytes = b"bogazici-curated-gzip-sample";
    let raw_digest = Digest::of(sample_bytes);
    let pinned = bogazici_pin_with_digest(Some(raw_digest));
    assert_eq!(pinned.id, unpinned.id);
    assert_eq!(pinned.url, unpinned.url);
    assert_eq!(pinned.archive_digest, Some(raw_digest));

    let placed_dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(placed_dir.path().join(BOGAZICI_FILE), sample_bytes)
        .expect("write placed fixture");
    let expected_tree_digest = content_digest(placed_dir.path()).expect("compute tree digest");
    assert_eq!(pinned.digest, expected_tree_digest);
    assert_ne!(pinned.digest, raw_digest);

    assert!(
        bogazici_replacement_path(Path::new("/cache"))
            .ends_with("mouse_movements/bogazici/trajectories.csv.gz")
    );
}

/// Compile-time digest env validator accepts unset, empty, or exact
/// `sha256:<64 lowercase ASCII hex digits>`, and rejects every malformed form
/// so invalid `GOODFETCH_BOGAZICI_ARCHIVE_DIGEST` values fail compilation.
#[rstest]
#[case::unset(None, true)]
#[case::empty(Some(""), true)]
#[case::valid_hex(
    Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
    true
)]
#[case::missing_prefix(
    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
    false
)]
#[case::uppercase_hex(
    Some("sha256:0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef"),
    false
)]
#[case::too_short(
    Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde"),
    false
)]
#[case::too_long(
    Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0"),
    false
)]
#[case::non_hex_char(
    Some("sha256:0123456789abcdeg0123456789abcdef0123456789abcdef0123456789abcdef"),
    false
)]
#[case::trailing_whitespace(
    Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef "),
    false
)]
#[case::leading_whitespace(
    Some(" sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
    false
)]
fn compile_time_digest_validator_matches_digest_grammar(
    #[case] raw: Option<&str>,
    #[case] expected: bool,
) {
    assert_eq!(is_valid_optional_digest_env(raw), expected);
    if let Some(text) = raw.filter(|s| !s.is_empty()) {
        assert_eq!(is_valid_sha256_digest(text), expected);
        assert_eq!(text.parse::<Digest>().is_ok(), expected);
    }
}

/// `Recordings::parse_bogazici` parses both headered (with UTF-8 BOM, CRLF,
/// and RFC-4180 quoted fields containing commas, escaped quotes, and embedded
/// newlines) and 7-column headerless CSVs, segments trajectories across clicks,
/// idle gaps, window switches, multi-user timestamp rollbacks, and button
/// transitions, filters out too-short or single-point segments, and converts
/// UTC seconds to milliseconds.
#[test]
fn parse_bogazici_reads_headered_and_headerless_csv_with_rfc4180_quotes_and_segmentation() {
    let rows = concat!(
        // Segment 1: 4 samples, 200 px horizontal, 48 ms total, quoted window with comma + escaped quotes + newline
        "Move,1700000000.000,10,100,None,Move,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        "Move,1700000000.016,75,115,None,Move,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        "Move,1700000000.032,140,120,None,Move,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        "Move,1700000000.048,210,100,None,Move,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        // Click breaks Segment 1.
        "Click,1700000000.060,210,100,Left,Pressed,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        "Click,1700000000.120,210,100,Left,Released,\"Boğaziçi, \"\"Browser\"\"\nTab 1\"\r\n",
        // Single-point move + short (< 1 px) move before click: filtered out.
        "Move,1700000000.200,210,100,None,Move,Chrome\r\n",
        "Move,1700000000.216,210.2,100.1,None,Move,Chrome\r\n",
        "Click,1700000000.230,210.2,100.1,Right,Press,Chrome\r\n",
        "Click,1700000000.280,210.2,100.1,Right,Release,Chrome\r\n",
        // Segment 2: normal movement in Chrome.
        "Move,1700000000.300,100,100,None,Move,Chrome\r\n",
        "Move,1700000000.320,160,130,None,Move,Chrome\r\n",
        "Move,1700000000.340,220,110,None,Move,Chrome\r\n",
        // Segment 3: idle gap (+1.2 s > 0.5 s) splits into a new segment.
        "Move,1700000001.540,220,110,None,Move,Chrome\r\n",
        "Move,1700000001.560,290,150,None,Move,Chrome\r\n",
        "Move,1700000001.580,360,120,None,Move,Chrome\r\n",
        // Segment 4: window switch splits into a new segment.
        "Move,1700000001.600,360,120,None,Move,Editor\r\n",
        "Move,1700000001.620,420,170,None,Move,Editor\r\n",
        "Move,1700000001.640,490,150,None,Move,Editor\r\n",
        // Segment 5: timestamp rollback (user 2 session) splits cleanly.
        "Move,1600000000.000,50,50,None,Move,Firefox\r\n",
        "Move,1600000000.020,110,90,None,Move,Firefox\r\n",
        "Move,1600000000.040,190,80,None,Move,Firefox\r\n",
        // Segment 6: button transition (drag with Left button) splits cleanly.
        "Drag,1600000000.060,190,80,Left,Move,Firefox\r\n",
        "Drag,1600000000.080,260,120,Left,Move,Firefox\r\n",
        "Drag,1600000000.100,340,140,Left,Move,Firefox\r\n",
        "\r\n",
    );

    let headered = format!("\u{feff}Action Type,Timestamp,X,Y,Button,State,Window Name\r\n{rows}");
    let parsed_headered = Recordings::parse_bogazici(&gzip_bytes(headered.as_bytes()))
        .expect("headered Boğaziçi CSV must parse");
    assert_eq!(parsed_headered.source(), RecordingSource::Bogazici);
    assert_eq!(parsed_headered.len(), 6);

    let parsed_headerless = Recordings::parse_bogazici(&gzip_bytes(rows.as_bytes()))
        .expect("headerless 7-column Boğaziçi CSV must parse");
    assert_eq!(parsed_headerless.source(), RecordingSource::Bogazici);
    assert_eq!(parsed_headerless.len(), 6);

    // Verify seconds-to-milliseconds conversion on a single 200 px, 100 ms arc:
    // reshaping to an identical 200 px move must preserve ~100 ms (never ~0.1 ms).
    let timed_csv = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1700000000.000,0,0,None,Move,Win\n",
        "Move,1700000000.050,100,25,None,Move,Win\n",
        "Move,1700000000.100,200,0,None,Move,Win\n",
    );
    let timed = Recordings::parse_bogazici(&gzip_bytes(timed_csv.as_bytes())).unwrap();
    let mut entropy = Entropy::seeded(1);
    let moves = timed.path(
        &mut entropy,
        Point { x: 100.0, y: 100.0 },
        Point { x: 300.0, y: 100.0 },
    );
    let total: Duration = moves.iter().map(|m| m.after).sum();
    assert!(
        total >= Duration::from_millis(90) && total <= Duration::from_millis(110),
        "expected ~100 ms from seconds->ms conversion, got {total:?}"
    );
}

/// Malformed, corrupt, oversized, and empty Boğaziçi inputs fail closed with
/// typed `RecordingsError` variants.
#[rstest]
#[case::not_gzip(b"Action Type,Timestamp,X,Y,Button,State,Window Name\n".to_vec(), "Unreadable")]
#[case::truncated_gzip(vec![0x1f, 0x8b, 0x08, 0x00, 0x00], "Unreadable")]
#[case::invalid_utf8(gzip_bytes(&[0xff, 0xfe, 0xfd]), "Format")]
#[case::wrong_column_count(gzip_bytes(b"Move,1000.0,10,20,None\n"), "Format")]
#[case::too_many_columns(gzip_bytes(b"Move,1000.0,10,20,None,Move,Win,Extra\n"), "Format")]
#[case::unterminated_quote(gzip_bytes(b"Move,1000.0,10,20,None,Move,\"unterminated\n"), "Format")]
#[case::stray_quote_in_unquoted(gzip_bytes(b"Move,1000.0,10,20,None,Move,bad\"quote\n"), "Format")]
#[case::trailing_after_quote(gzip_bytes(b"Move,1000.0,10,20,None,Move,\"ok\"extra\n"), "Format")]
#[case::unknown_header(gzip_bytes(b"foo,bar,baz,qux,quux,corge,grault\n"), "Format")]
#[case::non_numeric_coord(
    gzip_bytes(
        b"Action Type,Timestamp,X,Y,Button,State,Window Name\nMove,1000.0,abc,20,None,Move,Win\n"
    ),
    "Format"
)]
#[case::nan_timestamp(
    gzip_bytes(
        b"Action Type,Timestamp,X,Y,Button,State,Window Name\nMove,NaN,10,20,None,Move,Win\n"
    ),
    "Format"
)]
#[case::inf_coord(
    gzip_bytes(
        b"Action Type,Timestamp,X,Y,Button,State,Window Name\nMove,1000.0,inf,20,None,Move,Win\n"
    ),
    "Format"
)]
#[case::unknown_state(gzip_bytes(b"Move,1000.0,10,20,None,Teleport,Win\n"), "Format")]
#[case::unknown_button(gzip_bytes(b"Move,1000.0,10,20,Foot,Move,Win\n"), "Format")]
#[case::json_payload(
    gzip_bytes(br#"[{"points":[[0,0],[10,10]],"timing":[0,16]}]"#),
    "Format"
)]
#[case::empty_gzip(gzip_bytes(b""), "Empty")]
#[case::whitespace_only(gzip_bytes(b"   \r\n\t\n"), "Empty")]
#[case::header_only(
    gzip_bytes(b"Action Type,Timestamp,X,Y,Button,State,Window Name\n"),
    "Empty"
)]
#[case::only_clicks_and_short_segments(
    gzip_bytes(concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1000.000,10,10,None,Move,Win\n",
        "Move,1000.016,10.3,10.2,None,Move,Win\n",
        "Click,1000.032,10.3,10.2,Left,Pressed,Win\n",
        "Move,1000.100,50,50,None,Move,Win\n",
        "Click,1000.116,50,50,Left,Released,Win\n",
    ).as_bytes()),
    "Empty"
)]
#[case::overflow_distance_filtered(
    gzip_bytes(concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1000.000,-1e308,0,None,Move,Win\n",
        "Move,1000.016,1e308,0,None,Move,Win\n",
    ).as_bytes()),
    "Empty"
)]
fn parse_bogazici_rejects_unreadable_corrupt_and_empty_inputs(
    #[case] payload: Vec<u8>,
    #[case] expected: &str,
) {
    let error = Recordings::parse_bogazici(&payload).unwrap_err();
    let kind = match error {
        RecordingsError::Unreadable(_) => "Unreadable",
        RecordingsError::TooLarge => "TooLarge",
        RecordingsError::Format(_) => "Format",
        RecordingsError::Empty => "Empty",
    };
    assert_eq!(kind, expected, "unexpected error: {error}");
}

/// A gzip decompression bomb targeting `Recordings::parse_bogazici` is refused
/// with `RecordingsError::TooLarge` without exhausting memory.
#[test]
fn parse_bogazici_refuses_decompression_bomb() {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    let chunk = vec![b' '; 1024 * 1024];
    for _ in 0..65 {
        encoder.write_all(&chunk).unwrap();
    }
    let bomb = encoder.finish().unwrap();
    assert!(bomb.len() < 1024 * 1024);
    assert!(matches!(
        Recordings::parse_bogazici(&bomb),
        Err(RecordingsError::TooLarge)
    ));
}

/// Boğaziçi trajectories integrate with `HumanInput` using deterministic
/// `Entropy`-driven selection and reshaping, landing on the exact target inside
/// `VIEWPORT`, within `EVENTS_PER_GESTURE` (even when raw recordings have 160
/// samples) and `budget`, and reporting `"bogazici"` in `Shapes::source_name`.
#[test]
fn bogazici_recordings_reshape_deterministically_within_event_and_deadline_bounds() {
    let parsed = Recordings::parse_bogazici(&bogazici_sample_gzip()).unwrap();
    let shapes = Arc::new(Shapes::Recorded(parsed));
    assert_eq!(shapes.source_name(), "bogazici");
    assert!(!shapes.is_fallback());

    let from = Point { x: 100.0, y: 500.0 };
    let to = Point { x: 900.0, y: 220.0 };
    let budget = Duration::from_millis(600);

    let run_once = |seed| {
        let mut input = HumanInput::with_style(
            Entropy::seeded(seed),
            Arc::clone(&shapes),
            InputStyle::default(),
        );
        input.click_plan(from, VIEWPORT, Duration::from_secs(2));
        input.click_plan(to, VIEWPORT, budget)
    };

    let first = run_once(42);
    let repeat = run_once(42);
    let other = run_once(43);
    assert_eq!(
        first, repeat,
        "same Entropy seed must produce identical path"
    );
    assert_ne!(first, other, "different Entropy seeds must vary");

    assert!(!first.approach.is_empty() && first.approach.len() <= EVENTS_PER_GESTURE);
    assert_eq!(first.approach.last().unwrap().to, to);
    assert!(first.approach.iter().all(
        |s| (0.0..VIEWPORT.width).contains(&s.to.x) && (0.0..VIEWPORT.height).contains(&s.to.y)
    ));
    let points: Vec<Point> = first.approach.iter().map(|s| s.to).collect();
    assert!(
        max_bow(from, &points) > 5.0,
        "expected curved Boğaziçi trajectory, got bow={:.2}",
        max_bow(from, &points)
    );
    let total: Duration = first.approach.iter().map(|s| s.after).sum::<Duration>()
        + first.hover_settle
        + first.press_dwell;
    assert!(
        total <= budget,
        "total {total:?} exceeded budget {budget:?}"
    );
}

/// Merging Boğaziçi and Cursory pools produces `RecordingSource::Combined`
/// (`"bogazici+cursory"`) and selects deterministically across trajectories
/// from both sources.
#[test]
fn merged_bogazici_and_cursory_pool_reports_combined_source_and_selects_across_both() {
    let mut horiz_csv = String::from("Action Type,Timestamp,X,Y,Button,State,Window Name\n");
    push_bogazici_arc(
        &mut horiz_csv,
        (0.0, 0.0),
        (150.0, 45.0),
        20,
        (1_700_000_000.0, 0.016),
        "Win",
    );
    let bogazici = Recordings::parse_bogazici(&gzip_bytes(horiz_csv.as_bytes())).unwrap();
    let cursory = Recordings::parse(&cursory_vertical_gzip()).unwrap();
    assert_eq!(bogazici.len(), 1);
    assert_eq!(cursory.len(), 1);

    let merged = bogazici.merge(cursory);
    assert_eq!(merged.source(), RecordingSource::Combined);
    assert_eq!(merged.len(), 2);

    let shapes = Arc::new(Shapes::Recorded(merged));
    assert_eq!(shapes.source_name(), "bogazici+cursory");
    assert!(!shapes.is_fallback());

    let run = |seed| {
        let mut input = HumanInput::with_style(
            Entropy::seeded(seed),
            Arc::clone(&shapes),
            InputStyle::default(),
        );
        input.click_plan(
            Point { x: 100.0, y: 100.0 },
            VIEWPORT,
            Duration::from_secs(1),
        );
        input.click_plan(
            Point { x: 250.0, y: 100.0 },
            VIEWPORT,
            Duration::from_secs(1),
        )
    };
    let plan_a = run(9);
    let plan_b = run(9);
    assert_eq!(plan_a, plan_b);
    assert_eq!(
        plan_a.approach.last().unwrap().to,
        Point { x: 250.0, y: 100.0 }
    );
    let lengths: BTreeSet<usize> = (0..20).map(|seed| run(seed).approach.len()).collect();
    assert!(
        lengths.contains(&20) && lengths.contains(&40),
        "expected combined pool to select from both datasets, got step counts {lengths:?}"
    );
}

/// The Boğaziçi dataset is downloaded at runtime into the Browser cache and
/// never committed into the source tree.
#[test]
fn bogazici_dataset_is_never_checked_into_source_tree() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !manifest_dir
            .join("src/human_input")
            .join(BOGAZICI_FILE)
            .exists(),
        "Boğaziçi trajectories must never be committed into source"
    );
}

/// Regression (B1): a segment with finite endpoints (`length >= SHORTEST`) and
/// a huge interior coordinate (`1e307`) must not survive into `reshaped` /
/// `Viewport::clamp` to produce `NaN` move coordinates, while valid negative
/// multi-monitor coordinates continue to parse and reshape cleanly.
#[test]
fn huge_interior_coordinate_delta_is_rejected_and_negative_multi_monitor_coords_work() {
    let huge_interior = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1700000000.000,0,0,None,Move,Win\n",
        "Move,1700000000.016,1e307,1e307,None,Move,Win\n",
        "Move,1700000000.032,2,0,None,Move,Win\n",
    );
    assert!(
        matches!(
            Recordings::parse_bogazici(&gzip_bytes(huge_interior.as_bytes())),
            Err(RecordingsError::Empty)
        ),
        "segment with huge interior offset must be filtered out"
    );

    let multi_monitor = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1700000000.000,-3840,-1080,None,Move,LeftMonitor\n",
        "Move,1700000000.016,-2500,-600,None,Move,LeftMonitor\n",
        "Move,1700000000.032,-1200,-120,None,Move,LeftMonitor\n",
    );
    let parsed = Recordings::parse_bogazici(&gzip_bytes(multi_monitor.as_bytes()))
        .expect("negative multi-monitor coordinates must parse");
    let mut input = HumanInput::with_style(
        Entropy::seeded(7),
        Arc::new(Shapes::Recorded(parsed)),
        InputStyle::default(),
    );
    let plan = input.click_plan(
        Point { x: 400.0, y: 300.0 },
        VIEWPORT,
        Duration::from_secs(1),
    );
    assert!(plan.approach.iter().all(|step| {
        step.to.x.is_finite()
            && step.to.y.is_finite()
            && (0.0..VIEWPORT.width).contains(&step.to.x)
            && (0.0..VIEWPORT.height).contains(&step.to.y)
    }));
}

/// Regression (B1 + N5): `Viewport::clamp` never returns `NaN`, and `fitted()`
/// saturates extreme Cursory timing deltas rather than panicking on `Duration`
/// overflow.
#[test]
fn viewport_clamp_sanitizes_non_finite_and_fitted_saturates_extreme_timings() {
    let clamped = VIEWPORT.clamp(Point {
        x: f64::NAN,
        y: f64::INFINITY,
    });
    assert!(clamped.x.is_finite() && clamped.y.is_finite());
    assert!((0.0..VIEWPORT.width).contains(&clamped.x));
    assert!((0.0..VIEWPORT.height).contains(&clamped.y));

    let samples = 150_u32;
    let points: Vec<[f64; 2]> = (0..=samples)
        .map(|i| [f64::from(i) * 2.0, f64::from(i)])
        .collect();
    let timing: Vec<f64> = (0..=samples).map(|i| f64::from(i) * 1e22).collect();
    let payload = json!([{
        "points": points,
        "timing": timing,
    }])
    .to_string();
    let parsed = Recordings::parse(&gzip_bytes(payload.as_bytes())).unwrap();
    let mut input = HumanInput::with_style(
        Entropy::seeded(3),
        Arc::new(Shapes::Recorded(parsed)),
        InputStyle::default(),
    );
    let plan = input.click_plan(
        Point { x: 500.0, y: 300.0 },
        VIEWPORT,
        Duration::from_millis(500),
    );
    assert!(!plan.approach.is_empty() && plan.approach.len() <= EVENTS_PER_GESTURE);
    assert!(
        plan.approach
            .iter()
            .all(|s| s.to.x.is_finite() && s.to.y.is_finite())
    );
}

/// Regression (N3 spec + N3 disp): scroll rows with empty or directional `State`
/// flush cleanly before state validation, while negative timestamps fail closed
/// with `RecordingsError::Format`.
#[test]
fn scroll_rows_flush_before_state_check_and_negative_timestamps_fail_closed() {
    let with_scroll = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1700000000.000,10,10,None,Move,Browser\n",
        "Move,1700000000.020,80,30,None,Move,Browser\n",
        "Scroll,1700000000.040,80,30,None,ScrollDown,Browser\n",
        "Scroll,1700000000.050,80,30,Scroll,,Browser\n",
        "Move,1700000000.060,80,30,None,Move,Browser\n",
        "Move,1700000000.080,160,90,None,Move,Browser\n",
    );
    let parsed = Recordings::parse_bogazici(&gzip_bytes(with_scroll.as_bytes()))
        .expect("scroll rows with empty or directional state must break segments cleanly");
    assert_eq!(parsed.len(), 2);

    let negative_ts = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,-100.000,10,10,None,Move,Browser\n",
        "Move,-99.900,80,30,None,Move,Browser\n",
    );
    assert!(matches!(
        Recordings::parse_bogazici(&gzip_bytes(negative_ts.as_bytes())),
        Err(RecordingsError::Format(_))
    ));
}

/// Regression (N4 disp): concatenated multi-member `.csv.gz` archives decode
/// trajectories from every gzip member instead of stopping after member 1.
#[test]
fn multi_member_gzip_archive_parses_all_members() {
    let member_one = concat!(
        "Action Type,Timestamp,X,Y,Button,State,Window Name\n",
        "Move,1700000000.000,0,0,None,Move,User1\n",
        "Move,1700000000.020,100,20,None,Move,User1\n",
    );
    let member_two = concat!(
        "Move,1700000010.000,0,0,None,Move,User2\n",
        "Move,1700000010.020,150,40,None,Move,User2\n",
    );
    let mut combined = gzip_bytes(member_one.as_bytes());
    combined.extend_from_slice(&gzip_bytes(member_two.as_bytes()));
    let parsed = Recordings::parse_bogazici(&combined)
        .expect("concatenated multi-member gzip archive must parse");
    assert_eq!(parsed.len(), 2);
}

/// Regression (N2 disp): excessively long Boğaziçi segments are thinned at
/// parse time so per-click reshaping stays O(1) bounded while preserving start,
/// end, and total duration.
#[test]
fn long_bogazici_segment_is_thinned_at_parse_time() {
    let mut csv = String::from("Action Type,Timestamp,X,Y,Button,State,Window Name\n");
    push_bogazici_arc(
        &mut csv,
        (0.0, 0.0),
        (500.0, 60.0),
        1_200,
        (1_700_000_000.0, 0.005),
        "Win",
    );
    let segments = parse_bogazici_csv(csv.as_bytes()).unwrap();
    assert_eq!(segments.len(), 1);
    let seg = &segments[0];
    assert!(
        seg.points.len() <= MAX_BOGAZICI_SEGMENT_SAMPLES,
        "expected segment thinned to <= {MAX_BOGAZICI_SEGMENT_SAMPLES} samples, got {}",
        seg.points.len()
    );
    assert_eq!(seg.points[0], Point { x: 0.0, y: 0.0 });
    assert_eq!(seg.points[seg.points.len() - 1], Point { x: 500.0, y: 0.0 });
    assert!(seg.timing_ms[0].abs() <= f64::EPSILON);
    let total_ms = seg.timing_ms[seg.timing_ms.len() - 1];
    assert!(
        (total_ms - 6_000.0).abs() < 1.0,
        "expected preserved duration ~6000 ms, got {total_ms}"
    );
}

fn rfc4180_quote(raw: &str) -> String {
    if raw.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_owned()
    }
}

fn bogazici_segment_strategy() -> impl Strategy<Value = (Vec<(f64, f64, f64)>, String)> {
    let sample = (
        -5_000.0_f64..5_000.0,
        -5_000.0_f64..5_000.0,
        0.001_f64..0.45,
    );
    let window = prop_oneof![
        Just("Browser".to_owned()),
        Just("App, \"Tab\" 1".to_owned()),
        Just("Line1\nLine2".to_owned()),
        Just(String::new()),
    ];
    (prop::collection::vec(sample, 2..=32), window)
}

proptest! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Arbitrary byte slices (plain CSV, malformed UTF-8, or truncated gzip)
    /// must never panic in the Boğaziçi fuzz entry point or decoders.
    #[test]
    fn bogazici_decoders_never_panic_on_arbitrary_bytes(
        raw in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        crate::fuzz_bogazici_csv(&raw);
    }

    /// Generated valid 7-column RFC-4180 Boğaziçi CSVs parse without panicking,
    /// preserve finite coordinates, monotonic relative timings, and bounded
    /// segment lengths, filter segments shorter than `SHORTEST` (1.0 px), and
    /// reshape deterministically into finite in-viewport `ClickPlan` moves.
    #[test]
    fn generated_valid_bogazici_csv_preserves_invariants(
        with_header: bool,
        seed: u64,
        segments in prop::collection::vec(bogazici_segment_strategy(), 1..=3),
        target_x in 0.0_f64..1280.0,
        target_y in 0.0_f64..720.0,
    ) {
        let mut csv = String::new();
        if with_header {
            csv.push_str("Action Type,Timestamp,X,Y,Button,State,Window Name\n");
        }
        let mut ts = 1_700_000_000.0_f64;
        let mut expected_usable = 0usize;

        for (seg_idx, (samples, window)) in segments.iter().enumerate() {
            if seg_idx > 0 {
                // Break previous segment with a scroll row carrying a directional state.
                ts += 0.05;
                writeln!(
                    csv,
                    "Scroll,{ts:.6},0,0,None,ScrollDown,{}",
                    rfc4180_quote(window)
                )
                .unwrap();
                ts += 0.05;
            }
            let first = Point {
                x: samples[0].0,
                y: samples[0].1,
            };
            let last_sample = samples[samples.len() - 1];
            let last = Point {
                x: last_sample.0,
                y: last_sample.1,
            };
            let first_rounded = Point {
                x: format!("{:.3}", first.x).parse().unwrap(),
                y: format!("{:.3}", first.y).parse().unwrap(),
            };
            let last_rounded = Point {
                x: format!("{:.3}", last.x).parse().unwrap(),
                y: format!("{:.3}", last.y).parse().unwrap(),
            };
            if first_rounded.distance(last_rounded) >= 1.0 {
                expected_usable += 1;
            }
            let quoted_window = rfc4180_quote(window);
            for &(x, y, dt) in samples {
                ts += dt;
                writeln!(csv, "Move,{ts:.6},{x:.3},{y:.3},None,Move,{quoted_window}").unwrap();
            }
        }

        let raw_segments = parse_bogazici_csv(csv.as_bytes()).expect("valid CSV must parse");
        prop_assert_eq!(raw_segments.len(), segments.len());
        for seg in &raw_segments {
            prop_assert!(seg.points.len() >= 2 && seg.points.len() <= MAX_BOGAZICI_SEGMENT_SAMPLES);
            prop_assert_eq!(seg.points.len(), seg.timing_ms.len());
            prop_assert!(seg.points.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
            prop_assert!(seg.timing_ms.iter().all(|t| t.is_finite() && *t >= 0.0));
            prop_assert!(seg.timing_ms[0].abs() <= f64::EPSILON);
            prop_assert!(seg.timing_ms.windows(2).all(|pair| pair[1] >= pair[0]));
        }

        let parsed = Recordings::parse_bogazici(&gzip_bytes(csv.as_bytes()));
        if expected_usable == 0 {
            prop_assert!(matches!(parsed, Err(RecordingsError::Empty)));
        } else {
            let recordings = parsed.expect("segments >= SHORTEST must yield Recordings");
            prop_assert_eq!(recordings.len(), expected_usable);
            let mut input = HumanInput::with_style(
                Entropy::seeded(seed),
                Arc::new(Shapes::Recorded(recordings)),
                InputStyle::default(),
            );
            let target = Point {
                x: target_x,
                y: target_y,
            };
            let budget = Duration::from_millis(800);
            let plan = input.click_plan(target, VIEWPORT, budget);
            prop_assert!(!plan.approach.is_empty() && plan.approach.len() <= EVENTS_PER_GESTURE);
            prop_assert_eq!(plan.approach[plan.approach.len() - 1].to, target);
            let all_in_viewport = plan.approach.iter().all(|step| {
                step.to.x.is_finite()
                    && step.to.y.is_finite()
                    && (0.0..VIEWPORT.width).contains(&step.to.x)
                    && (0.0..VIEWPORT.height).contains(&step.to.y)
            });
            prop_assert!(all_in_viewport);
            let total: Duration = plan.approach.iter().map(|s| s.after).sum::<Duration>()
                + plan.hover_settle
                + plan.press_dwell;
            prop_assert!(total <= budget);
        }
    }
}

mod fuzz_bogazici_csv {
    goodfetch_test_support::fuzz_replay!(crate::fuzz_bogazici_csv, "fuzz/bogazici_csv");
}
