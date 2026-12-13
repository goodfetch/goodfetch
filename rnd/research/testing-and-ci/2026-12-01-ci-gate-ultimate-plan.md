# Goodfetch Merge Gate & Test Harness — Ultimate Consolidated Plan (2026-12-01)

> **Status:** Owner-approved (`P1`–`P10`, `P13`, and host `sweep-superseded.py` fix approved 2026-12-01 ~23:02 UTC). Supersedes the earlier 2026-12-01 CI gate optimization research draft (Report C) and reconciles the 2026-12-01 Consolidated Review (A/B/C) with **15 live controlled measurements on the idle Hetzner CCX53 host** (`73c825e7cb`, 32 vCPU / 122 GiB RAM, `systemd-run --user --scope` cgroup v2 `0-11` and `0-27`).

---

## 1. Approved Owner Decisions (2026-12-01)

| ID | Decision | Approved | Notes |
|---|---|---|---|
| **Host fix** | Guard `merge-gate/target/debug/deps` behind `if not gate_running():` in the host target-sweep script (`sweep-superseded.py`) | **Applied** (2026-12-01) | Eliminates hourly `:41` deletion of live test executables during gates (proven cause of PR `#4296` `stress` ENOENT crash at `17:41:14Z`). |
| **P1 + P2** | Extend `--observe-t2` specifically through `S-A`, `S-B`, `S-C` until first strict green T2; restrict `--observe-t2` to JUnit test failures recorded as `waived` (crashes, circuit breaker halts, non-JUnit failures, policy guards, `stress`, formal steps stay blocking `fail`, and `waived` is never reusable by strict `verify`). | **Approved** | Update ADR 0135 in `S-C`. |
| **P3** | Run first manual `just t3-run` on `main` after `S-C` reaches strict T2 green, exempting it once from zone blocking to establish the T3 baseline and cadence. | **Approved** | Owner action post-`S-C`. |
| **P4 + P6** | Keep `target/docs-samples` across gates (selective mtime-preserving extraction) and compile T2 Rust tests once with unified `--workspace` + `-E` filtersets instead of `-p` chunks. | **Approved** | Eliminates `188.7 s`+ of `-p <-> --workspace` `goodfetch-dev-workspace-hack` ping-pong + `stress` rebuilds. |
| **P5** | Regenerate `just codegen` at merge lead-in only when both sides touched a codegen input or a conflict was settled. | **Approved** | Replay of 224 merges since 2026-11-20: **`0 / 224`** had both sides touching codegen inputs (`131` one side, `93` neither). |
| **P7 + P8 + P13** | Launch-time elastic cgroup sizing (12c shared <-> 24–28c idle, zero hardcoded host constants); single keep-going `cross-compile + lint` stage; version gate build environment (`mold`, `CARGO_INCREMENTAL=0`, `line-tables-only`, etc.) in git. | **Approved** | Portable across laptop / Linux cgroup v2 / GitHub Actions. |
| **P9 + P10** | Content-keyed per-page signed cache (`N3` + `N4`) for Playwright `axe` sweep (page-keyed order seed); enable site build + links + incremental `axe` in `gate=docs` / `T1` **only after `N4` lands**. | **Approved** | Replay of 224 merges: whole-site key (`N3`) hits only `23.2%`, while per-page key (`N4`) covers `98.2%` of PRs (`website/src/` changed in only `1.8%`); Docusaurus build proven 100% bit-for-bit deterministic (`3,320/3,320`). |
| **Docs bundler** | Keep Webpack for Docusaurus (`48.8 s`); revisit `@docusaurus/faster` after Wave 5 (`#4298`). | **Approved** | Bisected: `swcJsLoader: true` causes React `#418` hydration mismatch with React `19.3.1`; safe subset without `swcJsLoader` saves only `15 s` (`33.8 s`). |
| **Dead code** | `fallow 3.52.0` + `knip 6.50.0` installed on-demand in `~/.local/bin/` (out of repo & out of gate). | **Done** | Used strictly on demand (`fallow check` runs in `1.13 s`). |

---

## 2. Measured Calm-Hetzner Telemetry (`73c825e7cb`, 2026-12-01)

