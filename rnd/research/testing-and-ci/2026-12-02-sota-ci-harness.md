# State-of-the-Art CI & Test Harness Research (2026-12-02)

External research synthesis for Goodfetch's modular, resumable 0 € 32-vCPU Linux harness (verified against primary docs + exact pinned workspace versions: `cargo-nextest 0.9.150`, `cargo-insta 1.49.0`, `vitest 5.0.5`, `@playwright/test 1.64.1`, `pytest 9.1.1`, `pytest-xdist 3.8.0`; respecting ADR 0064 zero-retry/order-seed/narrowing-var locks & ADR 0135 signed `goodfetch-gate-runs/`).

**Baseline already in Goodfetch (not repeated below):** `mold`, `split-debuginfo="unpacked"`, `lto="off"`, `debug=false` on deps/build-override, `opt-level=3` hot deps, `workspace_hack`, `sccache`, `test-groups` + `threads-required="num-test-threads"`, declarative tier profiles, `INSTA_SNAPSHOT_REFERENCES_FILE` + `xtask gate shards`, `dag_exec.rs` `TokenPool` + `cgroup v2`, and `vitest --changed` / `playwright --only-changed`.

---

### 1. `cargo-nextest 0.9.150` + `cargo-insta 1.49.0` (Highest-Leverage Unexploited Wins)
1. **Zero-archive "Build Once, Execute Many" on the local Linux box (`--binaries-metadata` + `--cargo-metadata`, zero tar/zstd):**
   - Instead of re-invoking `cargo` (or `cargo insta test`) per T2 8-crate chunk, tier (`hermetic`/`smoke`/`browser`), or stress iteration (`--stress-count=1`), build **once** and emit metadata:
     - `cargo nextest list --list-type binaries-only --message-format json --workspace ... > binaries-metadata.json`
     - `cargo metadata --format-version 1 > cargo-metadata.json` *(omit `--no-deps` so `deps()`/`rdeps()` filtersets keep full `resolve` graph!)*
   - Execute every chunk, stress iteration, and exact-resume pass via `cargo-nextest nextest run --binaries-metadata <path> --cargo-metadata <path>` (zero `cargo` invocation, zero `Cargo.lock` contention, zero tar/zstd overhead vs `--archive-file`). Add `--workspace-remap` / `--target-dir-remap` / `--build-dir-remap` only if relocating across worktrees.
2. **Dynamic LPT (Longest Processing Time) straggler scheduling via `priority` (`-100..=100`) + `--tool-config-file <TOOL:ABS_PATH>`:**
   - `.config/nextest.toml` currently has **zero `priority` overrides**. Nextest evaluates overrides per-setting (`repo config > --tool-config-file > default`); because `.config/nextest.toml` leaves `priority` unset, `xtask` can synthesize an ephemeral TOML from historical `GOODFETCH_RESULTS_DIR/index.jsonl` durations (e.g., >30s & `threads-required="num-test-threads"` / `browser-fleet` / `compile-fail` at `priority = 100`, 10–30s at `priority = 50`) and pass `--tool-config-file goodfetch:/abs/path/lpt.toml` without touching tracked `.config/nextest.toml`. Eliminates tail stragglers inside every chunk & T3 run.
3. **Mid-chunk circuit breaking & exact per-test journaling (`--max-fail <N[:MODE]>` + `libtest-json-plus` + `-R/--rerun`):**
   - Verified in `0.9.150`: `--max-fail N:immediate` (or `:wait`, since `0.9.111`) stops a broken chunk immediately instead of waiting for all 8 crates to finish (set `N = 16 + waived_known_failures_in_chunk` so `known-failures.toml` never false-trips).
   - Verified in `0.9.150`: `NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo-nextest nextest run --message-format libtest-json-plus --message-format-version <ver>` streams per-test pass/fail/duration/stress-index events in real time → enables live `known-failures.toml`-aware circuit breaking AND **per-test** resume journaling (resume ONLY unrun tests via `-E 'binary_id(=pkg::it) & (test(=a) | test(=b))'`).
   - Built-in `record` + `-R <run-id|latest>` (`0.9.150`) & Perfetto trace export (`cargo nextest store`): useful for local T0 debugging & straggler flamegraphs. **ADR 0064 lock:** NEVER use `-R` in a gate to rerun *failed* tests; resume ONLY *unrun/cancelled* tests after infra halt, and never feed untrusted `.zip` recordings to `-R` (GHSA-vc25-qg58-w57c patched in `0.9.150`, hardened in `0.9.151`/`0.9.152`).
   - Partitioning: `--partition hash:M/N` (stable hash, preferred over legacy `count:M/N`) and `--partition slice:M/N` (round-robin across binaries); `--stress-count <N>` + `--stress-duration <DUR>` (e.g. cap runaway stress windows).
