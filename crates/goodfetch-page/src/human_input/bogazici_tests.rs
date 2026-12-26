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
use rstest::rstest;
use serde_json::json;

use super::recordings::{
    BOGAZICI_FILE, BOGAZICI_VERSION, RecordingSource, RecordingsError, bogazici_pin_with_digest,
    bogazici_replacement_path,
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
/// `mouse_movements` targeting `v2`, carrying `None` archive digest until a
/// curated subset release digest is fixed, computing the matching Browser cache
/// tree digest when a digest is pinned, and resolving its replacement path
/// inside the cache.
#[test]
fn bogazici_pin_targets_mouse_movements_cache_entry_and_computes_tree_digest() {
    let default_pin = bogazici_pin();
    assert_eq!(default_pin.id.kind, ArtifactKind::MouseMovements);
    assert_eq!(default_pin.id.name, BOGAZICI_NAME);
    assert_eq!(default_pin.id.build, BOGAZICI_VERSION);
    assert_eq!(default_pin.platform, None);
    assert!(default_pin.url.starts_with("https://"));
    assert!(!default_pin.url.contains('?'));
    assert!(default_pin.url.ends_with(BOGAZICI_FILE));
    assert_eq!(default_pin.archive_digest, None);
    assert_eq!(default_pin.digest, Digest::of(&[]));
    assert!(default_pin.application_settings.is_empty());

    let sample_bytes = b"bogazici-curated-gzip-sample";
    let raw_digest = Digest::of(sample_bytes);
    let pinned = bogazici_pin_with_digest(Some(raw_digest));
    assert_eq!(pinned.id, default_pin.id);
    assert_eq!(pinned.url, default_pin.url);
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
