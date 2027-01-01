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
| `strict-exclusive` | Layer 2 validation, Layer 3 comparison runs, Baseline 0, and every publishable report | Required (`HostLockManager`) | Once per block: CPU idle, memory/I/O pressure, disk busy, thermal throttling | Disjoint Proving ground vs tool cores (hard pinning on Linux/Windows; `best_effort_qos` on macOS) | Host eligible unless invalidated. Campaign checks still apply. |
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

### Competitive workload and evidence

A comparison starts from the supported scenarios and build profiles in each
`goodfetch-bench/competitors/*/competitor.toml`. Validate a single path with
`goodfetch-bench validate <competitor> --scenario <name> --smoke-pages 11 --concurrency 4`.
This exercises the adapter against a local Proving ground. Validation runs
each allocator scheduled for the selected axes. For example, Spider's
`--compile-axis peak --guarantee-axis matched` checks both jemalloc and
mimalloc. Each result names the `allocator` and marks the `primary_allocator`
for its workload. For the crawl, extraction, browser and action workloads,
validation checks two successive jobs in one warm process. A site reset
between them makes each job prove delivery independently. Before a read
or reset, the full server log waits for response writes already handing
bytes to clients to finish recording the bytes accepted by the transport.
An incomplete response head remains unanswered. A delayed response from
before a reset cannot complete a request in the next job. Browser and
rendered jobs also preserve their process and cache evidence in
`rendered_lifetime`. The access checks retain their own task budget.
The report keeps the requested pages, concurrency, build, guarantees and
seed in `settings`. Each scenario lists its checked `jobs`, effective task
size, worker ceiling, timeout and independent site traffic. Peaks describe
overlapping requests globally and per origin. They cannot establish DNS
latency, connection reuse or attempts that never reached the site.
`adapter_pages` and `observed_pages` retain the counts even when a task
fails. `same_work_ok` and `oracle_ok` also require the scenario evidence.
For example, a title alone cannot verify article text, even when the site
served every page. `functional_smoke_ok` checks delivery and teardown.
`comparison_ineligible` lists incompatible controls such as a different
HTTP worker limit, browser engine, viewport or sandbox. These cause `passed` to be false
even when the driver delivered the work. Passing validation alone confers no
Standing. Pairing also requires the same workload and process lifecycle.

On Linux, Collie samples Chromium while the page is open. Foxhound keeps
the first nonempty sample during the crawl's finish call, with a final
check if it found none. Each recorded root must be a direct child of the
Linked or Attached engine with the local launch pipe and profile arguments.
The sample excludes version probes and browser subprocesses, including a
child that briefly inherits its parent's arguments. It can contain several
independent roots. The process target describes the settings. A sample
cannot establish the total launches or assign every page to a process.

For an action job, `controls` records the plan, timeout, guard mode and
force flag sent to the driver. Ordinary Collie and Playwright validation
uses guard-on. Puppeteer and its `puppeteer-stagehand` compatibility entry
use guard-off and request forced dispatch. Read the driver's `collie_actions`
summary alongside `action_witness`, the strict per-task verdict. The verdict
remains available if the summary is missing. In the external guard-off
smoke check, a duplicate-target violation on `/9` is allowed. A driver may
also report success on the form on `/20` without producing the expected
effect. In these cases the scenario can pass the smoke check while the
strict verdict records the error and sets `action_witness.can_win` to
false. The separate `action_witness.eligibility.status` indicates whether
the plan supports independent verification. An eligible plan can fail.

An unanswered job leaves `adapter_reported_browser_launch` null. An explicit
false records a driver report of no launch. A closed warm session stops
validation at the last attempted job. The report retains the checked jobs
and their traffic even if shutdown fails. The controller gives each driver
process a temporary directory through `TMPDIR`, `TMP` and `TEMP`, keeping any
explicit settings in the manifest or profile. It removes its own directory
after shutdown, including forced shutdown.

`baseline-0` defaults to cold jobs because the required Collie page load
has a compatible browser peer at that boundary. An explicit warm run
retains unmatched observations as diagnostics. `compare` still defaults to
warm jobs and admits only lifecycle-compatible pairs.

