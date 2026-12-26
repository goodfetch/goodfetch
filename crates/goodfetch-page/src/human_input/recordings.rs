//! Recorded mouse movements from runtime-downloaded Browser cache datasets
//! (ADRs 0018, 0035, 0043, and 0098), never compiled into any executable:
//! - Boğaziçi University Mouse Dynamics Dataset (Mendeley Data v2,
//!   `DOI: 10.17632/w6cxr8yc7p.2`, `CC-BY-4.0`, 24 users; #4624, #5008),
//!   stored as gzip-compressed PMC8141654 7-column CSV (`trajectories.csv.gz`).
//! - Cursory's recorded mouse movements (`LGPL-3.0-or-later`, Vinyzu's
//!   `cursory`, `trajectories.json.gz`).
//!
//! Goodfetch's own step reshapes one of the recordings closest to a gesture's
//! length and direction so its ends land on the move's, its inner points
//! shift by up to a pixel, and its timing stretches with the square root of
//! the scale. Cursory publishes the method's outline only, so the step is
//! Goodfetch's design.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use flate2::read::MultiGzDecoder;
use goodfetch_engine::browser_cache::{
    BrowserCache, CacheLocation, CacheMode, HeldArtifact, PinnedArtifact, VerifyMode,
    single_file_tree_digest,
};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::Home;
use goodfetch_engine::pinned_download::{Digest, Fetching};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{RunSettings, get_or_default};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind, PinnedBy, READ_ONLY};
use serde::Deserialize;

use super::{Move, Point, below, between, millis};

/// The artifact name of Cursory's recordings in the Browser cache.
pub const CURSORY_NAME: &str = "cursory";

/// The artifact name of the Boğaziçi University Mouse Dynamics Dataset in the
/// Browser cache (`DOI: 10.17632/w6cxr8yc7p.2`, `CC-BY-4.0`, 24 users; #4624,
/// #5008).
pub const BOGAZICI_NAME: &str = "bogazici";

/// The pinned release version of the Boğaziçi University Mouse Dynamics Dataset
/// (Mendeley Data v2, `DOI: 10.17632/w6cxr8yc7p.2`).
pub(super) const BOGAZICI_VERSION: &str = "v2";

/// The file name of the gzip-compressed Boğaziçi trajectory CSV inside its
/// Browser cache entry and for a user-supplied replacement.
pub(super) const BOGAZICI_FILE: &str = "trajectories.csv.gz";

/// The pinned HTTPS URL for the bounded single-file Boğaziçi trajectory bundle
/// (ADRs 0035 and 0043). Upstream Mendeley Data v2 distributes the raw
/// 2,550-hour capture as a 4.64 GiB ten-part split ZIP archive
/// (`.z01`–`.z09` and `.zip`), which exceeds bounded runtime download limits
/// and is not a standalone single-file archive; release builds supply the
/// verified curated bundle's SHA-256 via `GOODFETCH_BOGAZICI_ARCHIVE_DIGEST`.
const BOGAZICI_URL: &str =
    "https://releases.goodfetch.dev/mouse-movements/bogazici/v2/trajectories.csv.gz";

/// The pinned commit of Cursory's recordings.
pub(crate) const CURSORY_COMMIT: &str = "51a40db323fec9c294af099112e2df08d8cf5086";

/// The file name of Cursory's gzip-compressed trajectories inside its
/// cache entry and for a user-supplied replacement.
pub(crate) const CURSORY_FILE: &str = "trajectories.json.gz";

/// The pinned HTTPS URL for Cursory's recordings (ADR 0043).
const CURSORY_URL: &str = "https://raw.githubusercontent.com/Vinyzu/cursory/51a40db323fec9c294af099112e2df08d8cf5086/cursory/trajectories.json.gz";

/// The SHA-256 digest of `trajectories.json.gz` at [`CURSORY_COMMIT`].
const CURSORY_ARCHIVE_DIGEST: &str =
    "sha256:1bf3af168719a580e2c5d6fb439f894f9bfff72fc90147149cc531dee80b6203";

