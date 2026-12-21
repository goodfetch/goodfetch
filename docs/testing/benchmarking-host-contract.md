## Benchmarking host contract

Decided in [ADR 0025](../adr/0025-benchmark-per-verified-result-on-the-proving-ground.md), [ADR 0071](../adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md), [ADR 0087](../adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md) and [ADR 0134](../adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md) (amended 2026-11-30). Implemented by the standalone workspace crate `goodfetch-bench` (`HostBackend`, `HostLockManager`, `evaluate_block_start`, `evaluate_mid_block_breach`, `evaluate_probe`, `HostIdentity`).

### Exclusive host lock

- **One timed benchmark runs on a machine at a time.** Every timed block acquires an OS-enforced exclusive lock (`HostLockManager::acquire`) via safe `std::fs::File::try_lock()` (`flock` on Linux and macOS, `LockFileEx` on Windows) before probing or launching workloads.
- **Never overlap timed measurements with builds, merge gates or other agents.** Holder metadata (`pid=<pid> owner=<owner_label>`) is written into an unlocked companion `<lock_path>.holder` file so Windows mandatory locks never block contention diagnostics. If the lock is already held by another benchmark, build, merge gate or agent, lock acquisition returns `HostError::HostLockHeld` with the lock file path and holder metadata and refuses to start.
- **Release is automatic on drop or crash.** Dropping `HostLockGuard` removes the companion metadata file and unlocks the file descriptor or Win32 handle; process exit, signal termination or panic releases the kernel lock immediately without stale locks blocking later runs.

### Execution classes

Every benchmark run declares one of two execution classes:

| Class | Intended use | Host lock | Quiet-host check | Core layout | Publishable |
|---|---|---|---|---|---|
| `strict-exclusive` | Layer 2 validation, Layer 3 comparison runs, Baseline 0, and every publishable report | Required (`HostLockManager`) | Once per block: CPU idle, memory/I/O pressure, disk busy, thermal throttling | Disjoint Proving ground vs tool cores (hard pinning on Linux/Windows; `best_effort_qos` on macOS) | `true` (unless invalidated) |
| `dev-isolated` | Explicit opt-in for Layer 1 rapid iteration only | Required for timed wall runs; skipped on deterministic counted runs | `0 s` wait on deterministic counted runs; explicit reserved quiet-share core idle + disk busy checks on quick wall runs | Explicit `reserved_quiet_cores` (required on quick wall runs; fails closed if empty) | Always `false` |

- **`strict-exclusive` is the default for timed comparisons.** It checks host calm once per block via `evaluate_block_start` instead of sleeping 3 seconds before every trial. Default thresholds (`QuietThresholds`): host CPU idle `>= 90%`, Linux CPU PSI `some avg10 <= 2.0%`, memory PSI `some avg10 <= 1.0%`, available physical memory `>= 15%`, I/O PSI `some avg10 <= 2.0%`, disk busy `<= 10.0%` (protecting SQLite WAL durability measurements), and zero thermal throttling. Mandatory cross-platform telemetry (`cpu_idle_percent`, `memory_available_percent`, `disk_busy_percent`) fails closed when unreadable (`None`); Linux-only kernel PSI metrics remain optional on macOS and Windows.
- **`dev-isolated` is strictly non-publishable.** Deterministic counted runs (`WorkloadKind::DeterministicCounted`: Callgrind instructions, DHAT allocations, counted-work rows) incur `0 s` quiet-wait sleep. Quick wall-time iterations (`WorkloadKind::TimedWall`) require explicit `reserved_quiet_cores` (failing closed when empty), probe reserved-core idle via `HostBackend::probe_reserved_cores` (`min_reserved_cores_idle_percent >= 90%`) and `max_disk_busy_percent <= 10%`, and stamp every report `execution_class = "dev-isolated"` and `publishable = false`.
- **Zero silent fallback to noisy runs.** When a host does not settle before `max_wait_seconds`, `evaluate_block_start` never prints a warning and continues quietly: it either aborts with `HostError::QuietWindowExpired` / `HostError::InvalidatedHost` or, when the caller explicitly asks for an invalidated artifact (`allow_invalidated_artifact = true`), returns `GateDecision::Invalidated` stamped `invalidated_host` and `publishable = false`. Mid-block or post-block checks call `evaluate_mid_block_breach`.

### Per-OS isolation and capability disclosures

`goodfetch-bench` runs natively on Linux, macOS and Windows with zero POSIX shell assumptions. Each OS exposes only the isolation guarantees its kernel actually provides and discloses them honestly in `HostIdentity.capabilities`:

| Capability | Linux (`LinuxHostBackend`) | macOS (`MacOsHostBackend`) | Windows (`WindowsHostBackend`) |
|---|---|---|---|
| Process-tree containment & teardown | Rootless user `cgroup v2` scope (`systemd-run --user --scope`), atomic `cgroup.kill` on hard stop, cancellation or drop | Dedicated process group via `posix_spawnp` (`POSIX_SPAWN_SETPGROUP`), `killpg(..., SIGKILL)` | Win32 Job Object (`CreateProcessW(CREATE_SUSPENDED)` + `AssignProcessToJobObject` + `ResumeThread`) with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, atomic close/terminate |
| Whole-tree CPU accounting (`CPU·s`) | `cgroup v2` `cpu.stat` (`user_usec`, `system_usec`), with `/proc/<pid>/stat` tick fallback if scope is absent or removed before final read; cold wall clock measured via `Instant::now()` paired with blocking `waitid`/`pidfd` decoupled from the memory-sampler thread; multi-core `on_cpu_share` unclamped (`cpu_total_ns / wall_ns`) and `off_cpu_ns` never fabricated by saturating subtraction | Recursive `proc_listchildpids` + `proc_pid_rusage(RUSAGE_INFO_V4)` (`ri_user_time`, `ri_system_time` via `libc::mach_timebase_info`) | Win32 Job `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` (`TotalUserTime`, `TotalKernelTime`) |
| Whole-tree memory accounting (`memory.peak`, `RAM·GB·s`) | Separated tagged `Metric<u64>` fields: `cgroup v2` `cgroup_peak_bytes` (`memory.peak`), `cgroup_working_set_bytes` (`memory.current`), plus `/proc/<pid>/smaps_rollup` `sum_pss_bytes` and `sum_uss_bytes` (never conflated with legacy `max_rss_bytes`) | Recursive `proc_listchildpids` + simultaneous `proc_pid_rusage` `phys_footprint_bytes` (`ri_phys_footprint`, never summed `ri_lifetime_max_phys_footprint`), plus periodic integration | Job `PeakJobMemoryUsed` plus periodic per-PID `GetProcessMemoryInfo` (`PROCESS_MEMORY_COUNTERS_EX2.PrivateWorkingSetSize`) integration |
| Core isolation (`core_isolation`) | `linux_cgroup_cpuset` (`AllowedCPUs` hard pinning; fails closed with `unsupported_on_os` if pinning is requested without `cgroup v2`) | `best_effort_qos` (`posix_spawnattr_set_qos_class_np(QOS_CLASS_USER_INTERACTIVE)` P-core hint; XNU exposes no hard pinning on Apple Silicon) | `windows_hard_affinity` (Win32 Job hard affinity masks) |
| Host calm probes (`HostProbe`) | `/proc/stat` (aggregate and per-core `cpu<N>`), `/proc/pressure/{cpu,memory,io}`, `/proc/meminfo`, per-device `/proc/diskstats` deltas, `/sys/class/thermal`, THP sysfs | Host CPU ticks (`iostat`), VM memory pressure, disk busy (`iostat`), thermal pressure (`xcpm` / `pmset`) | `GetSystemTimes`, `GlobalMemoryStatusEx` (commit pressure), `typeperf` disk idle counters |
| `--page-cache cold` | Supported via `POSIX_FADV_DONTNEED` on target executables and data files | Fails closed: `unsupported_on_os` (no unprivileged executable-page eviction; pass `--page-cache warm`; `F_NOCACHE` available for uncached data reads) | Fails closed: `unsupported_on_os` (no unprivileged standby executable-page purge; pass `--page-cache warm`) |
| `--netem` (`KernelTcNetem`) | Supported only when `tc netem` capability probe succeeds; otherwise `unsupported_on_os` | Fails closed: `unsupported_on_os` (use Proving ground user-space shaper) | Fails closed: `unsupported_on_os` (use Proving ground user-space shaper) |
| Proving ground user-space network shaper | Supported | Supported | Supported |

### Pre-checks and optional capability probes

Before any timed block begins:

1. **Exclusive lock check:** Acquire `HostLockManager::acquire` for the run's lock path.
2. **Strict capability check (`validate_capabilities`):** Verify that `--page-cache` and `--netem` are supported by `HostBackend::capabilities()`. Missing required support returns `HostError::UnsupportedOnOs` immediately before any workload starts.
3. **Optional host capability probes (`OptionalCapabilities`):** Read and record `perf_event_paranoid`, `cgroup_v2`, `tc_netem`, `valgrind` and `samply` availability as `OptionalCapabilityState::Available { detail }` or `OptionalCapabilityState::Unavailable { reason }`. Missing optional tools are disclosed in `HostIdentity` and never fail runs that do not request them.
4. **Build and host disclosure check:** Record release build profile, PGO status (and training workloads), linker symbol ordering, global allocator and host transparent huge pages (`thp_state`) via `HostBackend::build_identity` so every report states exact optimization parity.
5. **Quiet-host probe (`HostBackend::probe` / `HostBackend::probe_reserved_cores`):** Sample CPU idle (host-wide or per-core reserved subset), memory/I/O pressure, disk utilization and thermal throttling according to the active execution class (`strict-exclusive` or `dev-isolated`).

### Typed telemetry (`Metric<T>`) and `HostIdentity` report fields

Every telemetry field in `goodfetch-bench` trial records uses a tagged `Metric<T>` enum (`Measured(T)`, `Partial { value: T, reason }`, `Missing(MissingReason)`, `Denied`, `Unsupported`, `NotApplicable`) so unreadable, denied, or unsupported kernel counters never serialize as `0`. Memory samples separate exact OS semantics (`sum_pss_bytes`, `sum_uss_bytes`, `cgroup_working_set_bytes`, `cgroup_peak_bytes`, `phys_footprint_bytes`, `max_rss_bytes`) and never mix concepts into one field.

Every JSON and Markdown benchmark report produced through `goodfetch-bench` embeds a two-tier `HostIdentity` card (`HostIdentityHard` + `HostIdentitySoft`) with a deterministic `host_hard_hash` SHA-256:

- **Hard hardware & OS fingerprint (`HostIdentityHard`, hashed into `host_hard_hash`):** `arch`, `os`, `kernel`, `cpu_model`, `cpu_stepping`, `cpu_microcode`, `logical_cpus`, `smt_enabled`, `numa_nodes`, `physical_memory_bytes`, `cpu_governor`, `turbo_enabled`, `thp_state` (`always`, `madvise`, `never`, `unsupported`, `unknown`), `allocator`, `build_profile`, `pgo` (`PgoDisclosure`: `enabled` with `profdata` manifest / training workloads, or `disabled`), `symbol_ordering` (`OptimizationFlag`: `enabled` or `disabled`). Longitudinal `Performance series`, checkpoints, planned-block join keys, and cross-campaign `@previous` release-gate comparisons key strictly on `host_hard_hash`.
- **Soft environmental metadata (`HostIdentitySoft`):** `hardware` label / hostname, capture timestamp, transient temperatures/notes, `pinned_versions` (deterministic sorted map of tools, runtimes and compared executables), and `reproduction_command` (the exact command line that repeats the run).
- **Execution & validity:** `execution_class` (`strict-exclusive` or `dev-isolated`), `publishable` (`bool`, strictly coupled to `execution_class == strict-exclusive && host_status.is_none()` and validated on JSON deserialization), `host_status` (optional fail-closed tag: `invalidated_host`, `invalidated_network`, or `unsupported_on_os`).
- **Isolation & conditioning:** `capabilities` (`core_isolation`, `can_evict_executable_page_cache`, `can_use_tc_netem`, `supports_uncached_data_reads`, and `optional` probe records for `perf_event_paranoid`, `cgroup_v2`, `tc_netem`, `valgrind`, `samply`), `core_assignment` (`proving_ground_cores`, `tool_cores`, `mode`), `page_cache_mode` (`cold`, `warm`, `unchanged`), `network_shaper_mode` (`none`, `tc-netem`, `proving-ground-userspace`).

Every derived report view (raw metrics, per-verified-result ratios, resource-cost tables) is wrapped in `DerivedViewEnvelope<T>`, which carries `HostIdentity` verbatim so any `invalidated_host` status and `publishable = false` flag propagates automatically across every view and Standing table.

### Fail-closed diagnostics