`compare` fixes the profile selection, claims and paired blocks before warmup.
Every discarded warmup must complete its workload. The same deployment,
image and service checks apply to warmups and recorded container jobs.
A failed warmup invalidates the block even if the next job succeeds.
Each scheduled adapter trial must include its job inputs, even for
descriptive arms. Readers recompute the pairing digest from the recorded
inputs before accepting the count. Cold jobs require zero warmups. A warm
job with no warmups is descriptive and needs a recorded plan with zero
requested and verified. Missing evidence cannot establish that plan.
Two matched zero counts and a valid digest still leave a competitive warm
pair unprimed. The direct readers withhold the estimates and Standing.
Where cold executable cache conditioning was assigned, the recorded mode
and method must also agree. For a descriptive cell, the report retains
the invalidation, the later response and the measured
window. Even one invalid active block makes the cell's feasibility
unavailable and withholds its completion interval and per-result costs.
Direct and replayed JSON omit `completion_rate`, `view1_raw.throughput_verified_per_sec`
and `view1_raw.harmonic_mean_rate_per_sec`. The same rule omits
`descriptive_delivery.completion_rate` and `descriptive_delivery.delivered_per_sec`
for descriptive browser results. A failed job after valid preparation
still counts against completion and can produce a measured rate of zero.
An invalidated pair keeps the planned block count and each arm's
completed count. Neither arm receives a paired completion estimate,
Wilson interval, feasibility classification or ranking. An invalid
comparative trial also withholds the campaign's crawl targets. It cannot
remove just one rival and promote the next one.
An incompatible browser profile can warm its own descriptive row only
when the site and client both confirm delivery.

For fixed-rate work, a host, network or preparation failure in any
active block invalidates the rates for the whole window and every origin.
Keep the observed counts, pacing violations and resource totals. Leave
all costs per verified result unknown. If the ledger mixes runs or
misattributes a delivery, only the independent dispatch evidence remains
usable. Archived records do not affect the active window.

For publication, run `compare` with `--json <run>/report.json --ndjson <run>/trials.ndjson`.
Keep `trials.profiles.json` and `trials.claims.json` alongside both files.
`publish` also accepts `trials.json` in place of `trials.ndjson` and still
requires both predeclared files. Their names replace the ledger extension
with `.profiles.json` and `.claims.json`. Without a ledger, `compare` uses the
report stem for these files.
The selection includes each requested tool, scenario, build, guarantee and
lifecycle, even when the tool cannot run a single job. Its
`configuration_digests` identify the adapters and shared code on disk.
Strict runs check the registry path, exact manifest, lockfile and program
against the run commit before building and after the last block. Publication
checks the measured configuration digests and unsupported profiles against
that commit and the raw trials. Preserve the pre-run files independently to
detect replacement of all local copies. Redo checks both files, keeps the
site seed and changes the shuffle seed for each
generation. Without `--ndjson`, redo updates the original ledger atomically
and keeps all superseded attempts in it. A public comparison must reproduce
the plan from the accompanying evidence. Missing, duplicate or unplanned
pairs prevent confirmation.

- **Matched** compares a common result under the same task, guarantees,
  network profile, workload size, seed, timeout, worker ceiling and lifecycle.
  Where a rival has a lower ceiling, the reference runs at that ceiling too.
  Observed request counts and peak simultaneous requests describe site traffic.
  A configured worker limit does not establish observed parallelism.
- **Default** keeps scenario-specific constraints, including the requested
  fetch tier and pacing. These rows remain descriptive. The ledger records
  the reason for each exclusion. A missing lifecycle or build profile is
  reported as unsupported. No substitution is made.