| Benchmark | Baseline / Cold | Calm Hetzner Measured | Key Takeaway |
|---|---:|---:|---|
| `linux-musl` warm target kept (`B2`) | `133–140 s` | **`7.4 s`** | `-133 s` |
| `windows` Podman warm target kept (`B2`) | `244 s` | **`7.9 s`** | `-236 s`; Podman verified 100% inside gate systemd cgroup v2 |
| `ci/clippy-excluded.sh` warm target kept (`B2`) | `113 s` | **`1.5 s`** | `-111 s` (`-480 s = -8.0 min` total from keeping 3 dirs!) |
| `-p <8 crates>` on warm `--workspace` target (`B6`) | assumed `60–100 s` | **`137.3 s`** + **`51.4 s`** back to `--workspace` | `188.7 s` (`3.1 m`) wasted on 1 round-trip; `nextest --workspace -E` = **`1.62 s`** |
| `cargo run --bin xtask` vs direct binary (`B7`) | — | `574 ms` (shim) / `462 ms` (real) vs **`19 ms`** | `~21 s` in `lint`, `~70 s` across gate |
| 7 heavy read-only `xtask` lint checks (`L1`) | `101.5 s` serial | **`20.7 s`** parallel (12c) | **4.9x** (`-80.8 s`, `~98 s` w/ `sdk-api`) |
| Playwright `axe` 32 shards — `4w / 12c / trace=retain` | `1,108 s` (`18.5 m`) | `8.47/12 c`, `2.12 c/w`, `10.26 GiB` | Baseline |
| Playwright `axe` 32 shards — `4w / 12c / trace=off` | — | **`1,014 s` (`16.9 m`)**, `7.39 GiB` | **`-94 s` & `-2.9 GiB`** from `trace: "off"` alone (`N1b`) |
| Playwright `axe` 32 shards — **`6w / 12c / trace=off`** | — | **`851 s` (`14.2 m`)**, `10.75/12 c`, `10.01 GiB` | **12-core sweet spot** (`140 s` margin to 300s timeout) |
| Playwright `axe` 32 shards — `8w / 12c / trace=off` | — | `815 s` (`13.6 m`), `11.39/12 c`, `12.89 GiB` | Tighter timeout margin (`96 s`) |
| Playwright `axe` 32 shards — **`12w / 28c / trace=off`** | — | **`388 s` (`6.5 m`)**, `23.31/28 c`, `19.82 GiB` | **28-core elastic sweet spot (2.85x, -12.0 m!)** |
| Playwright `axe` 32 shards — `16w / 28c / trace=off` | — | `367 s` (`6.1 m`), `25.40/28 c`, `25.98 GiB` | `3.02x`, `rc=0` |
| Vitest (`sdks/typescript/collie/tests`, 52 files) | `4w/12c`: `83.0 s` (`3.62 c`) | `8w/12c`: **`63.2 s`** (`4.78 c`) · `12w/28c`: **`58.2 s`** (`5.30 c`) | `-24%` at 8w; tail-bound by 60–131s single files |
| `pytest` (`sdks/python/collie/tests`, 750 tests) | `4w/12c`: `202.6 s` (`4.54 c`) | `8w/12c`: **`142.7 s`** (`7.39 c`) · `12w/28c`: **`82.5 s`** (`12.06 c`) | `~1.0 c/worker`; overlaps cleanly with Playwright at `>= 20` cores |
| Docusaurus build determinism (Webpack) | — | **`48.8 s`**, `3,320/3,320` files **0 diff** | 100% bit-for-bit deterministic |

---

## 3. Five-Wave Execution Order

Strict serialization rule: specs touching `ci/pre-merge.sh`, `justfile`, `ci/keep-going.sh`, `ci/gate-host.sh`, or `xtask/src/gate/steps.rs` run **sequentially** (never overlapping on the same files):

1. **`R1` (standalone safety fix first)** — Add crate-to-package read edge in `xtask/src/affected/` so TS/Python SDK edits select Rust tests that read SDK files.
2. **Wave 1 — `S-A` "See the gate"** (`M1`–`M3`, `E1`–`E5`, `E6` shadow, `R2` Guard v2 across all forms, `B5` nextest pin alignment).
3. **Wave 2 — `S-B` "Stop redoing work"** (`B2` keep 3 Cargo profile dirs + stamps, `B1` single selective `docs-samples` extraction + stamped counts, **`B6` promoted here**: unified `--workspace -E` nextest + 1x tools/quarantine/doctests, `N1` merge dual `visitAll` + **`N1b`** `trace: "off"` on 32 axe shards, `B3` `child_cargo`, **`B7` promoted here**: single `xtask` binary per gate passed by path). **Measured savings: `-14 to -19 min` T2, `-7 to -8 min` T1.**
4. **Wave 3 — `S-C` "A true verdict"** (`E7` raw step outcomes + `waived` JUnit-only status + ADR 0135 update, `E6` active zero-test/listing guard, `E8` fix `head_order` + 300s timeout tests + triage remaining reds, `N2` skip duplicate Smoke halves, `E9` document T3 cadence + owner runs first `just t3-run`). **Ends `--observe-t2`.**
5. **Wave 4 — `S-D` "Scheduler & Elasticity" + `S-E` "Parallel Lint & Tracked Host"** (`S1` Rust portable budget module, `S2` explicit grant formulas `pw=clamp(cores/2,2,16)` / `vitest,pytest=clamp(cores*0.65,2,12)` / TLC/Miri/Loom grants, `S6` launch-time elastic sizing 12c <-> 24–28c, `L1` `xtask lint` parallel check table, `B8` skip merge `codegen` unless both sides touched input, `S3` token DAG in `xtask`, `S4` overlap Vitest/pytest with Playwright when `cores >= 20`, `P8` single keep-going `cross-compile + lint` stage without parallelizing `<8s` cross legs, `H1` tracked build env + `gate host-check --explain`).
6. **Wave 5 — `S-F` "Per-Page Docs Cache & Cost Tiers" + `S-G` "Selection & Modularity"** (after strict T2 + green T3: `N3` + `N4` signed per-page `axe` cache on deterministic build, `N5` `gate=docs`/`T1` site + links + incremental `axe`, `N7` member-scoped `orders_by_the_head` in T2 / full in T3, `N6` Vitest cost tags + build-closure triggers, `R4` `justfile` literal `import 'ci/just/*.just'` under Guard v2, `R3` per-unit ancestor lookup stopping on any non-pass/unclosed record, `R6` narrow `ci/egress/endpoints.toml` & `ci/deslop-please.allow`).

