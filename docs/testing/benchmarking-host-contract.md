## Benchmarking host contract

Decided in [ADR 0025](../adr/0025-the-release-benchmark-measures-foxhound-and-collie-against-their-alternatives-on-the-proving-ground-and-publishes-with-every-release.md), [ADR 0071](../adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md), [ADR 0087](../adr/0087-foxhound-stays-a-separate-crate-behind-internal-boundaries-with-no-cargo-feature-gating.md) and [ADR 0134](../adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md) (amended 2026-11-30). Implemented by the standalone workspace crate `goodfetch-bench` (`HostBackend`, `HostLockManager`, `evaluate_gate`, `HostIdentity`).

### Exclusive host lock

- **One timed benchmark runs on a machine at a time.** Every timed block acquires an OS-enforced exclusive lock (`HostLockManager`) before probing or launching workloads: `flock(LOCK_EX | LOCK_NB)` on Linux and macOS, and `LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY)` on Windows.
- **Never overlap timed measurements with builds, merge gates or other agents.** If the lock is already held by another benchmark, build, merge gate or agent, lock acquisition returns `HostError::HostLockHeld` with the lock file path and holder metadata (`pid`, `hostname`, `execution_class`, `command`) and refuses to start.
- **Release is automatic on drop or crash.** Because the lock is held on an open OS file descriptor or Win32 handle, process exit, signal termination or panic releases it without stale lock files blocking later runs.

### Execution classes

Every benchmark run declares one of two execution classes:

| Class | Intended use | Host lock | Quiet-host check | Core layout | Publishable |
|---|---|---|---|---|---|
| `strict-exclusive` | Layer 2 validation, Layer 3 comparison runs, Baseline 0, and every publishable report | Required (`HostLockManager`) | Once per block: CPU idle, memory/I/O pressure, disk busy, thermal throttling | Disjoint Proving ground vs tool cores (hard pinning on Linux/Windows; `best_effort_qos` on macOS) | `true` (unless invalidated) |
| `dev-isolated` | Explicit opt-in for Layer 1 rapid iteration only | Required for timed wall runs; skipped on deterministic counted runs | `0 s` wait on deterministic counted runs; reserved quiet-share core idle + disk busy checks on quick wall runs | Reserved quiet-share cores on quick wall runs | Always `false` |

- **`strict-exclusive` is the default for timed comparisons.** It checks host calm once per block instead of sleeping 3 seconds before every trial. Default thresholds (`QuietThresholds`): host CPU idle `>= 90%`, Linux CPU PSI `some avg10 <= 2.0%`, memory PSI `some avg10 <= 1.0%`, available physical memory `>= 15%`, I/O PSI `some avg10 <= 2.0%`, disk busy `<= 10.0%` (protecting SQLite WAL durability measurements), and zero thermal throttling.
- **`dev-isolated` is strictly non-publishable.** Deterministic counted runs (`WorkloadKind::DeterministicCounted`: Callgrind instructions, DHAT allocations, counted-work rows) incur `0 s` quiet-wait sleep. Quick wall-time iterations (`WorkloadKind::TimedWall`) pin to explicit reserved quiet-share cores (`min_reserved_cores_idle_percent >= 90%` and `max_disk_busy_percent <= 10%`) and stamp every report `execution_class = "dev-isolated"` and `publishable = false`.
- **Zero silent fallback to noisy runs.** When a host does not settle before `max_wait_seconds`, `evaluate_gate` never prints a warning and continues quietly: it either aborts with `HostError::QuietWindowExpired` / `HostError::InvalidatedHost` or, when the caller explicitly asks for an invalidated artifact (`allow_invalidated_artifact = true`), returns `GateDecision::Invalidated` stamped `invalidated_host` and `publishable = false`.

### Per-OS isolation and capability disclosures

`goodfetch-bench` runs natively on Linux, macOS and Windows with zero POSIX shell assumptions. Each OS exposes only the isolation guarantees its kernel actually provides and discloses them honestly in `HostIdentity.capabilities`:

| Capability | Linux (`LinuxHostBackend`) | macOS (`MacosHostBackend`) | Windows (`WindowsHostBackend`) |
|---|---|---|---|
| Process-tree containment & teardown | Rootless user `cgroup v2` scope (`systemd-run --user --scope`), atomic `cgroup.kill` on hard stop, cancellation or drop | Dedicated process group (`setpgid`), `killpg` (`SIGTERM` then `SIGKILL`) | Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, atomic close/terminate |
| Whole-tree CPU accounting (`CPU·s`) | `cgroup v2` `cpu.stat` (`user_usec`, `system_usec`) | Recursive `proc_listchildpids` + `proc_pid_rusage(RUSAGE_INFO_V4)` (`ri_user_time`, `ri_system_time` via `mach_timebase_info`) | Win32 Job `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` (`TotalUserTime`, `TotalKernelTime`) |
| Whole-tree memory accounting (`memory.peak`, `RAM·GB·s`) | `cgroup v2` `memory.peak`, periodic `memory.current` integration, plus `/proc/<pid>/smaps_rollup` (`PSS`, `USS`, `RssAnon`) | Recursive `proc_pid_rusage` (`ri_phys_footprint`, `ri_lifetime_max_phys_footprint`, periodic integration) | Job `PeakJobMemoryUsed` plus periodic per-PID `GetProcessMemoryInfo` (`PrivateUsage` / private working set) integration |
| Core isolation (`core_isolation`) | `linux_cgroup_cpuset` (`AllowedCPUs` hard pinning) | `best_effort_qos` (`pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE)` P-core hint; XNU exposes no hard pinning on Apple Silicon) | `windows_hard_affinity` (Win32 Job / process hard affinity masks) |
| Host calm probes (`HostProbe`) | `/proc/stat`, `/proc/pressure/{cpu,memory,io}`, `/proc/meminfo`, `/proc/diskstats`, `/sys/class/thermal`, THP sysfs | Host CPU ticks, VM memory pressure / `vm_stat`, `iostat` disk busy, thermal pressure | `GetSystemTimes`, `GlobalMemoryStatusEx` (commit pressure), disk idle counters |
| `--page-cache cold` | Supported via `POSIX_FADV_DONTNEED` on target executables and data files | Fails closed: `unsupported_on_os` (no unprivileged executable-page eviction; pass `--page-cache warm`; `F_NOCACHE` available for uncached data reads) | Fails closed: `unsupported_on_os` (no unprivileged standby executable-page purge; pass `--page-cache warm`) |
| `--netem` (`KernelTcNetem`) | Supported only when `tc netem` capability probe succeeds; otherwise `unsupported_on_os` | Fails closed: `unsupported_on_os` (use Proving ground user-space shaper) | Fails closed: `unsupported_on_os` (use Proving ground user-space shaper) |
| Proving ground user-space network shaper | Supported | Supported | Supported |