- The compared unit is an end-to-end job. Cold jobs include process startup.
  A warm driver may recreate the engine or browser on each job. Browser
  comparisons require compatible boundaries and process start identities.
  An interrupted warm session or a cleanup failure stops the campaign.
  `compare` saves measured attempts in an invalidated `.partial.ndjson` file
  beside the ledger or, without a ledger, beside the report. If teardown
  fails after dispatch, the file includes that attempt, any response, site
  traffic and resource usage. The affected attempt or warm session earns
  no delivery credit. A discarded warmup never creates a measured attempt.
  `validate` keeps the checked jobs and stops before the next dispatch.
  A missing or malformed warm reply ends the session. A complete negative
  reply with successful cleanup allows another job. A cold driver that
  fails after returning a valid reply stops dispatch even when the reply
  was negative. A failed warm quit write fails shutdown even if the driver
  exits successfully.
- An adapter can return a complete reply before its worker exits. If
  the worker then fails to close, the adapter preserves the job evidence
  and sets the optional `teardown_error` string on that reply. The
  controller stops even if the reply claims success. A failure at final
  warm shutdown applies to all measured jobs from that session. It does
  not change a different allocator's results. Validation reports the
  combined cleanup diagnostics in `teardown_error`. The partial ledger
  retains a driver refusal, any mismatch observed by the site and any
  shutdown failure, even when all three occur on one job. A duplicate
  visit can hide a missing page in the request total. Use the site
  evidence available for that scenario, without inferring a site problem
  from missing client output. Compact site counters omit untouched hosts.
  An absent article host in a complete snapshot establishes zero visits.
  A missing count on a reported host leaves the evidence incomplete.
  Check the aggregate 200 visit digest and every reported host's 200 and
  301 visit digests before comparing counts. Each has 64 lowercase hex
  digits, including all zeros for no visits. Missing or malformed digests
  make the evidence ineligible, with no credit or false successes. A
  well-formed digest that contradicts the expected visits still counts
  as evidence of a mismatch. A host outside the scenario can transfer
  bytes without recording a visit. If it reports zero case and policy
  requests, both visit digests must be all zeros.
  The private handled client appends a close failure after `;` and a space
  when a job has already failed. The ledger reports that exact suffix
  once under shutdown and keeps the job error.
- First-party workers that close after each job get up to two seconds
  to exit after the final RPC or a complete handled reply. A matching
  rejection and a later exit failure are separate evidence. Each shutdown
  step gets at most half the remaining job timeout to leave time to reap
  the worker and return its evidence. Active work before delivery still
  has the original job timeout. A persistent warm engine closes when its
  session ends. The driver and its controller each allow up to two
  seconds from quit for native shutdown. Pipe reads run alongside the
  worker. After exit, each pending pipe read may use the smaller of
  80 ms and half the remaining budget to collect bytes already in flight.
  The Attached driver can report the exit status and the last 4 KiB of
  diagnostic output even when a duplicate writer remains open.
- The private TypeScript handler sends one JSON reply per job, up to
  64 MiB including the terminating newline. The cold Foxhound driver
  verifies the delivery and publishes it atomically in `--out` before
  waiting for Node to exit. It retains any bytes read ahead and checks
  the rest of stdout during shutdown. Additional non-whitespace bytes
  invalidate the job. The driver updates the reply atomically with
  any framing and exit errors, retaining the first delivery. A controller
  timeout or failed driver exit after the first write preserves the
  evidence and disqualifies the job. A partial reply cannot establish
  delivery.
- Cold drivers report survivors after process cleanup. At warm quit the
  controller also counts a driver that needs a forced stop and descendants
  still present after the grace period. A later successful cleanup does
  not erase those counts. The controller checks the service label after
  each cold attempt or warm session. The driver and the independent
  inspection can observe the same services. The controller adds the
  larger service count to the process count once per cleanup scope.
  Inspection continues across independent lookups after an error.
  Complete IDs from interrupted lists need independent confirmation
  of the object type, full ID and run label or membership in a known pod.
  Short and full IDs for the same object count once. A conflicting run
  label protects the member and every pod tied to it by a complete
  listing record or by inspection. A missing or contradictory parent
  in an inspection cannot erase earlier evidence of membership. When two
  full IDs share a prefix, a short listing can be disambiguated if both
  inspections confirm distinct members and the exact full parent IDs in
  their respective listings. An explicit full listing still counts as
  evidence of membership. If a complete member record from an interrupted
  pod listing remains unconfirmed, preserve the pod because removing it
  would remove the member too. An unterminated final record from that
  listing proves no membership. Other confirmed resources remain eligible
  for cleanup. An unavailable runtime or a failed inspection stops dispatch
  and preserves the known survivors and independent cleanup errors
  without adding an unobserved survivor.
