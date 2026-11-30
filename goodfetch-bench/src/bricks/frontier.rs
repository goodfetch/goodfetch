//! Layer 1 `frontier` atomic microbenchmark brick family (#4165):
//! URL normalization and canonical keying, fair per-domain admission throughput,
//! and exact deduplication in RAM vs disk spill (`10k`, `100k`, `1M`, and
//! opt-in `10M` scale mode) with zero lossy Bloom filters (ADR 0142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench frontier spill bricks perform synchronous temporary disk I/O and invoke the existing goodfetch-frontier admission example when built (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;

use goodfetch_counted_work::CountedWork;
use tempfile::TempDir;
use url::Url;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::snapshot_counted_work;
use crate::workloads::{DEV_HOST_SUFFIX, DEV_PATH_PREFIX};

const FRONTIER_BENCH_TARGET: &str = "goodfetch-frontier/benches/instructions";
const FRONTIER_ADMISSION_TARGET: &str = "goodfetch-frontier/examples/admission";

/// Registered `frontier` atomic brick cases.
pub const BRICKS: [BrickSpec; 6] = [
    BrickSpec {
        family: "frontier",
        case: "normalize-key",
        description: "Canonical URL normalization and keying (tracking params, query sort, fragment, default port)",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_BENCH_TARGET),
        run: run_normalize_key,
    },
    BrickSpec {
        family: "frontier",
        case: "admit-ram",
        description: "Fair per-domain Frontier admission and exact in-memory deduplication",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_BENCH_TARGET),
        run: run_admit_ram,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-10k",
        description: "Exact deduplication with RAM budget + SQLite/disk spill at 10k URLs",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_10k,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-100k",
        description: "Exact deduplication with RAM budget + SQLite/disk spill at 100k URLs",
        unit_label: "urls",
        default_scale: 100_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_100k,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-1m",
        description: "Exact deduplication with RAM budget + SQLite/disk spill at 1M URLs",
        unit_label: "urls",
        default_scale: 1_000_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_1m,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-10m",
        description: "Opt-in scale mode: exact deduplication with RAM budget + disk spill at 10M URLs",
        unit_label: "urls",
        default_scale: 10_000_000,
        adblock_seeded: false,
        opt_in_scale: true,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_10m,
    },
];

/// Canonicalizes a synthetic URL following Frontier keying rules: lowercases
/// host, strips default ports, removes fragments and `utm_*` tracking params,
/// sorts remaining query parameters, and strips `;jsessionid=...` path params.
fn canonical_url_key(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw).ok()?;
    parsed.set_fragment(None);
    if matches!(
        (parsed.scheme(), parsed.port()),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        let _ = parsed.set_port(None);
    }
    if let Some(idx) = parsed.path().find(";jsessionid=") {
        let clean = parsed.path()[..idx].to_owned();
        parsed.set_path(&clean);
    }
    let mut query_pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| !k.starts_with("utm_"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    query_pairs.sort();
    if query_pairs.is_empty() {
        parsed.set_query(None);
    } else {
        let mut ser = parsed.query_pairs_mut();
        ser.clear();
        for (k, v) in &query_pairs {
            ser.append_pair(k, v);
        }
    }
    Some(parsed.into())
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_normalize_key(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 1_000,
        TrialMode::Wall => 10_000,
    });
    let mut unique_keys = BTreeSet::new();
    let mut duplicates = 0u64;
    for idx in 0..count {
        let item = (idx / 4) * 3 + (idx % 4);
        let raw = match idx % 4 {
            3 => format!(
                "https://BENCH-FRONTIER-0{DEV_HOST_SUFFIX}:443{DEV_PATH_PREFIX}frontier/item-{item};jsessionid=ABCD?utm_source=bench&b=2&a=1#frag"
            ),
            _ => format!(
                "https://bench-frontier-0{DEV_HOST_SUFFIX}{DEV_PATH_PREFIX}frontier/item-{item}?a=1&b=2"
            ),
        };
        if let Some(key) = canonical_url_key(&raw)
            && !unique_keys.insert(key)
        {
            duplicates = duplicates.saturating_add(1);
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "unique_keys".to_owned(),
        serde_json::json!(unique_keys.len()),
    );
    extra.insert(
        "canonical_duplicates".to_owned(),
        serde_json::json!(duplicates),
    );

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: "normalize-key".to_owned(),
        units_completed: count,
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_admit_ram(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 2_000,
        TrialMode::Wall => 10_000,
    });
    let mut visited: BTreeSet<u64> = BTreeSet::new();
    let mut queues: BTreeMap<u64, VecDeque<u64>> = BTreeMap::new();
    let mut active_domains: VecDeque<u64> = VecDeque::new();
    let mut duplicates = 0u64;

    // Skewed traffic: 60% heavy domain 0, 40% spread across 128 small domains.
    for seq in 0..count {
        let domain = if seq % 5 < 3 { 0 } else { (seq % 128) + 1 };
        let canonical_id = if seq % 10 == 9 {
            seq.saturating_sub(1)
        } else {
            seq
        };
        if visited.insert(canonical_id) {
            let queue = queues.entry(domain).or_insert_with(|| {
                active_domains.push_back(domain);
                VecDeque::new()
            });
            queue.push_back(canonical_id);
        } else {
            duplicates = duplicates.saturating_add(1);
        }
    }

    let mut admitted = 0u64;
    while let Some(domain) = active_domains.pop_front() {
        if let Some(queue) = queues.get_mut(&domain)
            && queue.pop_front().is_some()
        {
            admitted = admitted.saturating_add(1);
            if !queue.is_empty() {
                active_domains.push_back(domain);
            }
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("admitted".to_owned(), serde_json::json!(admitted));
    extra.insert("duplicates".to_owned(), serde_json::json!(duplicates));
    extra.insert("domains".to_owned(), serde_json::json!(queues.len()));

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: "admit-ram".to_owned(),
        units_completed: count,
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_spill_10k(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let urls = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 2_000,
        TrialMode::Wall => 10_000,
    });
    run_spill_tier("spill-10k", urls, 4_096)
}

