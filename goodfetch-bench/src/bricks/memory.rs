//! Layer 1 `memory` atomic microbenchmark brick family (#4166):
//! per-page DHAT allocation pressure, real Collie/engine idle Attached and
//! idle Daemon footprint, whole-tree `memory.peak` and `RAM·GB·s`, OS-native
//! resident breakdown (`PSS`/`USS`/`RssAnon`, `ri_phys_footprint`, or Win32
//! private working set), page-aligned THP `madvise` vs `MADV_HUGEPAGE` with
//! checked kernel return status, and real `goodfetch-engine` sequential Run
//! lifecycle probes (`daemon-soak` and `engine-heap` with `heap::live()`).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench memory bricks read Linux THP sysfs and run synchronous engine memory/soak workloads (STYLE.md)"
)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::BTreeMap;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::events::EventsOptions;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_extractor::{Chosen, Context, Document, Serialization, formats};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::page::{
    Asked, FormatsRequest, HtmlFormat, MarkdownContent, MarkdownFormat, MarkdownOptions,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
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
        description: "Real goodfetch-engine Attached engine idle after hello (whole-tree peak, RAM·GB·s, live heap)",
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
        description: "Real goodfetch-engine Daemon idle after hello + daemon.status and clean daemon.stop",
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
        description: "Page-aligned anonymous slab faulting for OS-native PSS/USS/RssAnon or platform working-set breakdown",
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
        description: "Page-aligned anonymous working set with default THP madvise policy (no MADV_HUGEPAGE)",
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
        description: "Page-aligned anonymous working set requesting MADV_HUGEPAGE on Linux with verified kernel return status",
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
        description: "Real goodfetch-engine Daemon sequential Run lifecycles measuring steady-state heap retention",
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
        description: "Real goodfetch-engine warm-up + sequential run.start/run.finish live heap slope (bytes/run)",
        unit_label: "runs",
        default_scale: 32,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(HEAP_TARGET),
        run: run_engine_heap,
    },
];

struct NoHandoverSuccession;

impl Succession for NoHandoverSuccession {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

fn build_bench_engine(brick: &str, retained_events: usize) -> Result<Engine, MicroError> {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default().with(goodfetch_engine::contribution());
    Engine::new(identity, &composition)
        .map(|engine| {
            engine.with_events(EventsOptions {
                queue: 64,
                retained: retained_events,
            })
        })
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("Engine::new failed: {err}"),
        })
}

fn bench_dependencies(home: &std::path::Path) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        clock: Clock::paused(UNIX_EPOCH),
        entropy: Entropy::seeded(42),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
    }
}