- Ordinary failed results count against completion and consume their
  measured windows. A cold timeout
  without output, launch or site traffic earns zero delivery credit and
  counts as a missed block. HTTP requires a complete, empty site log.
  A cold process exiting with an error before any reply or activity also
  has no observed response cache. Its measured window, executable cache
  condition and correctness failure still count. Two different observed
  response caches always disqualify the pair.
  Contradictory claims, unobserved work and surviving descendants still
  fail verification.

| Workload | Required evidence and comparison scope |
|---|---|
| `raw`, `realistic` | Verify HTTP discovery and one materialized delivery per canonical page at the client. A client may report a declared redirect alias or omit redirect rows. The site independently verifies terminal responses, redirect sources and their multiplicities. Client status `0` means unknown and requires complete site confirmation. `realistic` uses at least seven pages. Selecting both names for the same graph schedules it once. |
| `polite` | The site checks that each origin supplied its own policy before protected work. Matched starts each job with an empty policy cache. Warm Default may reuse policies proved in the same process for less than 24 hours. |
| `handled` | Require one callback per page and the full set of 20 typed fields including absent values. Check the client's callback total, each delivered record by page and the independent site visits. The site cannot observe the client's individual callbacks. Include delivery to the consumer, any storage and reread, and teardown. |
| `extraction` | Compare the title and complete ordered text from the known template (`title`, `article.item > p`), excluding ads. Record the extraction method and format. Keep automatic extraction, service HTML and Collie's explicit browser URL list separate from the matched HTTP crawl. This workload does not test generalization to unseen layouts. |
| `rendered` | Verify each document, JavaScript marker, account, viewport, sandbox and isolation. Separate warm jobs with different engine or browser lifetimes. |
| `browser` | One navigation to `/plain`, the 150 required assets, the script's effect and the delivered text. Missing independent evidence cannot earn a success. |
| `collie` | Check the action plan and dispatch mode. Count individual gestures and check the effect or refusal independently for each task. Validation covers five of the 19 tasks in the comparison. For each arm, divide total wall time and CPU across attempts by verified tasks when the measurements are complete and at least one task is verified. Estimate Guard cost per action only within Collie for paired blocks with verified tasks and identical controls apart from Guard and force settings. Different gestures and audit windows make cross-tool timings descriptive only. |
| `auto`, `w8-antibot` | Report the single-product sampling control and the individual access tasks separately. Neither supports a general throughput claim. |

Service APIs, alternative engines and command or server interfaces carry
separate execution and delivery costs. Their descriptive observations stay in
the ledger. The Puppeteer compatibility entry resolves to the same arm as
Puppeteer. Its `collie` actions use Puppeteer's native `pierce/` CSS lookup
in the document and in open shadow roots. The first matching element still
receives the action. A click on a persistent duplicate fails the unique
target requirement, even when the input command completed.

The controller bounds every cold job from driver launch through exit.
A warm session has a separate readiness deadline. Each warm job starts
its clock before the controller sends the command. An unsolicited reply
invalidates the session. A pipe already closed before dispatch retains
its read or write failure.

For ordinary Matched jobs, Collie and rendered Foxhound set browser launch
and navigation to the job budget. Playwright and Puppeteer set launch and
navigation to the same value, as does Scrapy's Playwright handler.
Puppeteer also sets the protocol timeout. A per-command limit cannot
extend the end-to-end deadline. Action timeouts still apply to individual
gestures. All native first-party RPC reads in a Matched job share its
remaining time, including the first handshake and later result pages.
An unrelated frame cannot reset the countdown. Outside these jobs the
native driver retains its 60-second inactivity limit per line.