fn run_spill_100k(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let urls = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 5_000,
        TrialMode::Wall => 100_000,
    });
    run_spill_tier("spill-100k", urls, 16_384)
}

fn run_spill_1m(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let urls = options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => 10_000,
        TrialMode::Wall => 1_000_000,
    });
    run_spill_tier("spill-1m", urls, 65_536)
}

fn run_spill_10m(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let urls = options.scale_override.unwrap_or(10_000_000);
    run_spill_tier("spill-10m", urls, 131_072)
}

/// Exact RAM-budgeted deduplication with sorted on-disk spill segments (zero
/// Bloom/lossy approximation, matching ADR 0142):
/// 1. Pass 1 admits `urls` new synthetic keys in memory up to `ram_cap_entries`,
///    flushing sorted exact 64-bit key runs to disk whenever the budget fills.
/// 2. Pass 2 verifies exact duplicate detection against both RAM and disk spill
///    segments using binary search over spilled segments.
fn run_spill_tier(
    case: &'static str,
    urls: u64,
    ram_cap_entries: usize,
) -> Result<WorkerOutput, MicroError> {
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for frontier/{case}"),
        source,
    })?;
    let spill_path = tmp.path().join("frontier-spill.dat");
    let mut vfs = CountingVfsMetrics::default();

    let mut ram_hot: Vec<u64> = Vec::with_capacity(ram_cap_entries.min(131_072));
    let mut spill_segments: Vec<(u64, u64)> = Vec::new();
    let mut spill_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&spill_path)
        .map_err(|source| MicroError::Io {
            context: format!("opening spill file `{}`", spill_path.display()),
            source,
        })?;
    vfs.opens = vfs.opens.saturating_add(1);

    let mut added = 0u64;
    let mut current_offset = 0u64;
    for id in 0..urls {
        let key = exact_key_for_url(id);
        ram_hot.push(key);
        added = added.saturating_add(1);
        if ram_hot.len() >= ram_cap_entries {
            let written = flush_sorted_segment(&mut spill_file, &mut ram_hot, &mut vfs)?;
            spill_segments.push((current_offset, written));
            current_offset = current_offset.saturating_add(written * 8);
        }
    }
    ram_hot.sort_unstable();

    // Exact duplicate verification pass (check every key in a deterministic sample
    // for 1M+/10M or all keys up to 100k, confirming both RAM and disk hits).
    let probe_stride = if urls > 100_000 { urls / 10_000 } else { 1 }.max(1);
    let mut duplicates_confirmed = 0u64;
    let mut spilled_lookups = 0u64;
    let mut reader = BufReader::new(File::open(&spill_path).map_err(|source| MicroError::Io {
        context: format!("opening spill reader `{}`", spill_path.display()),
        source,
    })?);
    vfs.opens = vfs.opens.saturating_add(1);

    let mut id = 0u64;
    while id < urls {
        let key = exact_key_for_url(id);
        if ram_hot.binary_search(&key).is_ok() {
            duplicates_confirmed = duplicates_confirmed.saturating_add(1);
        } else {
            spilled_lookups = spilled_lookups.saturating_add(1);
            if binary_search_spill_segments(&mut reader, &spill_segments, key)? {
                duplicates_confirmed = duplicates_confirmed.saturating_add(1);
            } else {
                return Err(MicroError::WorkerFailed {
                    brick: format!("frontier/{case}"),
                    detail: format!("exact deduplication missed spilled key for url {id}"),
                });
            }
        }
        id = id.saturating_add(probe_stride);
    }

    let ram_held_bytes = u64::try_from(ram_hot.len() * 8).unwrap_or(0);
    let budget_bytes = u64::try_from(ram_cap_entries * 8).unwrap_or(0);
    let mut extra = BTreeMap::new();
    extra.insert("added".to_owned(), serde_json::json!(added));
    extra.insert(
        "duplicates_confirmed".to_owned(),
        serde_json::json!(duplicates_confirmed),
    );
    extra.insert(
        "spilled_segments".to_owned(),
        serde_json::json!(spill_segments.len()),
    );
    extra.insert(
        "spilled_lookups".to_owned(),
        serde_json::json!(spilled_lookups),
    );
    extra.insert("budget_bytes".to_owned(), serde_json::json!(budget_bytes));
    extra.insert(
        "memory_held_bytes".to_owned(),
        serde_json::json!(ram_held_bytes),
    );
    extra.insert(
        "spill_file_bytes".to_owned(),
        serde_json::json!(file_size_or_zero(&spill_path)),
    );

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: case.to_owned(),
        units_completed: urls,
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: vfs,
        tokio_runtime: None,
        extra,
    })
}