/// The Browser cache tree digest of `files/trajectories.json.gz` at
/// [`CURSORY_COMMIT`].
const CURSORY_TREE_DIGEST: &str =
    "sha256:836e32551610dd57af158a11cae59b5cd9d8f9d34f861d9e3d8d593a74082ae0";

/// How many of the closest recordings a path is drawn among.
const CLOSEST: usize = 5;

/// The fewest pixels between a recording's ends for it to give a shape.
const SHORTEST: f64 = 1.0;

/// Maximum coordinate offset (in pixels) of any point in a recording from its
/// starting point. Generous enough for multi-monitor setups (including
/// negative coordinates) while preventing `(point - origin) * scale` in
/// [`Recording::reshaped`] from overflowing `f64` into `Inf`/`NaN`.
const MAX_RECORDING_SPAN_PX: f64 = 1_000_000.0;

/// How far an inner point of a reshaped recording may shift, in pixels.
const JITTER: f64 = 1.0;

/// Returns `true` when `text` matches `Digest::from_str`'s grammar:
/// `sha256:` followed by 64 lowercase ASCII hexadecimal digits.
pub(super) const fn is_valid_sha256_digest(text: &str) -> bool {
    let bytes = text.as_bytes();
    let prefix = b"sha256:";
    if bytes.len() != prefix.len() + 64 {
        return false;
    }
    let mut index = 0;
    while index < prefix.len() {
        if bytes[index] != prefix[index] {
            return false;
        }
        index += 1;
    }
    while index < bytes.len() {
        if !matches!(bytes[index], b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
        index += 1;
    }
    true
}

/// Returns `true` when an optional compile-time digest environment variable is
/// unset/empty (unpinned) or a valid `sha256:<64 lowercase hex digits>` digest.
pub(super) const fn is_valid_optional_digest_env(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(text) => text.is_empty() || is_valid_sha256_digest(text),
    }
}

const _: () = {
    assert!(
        is_valid_optional_digest_env(option_env!("GOODFETCH_BOGAZICI_ARCHIVE_DIGEST")),
        "GOODFETCH_BOGAZICI_ARCHIVE_DIGEST must be empty or `sha256:<64 lowercase hex digits>`",
    );
    assert!(
        is_valid_sha256_digest(CURSORY_ARCHIVE_DIGEST),
        "CURSORY_ARCHIVE_DIGEST must be `sha256:<64 lowercase hex digits>`",
    );
    assert!(
        is_valid_sha256_digest(CURSORY_TREE_DIGEST),
        "CURSORY_TREE_DIGEST must be `sha256:<64 lowercase hex digits>`",
    );
};

/// The most compressed bytes read from a recordings file in the Browser cache.
pub(super) const MAX_RECORDINGS_BYTES: u64 = 32 * 1024 * 1024;

/// The most decompressed bytes accepted from a recordings file, bounding
/// gzip decompression bombs even for a user-supplied replacement file.
const MAX_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;

/// The pinned Browser cache artifact for Cursory's recorded movements
/// (ADRs 0035, 0043 and 0098).
pub fn cursory_pin() -> PinnedArtifact {
    let parse = |text: &str| -> Digest {
        text.parse()
            .expect("invariant: Cursory's pinned digest is a valid sha256 digest")
    };
    PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::MouseMovements,
            name: CURSORY_NAME.to_owned(),
            build: CURSORY_COMMIT.to_owned(),
        },
        platform: None,
        url: CURSORY_URL.to_owned(),
        archive_digest: Some(parse(CURSORY_ARCHIVE_DIGEST)),
        digest: parse(CURSORY_TREE_DIGEST),
        application_settings: BTreeMap::new(),
    }
}