| Status / Error | Meaning | Required action |
|---|---|---|
| `HostError::HostLockHeld` | Another benchmark, build, merge gate or agent holds the exclusive host lock | Wait for the holder (`pid=<pid> owner=<owner_label>`) named in the diagnostic to finish; never force-remove the lock file or run concurrently |
| `invalidated_host` (`HostError::InvalidatedHost`, `HostError::QuietWindowExpired`) | CPU idle, PSI, memory, disk utilization, thermal thresholds or required telemetry checks failed before or during a timed block, or the quiet window expired | Stop background builds/tests/gates, resolve thermal or I/O contention, and rerun in a quiet window; never publish or cite an `invalidated_host` report |
| `invalidated_network` (`HostError::InvalidatedNetwork`) | Non-local WAN network shaping capability was missing or setup failed under `strict-exclusive` (never silently degrades to loopback or sleep timers) | Restore the required namespace/qdisc/network-administration setup (or select the supported shaper mode) and rerun; never publish or cite an `invalidated_network` report |
| `unsupported_on_os` (`HostError::UnsupportedOnOs`) | A strict capability (`--page-cache cold`, `--netem`, or Linux core pinning without `cgroup v2`) is unavailable on the active OS without elevation | Switch explicitly to the supported cross-platform mode (`--page-cache warm`, Proving ground user-space shaper) or run on Linux where rootless `POSIX_FADV_DONTNEED`, `cgroup v2` delegation, or configured `tc netem` is supported |

### Publishing benchmark and comparison runs

Published benchmark results and comparison reports are committed to the main repository by `goodfetch-bench publish` ([ADR 0025](../adr/0025-benchmark-per-verified-result-on-the-proving-ground.md), [ADR 0032](../adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md), [ADR 0094](../adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md), [ADR 0097](../adr/0097-one-docs-site-renders-each-products-section-from-one-source-and-neither-product-leads-with-access.md); `#2452`, `#179`):

1. **Pin competitors before a version's run:** Before running a minor or major version's comparison campaign, bump each external competitor in `goodfetch-bench/competitors/<name>/` to its latest stable release and commit the updated lockfile.
2. **Run in `strict-exclusive` mode on a named machine:** Only `strict-exclusive` runs with `publishable = true`, a calibrated host config (`calibrated: true`), a complete named two-tier `HostIdentity`, passing `same_work` and oracle checks, at least the confirmatory paired-block floor (`n >= ceil(log2(2m / alpha))`, `6` for `m = 1`, `12` for `m <= 100`, default `12`) per cell, and competitor versions matching the committed lockfiles at the run's commit can be published. `goodfetch-bench publish` recomputes all Standings and summary tables directly from raw `trials.ndjson`.
3. **Publish a minor/major version (`x.y.0`, including `0.y.0` previews):**
   - `goodfetch-bench publish --run-dir <run-folder> --version <x.y.0>`
   - Refuses patch versions (`x.y.z` with `z != 0`) and nightlies, writing nothing.
   - Accepts a run on the version's tagged commit (`v<x.y.0>`) or a commit differing only in harness files (`goodfetch-bench/`), annotating the latter as a dated harness correction with its commit or pull-request link; refuses any other file diff.
   - Writes small committed files (`summary.json`, `verdicts.json`, `configurations.json`, `release-assets.json`, `compare/report.md`, `compare/report.json`, `compare/trials.json`) under `bench/results/<version>/` with every cell and every Standing (losses and inconclusive included; no flag selects cells) and each result naming its Product (`Goodfetch Collie`, `Goodfetch Foxhound`).
4. **Publish an owner-requested inter-version run:**
   - `goodfetch-bench publish --run-dir <run-folder> --commit <sha>`
   - Verifies `<sha>` is on public `main` and writes to `bench/results/<date>-<commit>/compare/`. Omitting both `--version` and `--commit` refuses and writes nothing.
5. **14-day maintainer review hold-back (`bench/review-windows.toml`):**
   - Each external competitor's crawl program and settings (excluding version bumps and lockfiles) are hashed to a canonical `sha256:<hex>` digest.
   - Rows whose digest has no announcement entry read `held: not announced`; rows announced less than 14 days ago (counted no earlier than `repository_public_date`) read `held until <YYYY-MM-DD>: maintainers' review`.
   - A version bump alone changes no digest and opens no new window. A configuration marked `maintainer_corrected = true` is not held again. Re-running `goodfetch-bench publish` on the same run folder after the 14-day date fills the held row from that run.
6. **Redacted release assets and Benchmarks docs page:**
   - Raw trials, redacted traces, and Callgrind outputs are scrubbed of credentials, tokens, cookies, personal home paths, and email addresses, staged under `target/bench-release-assets/<folder>/` (or `--assets-out`), and linked by SHA-256 digest in `release-assets.json` and `compare/report.md` rather than committed to Git.
   - Every successful publish regenerates `docs/root/benchmarks.md` (`goodfetch.dev/docs/benchmarks`), listing all dated results and comparison reports newest-first with Products reached, machine, links, and correction instructions.