The Foxhound TypeScript handler sets the SDK connection timeout to the
Matched budget of the job opening the engine. A warm client reuses that
connection. The SDK's own 30-second close limit still applies. These
operations cover different intervals in different architectures.

Stagehand starts a fresh browser for each job, including jobs in
one warm driver. On Linux the adapter asks that Chrome process to shut down
its children before the SDK releases the browser. The job includes this
cleanup. A failed shutdown cannot earn a successful delivery. If the cold
driver itself observes the job deadline at the end of setup or cleanup,
it reports `ERR_STAGEHAND_DEADLINE` with phase `open` or `close` on stderr.
An external timeout may kill the process before it can reply.

Stagehand 4.4.0 separately limits local browser launch and client creation
to 60 seconds each. It also has shorter limits for some setup operations.
Its public options do not expose those launch and creation limits. If the
cold adapter exits with code 1 without a reply, the controller can retain
a small failure record alongside the missing-reply diagnostic. It lists
the phase, reason, whether the adapter observed the selected Chrome child
and whether cleanup also failed. A false `spawn_observed` means lack of
evidence. The diagnostic never establishes a launch, earns credit, extends
the deadline or triggers another attempt. The original failure phase
survives a second error during cleanup.

Spider's allocator variants have distinct identities. Only the
declared primary allocator for the workload can represent its Peak result in
the overall comparison. Spider uses its native Website crawler for `raw` and
`realistic`. Its `polite` and `handled` adapters schedule Spider Pages to
preserve per-origin policies and pending links within the same worker limit.

For direct cold `raw` trials on a strict Linux host, the runner requests
`POSIX_FADV_DONTNEED` for the launcher and, where applicable, the interpreter
or shipped executable. It records acceptance of the advisory. The kernel
does not guarantee physical eviction. The predeclared inputs and trial
receipt must agree on replay. A cold service or a warm driver has a separate
lifecycle.

Crawl targets use a publishable `strict-exclusive` cold `raw` comparison,
Peak × Matched, with `--network-profile none` and `--concurrency 16`.
At 1,000 pages, select the eligible primary rival with the shortest median
time from launch to the first document request admitted by the Proving ground.
Independently select the one with the highest median steady throughput.
The server's monotonic clock measures the 800 intervals between successful
document responses 100 and 900. A missing eligible observation withholds
the corresponding timing target. At 100, 1,000 and 10,000 pages, compare
the median measured by `xtask rss measure` against the fixed memory target.
A comparable Spider result at the same size tightens the target if lower.
For Spider, sum process-tree PSS at each sample, take each trial's peak sum,
then take the median across trials. Without comparable Spider data only
the fixed target applies.

Compute density uses decimal GB·s. Collect the whole process tree, including
the client and sidecars. Independent process peaks cannot establish a
simultaneous peak. Partial telemetry withholds the corresponding cost or
memory ranking. The reliability test applies the same failure threshold to
both arms. Report completion beside effects calculated on completed pairs.

`compare` embeds `goodfetch-bench/calibration.toml` at build time.
If calibration is unavailable or the block count falls short of the
calibrated or family minimum, Standings remain exploratory and
`targets_summary` has no measurements. Increasing `--blocks` alone cannot
remedy the pre-Baseline 0 default of `calibrated = false`.
A missing input or insufficient interval resolution leaves the reason in
the claim and withholds its verdict. An evaluated test can still be
inconclusive. The ordinal worst-rank label appears only if the ordinal
test ran. A reliability failure stops it early.

A previous release is a separate baseline of the same Product. It needs its
own tagged source and build identity, paired with the named candidate.
Its rows cannot win a competitor ranking. The current fixed-rate window,
deliveries, client work and costs exclude `@previous` rows, even when both
releases share a run ID. A harness correction cannot count the release it
corrects as a previous version.

### Native HTTP client evidence