/// The pinned Browser cache artifact for the Boğaziçi University Mouse
/// Dynamics Dataset (Mendeley Data v2, `DOI: 10.17632/w6cxr8yc7p.2`,
/// `CC-BY-4.0`, 24 users; ADRs 0018, 0035, 0043, and 0098; #4624, #5008).
///
/// Outside a release build that sets `GOODFETCH_BOGAZICI_ARCHIVE_DIGEST`,
/// `archive_digest` is `None` so an unpinned artifact is never downloaded
/// without verification, while a prepared Browser cache entry or a
/// user-supplied replacement at [`bogazici_replacement_path`] is still loaded
/// and verified at runtime.
pub fn bogazici_pin() -> PinnedArtifact {
    let parsed = option_env!("GOODFETCH_BOGAZICI_ARCHIVE_DIGEST")
        .filter(|text| !text.is_empty())
        .map(|text| {
            text.parse::<Digest>().expect(
                "invariant: compile-time const assertion validated GOODFETCH_BOGAZICI_ARCHIVE_DIGEST",
            )
        });
    bogazici_pin_with_digest(parsed)
}

/// Builds the Boğaziçi [`PinnedArtifact`] descriptor for a given optional
/// compressed-archive SHA-256 digest, deriving the matching Browser cache tree
/// digest via [`single_file_tree_digest`] when pinned.
pub(super) fn bogazici_pin_with_digest(archive_digest: Option<Digest>) -> PinnedArtifact {
    let digest = archive_digest.map_or_else(
        || Digest::of(&[]),
        |file_digest| single_file_tree_digest(BOGAZICI_FILE, file_digest),
    );
    PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::MouseMovements,
            name: BOGAZICI_NAME.to_owned(),
            build: BOGAZICI_VERSION.to_owned(),
        },
        platform: None,
        url: BOGAZICI_URL.to_owned(),
        archive_digest,
        digest,
        application_settings: BTreeMap::new(),
    }
}

/// Where a user places a replaceable LGPL recordings file in the Browser
/// cache: `<cache_root>/mouse_movements/cursory/trajectories.json.gz`.
pub(crate) fn replacement_path(cache_root: &Path) -> PathBuf {
    cache_root
        .join(ArtifactKind::MouseMovements.as_str())
        .join(CURSORY_NAME)
        .join(CURSORY_FILE)
}

/// Where a user places a replaceable Boğaziçi (`CC-BY-4.0`) recordings file in
/// the Browser cache: `<cache_root>/mouse_movements/bogazici/trajectories.csv.gz`.
pub(super) fn bogazici_replacement_path(cache_root: &Path) -> PathBuf {
    cache_root
        .join(ArtifactKind::MouseMovements.as_str())
        .join(BOGAZICI_NAME)
        .join(BOGAZICI_FILE)
}

/// Which mouse-movement dataset(s) supplied a [`Recordings`] pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordingSource {
    /// Cursory's `LGPL-3.0-or-later` recordings alone.
    Cursory,
    /// Boğaziçi University's `CC-BY-4.0` recordings alone.
    Bogazici,
    /// Boğaziçi and Cursory recordings merged into one selection pool.
    Combined,
}

impl RecordingSource {
    /// The source name recorded in Provenance.
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Cursory => "cursory",
            Self::Bogazici => "bogazici",
            Self::Combined => "bogazici+cursory",
        }
    }
}

/// Mouse-movement recordings loaded from the Browser cache, together with the
/// cache holds that keep clean-up from removing cached entries while a Session
/// runs (empty when loaded solely from user-supplied replacement files).
pub(crate) struct Loaded {
    pub(crate) recordings: Recordings,
    pub(crate) held: Vec<HeldArtifact>,
}