async fn send_rpc_call(
    writer: &mut transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    id: u64,
    method: &str,
    params: Value,
    brick: &str,
) -> Result<Value, MicroError> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    writer
        .write_all(format!("{req}\n").as_bytes())
        .await
        .map_err(|source| MicroError::Io {
            context: format!("{brick}: writing JSON-RPC `{method}`"),
            source,
        })?;
    loop {
        let Some(line) = lines.next_line().await.map_err(|source| MicroError::Io {
            context: format!("{brick}: reading JSON-RPC reply for `{method}`"),
            source,
        })?
        else {
            return Err(MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("engine closed connection before answering `{method}`"),
            });
        };
        let msg: Value = serde_json::from_str(&line).map_err(|source| MicroError::Json {
            context: format!("{brick}: parsing engine reply for `{method}`"),
            source,
        })?;
        if msg.get("id") == Some(&json!(id)) {
            if let Some(err) = msg.get("error") {
                return Err(MicroError::WorkerFailed {
                    brick: brick.to_owned(),
                    detail: format!("engine returned JSON-RPC error for `{method}`: {err}"),
                });
            }
            return Ok(msg);
        }
        if msg.get("id").is_some_and(Value::is_null)
            && let Some(err) = msg.get("error")
        {
            return Err(MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("engine rejected JSON-RPC request `{method}`: {err}"),
            });
        }
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_dhat_per_page(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(4, 16);
    let html = generate_dev_html_specimen("memory", "dhat-per-page", 40, true);
    let url = dev_url("memory", 0, 1);
    let work = CountedWork::default();
    let request = FormatsRequest {
        html: Some(HtmlFormat::Asked(Asked)),
        markdown: Some(MarkdownFormat::Options(MarkdownOptions {
            content: MarkdownContent::Fit,
        })),
        text: Some(Asked),
        ..FormatsRequest::default()
    };
    let chosen = Chosen::default();

    let mut total_output_bytes = 0u64;
    for _ in 0..pages {
        let context = Context {
            clean_up: None,
            extractor: chosen.extractor(),
            work: work.clone(),
        };
        let document = Document {
            html: &html,
            url: &url,
            base_url: &url,
            serialization: Serialization::Served,
        };
        let out = formats(&document, &request, &context);
        total_output_bytes = total_output_bytes
            .saturating_add(out.html.map_or(0, |s| s.len() as u64))
            .saturating_add(out.markdown.map_or(0, |s| s.len() as u64))
            .saturating_add(out.text.map_or(0, |s| s.len() as u64));
    }

    let mut extra = BTreeMap::new();
    extra.insert("html_input_bytes".to_owned(), serde_json::json!(html.len()));
    extra.insert(
        "total_output_bytes".to_owned(),
        serde_json::json!(total_output_bytes),
    );
    if let Some(live) = goodfetch_engine::heap::live() {
        extra.insert("live_heap_bytes".to_owned(), serde_json::json!(live));
    }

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
    let idle_ms: u64 = match options.mode {
        TrialMode::Counted => 10,
        TrialMode::Wall => 120,
    };
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating Goodfetch home for memory/idle-attached".to_owned(),
        source,
    })?;
    let engine = build_bench_engine("memory/idle-attached", 16)?;
    let runtime = build_runtime("memory/idle-attached", 1, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (hello_ok, live_heap_idle) = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = bench_dependencies(home.path());
        let client = async {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "memory/idle-attached".to_owned(),
                    detail: format!("connecting to Attached engine failed: {err}"),
                })?
                .split();
            let mut lines = BufReader::new(reader).lines();
            let hello = send_rpc_call(
                &mut writer,
                &mut lines,
                0,
                "hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION.to_string(),
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "0.0.0",
                }),
                "memory/idle-attached",
            )
            .await?;
            let _info = send_rpc_call(
                &mut writer,
                &mut lines,
                1,
                "engine.info",
                json!({}),
                "memory/idle-attached",
            )
            .await?;
            tokio::time::sleep(Duration::from_millis(idle_ms)).await;
            let live_idle = goodfetch_engine::heap::live();
            let _ = writer.shutdown().await;
            Ok::<(bool, Option<u64>), MicroError>((hello.get("result").is_some(), live_idle))
        };
        let (served, client_res) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client
        );
        served.map_err(|err| MicroError::WorkerFailed {
            brick: "memory/idle-attached".to_owned(),
            detail: format!("Attached engine failed: {err}"),
        })?;
        client_res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("mode_role".to_owned(), serde_json::json!("attached_engine"));
    extra.insert("idle_ms".to_owned(), serde_json::json!(idle_ms));
    extra.insert("hello_ok".to_owned(), serde_json::json!(hello_ok));
    if let Some(live) = live_heap_idle {
        extra.insert("live_heap_bytes".to_owned(), serde_json::json!(live));
    }

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "idle-attached".to_owned(),
        units_completed: 1,
        unit_label: "instances".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn build_daemon_options(token: &str) -> DaemonOptions {
    DaemonOptions {
        token: token.to_owned(),
        endpoint: DaemonEndpoint::Unix("bench-daemon.sock".into()),
        pid: std::process::id(),
        idle_timeout: Duration::from_secs(60),
        keep_alive: false,
        holds: Holds::new(),
        succession: Arc::new(NoHandoverSuccession),
        drain: Drain {
            asked: None,
            grace: Duration::from_secs(5),
        },
        install: None,
        ops: Ops::default(),
        websocket: None,
        accounts: None,
        live_view: None,
        http_listener: None,
    }
}