Each native HTTP result for `raw`, `realistic`, `polite`, `handled` and
`extraction` includes `http_client`. Its `settings` record the actual worker
limit, page-attempt budget, request timeout, application and transport retry
limits, client and robots policy scopes, and initial document cache. The
request timeout applies to the client's request or hop. The controller also
bounds the whole job, including redirects and processing. The same number
of milliseconds does not make these intervals interchangeable.
Foxhound applies the Matched budget to both the response head and the
entire hop. Its HTTP controls stay unknown until the engine replies to the
crawl request. Preparation, process startup and a lost reply provide no
such evidence. A seed rejected by the engine retains the settings for that
job. A warm process cannot supply settings from an earlier job.
Crawlee Python shares its navigation budget with the robots
hook. Crawl4AI applies the full Matched request deadline without rounding
or adding shorter connect and read limits. The originating job clock
always limits the remaining time.

A verified Matched delivery requires the assigned worker and timeout limits,
no application retries, no known transport retry allowance, a client scoped
to the request or job, the assigned robots policy and no prepopulated response
cache. A fresh connection for each request uses `client_scope = "request"`.
Only the robots policy can be `disabled` for a matched HTTP delivery.
An unavailable transport retry ceiling remains unknown. For example, Spider
disables the reqwest retry policy, but its pool can still retry a cancelled
checkout. Spider, Foxhound and Colly report an unknown transport limit.
Scrapy's Default transport can replay once per hop, so the limit for an
entire dispatch is unknown. Its Matched transport disables those replays.
Matched never credits extra page attempts as
more deliveries. The settings must be present for credit, including when the
ledger is read for publication or a release. Default keeps its own policy,
retry and timeout settings. Browser jobs, Collie's browser extraction and
separate services have different evidence.

- `page_attempts` counts admitted primary page dispatches when the adapter
  can observe them. It excludes policy lookups, redirect hops, internal
  transport retries and attempts denied by the client's page budget.
- `budget_rejections` counts those denials, when observable. A delivery
  limit does not establish a page-attempt budget. A known zero differs
  from an unavailable counter, recorded as `null`.
- `traffic` comes from the Proving ground. It includes requests that do
  not result in a delivered page. Handler calls and client deliveries are
  separate observations. None can recover the dispatches lost before arrival.

The five examples in `goodfetch-bench/scaffolds/` are serial. They declare
`max_concurrency = 1` for `raw` and `polite` and limit deliveries, leaving
the attempt budget unset. With seven raw pages the site sees eight requests
for seven dispatches because the seventh page moves once. A failed transfer,
HTTP 429 or a server error ends the job with its partial dispatch count.
The next link in the queue cannot replace that failure.

The cell summary reports each counter's total and number of contributing
jobs, and the set of observed settings. A partial sum covers only those
jobs. A client disclosure is not an independent site witness. A successful
article check can coexist with incompatible client controls. This preserves
the content verdict while excluding that attempt from comparative credit.

### Isolated adapter tests

The Node and Python adapter tests that launch processes use
`goodfetch-test-env` to prepare a fresh home and a cleared child environment.
From the workspace root, run
`just _test-tools --tool test_env --tool scripted_engine` and set
`GOODFETCH_TEST_TOOLS` to the absolute path of `target/test-tools.json`.
The Foxhound SDK checks use the scripted engine for protocol replies.
Use the frozen workspace and selected adapter installs. For browser tests,
set `CHROME_BIN` to the canonical Chrome executable. Keep crash detection
enabled during teardown.

- Use Node 24 for the adapter checks. For example, run
  `node --test goodfetch-bench/competitors/crawlee-js/adapter.test.mjs`.
- In each of `goodfetch-bench/competitors/{crawl4ai,crawlee-py,scrapling,scrapy}`,
  run `uv run --offline --no-sync python ../../scaffolds/python/http_adapter_checks.py`.
  In the Scrapy directory, also run `uv run --offline --no-sync python adapter_checks.py`.

### Publishing benchmark and comparison runs

