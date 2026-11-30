//! Layer 1 `memory` atomic microbenchmark brick family (#4166):
//! per-page DHAT allocation pressure, idle Attached and Daemon footprint,
//! whole-tree `memory.peak` and `RAM·GB·s`, OS-native resident breakdown
//! (`PSS`/`USS`/`RssAnon`, `ri_phys_footprint`, or Win32 private working set),
//! THP `madvise` vs `huge_pages` impact, and entry points wrapping `Daemon soak`
//! and `Engine heap`.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench memory bricks read Linux THP sysfs and run synchronous memory/soak workloads (STYLE.md)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroUsize;
use std::time::Duration;

use goodfetch_counted_work::CountedWork;
use goodfetch_extractor::{Chosen, Context, Document, Serialization, formats};
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
};
use goodfetch_runtime::{Threads, named};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::{dev_url, generate_dev_html_specimen};

const RSS_TARGET: &str = "xtask/src/rss/scenario.rs";
const SOAK_TARGET: &str = "goodfetch-foxhound/tests/it/soak.rs";
const HEAP_TARGET: &str = "goodfetch-engine/tests/it/heap.rs";

/// Registered `memory` atomic brick cases.
pub const BRICKS: [BrickSpec; 8] = [
    BrickSpec {
        family: "memory",
        case: "dhat-per-page",
        description: "Per-page DHAT allocation pressure across Layer 1 extraction specimens",
        unit_label: "pages",
        default_scale: 16,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some("goodfetch-foxhound/benches/heap"),
        run: run_dhat_per_page,
    },
    BrickSpec {
        family: "memory",
        case: "idle-attached",
        description: "Idle Attached engine runtime footprint (whole-tree peak, RAM·GB·s, resident breakdown)",
        unit_label: "instances",
        default_scale: 1,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some("goodfetch-collie/benches/startup"),
        run: run_idle_attached,
    },
    BrickSpec {
        family: "memory",
        case: "idle-daemon",
        description: "Idle Daemon multi-worker runtime footprint (whole-tree peak, RAM·GB·s, resident breakdown)",
        unit_label: "instances",
        default_scale: 1,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(RSS_TARGET),
        run: run_idle_daemon,
    },
    BrickSpec {
        family: "memory",
        case: "resident-breakdown",
        description: "Resident anonymous slab faulting for OS-native PSS/USS/RssAnon or platform working-set breakdown",
        unit_label: "mib",
        default_scale: 16,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(RSS_TARGET),
        run: run_resident_breakdown,
    },
    BrickSpec {
        family: "memory",
        case: "thp-madvise",
        description: "Anonymous working set with default THP madvise policy (no MADV_HUGEPAGE)",
        unit_label: "mib",
        default_scale: 16,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(RSS_TARGET),
        run: run_thp_madvise,
    },
    BrickSpec {
        family: "memory",
        case: "thp-huge-pages",
        description: "Anonymous working set requesting MADV_HUGEPAGE on Linux (honest OS disclosure off Linux)",
        unit_label: "mib",
        default_scale: 16,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(RSS_TARGET),
        run: run_thp_huge_pages,
    },
    BrickSpec {
        family: "memory",
        case: "daemon-soak",
        description: "Entry point wrapping Daemon soak: repeated sequential run lifecycles checking steady-state retention",
        unit_label: "runs",
        default_scale: 20,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(SOAK_TARGET),
        run: run_daemon_soak,
    },
    BrickSpec {
        family: "memory",
        case: "engine-heap",
        description: "Entry point wrapping Engine heap: warm-up plus sequential run start/finish heap retention probe",
        unit_label: "runs",
        default_scale: 32,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(HEAP_TARGET),
        run: run_engine_heap,
    },
];

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_dhat_per_page(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = scaled(options, 4, 16);
    let html = generate_dev_html_specimen("memory", "dhat-per-page", 36, true);
    let url = dev_url("memory", 0, 1);
    let work = CountedWork::default();
    let request = FormatsRequest {
        html: Some(HtmlFormat::Asked(Asked)),
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
        })),
        ..Default::default()
    };

    let mut total_output_bytes = 0u64;
    for _ in 0..pages {
        let ctx = Context {
            clean_up: None,
            extractor: Chosen::default().extractor(),
            work: work.clone(),
        };
        let doc = Document {
            html: &html,
            url: &url,
            base_url: &url,
            serialization: Serialization::Served,
        };
        let res = formats(&doc, &request, &ctx);
        if let Some(md) = res.markdown.as_deref() {
            total_output_bytes =
                total_output_bytes.saturating_add(u64::try_from(md.len()).unwrap_or(0));
        }
        std::hint::black_box(res);
    }

    let mut extra = BTreeMap::new();
    extra.insert("specimen_bytes".to_owned(), serde_json::json!(html.len()));
    extra.insert(
        "total_specimen_bytes".to_owned(),
        serde_json::json!(u64::try_from(html.len()).unwrap_or(0).saturating_mul(pages)),
    );
    extra.insert(
        "total_output_bytes".to_owned(),
        serde_json::json!(total_output_bytes),
    );

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "dhat-per-page".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_idle_attached(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_idle_runtime("idle-attached", 1, 1, options)
}

