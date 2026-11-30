---
name: quiet-benchmarking
description: "Apply whenever running, planning, or triaging timed benchmarks, comparison runs, or host-metrology workloads in Goodfetch. Enforces exclusive host locking, strict-exclusive vs dev-isolated execution classes, quiet-host verification, and fail-closed error handling."
---

# Quiet Benchmarking

Follow the host contract in [`docs/testing/benchmarking-host-contract.md`](../../../docs/testing/benchmarking-host-contract.md) (ADRs 0025, 0071, 0087, 0134) whenever running or orchestrating benchmarks.

## 1. Acquire the exclusive host lock

- Never run a timed benchmark concurrently with builds, merge gates (`just merge`), test suites, or other agents on the same machine.
- Acquire the OS-backed exclusive lock through `goodfetch-bench`'s `HostLockManager::acquire` (safe `std::fs::File::try_lock()` backed by `flock` on Linux/macOS and `LockFileEx` on Windows, with holder metadata in companion `<lock_path>.holder`).
- If acquisition returns `HostError::HostLockHeld`, report the holder (`pid=<pid> owner=<owner_label>`) and wait or stop. Never remove the lock file, open a second lock path, or run unlocked.

## 2. Choose the execution class explicitly

- **`strict-exclusive`** — required for Layer 2 validation, Layer 3 comparison runs, Baseline 0, and any report that may be published or cited for Standing (`ahead` / `behind` / `equivalent` / `inconclusive` / `unreliable`). Uses the exclusive lock, full CPU/memory/I/O/thermal calm checks once per block, and disjoint Proving ground vs tool core isolation.
- **`dev-isolated`** — explicit opt-in for Layer 1 rapid iteration only.
  - Deterministic counted runs (`WorkloadKind::DeterministicCounted`: Callgrind instructions, DHAT allocations, counted-work rows) run with `0 s` quiet-wait sleep.
  - Quick wall-time iterations (`WorkloadKind::TimedWall`) require explicit `reserved_quiet_cores` (empty reserved cores fail closed) and still enforce reserved-core idle (`HostBackend::probe_reserved_cores`) and disk-busy checks.
  - Always stamps `execution_class = "dev-isolated"` and `publishable = false`. Never promote or relabel a `dev-isolated` artifact as publishable.

## 3. Verify a quiet host before timed measurements

- Before launching timed workloads, confirm no background `cargo` builds, `just merge` gates, fuzzers, or sibling agents are competing for CPU, memory, or disk I/O.
- Run `HostBackend::probe` (or `HostBackend::probe_reserved_cores` for `dev-isolated` timed wall runs) with `evaluate_block_start` once per block, and `evaluate_mid_block_breach` on mid/post-block samples, rather than adding ad-hoc sleeps between trials.
- Confirm the active `HostIdentity` card (`HostBackend::build_identity`) records honest build disclosures (profile, PGO status and training workloads, symbol ordering, allocator, THP state) and honest OS isolation capabilities (`linux_cgroup_cpuset`, `windows_hard_affinity`, or `best_effort_qos` on macOS).
- Respect the zero-spend rule (ADR 0076): never provision paid cloud hosts or enable scheduled benchmark cron schedules.

## 4. Handle fail-closed diagnostics without overriding or silent retries

- **`invalidated_host` (`HostError::InvalidatedHost`, `HostError::QuietWindowExpired`):**
  - Stop and surface the exact breaching readings (CPU idle, PSI, memory, disk busy, thermal throttling, or unreadable mandatory telemetry).
  - Do not lower `QuietThresholds`, do not suppress the status tag, and do not silently retry in a loop until a noisy sample passes.
  - Ensure `invalidated_host` and `publishable = false` remain propagated to every derived report view (`DerivedViewEnvelope`).
- **`unsupported_on_os` (`HostError::UnsupportedOnOs`):**
  - When `--page-cache cold`, `--netem`, or Linux core pinning without `cgroup v2` is unavailable, stop and report the exact missing capability.
  - Do not substitute a weaker mode silently. Either ask for or explicitly select the supported cross-platform mode (`--page-cache warm`, Proving ground user-space shaper), or run the strict mode on a Linux host that provides it.