fn run_idle_daemon(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let idle_ms: u64 = match options.mode {
        TrialMode::Counted => 15,
        TrialMode::Wall => 120,
    };
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating Goodfetch home for memory/idle-daemon".to_owned(),
        source,
    })?;
    let engine = build_bench_engine("memory/idle-daemon", 16)?;
    let runtime = build_runtime("memory/idle-daemon", 2, 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (status_ok, live_heap_idle) = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(std::path::Path::new("bench-daemon.sock"))
            .map_err(|source| MicroError::Io {
                context: "creating in-memory DaemonListener".to_owned(),
                source,
            })?;
        let token = "bench-daemon-token";
        let daemon_opts = build_daemon_options(token);
        let deps = bench_dependencies(home.path());

        let client = async {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "memory/idle-daemon".to_owned(),
                    detail: format!("connecting to Daemon failed: {err}"),
                })?
                .split();
            let mut lines = BufReader::new(reader).lines();
            let _hello = send_rpc_call(
                &mut writer,
                &mut lines,
                0,
                "hello",
                json!({
                    "protocol_version": PROTOCOL_VERSION.to_string(),
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "0.0.0",
                    "token": token,
                }),
                "memory/idle-daemon",
            )
            .await?;
            let status = send_rpc_call(
                &mut writer,
                &mut lines,
                1,
                "daemon.status",
                json!({}),
                "memory/idle-daemon",
            )
            .await?;
            tokio::time::sleep(Duration::from_millis(idle_ms)).await;
            let live_idle = goodfetch_engine::heap::live();
            let _stop = send_rpc_call(
                &mut writer,
                &mut lines,
                2,
                "daemon.stop",
                json!({}),
                "memory/idle-daemon",
            )
            .await?;
            let _ = writer.shutdown().await;
            Ok::<(bool, Option<u64>), MicroError>((status.get("result").is_some(), live_idle))
        };

        let (_end, client_res) =
            tokio::join!(engine.run_daemon(listener, deps, daemon_opts), client);
        client_res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("mode_role".to_owned(), serde_json::json!("daemon_engine"));
    extra.insert("idle_ms".to_owned(), serde_json::json!(idle_ms));
    extra.insert("daemon_status_ok".to_owned(), serde_json::json!(status_ok));
    if let Some(live) = live_heap_idle {
        extra.insert("live_heap_bytes".to_owned(), serde_json::json!(live));
    }

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: "idle-daemon".to_owned(),
        units_completed: 1,
        unit_label: "instances".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