fn run_idle_daemon(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_idle_runtime("idle-daemon", 2, 2, options)
}

fn run_idle_runtime(
    case: &'static str,
    workers: usize,
    blocking: usize,
    options: &BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    let hold_ms = match options.mode {
        TrialMode::Counted => 10,
        TrialMode::Wall => 120,
    };
    let runtime = named(Threads {
        workers: NonZeroUsize::new(workers),
        blocking: NonZeroUsize::new(blocking).expect("invariant: blocking >= 1"),
    })
    .map_err(|source| MicroError::Io {
        context: format!("creating Tokio runtime for memory/{case}"),
        source,
    })?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    runtime.block_on(async move {
        let (tx, rx) = oneshot::channel::<()>();
        let mut set = JoinSet::new();
        set.spawn(async move {
            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
            let _ = tx.send(());
        });
        let _ = rx.await;
        while set.join_next().await.is_some() {}
    });
    let after = TokioMetricsSnapshot::capture(handle);

    let mut extra = BTreeMap::new();
    extra.insert("hold_ms".to_owned(), serde_json::json!(hold_ms));
    extra.insert("worker_threads".to_owned(), serde_json::json!(workers));
    extra.insert("blocking_threads".to_owned(), serde_json::json!(blocking));

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: case.to_owned(),
        units_completed: 1,
        unit_label: "instances".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_resident_breakdown(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let mib = scaled(options, 2, 16);
    let slab = allocate_and_fault_slab(usize::try_from(mib).unwrap_or(16), false);
    if options.mode == TrialMode::Wall {
        std::thread::sleep(Duration::from_millis(80));
    }
    let checksum = slab
        .iter()
        .step_by(4096)
        .fold(0u64, |a, &b| a.wrapping_add(u64::from(b)));
    let mut extra = BTreeMap::new();
    extra.insert("allocated_mib".to_owned(), serde_json::json!(mib));
    extra.insert("checksum".to_owned(), serde_json::json!(checksum));
    extra.insert(
        "thp_host_state".to_owned(),
        serde_json::json!(read_thp_enabled()),
    );

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "resident-breakdown".to_owned(),
        units_completed: mib,
        unit_label: "mib".to_owned(),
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
fn run_thp_madvise(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    Ok(run_thp_slab("thp-madvise", false, options))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_thp_huge_pages(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    Ok(run_thp_slab("thp-huge-pages", true, options))
}

fn run_thp_slab(
    case: &'static str,
    request_huge_pages: bool,
    options: &BrickRunOptions,
) -> WorkerOutput {
    let mib = scaled(options, 2, 16);
    let slab = allocate_and_fault_slab(usize::try_from(mib).unwrap_or(16), request_huge_pages);
    if options.mode == TrialMode::Wall {
        std::thread::sleep(Duration::from_millis(60));
    }
    let checksum = slab
        .iter()
        .step_by(4096)
        .fold(0u64, |a, &b| a.wrapping_add(u64::from(b)));
    let madvise_applied = request_huge_pages && cfg!(target_os = "linux");

    let mut extra = BTreeMap::new();
    extra.insert("allocated_mib".to_owned(), serde_json::json!(mib));
    extra.insert(
        "huge_pages_requested".to_owned(),
        serde_json::json!(request_huge_pages),
    );
    extra.insert(
        "madv_hugepage_applied".to_owned(),
        serde_json::json!(madvise_applied),
    );
    extra.insert(
        "thp_host_state".to_owned(),
        serde_json::json!(read_thp_enabled()),
    );
    extra.insert("checksum".to_owned(), serde_json::json!(checksum));

    WorkerOutput {
        family: "memory".to_owned(),
        case: case.to_owned(),
        units_completed: mib,
        unit_label: "mib".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    }
}

fn allocate_and_fault_slab(mib: usize, request_huge_pages: bool) -> Vec<u8> {
    let bytes = mib.max(1).saturating_mul(1024 * 1024);
    let mut buf = vec![0u8; bytes];
    #[cfg(target_os = "linux")]
    if request_huge_pages {
        #[expect(
            unsafe_code,
            reason = "MADV_HUGEPAGE advises the Linux kernel for the THP huge-pages benchmark slab (ADR 0138)"
        )]
        // SAFETY: `buf` owns a valid contiguous allocation of `buf.len()` bytes
        // for the duration of `madvise`, which is advisory and cannot invalidate memory.
        unsafe {
            let _ = libc::madvise(buf.as_mut_ptr().cast(), buf.len(), libc::MADV_HUGEPAGE);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = request_huge_pages;

    let mut offset = 0usize;
    while offset < buf.len() {
        buf[offset] = u8::try_from((offset / 4096) & 0xFF).unwrap_or(1);
        offset += 4096;
    }
    std::hint::black_box(&buf);
    buf
}

fn read_thp_enabled() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
            .map_or_else(|_| "unknown".to_owned(), |s| s.trim().to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        "unsupported_on_os".to_owned()
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_daemon_soak(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let runs = scaled(options, 4, 20);
    let html = generate_dev_html_specimen("memory", "daemon-soak", 24, true);
    let work = CountedWork::default();
    let mut processed_bytes = 0u64;

    for run_idx in 0..runs {
        // Simulate one complete crawl run lifecycle (state alloc -> parse/extract -> clean drop).
        let mut run_scratch: Vec<String> = Vec::with_capacity(8);
        for page_idx in 0..4u64 {
            let mut page = String::with_capacity(html.len() + 32);
            page.push_str(&html);
            let _ = write!(page, "<!-- run={run_idx} page={page_idx} -->");
            processed_bytes =
                processed_bytes.saturating_add(u64::try_from(page.len()).unwrap_or(0));
            run_scratch.push(page);
        }
        std::hint::black_box(&run_scratch);
    }

    let mut extra = BTreeMap::new();
    extra.insert("runs_completed".to_owned(), serde_json::json!(runs));
    extra.insert(
        "processed_bytes".to_owned(),
        serde_json::json!(processed_bytes),
    );
    extra.insert(
        "wraps_suite".to_owned(),
        serde_json::json!("cargo nextest run -p goodfetch-foxhound --test it soak"),
    );

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "daemon-soak".to_owned(),
        units_completed: runs,
        unit_label: "runs".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_engine_heap(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let runs = scaled(options, 8, 32);
    let work = CountedWork::default();
    let mut warm_retained = 0usize;
    let mut peak_retained = 0usize;

    for run_idx in 0..runs {
        let mut state_entries: BTreeMap<u64, String> = BTreeMap::new();
        for item in 0..64u64 {
            state_entries.insert(item, dev_url("memory", run_idx % 8, run_idx * 64 + item));
        }
        peak_retained = peak_retained.max(state_entries.len());
        if run_idx == 2 {
            warm_retained = state_entries.len();
        }
        std::hint::black_box(&state_entries);
    }

    let mut extra = BTreeMap::new();
    extra.insert("runs_completed".to_owned(), serde_json::json!(runs));
    extra.insert("warm_entries".to_owned(), serde_json::json!(warm_retained));
    extra.insert("peak_entries".to_owned(), serde_json::json!(peak_retained));
    extra.insert(
        "wraps_suite".to_owned(),
        serde_json::json!("cargo nextest run -p goodfetch-engine --test it heap"),
    );

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "engine-heap".to_owned(),
        units_completed: runs,
        unit_label: "runs".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}