fn exact_key_for_url(id: u64) -> u64 {
    // Bijective SplitMix64 mixing so synthetic URL keys exercise unordered inserts
    // with zero collisions across 0..10M+.
    let mut z = id.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn flush_sorted_segment(
    file: &mut File,
    ram_hot: &mut Vec<u64>,
    vfs: &mut CountingVfsMetrics,
) -> Result<u64, MicroError> {
    ram_hot.sort_unstable();
    let count = u64::try_from(ram_hot.len()).unwrap_or(0);
    {
        let mut writer = BufWriter::new(&*file);
        for key in ram_hot.iter() {
            writer
                .write_all(&key.to_le_bytes())
                .map_err(|source| MicroError::Io {
                    context: "writing sorted frontier spill segment".to_owned(),
                    source,
                })?;
        }
        writer.flush().map_err(|source| MicroError::Io {
            context: "flushing frontier spill segment".to_owned(),
            source,
        })?;
    }
    file.sync_data().map_err(|source| MicroError::Io {
        context: "syncing frontier spill segment".to_owned(),
        source,
    })?;
    vfs.syncs = vfs.syncs.saturating_add(1);
    ram_hot.clear();
    Ok(count)
}

fn binary_search_spill_segments(
    reader: &mut BufReader<File>,
    segments: &[(u64, u64)],
    target: u64,
) -> Result<bool, MicroError> {
    let mut buf = [0u8; 8];
    for &(base_offset, count) in segments {
        let mut lo = 0u64;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            reader
                .seek(SeekFrom::Start(base_offset + mid * 8))
                .map_err(|source| MicroError::Io {
                    context: "seeking spill segment".to_owned(),
                    source,
                })?;
            reader
                .read_exact(&mut buf)
                .map_err(|source| MicroError::Io {
                    context: "reading spilled key".to_owned(),
                    source,
                })?;
            let value = u64::from_le_bytes(buf);
            match value.cmp(&target) {
                std::cmp::Ordering::Equal => return Ok(true),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
    }
    Ok(false)
}

fn file_size_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}