---

## 4. Defensible End-to-End Projections (Minutes)

| PR Archetype | Budget | Baseline | Post-Wave 2 | Post-Wave 3 | Post-Wave 4 | Post-Wave 5 |
|---|---|---:|---:|---:|---:|---:|
| **T1 `quick`** (non-docs) | 12c | 18–31 m | **10–14 m** | 10–14 m | **8–11 m** *(5–8 m @ 28c)* | **8–11 m** |
| **Worst-case T2** (full workspace) | 12c shared | **88–106 m** | **70–78 m** | **54–62 m** | **46–53 m** | **30–36 m** *(98% PRs)* |
| **Worst-case T2** (idle host) | **28c elastic** | 88–106 m | 70–78 m | 54–62 m | **24–31 m** | **17–23 m** *(<= 20m budget)* |
| **Leaf Rust PR** (1–2 crates, warm) | 12c shared | 64–71 m | 50–58 m | 44–50 m | **34–40 m** | **12–18 m** |
| **Leaf Rust PR** (idle host) | **28c elastic** | 64–71 m | 50–58 m | 44–50 m | **16–22 m** | **7–11 m** |
| **Docs-only PR** (`gate=docs`) | either | 1.2 m *(no axe)* | 1.0 m | 1.0 m | 0.8 m | **1.5–2.5 m** *(with `N4` axe)* |
| **`ci/just/dev.just` only** | either | 88–106 m | 70–78 m | 54–62 m | 24–53 m | **~1 m** |


---

## 5. Live GitHub Issue & Spec Map (Verified 2026-12-01 at `73c825e7cb`)

All 8 root items (`R1` + 7 specs `S-A` through `S-G`) and all **43 child tickets** (51 issues total, plus `#4298` for `@docusaurus/faster`) passed `xtask existing-code check` and `xtask load-proofs check` (exit code `0`), carry milestone `M7 Release & V1 Polish`, native sub-issue links, and native `blocked_by` edges.

| Order | Spec / Issue | Label | Sub-issues | Blocked By (native) | Tickets |
|---|---|---|---|---|---|
| **0 (Frontier)** | **#4299** (`R1`) | `ready-for-agent` | — | None | Standalone crate-to-package read edge in `xtask affected` |
| **1 (Wave 1)** | **#4300** (`S-A`) | `ready-for-agent` | 11 | `#4299` | `#4314` (`M1`), `#4317` (`M2`), `#4319` (`M3`), `#4320` (`E1`), `#4321` (`E2`), `#4322` (`E3`), `#4323` (`E4`), `#4324` (`E5`), `#4325` (`E6` shadow), `#4326` (`R2`), `#4327` (`B5`) |
| **2 (Wave 2)** | **#4301** (`S-B`) | `ready-for-agent` | 6 | `#4300` | `#4303` (`B2`), `#4304` (`B1`), `#4305` (`B3`), `#4307` (`B6`), `#4310` (`N1+N1b`), `#4311` (`B7`) |
| **3 (Wave 3)** | **#4302** (`S-C`) | `ready-for-agent` | 7 | `#4301` | `#4306` (`E7`), `#4308` (`E6` active), `#4309` (`N2`), `#4313` (`E8a`), `#4315` (`E8b`), `#4316` (`E9` repo), `#4318` (Owner `ready-for-human`: first manual `just t3-run`) |
| **4 (Wave 4A)** | **#4312** (`S-D`) | `ready-for-agent` | 6 | `#4302` | `#4328` (`S1`), `#4329` (`S2`), `#4330` (`S6`), `#4331` (`S3`), `#4332` (`P8`), `#4333` (`S4`) |
| **5 (Wave 4B)** | **#4334** (`S-E`) | `ready-for-agent` | 4 | `#4312` | `#4335` (`L1a`), `#4336` (`L1b`), `#4337` (`B8`), `#4338` (`H1`) |
| **6 (Wave 5A)** | **#4339** (`S-F`) | `ready-for-agent` | 4 | `#4334`, `#4318` | `#4340` (`N3`), `#4341` (`N4`), `#4344` (`N5`), `#4343` (`N6`, also blocked by `#4318`) |
| **7 (Wave 5B)** | **#4342** (`S-G`) | `ready-for-agent` | 5 | `#4339`, `#4318` | `#4345` (`N7`, also blocked by `#4318`), `#4346` (`R3`), `#4347` (`R4`, also blocked by `#4326`), `#4348` (`R6`), `#4349` (`R5`) |
| **Deferred** | **#4298** | `enhancement`, `needs-triage` | — | — | Consider `@docusaurus/faster` after Wave 5 (`N4` + `N5`) |