/// Page-aligned anonymous memory slab ensuring `libc::madvise` receives a
/// strictly page-aligned base address and freeing deterministically on drop.
struct AlignedSlab {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl AlignedSlab {
    #[expect(
        unsafe_code,
        reason = "allocating a strictly OS-page-aligned anonymous slab for madvise(MADV_HUGEPAGE) requires std::alloc::alloc_zeroed"
    )]
    fn allocate(bytes: usize, page_size: usize) -> Result<Self, MicroError> {
        let align = page_size.max(4096).next_power_of_two();
        let rounded = bytes.max(align).div_ceil(align).saturating_mul(align);
        let layout =
            Layout::from_size_align(rounded, align).map_err(|err| MicroError::WorkerFailed {
                brick: "memory/slab".to_owned(),
                detail: format!("invalid slab layout ({rounded} bytes, align {align}): {err}"),
            })?;
        // SAFETY: `layout.size() >= align > 0` and `align` is a power of two.
        let raw = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(raw).ok_or_else(|| MicroError::WorkerFailed {
            brick: "memory/slab".to_owned(),
            detail: format!("allocation failed for {rounded}-byte page-aligned slab"),
        })?;
        Ok(Self { ptr, layout })
    }

    #[expect(
        unsafe_code,
        reason = "borrowing the owned page-aligned slab mutably for page faulting"
    )]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` is non-null, properly aligned, and valid for `self.layout.size()` bytes.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.size()) }
    }

    #[cfg(target_os = "linux")]
    #[expect(
        unsafe_code,
        reason = "invoking Linux libc::madvise(MADV_HUGEPAGE) on a page-aligned owned allocation"
    )]
    fn request_huge_pages(&mut self) -> Result<(), std::io::Error> {
        // SAFETY: `self.ptr` is aligned to OS page size and valid for `self.layout.size()` bytes.
        let rc = unsafe {
            libc::madvise(
                self.ptr.as_ptr().cast::<libc::c_void>(),
                self.layout.size(),
                libc::MADV_HUGEPAGE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

impl Drop for AlignedSlab {
    #[expect(
        unsafe_code,
        reason = "deallocating the exact Layout allocated by AlignedSlab::allocate"
    )]
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(self.layout)`.
        unsafe {
            dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

fn os_page_size() -> usize {
    #[cfg(unix)]
    {
        #[expect(
            unsafe_code,
            reason = "querying POSIX sysconf(_SC_PAGESIZE) for exact page alignment"
        )]
        // SAFETY: `sysconf(_SC_PAGESIZE)` is a thread-safe POSIX query with no pointer arguments.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(size)
            .ok()
            .filter(|&n| n >= 4096)
            .unwrap_or(4096)
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

fn read_linux_thp_policy() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
            .ok()
            .map(|s| s.trim().to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn fault_aligned_slab(
    mib: u64,
    request_huge_pages: bool,
) -> Result<(u64, bool, Option<i32>, usize), MicroError> {
    let page_size = os_page_size();
    let bytes = usize::try_from(mib)
        .unwrap_or(1)
        .saturating_mul(1024 * 1024);
    let mut slab = AlignedSlab::allocate(bytes, page_size)?;
    let (applied, errno) = if request_huge_pages {
        #[cfg(target_os = "linux")]
        {
            match slab.request_huge_pages() {
                Ok(()) => (true, None),
                Err(err) => (false, err.raw_os_error()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            (false, None)
        }
    } else {
        (false, None)
    };

    let buf = slab.as_mut_slice();
    let mut checksum = 0u64;
    for offset in (0..buf.len()).step_by(page_size) {
        let val = u8::try_from((offset / page_size) & 0xFF).unwrap_or(0);
        buf[offset] = val;
        checksum = checksum.wrapping_add(u64::from(buf[offset]));
    }
    Ok((std::hint::black_box(checksum), applied, errno, page_size))
}

fn run_resident_breakdown(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let mib = options.scale(4, 16);
    let (checksum, _, _, page_size) = fault_aligned_slab(mib, false)?;
    let mut extra = BTreeMap::new();
    extra.insert("allocated_mib".to_owned(), serde_json::json!(mib));
    extra.insert("page_size_bytes".to_owned(), serde_json::json!(page_size));
    extra.insert("checksum".to_owned(), serde_json::json!(checksum));
    if let Some(thp) = read_linux_thp_policy() {
        extra.insert("linux_thp_enabled".to_owned(), serde_json::json!(thp));
    }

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

fn run_thp_case(
    case: &str,
    request_huge_pages: bool,
    options: &BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    let mib = options.scale(4, 16);
    let (checksum, madv_applied, madv_errno, page_size) =
        fault_aligned_slab(mib, request_huge_pages)?;

    let mut extra = BTreeMap::new();
    extra.insert("allocated_mib".to_owned(), serde_json::json!(mib));
    extra.insert("page_size_bytes".to_owned(), serde_json::json!(page_size));
    extra.insert(
        "madv_hugepage_requested".to_owned(),
        serde_json::json!(request_huge_pages),
    );
    extra.insert(
        "madv_hugepage_applied".to_owned(),
        serde_json::json!(madv_applied),
    );
    if let Some(code) = madv_errno {
        extra.insert("madv_hugepage_errno".to_owned(), serde_json::json!(code));
    }
    extra.insert("os".to_owned(), serde_json::json!(std::env::consts::OS));
    extra.insert("checksum".to_owned(), serde_json::json!(checksum));
    if let Some(thp) = read_linux_thp_policy() {
        extra.insert("linux_thp_enabled".to_owned(), serde_json::json!(thp));
    }

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: case.to_owned(),
        units_completed: mib,
        unit_label: "mib".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_thp_madvise(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_thp_case("thp-madvise", false, options)
}

fn run_thp_huge_pages(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_thp_case("thp-huge-pages", true, options)
}

fn slope_of(heap: &[u64]) -> i64 {
    if heap.len() < 2 {
        return 0;
    }
    let count = i128::try_from(heap.len()).unwrap_or(1);
    let total: i128 = (0..count).sum();
    let distance = |run: i128| count * run - total;
    let rise: i128 = (0..count)
        .zip(heap)
        .map(|(run, held)| distance(run) * i128::from(*held))
        .sum();
    let run_denom: i128 = (0..count).map(|run| distance(run) * run).sum();
    if run_denom == 0 {
        return 0;
    }
    i64::try_from(rise / run_denom).unwrap_or(0)
}

async fn drive_sequential_runs_client(
    dialer: transport::InMemoryDialer,
    case: &str,
    brick: &str,
    as_daemon: bool,
    token: &str,
    warmup_runs: usize,
    measured_runs: usize,
) -> Result<Vec<u64>, MicroError> {
    let (reader, mut writer) = dialer
        .connect()
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("connecting to engine failed: {err}"),
        })?
        .split();
    let mut lines = BufReader::new(reader).lines();
    let mut hello_params = json!({
        "protocol_version": PROTOCOL_VERSION.to_string(),
        "surface": "rust",
        "needs": "collie",
        "product_version": "0.0.0",
    });
    if as_daemon {
        hello_params["token"] = json!(token);
    }
    let _hello = send_rpc_call(&mut writer, &mut lines, 0, "hello", hello_params, brick).await?;

    let total_runs = warmup_runs.saturating_add(measured_runs);
    let mut samples = Vec::with_capacity(measured_runs);
    for idx in 1..=total_runs {
        let run_id = format!("l1-{case}-{idx}");
        let base_id = u64::try_from(idx).unwrap_or(1).saturating_mul(2);
        let _started = send_rpc_call(
            &mut writer,
            &mut lines,
            base_id,
            "run.start",
            json!({ "run_id": run_id }),
            brick,
        )
        .await?;
        let _finished = send_rpc_call(
            &mut writer,
            &mut lines,
            base_id + 1,
            "run.finish",
            json!({ "run_id": run_id }),
            brick,
        )
        .await?;
        if idx > warmup_runs {
            samples.push(goodfetch_engine::heap::live().unwrap_or(0));
        }
    }
    if as_daemon {
        let stop_id = u64::try_from(total_runs)
            .unwrap_or(1)
            .saturating_mul(2)
            .saturating_add(2);
        let _stop = send_rpc_call(
            &mut writer,
            &mut lines,
            stop_id,
            "daemon.stop",
            json!({}),
            brick,
        )
        .await?;
    }
    let _ = writer.shutdown().await;
    Ok(samples)
}

fn run_sequential_engine_runs(
    case: &str,
    as_daemon: bool,
    warmup_runs: usize,
    measured_runs: usize,
) -> Result<WorkerOutput, MicroError> {
    let brick = format!("memory/{case}");
    let home = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating Goodfetch home for {brick}"),
        source,
    })?;
    let engine = build_bench_engine(&brick, 16)?;
    let runtime = build_runtime(&brick, 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let heap_samples: Vec<u64> = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = bench_dependencies(home.path());
        let token = "bench-soak-token";
        let drive_client = drive_sequential_runs_client(
            dialer,
            case,
            &brick,
            as_daemon,
            token,
            warmup_runs,
            measured_runs,
        );

        if as_daemon {
            let (listener, _) = Network::InMemory(network)
                .listen(std::path::Path::new("bench-soak.sock"))
                .map_err(|source| MicroError::Io {
                    context: format!("creating DaemonListener for {brick}"),
                    source,
                })?;
            let daemon_opts = build_daemon_options(token);
            let (_end, samples) =
                tokio::join!(engine.run_daemon(listener, deps, daemon_opts), drive_client);
            samples
        } else {
            let (served, samples) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                drive_client
            );
            served.map_err(|err| MicroError::WorkerFailed {
                brick: brick.clone(),
                detail: format!("Attached engine failed: {err}"),
            })?;
            samples
        }
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let slope_bytes_per_run = slope_of(&heap_samples);
    let first_heap = heap_samples.first().copied().unwrap_or(0);
    let last_heap = heap_samples.last().copied().unwrap_or(0);

    let mut extra = BTreeMap::new();
    extra.insert("warmup_runs".to_owned(), serde_json::json!(warmup_runs));
    extra.insert("measured_runs".to_owned(), serde_json::json!(measured_runs));
    extra.insert(
        "first_live_heap_bytes".to_owned(),
        serde_json::json!(first_heap),
    );
    extra.insert(
        "last_live_heap_bytes".to_owned(),
        serde_json::json!(last_heap),
    );
    extra.insert(
        "heap_slope_bytes_per_run".to_owned(),
        serde_json::json!(slope_bytes_per_run),
    );
    extra.insert(
        "engine_mode".to_owned(),
        serde_json::json!(if as_daemon { "daemon" } else { "attached" }),
    );

    Ok(WorkerOutput {
        family: "memory".to_owned(),
        case: case.to_owned(),
        units_completed: u64::try_from(warmup_runs + measured_runs).unwrap_or(u64::MAX),
        unit_label: "runs".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_daemon_soak(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let runs = usize::try_from(options.scale(6, 20)).unwrap_or(10);
    let warmup = (runs / 4).max(2);
    let measured = runs.saturating_sub(warmup).max(2);
    run_sequential_engine_runs("daemon-soak", true, warmup, measured)
}

fn run_engine_heap(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let runs = usize::try_from(options.scale(8, 32)).unwrap_or(16);
    let warmup = (runs / 4).max(2);
    let measured = runs.saturating_sub(warmup).max(2);
    run_sequential_engine_runs("engine-heap", false, warmup, measured)
}