/// Loads mouse-movement recordings from the Browser cache at `home` for `run`:
/// checking Boğaziçi (`CC-BY-4.0`) first via [`bogazici_replacement_path`] and
/// the Browser cache (`prepare` when digest-pinned, `find_prepared` otherwise),
/// then checking Cursory offline-only when Boğaziçi loaded (so Boğaziçi runs
/// in place of LGPL Cursory without triggering a download, or merges with a
/// locally cached/replaced Cursory pool into `bogazici+cursory`), or checking
/// Cursory normally when Boğaziçi is absent. Returns `None` when neither
/// dataset is available or readable, so the caller falls back to ghost-cursor
/// with `human_input_fallback`.
pub(crate) async fn load(home: &Home, run: &RunIdentity, pinned_by: &PinnedBy) -> Option<Loaded> {
    let fetching = match run.settings() {
        Some(settings) => Fetching::of(settings.resolved(), run.clock(), run.owner(), None).await,
        None => Fetching::new(run.clock()),
    };
    load_with_pins(
        home,
        run,
        pinned_by,
        &bogazici_pin(),
        &cursory_pin(),
        fetching,
    )
    .await
}

/// Loads mouse-movement recordings using explicit dataset pins and `fetching`
/// policy (used by [`load`] and by loopback-TLS / offline tests).
pub(super) async fn load_with_pins(
    home: &Home,
    run: &RunIdentity,
    pinned_by: &PinnedBy,
    bogazici: &PinnedArtifact,
    cursory: &PinnedArtifact,
    fetching: Fetching,
) -> Option<Loaded> {
    let location = CacheLocation::new(home.root(), home.browsers_path().map(Path::to_path_buf));
    let blocking = run.owner().blocking_threads();
    let settings = run.settings().map(RunSettings::resolved);
    let read_only = get_or_default(settings, &READ_ONLY);
    let verify: &str = get_or_default(settings, &goodfetch_protocol::browser_cache::VERIFY);
    let cache = BrowserCache::new(&location, blocking.clone())
        .in_mode(CacheMode::of(read_only))
        .with_verify(VerifyMode::of(verify));
    let fetching = if run.is_strict_replay() {
        fetching.force_offline()
    } else {
        fetching
    };
    let now = run.clock().timestamp();

    let loaded_bogazici = load_one(
        &blocking,
        &cache,
        DatasetSpec {
            replacement: bogazici_replacement_path(location.root()),
            file_name: BOGAZICI_FILE,
            format: RecordingFormat::Bogazici,
            pin: bogazici,
        },
        pinned_by,
        &fetching,
        now,
    )
    .await;

    // When Boğaziçi is available, only check Cursory offline so Boğaziçi runs
    // in place of LGPL Cursory without initiating a Cursory download, while
    // still merging an already-cached or user-replaced Cursory pool.
    let cursory_fetching = if loaded_bogazici.is_some() {
        fetching.clone().force_offline()
    } else {
        fetching
    };
    let loaded_cursory = load_one(
        &blocking,
        &cache,
        DatasetSpec {
            replacement: replacement_path(location.root()),
            file_name: CURSORY_FILE,
            format: RecordingFormat::Cursory,
            pin: cursory,
        },
        pinned_by,
        &cursory_fetching,
        now,
    )
    .await;

    match (loaded_bogazici, loaded_cursory) {
        (Some((b_rec, b_held)), Some((c_rec, c_held))) => Some(Loaded {
            recordings: b_rec.merge(c_rec),
            held: b_held.into_iter().chain(c_held).collect(),
        }),
        (Some((recordings, held)), None) | (None, Some((recordings, held))) => Some(Loaded {
            recordings,
            held: held.into_iter().collect(),
        }),
        (None, None) => None,
    }
}

#[derive(Clone, Copy)]
enum RecordingFormat {
    Cursory,
    Bogazici,
}

struct DatasetSpec<'a> {
    replacement: PathBuf,
    file_name: &'static str,
    format: RecordingFormat,
    pin: &'a PinnedArtifact,
}