4. **Decoupling `cargo-insta 1.49.0` from per-chunk execution:**
   - Never invoke `cargo insta test` per chunk (re-invokes cargo, runs doctests unless `--disable-nextest-doctest`, and breaks `--unreferenced reject` on partial runs).
   - Run prebuilt chunks directly via `cargo-nextest nextest run --binaries-metadata ...` with `INSTA_UPDATE=no` + `INSTA_SNAPSHOT_REFERENCES_FILE=<chunk-refs.txt>` (and `INSTA_PENDING_DIR=<tmp>` if read-only tree), persist each green crate's referenced-snapshot set beside its signed verdict, union fresh + cached refs, and run `xtask gate shards` unreferenced check **once** over the merged set.

---

### 2. Vitest 5.0.5, Playwright 1.64.1, and Pytest 9.1.1 / xdist 3.8.0 (Exact Resume & Speed)
- **Vitest `5.0.5`** (no native `--test-list` CLI flag; `-t` is a JS RegExp with metacharacter/substring traps):
  - **Exact resume:** Prefer positional **`file:line`** filters (`vitest run path/a.test.ts:42 path/b.test.ts:108`, Vitest 3+) OR explicit file paths + regex-escaped anchored `-t '^(exact full name 1|exact full name 2)$'`, paired with **`--experimental.preParse`** (verified in `5.0.5`: parses specs upfront so non-matching files aren't executed).
  - **Dynamic TIA:** **`--experimental.recordDependencies`** (verified in `5.0.5`): records runtime-loaded modules per test file into cache so `--changed` / `--related` catches dynamic `import()` and fixture JSON reads that static AST graphs miss (fail-closed: files without a record always run).
  - **Caching & startup:** `--fsModuleCache` (on by default in `5.0.5`, stored in `node_modules/.vitest-cache`) and `--sharedViteServer` (default `true`): preserve `.vitest-cache` across clean worktree resets (invalidate on lockfile/config hash, don't blindly wipe). Use `--experimental.diagnostics` + `--experimental.importDurations` to spot slow barrel imports; evaluate **`--pool=vmThreads` + `--vmMemoryLimit`** for the pure Node `unit` project only (keep `forks` for native addons / `detectAsyncLeaks`).
  - **LPT ordering & sharding:** Custom `sequence.sequencer` (`BaseSequencer` subclass) sorting *files* descending by historical `index.jsonl` duration while keeping `sequence.shuffle.tests: true` + `sequence.seed` intact (ADR 0064 compliant!); `--shard=M/N --reporter=blob` + `--mergeReports`, `--bail <N>`, `--silent=passed-only`.
- **Playwright `1.64.1`:**
  - **Exact resume & exclusion (zero regex traps!):** **`--test-list <file>`** and **`--test-list-invert <file>`** (verified in `1.64.1`; plain-text format matching `playwright test --list`, supports `#` comments, ignores line/col). Solves `ARG_MAX` and `--grep-invert` escaping bugs for both exact unrun-test resume and quarantine/cache exclusion.
  - **Local T0 only:** `--last-failed --last-failed-file <path>` (NEVER in merge gates per ADR 0064).
  - **Sharding & profiling:** `--shard=M/N --reporter=blob` + `playwright merge-reports <dir>`, `--add-reporter` (keeps JUnit while adding `blob`/`perfetto`), **`--reporter=perfetto`** (verified in `1.64.1` for browser/fixture flamegraphs), `--max-failures <N>`.
  - **Fixture pooling:** Built-in `browser` fixture is already worker-scoped (isolated `BrowserContext` per test); hoist expensive local servers/auth setup into `{ scope: 'worker' }` fixtures + `storageState`.
- **Pytest `9.1.1` + `pytest-xdist 3.8.0`:**
  - **Exact resume (zero `ARG_MAX` / `-k` traps):** Native **`@file` argsfile** (since pytest 8.2, verified in `9.1.1`): write exact collected nodeids (`path/test_a.py::Cls::test_fn[p]`) one per line and run `pytest @unrun-nodeids.txt`.
  - **Isolated cache:** `-o cache_dir=<worktree-or-run-dir>` + `--lf --lfnf=none` (critical: `--lfnf=none` prevents silently running the *entire* suite when 0 failures are cached; T0/unrun-only, never retry).
  - **xdist scheduling & cgroup v2:** **`--dist=worksteal`** eliminates tail stragglers on stateless suites, *but* breaks worker-affinity reproducibility under `pytest-randomly`; use **`--dist=loadscope --no-loadscope-reorder`** (or `--dist=loadgroup` with `@pytest.mark.xdist_group`) where module/session fixtures or deterministic `pytest-randomly` order matter. Always pass explicit `-n <budget_workers>` + `PYTHON_CPU_COUNT=<N>` (Python 3.13+) so `xdist` never over-subscribes to 32 host vCPUs inside a constrained `cgroup v2`.
  - **Cross-worker fixture pooling:** Use `pytest-xdist`'s official `FileLock` pattern under `tmp_path_factory.getbasetemp().parent` so session-scoped fixtures initialize once across `gw0..gwN`.

---

### 3. Content-Addressed Test Caching & Fine-Grained TIA (Bazel / Buck2 / Turborepo / Meta / Google Lessons)
1. **Binary-level (`binary_id`) vs. Crate-level Hashing (Rust):**
   - Crate-level source hashing over-invalidates when a shared dep edits comments, dead code, or another crate's private module, or when a crate has both `lib` unit tests and multiple `tests/it` binaries.
   - **SOTA on a single Linux host (Bazel/Buck2 test-action model):** Build once, then compute a fast BLAKE3 **`content_key`** per compiled test binary (`binary_id` from `binaries-metadata.json`):
     `content_key = BLAKE3(ELF_bytes_stripped_of_non_det_paths || dynamic_libs_from_ldd || declared_runtime_env_allowlist || sorted_runtime_fixture_digests || host_fingerprint || runner_flags || order_seed || known_failures_digest)`
   - **Why binary hashing beats source-only hashing:** Automatically skips re-running unchanged downstream test binaries when a dependency edit produces identical machine code (or only touches unreferenced items / docs / other targets), AND catches compiler/rustc/feature-unification/proc-macro changes automatically because they change the ELF bytes!
   - **Crucial catch (`.d` dep-info & `build.rs` limits):** `rustc --emit=dep-info` tracks `include_bytes!`/`include_str!`, and unstable `proc_macro::tracked_env`/`tracked_path` aren't universal; `build.rs` dynamic `rerun-if-env-changed` and runtime `std::fs::read(...)` fixtures (like `test-support/fixtures/`, `pins.json`, `ci/known-failures.toml`, `.snap` files!) do **NOT** appear in the ELF or `.d` files! Therefore `content_key` MUST fold in:
     1. Exact BLAKE3 of every runtime fixture/snapshot dir mapped to that binary (keep Goodfetch's fail-closed literal/fixture map + `known-failures.toml` hash).
     2. Explicit allowlisted runtime env vars (Turborepo "Strict Mode" principle — never `passThroughEnv` anything that affects assertions, never hash ephemeral vars like `PWD`/`TMPDIR`).
2. **Fine-Grained JS/TS & Python Caching:**
   - **JS/TS:** Combine Vitest `5.0.5` `--experimental.recordDependencies` (dynamic per-test-file module graph) + lockfile/config/runtime-env digest to cache green test *files* (when `sequence.shuffle.files` is off and per-file isolation is on) or package chunks.
   - **Python:** Hash `uv.lock` + touched package AST/source closure + `conftest.py` chain + runtime fixtures + `GOODFETCH_ORDER_SEED`.
3. **Adaptive 32-vCPU Scheduling (Google TAP / Meta Buck2 / Tpx):**
   - Combine **LPT bin-packing** (historical `index.jsonl` durations, descending) across nextest `priority`, Vitest `BaseSequencer`, and `dag_exec.rs` step dispatch so the longest poles start at `t=0`.
   - Keep **one build phase → fan-out execution** (`--binaries-metadata`), and size runner concurrency from `cgroup v2` live CPU/RAM quota (`AllowedCPUs`, `MemoryHigh`) + PSI (`memory.pressure` / `io.pressure` on Linux!) to dynamically throttle new Chromium/container spawns before OOM/governor shedding triggers.

---

### 4. Pitfalls & Anti-Patterns to Explicitly AVOID
1. **Flake Masking / Silent Retries (ADR 0064 violation):**
   - NEVER use `cargo nextest run -R`, `playwright --last-failed`, or `pytest --lf` to re-execute *failed* tests on the same tree and flip a red gate green. Resumability may ONLY skip *already-green* units (under identical `content_key` + signed verdict) and execute *never-run/halted* units; any failed test taints its unit red until the code/tree changes.
   - NEVER drop `order_seed` from the cache key for Vitest/Playwright/Pytest when reusing across trees/seeds (preserves ADR 0064's same-tree deterministic order guarantee).
2. **Cache Poisoning / Unsound `content_key`s:**
   - **Runtime reads invisible to ELF/`.d`:** Missing `.snap` files, `test-support/fixtures/`, `ci/known-failures.toml`, `quarantine.toml`, or `build.rs` `rerun-if-env-changed` env vars will yield false green hits. Fail closed whenever evidence/fixture mapping is missing.
   - **Absolute paths in `build.rs` / `OUT_DIR`:** Baking worktree paths into binaries ruins binary-hash reuse across worktrees (`--remap-path-prefix` or fixed gate worktree path mitigates this).
   - **Non-hermetic / durability tests:** Never apply `eatmydata`, `tmpfs` over durability/LazyFS/fsync tests, or `--no-isolate` on stateful Vitest tests; keep `detectAsyncLeaks` on `forks` pool.
3. **`cargo-insta` False-Positive Unreferenced Snapshots on Cached/Chunked Runs:**
   - Running `--unreferenced reject` when any crate/chunk/quarantined test is cached or skipped will reject valid `.snap` files belonging to skipped tests.
   - **Fix:** Store each crate's `INSTA_SNAPSHOT_REFERENCES_FILE` manifest alongside its signed green gate record (bound to the same `content_key` + `.snap` tree hash), union fresh + cached manifests, and validate orphans **once** at gate end (still downgrading to `warn` while `quarantine.toml` is non-empty).
4. **Runner-Specific Traps:**
   - `pytest --lf` without `--lfnf=none` silently re-runs the entire suite when 0 failures exist.
   - `pytest-xdist --dist=worksteal` breaks `pytest-randomly` worker-order determinism; `-n auto` inside Linux `cgroup v2` over-subscribes without `PYTHON_CPU_COUNT` / explicit `-n`.
   - `vitest -t` without regex escaping + `^...$` anchoring causes silent over-matching or syntax errors on test names containing `()[]+.$`.
   - `cargo nextest run --max-fail N` without accounting for `known-failures.toml` waived tests trips the circuit breaker early on already-waived reds.
   - Trusting external/untrusted nextest `.zip` recordings with `-R` (GHSA-vc25-qg58-w57c).

---

### Primary Sources Consulted
- `nexte.st`: Archiving & reusing builds (`--binaries-metadata`, `--cargo-metadata`, `--list-type binaries-only`), Filtersets DSL, Test priorities & `--tool-config-file` precedence, `--max-fail` (`wait`/`immediate`), Record/Replay/Rerun (`-R`, `store`, Perfetto), `libtest-json-plus`, GHSA-vc25-qg58-w57c (`0.9.150`–`0.9.152`).
- `insta.rs` / `docs.rs`: `INSTA_UPDATE`, `INSTA_UNREFERENCED`, `INSTA_PENDING_DIR`, `INSTA_SNAPSHOT_REFERENCES_FILE`, `cargo-insta 1.49.0` `--test-runner nextest`.
- `vitest.dev` (+ installed `vitest 5.0.5` CLI): `file:line`, `--experimental.preParse`, `--experimental.recordDependencies`, `--fsModuleCache`, `--sharedViteServer`, `vmThreads`, `BaseSequencer`, `--reporter=blob` / `--mergeReports`.
- `playwright.dev` (+ installed `playwright 1.64.1` CLI): `--test-list`, `--test-list-invert`, `--last-failed-file`, `--only-changed`, `--reporter=blob` / `perfetto`, `merge-reports`, worker-scoped fixtures.
- `docs.pytest.org` / `pytest-xdist` (+ installed `pytest 9.1.1` / `xdist 3.8.0`): `@file` (8.2+), `--lf`/`--lfnf=none`, `-o cache_dir`, `--dist=worksteal`/`loadscope`/`--no-loadscope-reorder`/`loadgroup`, `FileLock` shared session fixtures, Python 3.13 `PYTHON_CPU_COUNT` cgroup interaction.
- Build/CI SOTA: Rust `rustc --emit=dep-info` & `build.rs` `rerun-if-env-changed` / `proc_macro::tracked_env`, Bazel/Buck2 content-addressed test action hashing & `Tpx`, Turborepo/Nx strict env hashing (`env` vs `passThroughEnv`), Meta Predictive Test Selection & LPT makespan scheduling.