### Pre-checks and optional capability probes

Before any timed block begins:

1. **Exclusive lock check:** Acquire `HostLockManager` for the run's lock path.
2. **Strict capability check (`validate_capabilities`):** Verify that `--page-cache` and `--netem` are supported by `HostBackend::capabilities()`. Missing required support returns `HostError::UnsupportedOnOs` immediately before any workload starts.
3. **Optional host capability probes (`OptionalHostCapabilities`):** Read and record `perf_event_paranoid`, `cgroup_v2`, `tc_netem`, `valgrind` and `samply` availability as `Available`, `Unavailable` or `NotApplicable` with a detail string. Missing optional tools are disclosed in `HostIdentity` and never fail runs that do not request them.
4. **Build and host disclosure check:** Record release build profile, PGO status (and training workloads), linker symbol ordering, global allocator and host transparent huge pages (`thp_state`) so every report states exact optimization parity.
5. **Quiet-host probe (`HostBackend::probe_host`):** Sample CPU idle, memory/I/O pressure, disk utilization and thermal throttling according to the active execution class (`strict-exclusive` or `dev-isolated`).

### `HostIdentity` report fields

Every JSON and Markdown benchmark report produced through `goodfetch-bench` embeds a complete `HostIdentity` card with these fields:

- **Machine & OS:** `hardware`, `os`, `kernel`, `arch`, `cpu_model`, `logical_cpus`, `physical_memory_bytes`.
- **Host tuning:** `smt_enabled`, `turbo_enabled`, `thp_state` (`always`, `madvise`, `never`, `not_applicable`, `unknown`).
- **Build & optimization disclosure:** `allocator`, `build_profile`, `pgo` (`enabled` / `disabled` / `unknown`, plus `training_workloads`), `symbol_ordering` (`enabled` / `disabled` / `unknown`), `pinned_versions` (deterministic sorted map of tools, runtimes and compared executables).
- **Execution & validity:** `execution_class` (`strict-exclusive` or `dev-isolated`), `publishable` (`bool`), `host_status` (optional fail-closed tag: `invalidated_host` or `unsupported_on_os`).
- **Isolation & conditioning:** `capabilities` (`core_isolation`, `can_evict_executable_page_cache`, `can_use_tc_netem`, `supports_uncached_data_reads`, and `optional` probe records for `perf_event_paranoid`, `cgroup_v2`, `tc_netem`, `valgrind`, `samply`), `core_assignment` (`proving_ground_cores`, `tool_cores`, `mode`), `page_cache_mode` (`cold`, `warm`, `unchanged`), `network_shaper_mode` (`none`, `tc-netem`, `proving-ground-userspace`).
- **Reproducibility:** `reproduction_command` (the exact command line that repeats the run).

Every derived report view (raw metrics, per-verified-result ratios, resource-cost tables) is wrapped in `DerivedViewEnvelope<T>`, which carries `HostIdentity` verbatim so any `invalidated_host` status and `publishable = false` flag propagates automatically across every view and Standing table.

### Fail-closed diagnostics

| Status / Error | Meaning | Required action |
|---|---|---|
| `HostError::HostLockHeld` | Another benchmark, build, merge gate or agent holds the exclusive host lock | Wait for the holder named in the diagnostic to finish; never force-remove the lock file or run concurrently |
| `invalidated_host` (`HostError::InvalidatedHost`, `HostError::QuietWindowExpired`) | CPU idle, PSI, memory, disk utilization or thermal thresholds were breached before or during a timed block, or the quiet window expired | Stop background builds/tests/gates, resolve thermal or I/O contention, and rerun in a quiet window; never publish or cite an `invalidated_host` report |
| `unsupported_on_os` (`HostError::UnsupportedOnOs`) | A strict capability (`--page-cache cold` or `--netem`) is unavailable on the active OS without elevation | Switch explicitly to the supported cross-platform mode (`--page-cache warm`, Proving ground user-space shaper) or run on Linux where rootless `POSIX_FADV_DONTNEED` / configured `tc netem` is supported |