async fn load_one(
    blocking: &goodfetch_engine::tasks::BlockingThreads,
    cache: &BrowserCache,
    spec: DatasetSpec<'_>,
    pinned_by: &PinnedBy,
    fetching: &Fetching,
    now: jiff::Timestamp,
) -> Option<(Recordings, Option<HeldArtifact>)> {
    if let Some(recordings) = read_file(blocking, spec.replacement, spec.format).await {
        return Some((recordings, None));
    }
    let unpinned = spec.pin.archive_digest.is_none() && spec.pin.digest == Digest::of(&[]);
    let held = if unpinned {
        match cache.find_prepared(&spec.pin.id, now).await {
            Ok(Some(held)) => held,
            Ok(None) => {
                tracing::debug!(
                    artifact = %spec.pin.id.name,
                    "unpinned mouse-movement recordings are not prepared in the Browser cache"
                );
                return None;
            }
            Err(error) => {
                tracing::debug!(
                    artifact = %spec.pin.id.name,
                    %error,
                    "prepared mouse-movement recordings could not be verified in the Browser cache"
                );
                return None;
            }
        }
    } else {
        match cache
            .prepare(spec.pin, pinned_by, fetching, now, &mut |_| {})
            .await
        {
            Ok(prepared) => prepared.artifact,
            Err(error) => {
                tracing::debug!(
                    artifact = %spec.pin.id.name,
                    %error,
                    "mouse-movement recordings are not available in the Browser cache"
                );
                return None;
            }
        }
    };
    let file = held.files().join(spec.file_name);
    let recordings = read_file(blocking, file, spec.format).await?;
    Some((recordings, Some(held)))
}

/// Reads and parses a recordings file on `blocking`, returning `None` if
/// absent, oversized or unreadable.
#[expect(
    clippy::disallowed_methods,
    reason = "reads human-input recordings file inside BlockingThreads::run"
)]
async fn read_file(
    blocking: &goodfetch_engine::tasks::BlockingThreads,
    path: PathBuf,
    format: RecordingFormat,
) -> Option<Recordings> {
    blocking
        .run(move || {
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            if meta.len() > MAX_RECORDINGS_BYTES {
                tracing::warn!(
                    path = %path.display(),
                    bytes = meta.len(),
                    limit = MAX_RECORDINGS_BYTES,
                    "mouse-movement recordings file exceeds compressed size limit; ignoring it"
                );
                return None;
            }
            let file = std::fs::File::open(&path).ok()?;
            let mut bytes = Vec::new();
            file.take(MAX_RECORDINGS_BYTES + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() as u64 > MAX_RECORDINGS_BYTES {
                tracing::warn!(
                    path = %path.display(),
                    limit = MAX_RECORDINGS_BYTES,
                    "mouse-movement recordings file grew past compressed size limit; ignoring it"
                );
                return None;
            }
            let parsed = match format {
                RecordingFormat::Cursory => Recordings::parse(&bytes),
                RecordingFormat::Bogazici => Recordings::parse_bogazici(&bytes),
            };
            match parsed {
                Ok(recordings) => Some(recordings),
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "mouse-movement recordings file could not be parsed; ignoring it"
                    );
                    None
                }
            }
        })
        .await
}

/// Recorded mouse movements, each with its ends apart.
#[derive(Debug)]
pub(crate) struct Recordings {
    recordings: Vec<Recording>,
    source: RecordingSource,
}

/// One recorded movement: its points, and when each was sampled, in
/// milliseconds since the first.
#[derive(Debug)]
struct Recording {
    points: Vec<Point>,
    timing: Vec<f64>,
    length: f64,
    angle: f64,
}

/// Why the recordings could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RecordingsError {
    #[error("the recordings are not a readable gzip archive: {0}")]
    Unreadable(#[from] std::io::Error),
    #[error("the recordings exceed the {MAX_DECOMPRESSED_BYTES}-byte decompressed limit")]
    TooLarge,
    #[error("the recordings are malformed: {0}")]
    Format(String),
    #[error("the recordings hold no movement")]
    Empty,
}

/// A recording as Cursory's file holds it; `start`, `end`, `dx`, `dy` and
/// `length` are left out, since the points give them.
#[derive(Deserialize)]
struct Recorded {
    points: Vec<(f64, f64)>,
    timing: Vec<f64>,
}