Published benchmark results and comparison reports are committed to the main repository by `goodfetch-bench publish` ([ADR 0025](../adr/0025-benchmark-per-verified-result-on-the-proving-ground.md), [ADR 0032](../adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md), [ADR 0094](../adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md), [ADR 0097](../adr/0097-one-docs-site-renders-each-products-section-from-one-source-and-neither-product-leads-with-access.md); `#2452`, `#179`):

1. **Pin competitors before a version's run:** Before running a minor or major version's comparison campaign, bump each external competitor in `goodfetch-bench/competitors/<name>/` to its latest stable release and commit the updated lockfile.
2. **Run in `strict-exclusive` mode on a named machine.** Publication requires `publishable = true`, a calibrated host configuration, a complete named two-tier `HostIdentity` and competitor versions matching the lockfiles at the run's commit. `goodfetch-bench publish` recomputes Standings and summary tables from the raw trials.
   - Each comparative cell needs at least the largest of `--min-blocks` (minimum accepted value 5), calibrated `B` (at least 12) and `ceil(log2(2m / alpha))` paired blocks, where `m` counts predeclared claims. For one claim at `alpha = 0.05`, only the resolution term is 6. Descriptive cells skip this floor and receive no Standing.
   - Check `same_work` and oracle evidence. A valid failed delivery counts against completion. A first-party correctness failure in a comparative cell blocks publication. A rival-only correctness failure can leave that rival ineligible while the run remains publishable.
3. **Publish a minor/major version (`x.y.0`, including `0.y.0` previews):**
   - `goodfetch-bench publish --run-dir <run-folder> --version <x.y.0>`
   - Refuses patch versions (`x.y.z` with `z != 0`) and nightlies, writing nothing.
   - Accepts a run on the version's tagged commit (`v<x.y.0>`) or a commit differing only in harness files (`goodfetch-bench/`), annotating the latter as a dated harness correction with its commit or pull-request link; refuses any other file diff.
   - Writes small committed files (`summary.json`, `verdicts.json`, `configurations.json`, `release-assets.json`, `compare/report.md`, `compare/report.json`, `compare/trials.json`) under `bench/results/<version>/` with every cell and every Standing (losses and inconclusive included; no flag selects cells) and each result naming its Product (`Goodfetch Collie`, `Goodfetch Foxhound`).
4. **Publish an owner-requested inter-version run:**
   - `goodfetch-bench publish --run-dir <run-folder> --commit <sha>`
   - Verifies `<sha>` is on public `main` and writes to `bench/results/<date>-<commit>/compare/`. Omitting both `--version` and `--commit` refuses and writes nothing.
5. **The 14-day maintainer review window follows `bench/review-windows.toml`.**
   - Publication of the entire first report waits for a recorded public repository date and 14 full days. A requested publication date later than the current UTC day is invalid.
   - Each external competitor's crawl program and settings (excluding version bumps and lockfiles) are hashed to a canonical `sha256:<hex>` digest.
   - Rows whose digest has no announcement entry read `held: not announced`; rows announced less than 14 days ago (counted no earlier than `repository_public_date`) read `held until <YYYY-MM-DD>: maintainers' review`.
   - A version bump alone changes no digest and opens no new window. A maintainer correction needs a recorded announcement and preserves any remaining review period. Running `goodfetch-bench publish` again after the deadline fills the held rows from the same run.
6. **Redacted release assets and Benchmarks docs page:**
   - Raw trials, redacted traces, and Callgrind outputs are scrubbed of credentials, tokens, cookies, personal home paths, and email addresses, staged under `target/bench-release-assets/<folder>/` (or `--assets-out`), and linked by SHA-256 digest in `release-assets.json` and `compare/report.md` rather than committed to Git.
   - During a hold, name a trace or Callgrind file `<arm>.<ext>` or `<arm>-raw.<ext>` for one disclosed arm. Files with ambiguous ownership or a reference to a held arm stay out. Use an empty asset directory if an earlier edition contains traces that must now be withheld.
   - Every successful publish regenerates `docs/root/benchmarks.md` (`goodfetch.dev/docs/benchmarks`), listing all dated results and comparison reports newest-first with Products reached, machine, links, and correction instructions.