/// Decompresses a (single- or multi-member) gzip-compressed recordings archive
/// up to [`MAX_DECOMPRESSED_BYTES`], refusing gzip bombs before exhausting
/// memory.
fn decompress(compressed: &[u8]) -> Result<Vec<u8>, RecordingsError> {
    let mut text = Vec::new();
    MultiGzDecoder::new(compressed)
        .take(MAX_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut text)?;
    if text.len() as u64 > MAX_DECOMPRESSED_BYTES {
        return Err(RecordingsError::TooLarge);
    }
    Ok(text)
}

/// Fuzz target entry point for the Boğaziçi mouse trajectory CSV and gzip
/// decoder (ADR 0067; #5008).
pub fn fuzz_bogazici_csv(data: &[u8]) {
    let _ = Recordings::parse_bogazici_csv(data);
    let _ = Recordings::parse_bogazici(data);
}

impl Recordings {
    /// The recordings of Cursory's file, `compressed`: those with as many
    /// samples as points, two at least, and ends apart.
    pub(crate) fn parse(compressed: &[u8]) -> Result<Self, RecordingsError> {
        let text = decompress(compressed)?;
        let recorded: Vec<Recorded> = serde_json::from_slice(&text)
            .map_err(|error| RecordingsError::Format(error.to_string()))?;
        let recordings: Vec<Recording> = recorded.into_iter().filter_map(Recording::of).collect();
        if recordings.is_empty() {
            return Err(RecordingsError::Empty);
        }
        Ok(Self {
            recordings,
            source: RecordingSource::Cursory,
        })
    }

    /// Parses raw UTF-8 Boğaziçi University Mouse Dynamics Dataset CSV
    /// trajectories (PMC8141654 Table 1, 7 columns, headered or headerless)
    /// into segmented [`Recordings`].
    pub(super) fn parse_bogazici_csv(raw: &[u8]) -> Result<Self, RecordingsError> {
        let segments = super::bogazici::parse_bogazici_csv(raw)?;
        let recordings: Vec<Recording> = segments
            .into_iter()
            .filter_map(|segment| Recording::from_samples(segment.points, &segment.timing_ms))
            .collect();
        if recordings.is_empty() {
            return Err(RecordingsError::Empty);
        }
        Ok(Self {
            recordings,
            source: RecordingSource::Bogazici,
        })
    }

    /// Parses gzip-compressed Boğaziçi University Mouse Dynamics Dataset CSV
    /// trajectories (PMC8141654 Table 1, 7 columns: `Action Type, Timestamp,
    /// X, Y, Button, State, Window Name`, headered or headerless) into
    /// segmented [`Recordings`].
    pub(super) fn parse_bogazici(compressed: &[u8]) -> Result<Self, RecordingsError> {
        let raw = decompress(compressed)?;
        Self::parse_bogazici_csv(&raw)
    }

    /// Merges two [`Recordings`] pools into one selection pool.
    pub(super) fn merge(mut self, other: Self) -> Self {
        let source = if self.source == other.source {
            self.source
        } else {
            RecordingSource::Combined
        };
        self.recordings.extend(other.recordings);
        Self {
            recordings: self.recordings,
            source,
        }
    }

    /// Which dataset(s) supplied this pool.
    pub(super) const fn source(&self) -> RecordingSource {
        self.source
    }

    /// Number of usable trajectories in this pool.
    pub(super) fn len(&self) -> usize {
        self.recordings.len()
    }

    /// The moves from `from` to `to` of one of the closest recordings,
    /// reshaped, the last one on `to`.
    pub(super) fn path(&self, entropy: &mut Entropy, from: Point, to: Point) -> Vec<Move> {
        let length = from.distance(to);
        let angle = (to.y - from.y).atan2(to.x - from.x);
        let mut costs: Vec<(f64, usize)> = Vec::with_capacity(self.len());
        costs.extend(
            self.recordings
                .iter()
                .enumerate()
                .map(|(index, recording)| (recording.cost(length, angle), index)),
        );
        let closest = CLOSEST.min(costs.len());
        let cmp =
            |a: &(f64, usize), b: &(f64, usize)| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1));
        costs.select_nth_unstable_by(closest - 1, cmp);
        costs[..closest].sort_by(cmp);
        let recording = &self.recordings[costs[below(entropy, closest)].1];
        recording.reshaped(entropy, from, (length, angle))
    }
}

impl Recording {
    fn of(recorded: Recorded) -> Option<Self> {
        let points: Vec<Point> = recorded
            .points
            .into_iter()
            .map(|(x, y)| Point { x, y })
            .collect();
        Self::from_samples(points, &recorded.timing)
    }

    fn from_samples(points: Vec<Point>, raw_timing: &[f64]) -> Option<Self> {
        if points.len() < 2 || points.len() != raw_timing.len() {
            return None;
        }
        if !points
            .iter()
            .all(|point| point.x.is_finite() && point.y.is_finite())
        {
            return None;
        }
        let (first, last) = (points[0], points[points.len() - 1]);
        let length = first.distance(last);
        let bounded_offsets = points.iter().all(|point| {
            let dx = point.x - first.x;
            let dy = point.y - first.y;
            dx.is_finite()
                && dy.is_finite()
                && dx.abs() <= MAX_RECORDING_SPAN_PX
                && dy.abs() <= MAX_RECORDING_SPAN_PX
        });
        let start = raw_timing[0];
        let timing: Vec<f64> = raw_timing.iter().map(|at| at - start).collect();
        let ordered = timing.windows(2).all(|pair| pair[1] >= pair[0]);
        (length.is_finite()
            && length >= SHORTEST
            && bounded_offsets
            && ordered
            && timing.iter().all(|at| at.is_finite()))
        .then(|| Self {
            points,
            timing,
            length,
            angle: (last.y - first.y).atan2(last.x - first.x),
        })
    }

    /// How far this recording is from a move of `length` toward `angle`:
    /// the log of their ratio of lengths plus their angle apart.
    fn cost(&self, length: f64, angle: f64) -> f64 {
        let turn = (angle - self.angle).rem_euclid(std::f64::consts::TAU);
        let apart = turn.min(std::f64::consts::TAU - turn);
        (length / self.length).ln().abs() + apart
    }

    /// The recording turned and scaled so its first point is `from` and its
    /// last is `length` away toward `angle`, its inner points jittered.
    fn reshaped(
        &self,
        entropy: &mut Entropy,
        from: Point,
        (length, angle): (f64, f64),
    ) -> Vec<Move> {
        let scale = length / self.length;
        let (sin, cos) = (angle - self.angle).sin_cos();
        let origin = self.points[0];
        let last = self.points.len() - 1;
        let stretch = scale.sqrt();
        self.points
            .iter()
            .zip(&self.timing)
            .enumerate()
            .skip(1)
            .map(|(index, (point, at))| {
                let (dx, dy) = ((point.x - origin.x) * scale, (point.y - origin.y) * scale);
                let (jx, jy) = if index == last {
                    (0.0, 0.0)
                } else {
                    (
                        between(entropy, (-JITTER, JITTER)),
                        between(entropy, (-JITTER, JITTER)),
                    )
                };
                let before = self.timing[index - 1];
                let (x, y) = (
                    from.x + dx * cos - dy * sin + jx,
                    from.y + dx * sin + dy * cos + jy,
                );
                let to = if x.is_finite() && y.is_finite() {
                    Point { x, y }
                } else {
                    let progress = f64::from(u32::try_from(index).unwrap_or(u32::MAX))
                        / f64::from(u32::try_from(last).unwrap_or(u32::MAX).max(1));
                    Point {
                        x: from.x + angle.cos() * length * progress,
                        y: from.y + angle.sin() * length * progress,
                    }
                };
                Move {
                    to,
                    after: millis((at - before) * stretch),
                }
            })
            .collect()
    }
}
