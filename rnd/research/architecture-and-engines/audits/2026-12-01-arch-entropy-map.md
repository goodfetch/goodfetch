# Workspace Architecture & Entropy Map (2026-12-01)

Consolidated workspace-wide architecture, dependency graph, state-ownership, and structural-entropy map audited on 2026-12-01 against `origin/main` (`659ab8e9d5`, post-`#4287`/`#4288`) and cross-referenced against pending cleanup `PR #4290` (`8ff38ce0be`).

This document unifies the four partition maps produced during the Phase 1 architectural entropy sweep:

1. [Part 1 — Core Engine, Page & Collie](#part-1--core-engine-page--collie) (`goodfetch-protocol`, `goodfetch-engine`, `goodfetch-cdp`, `goodfetch-page`, `goodfetch-collie`, confinement & core primitives)
2. [Part 2 — Core Foxhound & Extractor](#part-2--core-foxhound--extractor) (`crates/foxhound/*` and `goodfetch-extractor`)
3. [Part 3 — SDKs, CLI, MCP & Adapters](#part-3--sdks-cli-mcp--adapters) (TypeScript/Python/Rust SDKs, MCP servers, AI SDK / framework adapters)
4. [Part 4 — Tooling & Harnesses](#part-4--tooling--harnesses) (`xtask/`, `goodfetch-test-support/`, `goodfetch-simulation/`, `proving-ground/`, `goodfetch-bench/`)

---

## Part 1 — Core Engine, Page & Collie

- **Baseline audited:** `origin/main` @ `659ab8e9d5` (includes `#4287` Spec `#4190` and `#4288` Spec `#4191`) cross-referenced against pending Phase 0 `PR #4290` (`origin/chore/deslop-and-lint-cleanup` @ `8ff38ce0be`) and `post-deslop-allow.json` so **zero work duplicates `#4290`**.
- **Scope:** Core named crates (`goodfetch-protocol`, `goodfetch-engine`, `goodfetch-cdp`, `goodfetch-page`, `goodfetch-collie`, `goodfetch-sandbox`, `goodfetch-confinement`) + directly owned core runtime/storage crates (`goodfetch-runtime`, `goodfetch-saved-file`, `goodfetch-counted-work`, `goodfetch-recording-gate`, `goodfetch-filter-broker`, `goodfetch-identity-profile`, `goodfetch-clean-up-rules`, `goodfetch-encoding`).
- **Policy frame:** `AGENTS.md` `pre-release` policy (delete dead shims, keep ADR 0030/0041/0047 contracts & real callers; leave pure DTO `goodfetch_protocol::plugin` untouched), 7 Engineering Properties + Deletion Test + anti-over-abstraction guardrail.

---

### 1. Architecture Map, Dependency Graph & State Ownership

#### 1A. Crate Inventory & Layering

| Layer | Crate | `.rs` Files (`src/`) | LOC (`src/`) | Primary Responsibility | Post-`#4290` Failures | Post-`#4290` Allowlist |
|---|---|---:|---:|---|---:|---:|
| **Wire Contracts** | `goodfetch-protocol` | 239 | 76,746 | Single source of truth for JSON-RPC operations, settings, errors, catalog, schemas, plugin DTOs (ADR 0038, 0095) | 1 *(DTO — DO NOT TOUCH)* | 1 *(catalog DTO)* |
| **Core Primitives** | `goodfetch-runtime` | 2 | 120 | Sole owner of Tokio `Runtime` construction (ADR 0060) | 0 | 0 |
| | `goodfetch-saved-file` | 4 | 644 | Canonical saved-file persistence shared by engine & client (ADR 0116) | 0 | 0 |
| | `goodfetch-counted-work` | 4 | 2,127 | Shared-path counted-work counters & `ParsedHtml` newtype (ADR 0140) | 0 | 0 |
| | `goodfetch-encoding` | 5 | 487 | Charset/encoding decode primitives | 0 | 0 |
| | `goodfetch-identity-profile` | 9 | 1,336 | Browser fingerprint/identity profile data | 0 | 0 |
| | `goodfetch-clean-up-rules` | 22 | 4,963 | Compiled Filter-list index, cosmetic & removal rules (ADR 0047) | 0 | 0 |
| **OS Confinement** | `goodfetch-confinement` | 36 | 10,964 | Cross-OS confinement (Linux userns/seccomp/Landlock, macOS `sandbox_init`, Windows Job/token), probes, attestation (ADR 0033) | 0 | 0 |
| | `goodfetch-sandbox` | 1 | 116 | Non-setuid Linux root-owned launcher binary (`main.rs`) invoking `goodfetch-confinement` | 0 | 0 |
| | `goodfetch-filter-broker` | 6 | 2,479 | Confined filter-rule broker over `confinement` + `protocol` | 0 | 0 |
| **CDP Transport** | `goodfetch-cdp` | 72 | 32,999 | CDP wire framing, `Connection::send_raw` (**C1**), typed failure translation (ADR 0127), generated CDP bindings | 0 | 2 *(generated)* |
| **Engine Runtime** | `goodfetch-engine` | 587 | 257,252 | RPC/framing/composition (**E1**), Daemon, `Runs` registry, `run_state` writer (**F2**), `audit` (**E2**), `ledger` (**E3**), `governor` (**E4**), `run_trace` (**E5**), `politeness` (**E6**), `live_view` (**C6**), `group` peering, `plugin_host`, `tasks`, `transport`, `EngineContext` | 0 | **85** |
| **Browser & Page** | `goodfetch-page` | 264 | 128,198 | Browser `pool` (**C7**), `sessions`, `cdp` driver/reads (**C2**), `guard` (**C3**), `recovery` (**C4**), `interception::pipeline` (**C5**), `egress_relay`, `hiding`, `pages` | **10** | **41** |
| **Test Adapter** | `goodfetch-recording-gate` | 1 | 353 | Dev-only `NavigationGate` / `LeaseCheck` / `ResponseObserver` test adapter (ADR 0125) | 0 | 0 |
| **Product Root** | `goodfetch-collie` | 90 | 26,816 | Collie composition root, CLI (`executable/`), linked Rust SDK (`linked/`) (ADR 0087) | 0 | 6 |

#### 1B. Directed Dependency Graph (Strict Acyclic Layering, Enforced by `xtask dependency-direction`)

```mermaid
flowchart TD
    proto[goodfetch-protocol]
    cw[goodfetch-counted-work]
    sf[goodfetch-saved-file]
    rt[goodfetch-runtime]
    idprof[goodfetch-identity-profile]
    enc[goodfetch-encoding]
    cur[goodfetch-clean-up-rules]
    conf[goodfetch-confinement]
    sbx[goodfetch-sandbox bin]
    fb[goodfetch-filter-broker]
    cdp[goodfetch-cdp]
    eng[goodfetch-engine]
    page[goodfetch-page]
    rec[goodfetch-recording-gate dev]
    collie[goodfetch-collie root]

    cur --> cw
    conf --> proto
    sbx --> conf
    sbx --> proto
    fb --> conf
    fb --> proto
    cdp --> cw
    eng --> proto
    eng --> conf
    eng --> cw
    eng --> sf
    page --> eng
    page --> cdp
    page --> proto
    page --> cw
    page --> cur
    page --> idprof
    rec --> page
    rec --> eng
    rec --> proto
    collie --> page
    collie --> eng
    collie --> conf
    collie --> proto
    collie --> rt
```

Key enforced architectural walls:
- **Zero Foxhound leakage:** None of these crates may name `crates/foxhound/*` or `goodfetch_protocol::foxhound` (`xtask dependency-direction`, ADR 0087).
- **CDP wall in `goodfetch-page`:** `[crates] goodfetch_cdp = ["cdp"]` in `crates/goodfetch-page/modules.toml` (ADR 0146) restricts production `goodfetch_cdp` imports strictly to `goodfetch-page/src/cdp/**`.
- **Single Tokio runtime & socket boundaries:** `goodfetch-runtime` alone constructs Tokio runtimes; `goodfetch-engine::transport` owns simulated sockets (ADR 0060); `goodfetch_engine::sync` owns panic-interruptible locks across all production crates (`xtask interrupted-locks`, ADR 0148).

#### 1C. State Ownership & Shared-Path Map (Run 1)

| Subsystem / State | Canonical Owner | Concurrency Model | Shared Path (ADR 0140) |
|---|---|---|---|
| Engine DI handles & peer traits | `goodfetch_engine::engine_context::EngineContext` | Immutable `Arc<Held>` + `Arc<Stores>` + 7 direct cloneable fields (see §2B) | Cross-cutting (`large_futures` sensitive) |
| Daemon lifecycle, connections, auth/setup | `goodfetch_engine::daemon::{Daemon, Shared}` | Single actor loop (`transition::engine`, ADR 0128) + `Arc<Shared>` read by `ConnectionSide` | **E1** (auth/setup lock-free check) |
| RPC dispatch & framing | `goodfetch_engine::{rpc, framing, composition}` | Per-connection task under `TaskOwner` | **E1** (1 decode, 0 deep copies; X41 on stdio) |
| Run registry & lifecycle | `goodfetch_engine::runs::{Registry, Runs, progress::Progress}` | Single registry actor (`transition`, ADR 0128) + `watch::Sender<Progressing>` | Orchestrates F2, E3, E5 |
| Run-state SQLite writer & open batches | `goodfetch_engine::run_state::{Writer, open_batch::Batching}` | Dedicated thread/actor (`tasks` blocking policy, ADR 0142) | **F2** (0 waits/txns in `batch`/`off`, 1 txn/batch) |
| Audit log, Usage ledger, Governor, Run trace, Politeness, Live view | `goodfetch_engine::{audit, ledger::charging, governor, run_trace, politeness, live_view}` | Single writer actor per store / sampler task / bounded channels | **E2**, **E3**, **E4**, **E5**, **E6**, **C6** |
| CDP connection & command log | `goodfetch_cdp::Connection::send_raw` | Actor reader/writer over pipe or loopback WS bridge | **C1** (1 encode, 1 send, 0 file opens) |
| Browser pool & Seat placement | `goodfetch_page::pool::{Pool, Seat, Place}` | `SyncMutex<Browsers>` + per-seat `Place` actor (`mpsc::Sender<PlaceCommand>`) | **C7** (0 pool walks, 0 cache digests, ≤1 ctx/session) |
| Session & page table, Spare/Hop reuse | `goodfetch_page::sessions::{Sessions, Session, SessionSpares, spare_store}` | `AsyncMutex<State>` + `Index` + `PageOwners` + per-session `SessionSpares`/`HopPages` | **C7** (release commands, reuse lifecycle) |
| Isolated worlds & OOPIF registry | `goodfetch_page::page_worlds::{PageWorlds, State}` | `sync::Mutex<State>` + single-flight `GuardCreator` (`watch`) | **C2** (≤1 world creation/doc/frame), **C3** (0 script resends) |
| Action guard & frame reads | `goodfetch_page::{guard, page_reads::Turn, cdp::reads::CdpPage}` | Pointer-lending `Turn` + cached `check.js` handle in `PageWorlds` | **C2**, **C3** |
| Navigation recovery & live hiding | `goodfetch_page::{recovery, hiding::{PageHiding, Sheets}, consent}` | Composed detection read + per-page `follow` loop (`FuturesUnordered`, 0 spawned tasks/event) | **C4** (≤2 reads, 0 compilations; X12 on provenance) |
| Request interception & egress relay | `goodfetch_page::{interception::pipeline::PageContext, egress_relay}` | Per-page/worker pipeline + TLS-mirroring `egress_relay` | **C5** (0 `Fetch` msgs when clean/relayed, 1 match/pause) |

---

### 2. Verified Entropy Findings & Deviations (Post-`#4290` Delta)

> **Deduplication verified against `PR #4290` (`git diff --stat origin/main...origin/chore/deslop-and-lint-cleanup`):**
> `#4290` already resolves `sessions::{ends, session_pages, spare}` cycle (via `sessions/spare_store.rs`), `daemon::Shared::{program_tokens, setup}`, `effect::Book::answered`, `KeptStore::file`, `EgressRelay::auth_primed`, `PageContext::{in_flight_requests, sent_at}`, `cargo-shear` warnings in `goodfetch-{clean-up-rules,collie,engine,page}`, and removes 28 stale `ci/deslop-please.allow` lines. None of those are repeated below.

#### 2A. Active Post-`#4290` Gated Failures in Run 1 (`10` Actionable + `1` Excluded DTO)

All 10 actionable post-`#4290` Run 1 failures live in **`goodfetch-page`** (9 unblocked/introduced by `#4287` Spec `#4190`, plus mutated `pool` & `sessions` tangles):

| # | Lint | Location & Symbol | Verified Root Cause (`gf-lsp` + source) | Target Phase |
|---|---|---|---|---|
| F1 | `module-cycle` | `goodfetch-page/src/cdp/{borrowed.rs:214, launch.rs:242}` | `borrowed.rs` imports **1 type alias** (`super::launch::Driving`) while `launch.rs` calls 3 functions in `borrowed` (`validate_loopback_ws`, `open_local_ws`, `bridge_local_ws`). | **Run 1 — Batch 1** |
| F2 | `field-leak` | `goodfetch_page::cdp::driver::PageDriver::session` (`30` sites in `cdp/reads.rs`, `guard.rs`, `hiding.rs`, `page_reads.rs`) | `PageDriver::session()` (`cdp/driver/targets.rs:17`) & `CdpPage::session()` (`cdp/children.rs:100`) force callers to extract the main `TargetSession` only to pass it straight back into `CdpPage`, `PageDriver`, `PageWorlds`, and `Sheets` (which already holds `driver` from `Sheets::new`). | **Run 1 — Batch 1** |
| F3 | `field-leak` | `goodfetch_page::page_reads::Turn::target_frame` (`guard.rs:536,1350`) | Trivial 1-line setter `Turn::set_target_frame(Option<...>)` leaks child-frame state reset/selection out to `guard.rs`; resetting belongs inside `Turn::check` invariant and selecting belongs to a semantic `Turn::focus_child_frame(...)`. | **Run 1 — Batch 1** |
| F4 | `field-leak` | `goodfetch_page::page_worlds::State::sessions` (`11` sites in `page_worlds.rs`) | `PageWorlds` and `GuardCreator` reach directly into `state.sessions` under lock across 11 call sites instead of calling atomic invariant-preserving methods on `impl State`. | **Run 1 — Batch 1** |
| F5 | `field-leak` | `goodfetch_page::page_worlds::State::oopifs` (`3` sites in `page_worlds.rs:531,543,550`) | Same pattern inside `page_worlds.rs`: `register_oopif`, `oopifs`, `session_detached` mutate `state.oopifs` directly instead of methods on `impl State`. | **Run 1 — Batch 1** |
| F6 | `field-leak` | `goodfetch_page::session::Requests::fetch_enabled` (`benches/session.rs:1280,1292`) | Free function `moved_on(..., requests: &mut Requests, ...)` directly mutates/queries `requests.fetch_enabled` in the same file as `impl Requests` (active B2 counts bench, `#4287` already cleaned `Attachments::*`). | **Run 1 — Batch 1** |
| F7 | `field-leak` | `goodfetch_page::session::Requests::paused` (`benches/session.rs:1300`) | Same free function `moved_on` directly reads `requests.paused`; moving `moved_on` into `impl Requests` fixes both F6 & F7 in one move. | **Run 1 — Batch 1** |
| F8 | `tangle` | `goodfetch_page::sessions` (`7` items across `6` modules: `Sessions`, `charset_refetch::Refetcher`, `hop::PendingHopTake`, `robots_txt::Reader`, `session_pages::SessionPopups`, `spare::PendingSpareTake`, `spare::spawn_spare_release_task`) | `close_kept_hop_page` and `close_spare_page` are associated fns on `Sessions` that never take `&self` (only `open: &Arc<Session>`). `Reader` & `Refetcher` hold `Sessions` solely to call `engine_page`/`serves`, which only touch `open: &Arc<Session>` (`sessions.rs:2940-2998`). `SessionPopups` sits in `session_pages.rs` holding `Sessions` to call `Sessions::popup`. | **Run 1 — Batch 2** |
| F9 | `field-leak` | `goodfetch_page::sessions::session_pages::Unadopted::page` (`session_pages.rs:412`) | `Unadopted::take(&mut self)` is a 1-field extractor (`self.page.take().expect(...)`) called once in `Sessions::take_in`; replacing with a consuming `into_parts(mut self)` (disarming `Drop`) removes the leak cleanly. | **Run 1 — Batch 2** |
| F10 | `tangle` | `goodfetch_page::pool` (`13` items, `42` mutual ties in `pool.rs`, 2,308 LOC) | Single-file browser pool state machine where `Pool`, `Shared`, `Browsers`, `Pooled`, `InBrowser`, `Opening`, `Hold`, `Seat`, `SeatShared`, `PlaceCommand`, `SeatedAnswer`, `SeatingGuard`, `keep_place` all cross-reference `self.pool.shared.browsers.list`. High concurrency/C7 blast radius; needs dedicated structural split into registry/seat/place submodules. | **Phase 2 Untangle** |
| — | `shallow-module` | `goodfetch_protocol::plugin` (`41/82` = 50.0%) | Pure wire-protocol DTO & contract crate (same role as allowlisted `goodfetch_protocol::catalog`). **DO NOT TOUCH** per brief & Deletion Test (padding private fns violates `codebase-design`). | **Pending Owner Confirmation** |

#### 2B. Major Allowlisted Debt Hubs & Standard Deviations Across Run 1 (`135` Allowlist Entries)

1. **`goodfetch-engine` (`85` allowlist entries — largest hub in repo):**
   - **`daemon::Shared` (`15` `field-leak`s in `daemon.rs`):** Every single leak is intra-file (`ConnectionSide` & helpers in `daemon.rs` reaching into `self.shared.{presence, metrics, asks, state, health, runs, live_view, endpoint, idle_timeout, accounts, engine, websocket, runs_held, holds, blocking}`). PR `#4290` already began migrating `Shared` (`authenticates`, `requires_setup`, `complete_setup`). Finishing encapsulation on `Shared` retires **15** entries in 1 file with zero public API impact. -> **Run 1 — Batch 3**.
   - **`runs::progress::Progressing` (`12` `field-leak`s in `runs/progress.rs` + 4 lines in `runs.rs`):** Caused by the generic `Progress::change(&self, impl FnOnce(&mut Progressing))` closure escape hatch letting `runs.rs` mutate raw fields directly. Replacing with named domain transitions on `Progressing`/`Progress` retires **12** entries and prevents unvalidated `RunProgress` transitions. -> **Run 1 — Batch 3**.
   - **`run_state::open_batch::Batching` (`4` `field-leak`s in `run_state/open_batch.rs`, Shared path F2):** `impl Writer` in `open_batch.rs` reaches into `batching.{clock, open, opened, rows}` directly; `run_state.rs` only calls `Batching::of` and `is_some()`. Moving open-batch transitions into `impl Batching` retires **4** entries in 1 file with zero F2 count change. -> **Run 1 — Batch 3**.
   - **`runs` mega-tangle (`26` items, `runs.rs` is `8,507` LOC — longest non-test file in repo!) + `Runs::{gates, metrics}` (`2`):** Monolithic registry actor intertwined with `opening`, `end`, `clean_up`. Too large for a Phase 1 incremental batch; clear #1 engine target for **Phase 2 Dedicated Untangle**.
   - **`EngineContext` (`4` `field-leak`s: `audit`, `home`, `needs_you`, `settings`; `1,478` LOC; `284` workspace refs):** Holds 9 top-level fields (`home`, `clock`, `settings`, `audit`, `stores`, `needs_you`, `sandbox_probe`, `refusals`, `held`) instead of a single 8-byte `Arc<Inner>` pointer (`implementer-rules.md` warns about `EngineContext` size vs `large_futures`). Note: the 4 `field-leak` entries are intentional public DI getters; collapsing the 7 unboxed fields into `Arc<Held>` is a clean memory/future-size win, while hiding the getters would only add meaningless indirection (passes Deletion Test as a real DI root -> **Pending Owner Confirmation** on `Arc<Inner>` consolidation vs keeping allowlisted).
   - **Other `goodfetch-engine` allowlisted debt (`48` entries -> Phase 2 / Keep):**
     - `composition::params` (10-item tangle) + `CallContext`/`Handler`/`CallStream` (5 leaks) + `framing::Envelope` (3 leaks) — touches **E1** hot path; untangle in Phase 2.
     - `politeness` (4-item tangle `Erased/SharedRule/Take/memory::Store` + 4 leaks) — touches **E6**; untangle in Phase 2.
     - Remaining small 1–3 field leaks (`pinned_download::Fetching` [3], `effect::journal::Row` [2], `egress::Policy` [2], `governor::system` [2], `live_view::driver` [2], `mask::State` [2], `response_cache::freshness` [2], plus 11 singletons) — low priority / Phase 2 sweep.
     - `9` `shallow-module` entries (`admission`, `call_error`, `composition`, `run_files`, `sqlite_store`, `tasks`, `tls`, `trace`, `transport`): **Deletion Test assessment** — these are intentional crate-level public facade modules re-exporting core engine seams (`CallError`, `TaskOwner`, `Network`, `Tls`, etc.) consumed by `goodfetch-page`, `goodfetch-collie`, and `crates/foxhound/*`. Padding them with artificial private helpers would violate anti-over-abstraction; keep as legitimate facade seams unless real cohesion merges exist.

2. **`goodfetch-page` (`41` allowlist entries beyond the `10` active failures):**
   - **`cdp::{children, driver, masking, paused}` (`module-cycle`, allowlisted):** Verified exact culprit: `cdp/driver/service_workers.rs:534` calls ONE 15-line pure mapping function `crate::cdp::masking::metadata(&ClientHints) -> emulation::UserAgentMetadata`. Moving `metadata` + `brands` into `cdp/driver/identity.rs` breaks this entire 4-module cycle AND enables an **enforceable `[submodules.cdp]` DAG table** in `crates/goodfetch-page/modules.toml` (currently missing!). -> **Include in Run 1 — Batch 1!**
   - **`cdp::driver` (`10`-item tangle across `driver`, `popups`, `service_workers` + `6` field-leaks + `cdp::paused::AuthChallenge::id`):** `Browser`/`BrowserState`/`PageDriver` mutually couple with `Popups` and `ServiceWorkerChoices` (`2,844` LOC). -> **Phase 2 Untangle**.
   - **`interception` (`13` entries: `PageState <-> navigations::Pending` tangle + `PageContext` [6] + `Shared` [4] + `Route` [2]; `pipeline.rs` `3,335` LOC, `interception.rs` `2,700` LOC):** Owns **C5** Shared path (`PageContext` holds 20 fields and 9 mutexes). High-value **Phase 2 Untangle** track (after `#4290`'s initial `PageContext` cleanup).
   - **`egress_relay::client_hello::ClientHello` (`10` `field-leak`s):** Pure parsed TLS ClientHello value struct (`15` fields: `cipher_suites`, `extensions`, `groups`, `alpn`, `versions`, etc.) read solely by `egress_relay/terminate.rs:727-790` to configure BoringSSL `SslConnectorBuilder`. Applying the **Deletion Test**: adding 10 trivial getters adds complexity with zero encapsulation; moving BoringSSL config into `ClientHello::apply_to_boringssl(...)` would couple a pure TLS parser to `boring` FFI. -> **Pending Owner Confirmation** (recommend keeping `ClientHello` as a pure value struct / allowlisted).
   - **`clean_up_versions` (`Sources` [5] + `Kept::owner` [1]), `sessions::Sessions::page_owners` [1] (legitimate `pages.rs` seam across 10 call sites), `page_reads::Turn::call` [1], `pages::scroll_collect::kept::Kept::rows` [1]:** Small/clean Phase 2 items.

3. **`goodfetch-collie` (`6` allowlist entries):**
   - `2` localized tangles (`executable::daemon::Machine <-> foreground::{configured, reach}`; `linked::{Opening, ProductConnection} <-> refusable::Refusable`) + `4` singleton `field-leak`s (`catalog_commands::Call::params`, `engine_choice::ReadValues::receiver`, `needs_you::list::List::rows`, `linked::ProductConnection::connection`). Clean, low-risk **Phase 2 Untangle** track.

4. **Duplicate Implementations (`ci/copies.json` & `jscpd:ignore`):**
   - Only **5** `jscpd:ignore` regions exist across all 15 Run 1 crates — all 5 are in `goodfetch-protocol` (`foxhound/{frontier,progress,report}.rs`, `plugin/notification.rs`, `run/starts.rs`), each with a documented ADR/issue comment explaining why wire-contract DTO fields cannot be merged. Zero unauthorized Rust copy-paste detected in Run 1.

5. **Clean Crates Verified (Zero Structural Entropy Action Needed):**
   - `goodfetch-sandbox` (116 LOC, strict Linux confinement launcher), `goodfetch-confinement` (clean acyclic `modules.toml`, 0 deslop findings), `goodfetch-filter-broker`, `goodfetch-runtime`, `goodfetch-saved-file`, `goodfetch-counted-work`, `goodfetch-encoding`, `goodfetch-identity-profile`, `goodfetch-clean-up-rules`, `goodfetch-recording-gate`, and hand-written `goodfetch-cdp` (`connection`/`failure`/`framing`/`sync` — clean acyclic `modules.toml`; its 2 allowlisted cycles are inside `generated/` Chromium CDP schema bindings).

6. **Informational File-Length & Directory-Width Observations (Non-Gated, ADR 0126):**
   - Largest non-generated production files in Run 1: `goodfetch-engine/src/runs.rs` (8,507L), `goodfetch-page/src/sessions.rs` (5,634L), `goodfetch-engine/src/rpc/connection.rs` (3,670L), `goodfetch-page/src/interception/pipeline.rs` (3,335L), `goodfetch-page/src/pages.rs` (3,314L), `goodfetch-engine/src/plugin_host/instance.rs` (2,961L), `goodfetch-page/src/cdp/driver.rs` (2,844L), `goodfetch-page/src/interception.rs` (2,700L), `goodfetch-engine/src/politeness.rs` (2,524L), `goodfetch-page/src/pool.rs` (2,308L). All carry `Size:` rationales under ADR 0126; structural decomposition is driven by coupling/tangles (Phase 2), never arbitrary line-count splitting.

---

### 3. Prioritized, Strictly File-Disjoint Refactoring Batches (Phase 1 Run 1)

All 3 batches below are **100% file-disjoint** (pairwise intersection = `∅`), can execute in parallel in separate warm slots after Phase 0 merges (`#4290`, `#4289`, `#4269`, `#4278`, `#4282`), and together eliminate **9 of the 10 actionable post-`#4290` Run 1 gated failures** plus **32 allowlisted debt entries** (`1` module-cycle + `31` field-leaks) and add an enforceable `[submodules.cdp]` DAG wall.

> **Shared integration rule:** Do NOT edit `ci/deslop-please.allow` inside parallel batch branches (avoids conflicts and honors `floor_guard` single-shot shrinking; `just deslop-please` stays strictly on-demand). Shrink `ci/deslop-please.allow` once when requested/at Phase 2 integration with a `Quality-change:` trailer.

---

#### Batch 1 — `r1-page-cdp-guard-nh`: `goodfetch-page` CDP Boundary, World Registry & Guard Encapsulation

- **Resolves (`8` items):**
  - `7` active post-`#4290` gated failures: `F1` (`cdp::{borrowed,launch}` cycle), `F2` (`PageDriver::session` 30 sites), `F3` (`Turn::target_frame` 2 sites), `F4` (`PageWorlds::State::sessions` 11 sites), `F5` (`PageWorlds::State::oopifs` 3 sites), `F6` (`Requests::fetch_enabled` 2 sites), `F7` (`Requests::paused` 1 site).
  - `1` allowlisted `module-cycle`: `goodfetch_page::cdp::{children, driver, masking, paused}`.
- **Exact owned files (`15`):**
  - `crates/goodfetch-page/modules.toml` *(add `[submodules.cdp]` DAG table)*
  - `crates/goodfetch-page/src/cdp.rs`
  - `crates/goodfetch-page/src/cdp/borrowed.rs`
  - `crates/goodfetch-page/src/cdp/launch.rs`
  - `crates/goodfetch-page/src/cdp/masking.rs`
  - `crates/goodfetch-page/src/cdp/driver/identity.rs`
  - `crates/goodfetch-page/src/cdp/driver/service_workers.rs` *(1-line import update for `metadata`)*
  - `crates/goodfetch-page/src/cdp/driver/targets.rs`
  - `crates/goodfetch-page/src/cdp/children.rs`
  - `crates/goodfetch-page/src/cdp/reads.rs`
  - `crates/goodfetch-page/src/guard.rs`
  - `crates/goodfetch-page/src/hiding.rs`
  - `crates/goodfetch-page/src/page_reads.rs`
  - `crates/goodfetch-page/src/page_worlds.rs`
  - `crates/goodfetch-page/benches/session.rs`
- **Real callers verified (`gf-lsp` + grep):**
  - `Driving`: 1 external ref in `cdp/borrowed.rs:214` + 5 local refs in `cdp/launch.rs`.
  - `masking::metadata`: 1 external ref in `cdp/driver/service_workers.rs:534` + local refs in `cdp/masking.rs`.
  - `PageDriver::session` / `CdpPage::session`: 30 sites strictly inside `cdp/reads.rs`, `guard.rs`, `hiding.rs`, `page_reads.rs` (zero callers outside `goodfetch-page`).
  - `Turn::set_target_frame`: 2 sites in `guard.rs:536,1350`.
  - `PageWorlds::State::{sessions, oopifs}`: 14 sites strictly inside `page_worlds.rs`.
  - `Requests::{fetch_enabled, paused}`: 3 sites strictly inside `moved_on` in `benches/session.rs` (compiled via `#[path]` from `examples/counts.rs` and `tests/it/session_counts.rs`).
- **Options considered & chosen lowest-complexity design:**
  - *Option A (Rejected):* Add trait abstractions (`SessionTarget`, `WorldStorage`) or pass-through getters. Violates Deletion Test (`deslop-please` still flags getters; adds unnecessary indirection).
  - *Option B (Chosen — Lowest Complexity, Deep Modules):*
    1. **Break both `cdp` cycles:** Move `pub(crate) type Driving` from `cdp/launch.rs` to parent `cdp.rs`. Move pure 15-line `metadata(&ClientHints)` + `brands` helper from `cdp/masking.rs` into `cdp/driver/identity.rs` (re-exported/called by `masking.rs` and `service_workers.rs`).
    2. **Deepen `CdpPage` & `Sheets` (`PageDriver::session`):** Add main-target convenience operations on `CdpPage` (`main_guard_world`, `sync_main_closed_shadow_roots`, `call_main_isolated_wait`, main-scoped `PageWorlds` helpers `with_main_guard_world` / `forget_main_guard` / `main_guard_bundle`), have `Sheets` (`hiding.rs`) use the `PageDriver` it already owns from `Sheets::new(driver, starting)` instead of taking `driver.session()` as an argument on `styled`/`release`/`navigated`, delete `CdpPage::session()`, and narrow `PageDriver::session()` to `pub(super)` inside `cdp::driver` (with internal `cdp/reads.rs` using `PageDriver` methods or `CdpPage` delegating cleanly without leaking `session` outside `cdp::driver`).
    3. **Fix `Turn::target_frame`:** Delete `Turn::set_target_frame(Option<...>)`. Automatically reset `self.target_frame = None` at the start of `Turn::check` (main-frame check invariant) and add semantic `Turn::focus_child_frame(&mut self, session: TargetSession, frame_id: String, context: i64)` for `probe_isolated_action`.
    4. **Encapsulate `PageWorlds::State`:** Move all 14 lock-body mutations (`finish_guard`, `cancel_guard`, `keep_guard_bundle`, `forget_guard`, `register_oopif`, `snapshot_oopifs`, `detach_session`, `drop_frame`) onto `impl State` inside `page_worlds.rs`.
    5. **Encapsulate `Requests` in B2 bench:** Convert `fn moved_on(..., requests: &mut Requests, ...)` into `impl Requests { fn moved_on(&mut self, ...) }` in `benches/session.rs`.
- **Behavioral test baseline:**
  - `cargo clippy -p goodfetch-page --all-targets -- -D warnings` (covers `benches/session.rs` and `examples/counts.rs`!)
  - `cargo nextest run -P quick -p goodfetch-page`
  - `cargo nextest run -p goodfetch-page --test it session_counts` (verifies B2 counts invariants on `benches/session.rs`)
  - `cargo run -p xtask -- modules`
- **Shared-path Quality Register impact (ADR 0140):** Touches **C2** (`page_reads`, `page_worlds`), **C3** (`guard`, `page_reads`), **C4** (`hiding`). **Zero added counted work** (pure structural encapsulation; same CDP calls, same world cache semantics, same B2 counters). Implementer runs `just counts --fast` on `B2` (or `session_counts` integration test) per Shared-path rule.
- **Anti-regression constraint:** New `[submodules.cdp]` table in `crates/goodfetch-page/modules.toml` enforces the acyclic `cdp/*` dependency graph in `xtask modules` on every `just lint` / quick gate; private `PageDriver::session` / `Turn::target_frame` / `State::{sessions, oopifs}` enforced by Rust compiler privacy.
- **Gemini Model Score:** **`gemini-4-neon-high` (`-nh`)** — triggers **Criterion #4** (Shared-path `C2`/`C3`/`C4` Quality Register hot paths + core CDP/OOPIF/closed-shadow guard lifecycle in `guard.rs`/`page_worlds.rs`/`cdp/`).

---

#### Batch 2 — `r1-page-sessions-nh`: `goodfetch-page::sessions` Tangle Inversion & `Unadopted` Encapsulation

- **Resolves (`2` active post-`#4290` gated failures):** `F8` (7-item/6-module `sessions` tangle) and `F9` (`Unadopted::page` leak).
- **Exact owned files (`7`):**
  - `crates/goodfetch-page/src/sessions.rs`
  - `crates/goodfetch-page/src/sessions/session_pages.rs`
  - `crates/goodfetch-page/src/sessions/spare.rs`
  - `crates/goodfetch-page/src/sessions/spare_store.rs`
  - `crates/goodfetch-page/src/sessions/hop.rs`
  - `crates/goodfetch-page/src/sessions/robots_txt.rs`
  - `crates/goodfetch-page/src/sessions/charset_refetch.rs`
  *(Zero overlap with Batch 1's files or `modules.toml`!)*
- **Real callers verified (`gf-lsp` + grep):**
  - `Sessions::close_kept_hop_page(open, kept)` (`hop.rs:315`): associated fn taking only `open: &Arc<Session>`, never `&self`.
  - `Sessions::close_spare_page(open, spare, reason, guard)` (`spare.rs:521`): associated fn taking only `open: &Arc<Session>`, never `&self`.
  - `robots_txt::Reader` (`robots_txt.rs:60,224`) & `charset_refetch::Refetcher` (`charset_refetch.rs:37,86`): construct in `session_pages.rs:569,580`; only ever call `sessions.engine_page(&self.session, ...)` and `sessions.serves(&self.session, ...)`, both of which (`sessions.rs:2940-2998`) only operate on `open: &Arc<Session>`!
  - `SessionPopups` (`session_pages.rs:275`): implements `PopupHandler`, only calls `sessions.popup(&session, driver, &opener, ...)`.
  - `Unadopted::take` (`session_pages.rs:116,412`): single caller in `Sessions::take_in`.
- **Options considered & chosen lowest-complexity design:**
  - *Option A (Rejected):* Introduce a `SessionEnginePageOpener` trait object (`Arc<dyn ...>`) passed to `Reader`, `Refetcher`, `SessionPopups`. Fails `STYLE.md` ("a trait only where two adapters exist") and adds heap/vtable indirection.
  - *Option B (Chosen — Lowest Complexity, Direct Ownership Inversion):*
    1. Move `close_kept_hop_page(open: &Arc<Session>, kept: KeptHopPage)` to a free function in `sessions/hop.rs` and `close_spare_page(open: &Arc<Session>, ...)` to a free function in `sessions/spare.rs` (and `spawn_spare_release_task` calls that free function). Immediately severs 3 back-edges (`PendingHopTake`, `PendingSpareTake`, `spawn_spare_release_task` -> `Sessions`).
    2. Move the core body of `engine_page` and `serves` onto `impl Session` (in `sessions.rs`: `Session::open_engine_page(&self, ...)` and `Session::serves_value(&self, ...)`), with `Sessions::engine_page`/`Sessions::serves` delegating to `open`. Hand `robots_txt::Reader` and `charset_refetch::Refetcher` a `Weak<Session>` (upgraded on use, returning `closed` error if dropped — **strictly prevents `Arc` reference cycles**!) instead of `Sessions`. Severs `robots_txt` and `charset_refetch` from `Sessions` completely!
    3. Move `SessionPopups` (35 lines) from `sessions/session_pages.rs` into parent `sessions.rs` (which owns `Sessions` and `popup`) — or inject a single `Weak` popup dispatcher — breaking the final cross-module cycle in the 7-item tangle.
    4. Replace `Unadopted::take(&mut self)` with `Unadopted::into_parts(mut self) -> (PageDriver, InBrowser)` (extracting `self.page.take()` and consuming `self` cleanly so `Drop` is a no-op after adoption while preserving full cancel-safety before `into_parts`).
- **Behavioral test baseline:**
  - `cargo clippy -p goodfetch-page --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p goodfetch-page`
  - `cargo nextest run -p goodfetch-page --test it borrow` & `browser_recycle` (targeted verification of Session/Spare/Popup teardown & cancel-safety)
  - `cargo run -p xtask -- modules`
- **Shared-path Quality Register impact (ADR 0140):** Touches **C7** (`sessions` Spare/Hop page reuse lifecycle) & **C5** (`charset_refetch` callback). **Zero added counted work** (same `OpenBudget`, `C7.release_commands`, and `C5.charset_refetches`). Verify `B2` via `session_counts` / `just counts --fast`.
- **Anti-regression constraint:** `robots_txt.rs`, `charset_refetch.rs`, `hop.rs`, and `spare.rs` stop importing `super::Sessions` completely; `Weak<Session>` guarantees non-cyclic ownership at the type level; `xtask modules` validates `[submodules.sessions]`.
- **Gemini Model Score:** **`gemini-4-neon-high` (`-nh`)** — triggers **Criterion #2** (cancel-safe `Drop` guards `PendingHopTake`/`PendingSpareTake`/`Unadopted`, `Weak<Session>` lifecycle/shutdown liveness) AND **Criterion #4** (core browser/session lifecycle `sessions.rs` + **C7**).

---

#### Batch 3 — `r1-engine-core-encap-nh`: `goodfetch-engine` Top Allowlist Debt Hubs (`daemon::Shared`, `runs::progress`, `run_state::open_batch`)

- **Resolves (`31` allowlisted `field-leak` entries across `4` files — cuts `goodfetch-engine` allowlist debt by `36.5%` in one clean batch!):**
  - `goodfetch_engine::daemon::Shared` (`15` entries in `daemon.rs`)
  - `goodfetch_engine::runs::progress::Progressing` (`12` entries in `runs/progress.rs` + `runs.rs`)
  - `goodfetch_engine::run_state::open_batch::Batching` (`4` entries in `run_state/open_batch.rs`)
- **Exact owned files (`4`):**
  - `crates/goodfetch-engine/src/daemon.rs`
  - `crates/goodfetch-engine/src/runs/progress.rs`
  - `crates/goodfetch-engine/src/runs.rs` *(only 4 `progress.change(...)` call sites at lines 4762, 5072, 5359, 5861 + `current.last` check at 3411)*
  - `crates/goodfetch-engine/src/run_state/open_batch.rs`
  *(Zero overlap with Batch 1 or Batch 2!)*
- **Real callers verified (`gf-lsp` + grep):**
  - `daemon::Shared`: private struct in `daemon.rs:339`, zero references outside `daemon.rs`.
  - `Progressing`: `pub(super)` struct in `runs/progress.rs:104`, only referenced in `runs/progress.rs` and 5 sites in `runs.rs` (`3411`, `4762`, `5072`, `5359`, `5861`).
  - `Batching`: `pub(super)` struct in `run_state/open_batch.rs:35`; `run_state.rs` only calls `Batching::of` and `self.batching.is_some()`. All field accesses are inside `impl Writer` in `run_state/open_batch.rs`.
- **Options considered & chosen lowest-complexity design:**
  - *Option A (Rejected):* Split `daemon.rs` / `runs.rs` into new files simultaneously while encapsulating fields. Mixes structural file moves with encapsulation and risks merge-churn against `runs.rs`'s Phase 2 untangle.
  - *Option B (Chosen — Lowest Complexity, Surgical Locality of Change):*
    1. **`daemon::Shared` (`daemon.rs`):** Move `ConnectionSide`'s and module helpers' direct field reads/writes (`opened`, `refusing`/handover, `status`, `health`, `stop`, `live_view`, `record_termination`, `serve_ops`, `hold_outliving_run`, `accept`/`idle_timeout`/`accounts`/`websocket`) onto cohesive domain methods on `impl Shared`. `ConnectionSide` becomes a thin connection-scoped adapter forwarding `(self.connection, ...)` to `self.shared.<domain_method>(...)`.
    2. **`Progressing` (`runs/progress.rs` + `runs.rs`):** Make all `Progressing` fields private and delete `Progress::change(&self, impl FnOnce(&mut Progressing))`. Add explicit domain transition methods on `Progressing` (called by `Progress`): `record_checkpoint(time)`, `set_storage(storage)`, `mark_ended(report)`, `set_message(message)`, `resumed(lifecycle, message)`, `set_part`, `clear_part`, `set_typed_part`, `add_pause`, `remove_pause`, `is_last()`. Every `RunProgress` mutation now advances `position` and preserves state invariants in one place (`Progressing`).
    3. **`Batching` (`run_state/open_batch.rs`):** Keep `clock`, `open`, `opened`, `rows` private to `Batching`. Move open-batch state-machine transitions (`is_open`, `open_is_unsynced`, `has_barrier`, `begin_open`, `record_group_results`, `seal_if_reached`, `take_open_for_commit`, `record_committed_rows`) onto `impl Batching` so `Writer` orchestrates SQLite I/O while `Batching` owns batch accounting and timer notifications (`self.opened.send_replace(...)`).
- **Behavioral test baseline:**
  - `cargo clippy -p goodfetch-engine --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p goodfetch-engine`
  - `cargo clippy --workspace --all-targets --all-features -- -D warnings` *(required before `ready-for-review:` because `goodfetch-engine` is a shared library crate)*
  - `cargo run -p xtask -- modules`
- **Shared-path Quality Register impact (ADR 0140):** Touches **F2** (`run_state/open_batch.rs`) and **E1** (`daemon.rs` auth/setup/connection). **Zero added counted work** (exact same SQLite transactions, savepoints, syncs, and lock-free setup checks). Verify `B3` / `F2` via `just counts --fast` on `goodfetch-engine` counts.
- **Anti-regression constraint:** Compiler privacy on `Shared`, `Progressing`, and `Batching` fields + deletion of `Progress::change` closure escape hatch makes direct field mutation unrepresentable; `ci/deslop-please.allow` shrinks by 31 entries once re-run.
- **Gemini Model Score:** **`gemini-4-neon-high` (`-nh`)** — triggers **Criterion #1** (`daemon.rs` auth/token/exposure wiring), **Criterion #2** (`run_state/open_batch.rs` crash-durability/rollback/barrier batching invariants), and **Criterion #4** (**F2** Shared-path Quality Register ceiling).

---

#### Disjointness & Sequencing Summary

| Batch | Worker Name | Model (Criteria) | Owned Crate(s) | Files | Pairwise Overlap | Gated Failures Fixed | Allowlist Debt Retired |
|---|---|---|---|---:|---|---:|---:|
| **Batch 1** | `r1-page-cdp-guard-nh` | `-nh` (#4) | `goodfetch-page` (`cdp`, `guard`, `hiding`, `page_reads`, `page_worlds`, `benches/session`, `modules.toml`) | 15 | `∅` | **7** (`F1`–`F7`) | **1** (`cdp` cycle) |
| **Batch 2** | `r1-page-sessions-nh` | `-nh` (#2, #4) | `goodfetch-page` (`sessions.rs`, `sessions/*`) | 7 | `∅` | **2** (`F8`–`F9`) | 0 |
| **Batch 3** | `r1-engine-core-encap-nh` | `-nh` (#1, #2, #4) | `goodfetch-engine` (`daemon.rs`, `runs/progress.rs`, `runs.rs`, `run_state/open_batch.rs`) | 4 | `∅` | 0 | **31** |
| **Total** | | | | **26** | **0 conflicts** | **9 / 10** | **32** |

---

### 4. Explicit Phase 2 Untangle Handoff (Intentionally Deferred from Phase 1 Run 1)

These deeper structural tangles belong in **Phase 2 (Dedicated Codebase Untangle Pass)** so Phase 1 Run 1 lands fast, reviewable, low-risk batches before major multi-module decompositions:
1. **`goodfetch_page::pool` (`F10`, 13-item / 42-tie tangle, 2,308 LOC, Shared path C7):** Extract `Browsers` registry (behind a cohesive internal `PoolRegistry` encapsulating `SyncMutex<Browsers>` + `settle`/`judge_pages`) from `Seat`/`Place` actor (`pool/seat.rs`, `pool/place.rs`, `pool/registry.rs`) so `Hold`, `Opening`, `InBrowser` talk to `PoolRegistry` instead of reaching through `self.pool.shared.browsers.list`.
2. **`goodfetch_page::interception` (`13` allowlist entries, Shared path C5) + `goodfetch_page::cdp::driver` (`10`-item tangle + `6` leaks) + `clean_up_versions` (`6` leaks):** Invert `PageState <-> navigations::Pending` (pass `&PendingNavigation` or narrow token instead of `Weak<PageState>`), decompose `PageContext` (20 fields) into cohesive state sub-structs, and invert `Popups`/`ServiceWorkerChoices` callbacks from `Browser`.
3. **`goodfetch_engine::runs` (`26`-item mega-tangle, 8,507 LOC) + `politeness` (`8` entries, Shared path E6) + `composition::params` (`10`-item tangle, Shared path E1):** Decompose `Runs` actor state from `opening`/`end`/`clean_up` helpers and break `politeness` `Erased/SharedRule/Take <-> memory::Store` mutual references.
4. **`goodfetch_collie` (`6` allowlist entries):** Break `executable::daemon::Machine <-> foreground` and `linked::{Opening, ProductConnection} <-> refusable::Refusable` tangles + 4 singleton leaks.

---

### 5. Pending Owner Confirmation (Do Not Block Independent Batches)

1. **`goodfetch_protocol::plugin` `shallow-module` (`41/82` = 50.0%):** Pure public wire-protocol DTO & contract module (identical role to allowlisted `goodfetch_protocol::catalog`). **Recommendation:** Do NOT pad with artificial private functions; keep untouched and either add to `ci/deslop-please.allow` (requires owner authority since the allowlist only shrinks) or exempt pure DTO modules in `deslop-please` config.
2. **`goodfetch_page::egress_relay::client_hello::ClientHello` (`10` allowlisted `field-leak`s):** Pure parsed TLS `ClientHello` data struct consumed only by `egress_relay/terminate.rs` to configure BoringSSL. **Recommendation:** Keep as a pure data value struct (allowlisted) rather than adding shallow getters or coupling the pure TLS parser (`client_hello.rs`) to `boring` FFI (`terminate.rs`).
3. **`goodfetch_engine::engine_context::EngineContext` (`4` allowlisted `field-leak`s + 9-field struct footprint):** Currently holds 7 unboxed fields (`Home`, `Clock`, `Settings`, `Arc<AuditLog>`, `NeedsYou`, `SandboxProbe`, `Refusals`) beside `Arc<Stores>` and `Arc<Held>`, inflating every async future carrying `EngineContext` (`large_futures`). **Recommendation:** Consolidate all 9 fields behind a single 8-byte `Arc<Inner>` in Phase 2 (pure internal memory/future-size win with zero public API change), while keeping its public DI getters (`home()`, `audit()`, `settings()`, `needs_you()`) rather than inventing indirection.
4. **`goodfetch_cdp::generated` (`2` allowlisted `module-cycle`s):** Cycles (`browser <-> target`, `dom <-> emulation <-> network <-> page <-> security`) originate directly from Chromium's official CDP protocol schema cross-references. **Recommendation:** Keep permanently allowlisted (never hand-edit `generated/`).

---

## Part 2 — Core Foxhound & Extractor

- **Scope:** `crates/foxhound/*` (`goodfetch-crawl`, `goodfetch-frontier`, `goodfetch-fetch-tier`, `goodfetch-dataset`, `goodfetch-foxhound`, `goodfetch-sink`, `goodfetch-session-pool`, `goodfetch-partitioned-crawl`, `goodfetch-sql-tab`, `goodfetch-memory-site`, `goodfetch-foxhound-compile-fail`) + shared `crates/goodfetch-extractor` *(note: `crates/foxhound/sinks/` does not exist; all Sinks live in `crates/foxhound/goodfetch-sink/`)*.
- **Baseline verified:** `origin/main` + open `PR #4290` (`origin/chore/deslop-and-lint-cleanup`) + active sibling PRs (`#4280`, `#4117`, `#4282`).
- **Policy:** `pre-release` (`AGENTS.md`, in-place replacement with zero compat shims), 7 Engineering Properties (`code-quality-development`), Deletion Test & Deep Modules (`codebase-design`), ADR 0126/0129/0138/0140/0142.

---

### 0. De-duplication Against `PR #4290` & Active Sibling PRs

Run 2 **never duplicates** work already fixed in `PR #4290` (`origin/chore/deslop-and-lint-cleanup`), and sequences batches around active non-draft sibling PRs:

| Open PR | Branch | Foxhound Files Touched | Impact on Run 2 |
|---|---|---|---|
| **`#4290`** *(non-draft)* | `chore/deslop-and-lint-cleanup` | `goodfetch-crawl/src/{delivery.rs, delivery/attempt.rs, delivery/attempt/record_stage.rs, run_state.rs, run_state/tests/model.rs, tier_choice.rs}`, `goodfetch-fetch-tier/src/{transports.rs, transports/connect.rs}`, `goodfetch-foxhound/Cargo.toml`, `ci/deslop-please.allow` | Already fixes **5** Foxhound failing findings (`attempt::On`/`record_stage` tangle, `ServedLight::page_id`, `RunState::analysis_budget`, `Segment::tier`, `Connect::local`), cleans `cargo-shear` in `goodfetch-foxhound/Cargo.toml`, and removes **18** stale `goodfetch_crawl` allowlist entries. |
| **`#4280`** *(non-draft)* | `spec/611-service-runs` | `goodfetch-crawl/src/{delivery.rs, serving.rs, start.rs}`, `goodfetch-foxhound/src/{blocking/crawl.rs, crawl.rs, crawl/run.rs, crawl/start.rs}`, `goodfetch-partitioned-crawl/src/coordinator.rs` | Blocks refactoring `delivery.rs`, `goodfetch-foxhound/src/crawl/{,run.rs}`, and `coordinator.rs` until merged. |
| **`#4117`** *(non-draft)* | `spec/213-part3` | `goodfetch-crawl/src/{delivery.rs, delivery/attempt.rs, lease.rs, run_state.rs, run_state/asks.rs}`, `goodfetch-fetch-tier/src/gate.rs`, `goodfetch-session-pool/src/pool.rs` | Blocks refactoring `delivery.rs`, `delivery/attempt.rs`, `run_state.rs`, and `SessionPool::changes` until merged. |

**Post-`#4290` residual `deslop-please` state in Run 2 scope:**
- **Failing (2):** `shallow-module goodfetch_fetch_tier::driver` (`17/32`), `shallow-module goodfetch_frontier::identity` (`25/50`).
- **Allowlisted (18):** `goodfetch_crawl` (`9` `field-leak` + `1` `shallow-module` `run_state::stored`), `goodfetch_foxhound` (`6` `field-leak` + `1` `shallow-module` `crawl::context`), `goodfetch_session_pool` (`1` `field-leak` `SessionPool::changes`).
- **`module-cycle` / `tangle` / `ci/copies.json`:** **0** remaining in Foxhound crates post-`#4290`.

---

### 1. Architecture Map, Dependency Graph & State Ownership

#### 1A. Crate Inventory & Dependency Graph (ADR 0087)

```mermaid
flowchart TD
    FH["goodfetch-foxhound\n(Product root, CLI, Rust SDK)"]
    PC["goodfetch-partitioned-crawl\n(Multi-engine partition coord)"]
    CR["goodfetch-crawl\n(Run driver, RunState actor,\ndelivery, work_items)"]
    FT["goodfetch-fetch-tier\n(ADR 0129 HTTP driver,\nFetchTiers, HttpTier)"]
    FR["goodfetch-frontier\n(URL key, admit, rules,\nqueues, politeness, revisit)"]
    DS["goodfetch-dataset\n(Schemas, records, export)"]
    SK["goodfetch-sink\n(ADR 0129 Sink Driver<S>,\n9 Primitives impls)"]
    SP["goodfetch-session-pool\n(Pool draw, escalation, IPs)"]
    SQ["goodfetch-sql-tab\n(DuckDB sandbox + FTS5)"]
    EX["crates/goodfetch-extractor\n(Shared pure F1 HTML/stream/MD)"]
    CORE["Core: goodfetch-{engine,page,collie,protocol,counted-work}"]

    FH --> PC & CR & FT & FR & DS & SK & SP & SQ & CORE
    PC --> CR & DS & FR & CORE
    CR --> FT & FR & DS & SK & SP & EX & CORE
    FT --> FR & EX & CORE
    FR --> CORE
    SK --> DS & CORE
    SQ --> DS & CORE
    DS --> CORE
    SP --> CORE
    EX --> CORE
```

- **ADR 0087 compliance:** Verified clean. Nothing outside `crates/foxhound/`, `xtask`, and `goodfetch-bench` depends on any Foxhound crate; `goodfetch-extractor` stays in `crates/` with zero I/O, zero clock, and zero Foxhound types so Collie and Foxhound share F1.
- **ADR 0129 driver/primitives compliance:**
  - `goodfetch-fetch-tier`: Concrete `driver` owns timeouts, resend, header/signing composition, content-coding decoding, and `TransportFailure`; 9 transports/decorators implement narrow `Transport` (`Reqwest`, `Wreq`, `BrowserFetch`, `FetchBackendTransport`, `Cached`, `Proxied`, `WithJar`, `WarcTap`, `WithLocale`). Plugin backends fill narrow `FetchBackendPrimitives` (`ProcessFetchBackend`, `SdkFetchBackend`, `RunFetchBackend`). **Compliant.**
  - `goodfetch-sink`: Concrete `Driver<S>` owns batch ordering, `DeliveryId`, run epoch fencing, retries, and dead letters; all 9 Sinks implement narrow `Primitives` (`SqliteSink`, `PostgresSink`, `MySqlSink`, `DuckDbSink`, `SmtpSink`, `WebhookSink`, `PluginSink`, `BridgeSink`, `BuiltInSink`). **Compliant.**

#### 1B. State Ownership & Concurrency Map

| Crate / Subsystem | Primary State Owner | Concurrency Model | Risk / Finding |
|---|---|---|---|
| `goodfetch-crawl` Run state (`F2`/`F3`) | Single delivery loop owns `RunState` + `Stored` (delegating SQLite writes to `goodfetch-engine`'s single-writer actor & reads to kept read-only pool) | Actor + bounded channels (`asks.rs`), `AsyncMutex<FuturesUnordered<Claim>>`, short `sync::Mutex` in `Staging`/`Teacher`/`Serving` | Sound. `delivery.rs` (4,773L) & `work_items.rs` (3,343L) are cohesion hotspots, not lock bugs. |
| `goodfetch-frontier` Visited & Rules (`F3`) | `Invariants` + `UnwrittenVisits` (`SharedBudget`) held in `RunState` | Short `sync::Mutex` lock (`Holding`) guarding in-memory batch visits/rules; zero SQLite locks held across `.await` | Sound, but SQLite persistence is scattered across 14+ free `&Connection` fns in `identity.rs`. |
| `goodfetch-fetch-tier` Served pages (`F1`) | `FetchTiers` (`Pages` table) + `HttpTier` (`SessionTransports`, `Jars`, `SessionProxies`, `Redundant`) | Fine-grained `sync::Mutex` maps (never held across `.await`; `ReplayCursor` uses `AsyncMutex`) | Sound concurrency; severe cohesion bloat in `tiers.rs` (5,384L). |
| `goodfetch-dataset` (`F4`) | `Datasets` built once per Run; commits inside F2 outcome txn | Immutable compiled validators; zero locks on hot path | **Clean.** |
| `goodfetch-sink` (`F6`) | Per-Sink `Delivery` task serializing `Driver<BuiltInSink>` via `AsyncMutex<()>` | One delivery loop per Sink + `Mutex<Driver<BuiltInSink>>` | **Clean.** |
| `goodfetch-partitioned-crawl` | `coordinator::State` (`coordinator.rs:152-192`) | **14 independent `Mutex`/`RwLock` fields** (`known`, `by_partition_run`, `prepared`, `run_folders`, `domain_keys`, `blocking`, `store_path`, `hydrated`, `live_maps`, `start_params`, `known_domains`, `peer_weak`, `run_index`, `activated_domains`) | **Real lock-fragmentation & invariant-drift hazard** (deferred post-`#4280`). |
| `goodfetch-extractor` (`F1`) | Pure stateless transforms (`Streaming` uses internal `Mutex<State>` for `lol_html` closure capture) | Runs on `TaskOwner::analysis` CPU pool or inline streaming | **Clean.** |

#### 1C. Shared Paths (`F1`–`F6`) & Quality Register Anchors (`ci/quality-register.toml`)

- **F1 (`goodfetch-extractor` + `goodfetch-fetch-tier::untouched`, B1/B4):** `F1.parses <= 1`, `F1.selector_compilations == 0`, `F1.readability_runs <= 1`, `F1.file_opens == 0`, `F1.analysis_handoffs <= 1`. Open Exception **`X3`** (`F1.bytes_allocated` = 234.45 vs 2, tracked under `#2289`).
- **F2 (`goodfetch-engine::run_state` writer driven by `goodfetch-crawl`, B1):** `F2.transactions <= 2`, `F2.syncs <= 1`, `F2.prepares == 0`, `F2.writer_reads == 0`, `F2.page_waits == 0`.
- **F3 (`goodfetch-crawl::run_state` + `goodfetch-frontier`, B1):** `F3.invariant_reads == 0`, `F3.compilations == 0`, `F3.transactions == 0`, `F3.lease_reads == 0`, `F3.state_reads == 0`, `F3.actor_round_trips <= 1`, `frontier.heap_per_url <= 8` (`5.24`), `frontier.heap_before_spill <= 95` (`85.89`). Open Exception **`X40`** (`frontier::enqueue/hundred_thousand_urls`, tracked under `#3488`). **Critical Callgrind symbol:** `goodfetch_frontier::identity::admit_hop` carries `#[inline(never)]` (`identity.rs:598`) for `xtask counts --deep`.
- **F4 (`goodfetch-dataset`, B1):** `F4.declaration_reads == 0`, `F4.validator_builds == 0`, `F4.validations <= 1`, `F4.transactions == 0`.
- **F5 (`goodfetch-crawl::hooks`, B1):** `F5.messages_no_hook == 0`, `F5.calls <= 1`, `F5.builds == 0` *(telemetry, `not_run_yet = "#1481"`)*.
- **F6 (`goodfetch-sink::driver`, B1):** `F6.opens == 0`, `F6.transactions <= 1`, `F6.writer_reads == 0` *(telemetry, `not_run_yet = "#1121"`)*.

---

### 2. Verified Entropy Findings (7 Properties + Deletion Test + Anti-Over-Abstraction)

#### High-Value Refactoring Targets

1. **`goodfetch_fetch_tier::driver` (`crates/foxhound/goodfetch-fetch-tier/src/driver.rs`, 1,024L) — FAIL `shallow-module` (`17/32`)**
   - **Verified evidence:**
     - `BrowserFailure(pub CallError)` (`driver.rs:382-400`) is a verbatim 40-line duplicate of `CallFailure(pub CallError)` (`driver.rs:359-377`), is **not re-exported** in `lib.rs`, and has only 2 construction sites (`transports/in_browser.rs:94,122`). Passes Deletion Test cleanly: `TransportFailure::Browser(CallFailure)` already carries variant identity.
     - Six `pub` functions in `driver.rs` (`Hop::idempotent`, `driver::met`, `TransportFailure::network_error`, `TransportFailure::error`, `FetchBounds::of`, `driver::fetch`) have **zero callers outside `goodfetch-fetch-tier`** (verified via workspace `rg`: external crates only use `Transport`, `Body`, `Hop`, `Reuse`, `Sending`, `Sent`, `TransportFailure` [enum + `.met()`], `CallFailure`, and `FetchFailure`).
     - `fetch` (`driver.rs:642`) and `fetch_with` (`driver.rs:689`) are redundant wrappers over `fetch_on` (`driver.rs:801`); callers inside the crate can use one unified `pub(crate) async fn fetch` (or `fetch` taking `FetchOptions::default()`), eliminating redundant entrypoints.
   - **Anti-over-abstraction check:** Do NOT pad private helpers to game the 50% ratio. Deleting `BrowserFailure`, unifying `fetch`/`fetch_with`, and tightening the 6 crate-internal `pub` items to `pub(crate)` genuinely shrinks the public interface to the true external ADR 0129 seam (`< 50%` public functions).

2. **`goodfetch-fetch-tier/src/tiers.rs` (5,384L) — Largest non-test Foxhound file, 4 independent concerns**
   - **Verified evidence:** Zero overlap with `#4290`, `#4280`, `#4117`. `tiers.rs` already delegates `calls`, `reading`, and `sitemap`, yet still mixes 4 independent responsibilities that change for different reasons:
     - `HttpTier` + `SessionTransports` + `WithLocale` + `build_caching` + `wrap_warc_if_all` + `transport_identity` + `BuiltError` (`L4027–4856`, ~830L; only 4 call sites in `FetchTiers::built`/`in_browser`).
     - Document decoding/analysis bridge: `Decoding`, `Decoded`, `Opened`, `OpenedReading`, `ReadAhead`, `Classified`, `Untouched`, `PageFacts`, `Judged`, `FieldsFound`, `Lesson`, `Signed` (`L1188–1717`, ~530L).
     - Served-page lifecycle registry: `Served`, `LightPage`, `AttemptKey*`, `OwnOpening`, `OwnedPages`, `AttemptPages`, `HandOverScope`, `TableCounts`, `Pages`, `Replaying`, `ServedPage` (`L159–1187`, ~1,030L).
     - Provenance & secret-hop/response helpers: `Chosen`, `tier_provenance`, `record_tier`, `RaceEnd`, `Race`, `record_race`, `SecretHop`, `first_hop`, `prepare_serve_hop`, `unaccepted_content_type`, `apply_conditional_revisit` (`L4857–5384`, ~528L).
   - Extracting private submodules (`tiers/http_tier.rs`, `tiers/decoding.rs`, `tiers/served.rs`, `tiers/provenance.rs`) leaves `FetchTiers` + `HandlerPages` cleanly focused (~2,200L) with zero public API changes.

3. **`goodfetch-crawl/src/work_items.rs` (3,343L) + `Positions::taken` & `Tally::sitemaps` — Multi-concern SQL store**
   - **Verified evidence:** Zero overlap with `#4290`, `#4280`, `#4117`. Bundles 3 independent concerns:
     - Partition domain handoff (`L3008–3342`, ~335L: `export_and_remove_domains`, `install_domain_handoff`, `PendingHandoffRow`, `collect_domain_seen_fingerprints`, `take_domain_attached_state`, `remove_domain_pending_and_counts`).
     - Validation & admission staging (`L413–1627`, ~1,215L: `check_request_headers`, `check_seeds`, `admit_seeds`, `admit`, `admit_keyed`, `Positions`, `Decided`).
     - Core schema + lease/commit/outcome/recovery SQL (`L65–406`, `L1628–2996`, ~1,790L).
   - Plus 2 trivial single-site allowlisted `field-leak`s in untouched files: `Positions::taken` (`staging.rs:595`) and `Tally::sitemaps` (`progress.rs:714`).

4. **`goodfetch_frontier::identity` (`crates/foxhound/goodfetch-frontier/src/identity.rs`, 913L) — FAIL `shallow-module` (`25/50`)**
   - **Verified evidence:** Mixes pure RFC 3986 URL-key/identity computation (`url_key`, `canonical_identity`, `declared_key_of`, `fuzz_url_key`, `Declared`, `Key`, `Fixed`, `Identities`, `Seen`) with 14+ standalone SQLite `&Connection` free functions (`read_lookup`, `ensure_forget_indexes`, `touch_visited`, `stamp_unseen_visited`, `forget_stale`, `redirect_hop`, `rewrite`, `redirect_reached`, `admit_reached`, `hold_reached`, `visit_pending`, `seen`, `visit_all`, `visitor`).
   - **Real deepening:** Split pure URL/identity key rules into `identity/key.rs` (or keep `identity.rs` pure) and wrap all SQLite visited-set operations behind a single cohesive `VisitedStore<'a>` handle (`VisitedStore::on(connection)` / `.with_unwritten(unwritten)`). External callers are finite and verified (5 files: `delivery.rs`, `attempt_outcome.rs`, `run_state/stored.rs`, `run_state/stored/lookup.rs`, `compat-writer/run_state.rs`). **Sequenced post-`#4290`/`#4280`/`#4117`** because `delivery.rs` overlaps all 3 PRs.

#### Explicitly Deferred (Blocked by Open Sibling PRs) or Dropped (Anti-Over-Abstraction)

| Target | Verdict | Rationale |
|---|---|---|
| `goodfetch-crawl/src/delivery.rs` (4,773L) | **DEFER (Wave 2, post-`#4290/#4280/#4117`)** | Touched by all 3 open PRs. When unblocked, extract ONLY the 2 genuinely separate concerns — continuous revisit maintenance (`L929–1139, 2830–2888, 3049–3455`, ~750L -> `delivery/continuous.rs`) and partition handoff commands (`L754–838, 1667–1748`, ~170L -> `delivery/partition.rs`). **Keep the core single delivery loop intact** (ADR 0126 `Size:` rationale). |
| `goodfetch-crawl/src/delivery/attempt.rs` (3,805L) | **DEFER (Wave 2, post-`#4290/#4117`)** | Already split into 8 submodules; touched by `#4290` and `#4117`. When unblocked, extract only the ~650L sample-comparison/tier-probing logic (`forced_probe`, `forced_sample`, `sample`, `browser_sample`, `light_sampled`, `blocking_differs`, `matches_browser`) -> `attempt/sampling.rs`. |
| `goodfetch-foxhound/src/crawl/context.rs` (`shallow-module` + 6 `field-leak`s) | **DEFER (Wave 2, post-`#4280`)** | `Attempt::params` (`crawl.rs:417`) and `CrawlContext::attempt` (`crawl/run.rs:693`) touch files modified by `#4280`. Once `#4280` lands, a small 4-file encapsulation retires **all 7** `goodfetch_foxhound` allowlist entries. |
| `goodfetch-crawl` allowlist (`CrawlRun::end`, `Declared::*`, `RunState::{pool, stored}`, `run_state::stored` shallow) + `SessionPool::changes` | **DEFER (Wave 2, post-`#4290/#4117`)** | All touch `delivery.rs`, `run_state.rs`, or `goodfetch-session-pool/src/pool.rs`. |
| `goodfetch-partitioned-crawl/src/coordinator.rs` (3,357L, 14 locks) | **DEFER (Wave 2, post-`#4280`)** | Touched by `#4280`. Consolidate correlated per-crawl maps (`known`, `by_partition_run`, `prepared`, `run_folders`, `domain_keys`, `start_params`, `known_domains`, `live_maps`) behind 1–2 cohesive state structs to eliminate multi-lock ordering hazards. |
| **`CrawlRun::browser` (264 sites in 18 modules)** | **DROP / KEEP ALLOWLISTED** | Fails Deletion Test if wrapped: `CrawlRun` is an internal composition bundle (ADR 0145) whose purpose is carrying `Arc<BrowserRun>`. Replacing `run.browser` with 20 pass-through getters would add shallow boilerplate. |
| **`goodfetch-dataset`, `goodfetch-extractor`, `goodfetch-sink`, `goodfetch-sql-tab`** | **NO ACTION (CLEAN)** | 0 `deslop-please` findings, 0 `ci/copies.json` entries, clean ADR 0129 drivers and F1/F4/F6 contracts. Do not manufacture work. |

---

### 3. Prioritized, File-Disjoint Closed-Loop Refactoring Batches

All 3 batches have **pairwise disjoint file sets** and preserve every ADR 0138/0140/0142 invariant. Batches **2A** and **2B** can execute **immediately in parallel** with zero conflict against `#4290`, `#4280`, or `#4117`; Batch **2C** executes as soon as `#4290`/`#4280`/`#4117` land (or on a rebased branch).

---

#### Batch 2A — `goodfetch-fetch-tier`: Deepen `driver` (`shallow-module` fix) & Decompose `tiers.rs` (5,384L)
- **Readiness:** **READY NOW** (0 overlap with `#4290`, `#4280`, `#4117`, Batch 2B, Batch 2C).
- **Gemini Model Score:** **`gemini-4-neon-high` (`-nh`)** — triggers rubric Criteria **#1** (TLS/proxy/secret-hop transport wiring in `HttpTier` & `driver`) and **#4** (F1 Shared path `Decoding`/`UntouchedReaders` in `tiers.rs`).
- **Exact Owned Files:**
  - `crates/foxhound/goodfetch-fetch-tier/src/lib.rs`
  - `crates/foxhound/goodfetch-fetch-tier/src/driver.rs` (+ `driver/failure.rs`)
  - `crates/foxhound/goodfetch-fetch-tier/src/transports/in_browser.rs`
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers.rs`
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers/http_tier.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers/decoding.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers/served.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers/provenance.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-fetch-tier/src/tiers/{calls.rs, sitemap.rs, reading.rs, tests.rs}` *(import adjustments only if needed)*
- **Real Callers Verified:**
  - External crates calling `goodfetch_fetch_tier`: `goodfetch-crawl`, `goodfetch-memory-site`, `goodfetch-foxhound` (benches/examples/tests). None call `BrowserFailure`, `Hop::idempotent`, `driver::met`, `TransportFailure::network_error`, `TransportFailure::error`, `FetchBounds::of`, or `driver::fetch`.
  - `goodfetch-foxhound/examples/counts.rs:247` names `"goodfetch_fetch_tier::tiers::calls::encoded::<*>"` — **MUST NOT move or rename `tiers::calls::encoded`!**
- **Options Considered & Chosen Lowest-Complexity Design:**
  - *Option 1 (Rejected):* Add a `FetchDriver` struct wrapping `Transport` and rewrite all 15 internal call sites. High churn for a stateless function pipeline.
  - *Option 2 (Chosen):*
    1. In `driver.rs`: delete duplicate `BrowserFailure` (`TransportFailure::Browser(CallFailure)`), update `transports/in_browser.rs:94,122`; tighten the 6 crate-only `pub` fns (`Hop::idempotent`, `driver::met`, `TransportFailure::network_error`, `TransportFailure::error`, `FetchBounds::of`, `driver::fetch`) to `pub(crate)` and remove `lib.rs` re-exports of `fetch`/`met`; unify `fetch` & `fetch_with` behind one `pub(crate) async fn fetch(..., options: FetchOptions<'_>)` (or keep a tiny private helper). Verify `driver` drops cleanly under 50% public functions.
    2. In `tiers.rs`: move the 4 cohesive blocks (`http_tier.rs` ~830L, `decoding.rs` ~530L, `served.rs` ~1,030L, `provenance.rs` ~528L) into private submodules under `tiers/`, re-exporting all existing `pub` types from `tiers.rs` so `lib.rs` and every downstream crate stay 100% unchanged. Update `tiers.rs` `//! Size:` header.
- **Test Baseline & Verification:**
  - `goodfetch-fetch-tier` (149 unit/integration tests) + compile-check downstream `goodfetch-crawl` & `goodfetch-foxhound`:
    - `cargo clippy -p goodfetch-fetch-tier -p goodfetch-crawl -p goodfetch-memory-site --all-targets -- -D warnings`
    - `cargo nextest run -P quick -p goodfetch-fetch-tier`
    - `cargo run -p xtask -- modules`
    - `just counts --fast` (B1/B4 — verify F1 rows unchanged, especially `F1.parses`, `F1.selector_compilations`, `F1.analysis_handoffs`).
- **Quality Register & Anti-Regression Constraints:**
  - Zero change to `F1.*` or `E6.*` rows; `tiers::calls::encoded` symbol path preserved for `examples/counts.rs:247`.
  - No new `#[allow]`, no new `unwrap()`, no new `modules.toml` cycles (all new modules are private submodules of `tiers`, zero new top-level modules).

---

#### Batch 2B — `goodfetch-crawl`: Decompose `work_items.rs` (3,343L) & Retire `Positions::taken` + `Tally::sitemaps`
- **Readiness:** **READY NOW** (0 overlap with `#4290`, `#4280`, `#4117`, Batch 2A, Batch 2C).
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — triggers **0** of Criteria #1–#4 (mechanical intra-crate submodule split of existing SQL helpers + 2 single-site field encapsulations; zero SQL statement changes, zero concurrency changes).
- **Exact Owned Files:**
  - `crates/foxhound/goodfetch-crawl/src/work_items.rs`
  - `crates/foxhound/goodfetch-crawl/src/work_items/admission.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-crawl/src/work_items/handoff.rs` *(new private submodule)*
  - `crates/foxhound/goodfetch-crawl/src/staging.rs` *(line 595: replace `positions.taken()` leak with domain method)*
  - `crates/foxhound/goodfetch-crawl/src/run_state/tally.rs`
  - `crates/foxhound/goodfetch-crawl/src/progress.rs` *(line 714: replace `counted.sitemaps()` leak with domain method on `Tally`)*
- **Real Callers Verified:**
  - `work_items::*` is entirely `pub(crate)` except `pub fn url_of` (`lib.rs:57`, consumed by `goodfetch-foxhound/src/composition.rs:45`). Re-exporting from `work_items.rs` keeps every caller in `goodfetch-crawl` untouched!
  - `Positions::taken` has 1 caller (`staging.rs:595`); `Tally::sitemaps` has 1 caller (`progress.rs:714`).
- **Options Considered & Chosen Lowest-Complexity Design:**
  - *Option 1 (Rejected):* Promote `handoff` and `admission` to new top-level modules in `goodfetch-crawl/src/` (would worsen `wide-directory` = 49 and churn `modules.toml`).
  - *Option 2 (Chosen):*
    1. Split `work_items.rs` into private submodules: `work_items/handoff.rs` (`L3008–3342`, ~335L Partition domain export/install) and `work_items/admission.rs` (`L413–1627`, ~1,215L header/seed validation, sitemap/syndication/link admission, `Positions`, `Decided`), keeping core `TABLES` + leasing/claiming/commit/outcomes/recovery (~1,790L) in `work_items.rs`.
    2. Encapsulate `Positions::taken` by adding a domain method on `Positions` (e.g., `Positions::into_staged(...)` or `Positions::finish(...)` — NOT a getter!) used at `staging.rs:595`, and encapsulate `Tally::sitemaps` by moving `CrawlRunProgress` / live-counts projection onto `Tally::fill_progress(...)` used at `progress.rs:714`.
- **Test Baseline & Verification:**
  - `goodfetch-crawl` (265 unit tests):
    - `cargo clippy -p goodfetch-crawl --all-targets -- -D warnings`
    - `cargo nextest run -P quick -p goodfetch-crawl`
    - `cargo run -p xtask -- modules`
    - `just counts --fast` (verify F2/F3 counts unchanged — 0 extra `prepare_cached` statements or transactions).
- **Quality Register & Anti-Regression Constraints:**
  - Retires **2** `ci/deslop-please.allow` entries (`Positions::taken`, `Tally::sitemaps`) at next integration allowlist shrink (with `Quality-change: ci/deslop-please.allow:` trailer).
  - Keep every SQL query string verbatim so SQLite statement cache hit rate (`F2.prepares == 0`, `F3.prepares == 0`) is 100% preserved.

---

#### Batch 2C — `goodfetch-frontier`: Deepen `identity` Behind `VisitedStore` (`shallow-module` fix)
- **Readiness:** **POST-`#4290` / `#4280` / `#4117`** (touches `goodfetch-crawl/src/delivery.rs`, which all 3 open PRs modify). Strictly file-disjoint from Batches 2A and 2B!
- **Gemini Model Score:** **`gemini-4-neon-high` (`-nh`)** — triggers Criteria **#2** (`UnwrittenVisits` lock ordering & `PendingVisit` drop invariants on batched writes) and **#4** (F3 Shared path, `#[inline(never)]` `admit_hop` Callgrind symbol, `X40` `frontier::enqueue` heap budget).
- **Exact Owned Files:**
  - `crates/foxhound/goodfetch-frontier/src/lib.rs`
  - `crates/foxhound/goodfetch-frontier/src/identity.rs`
  - `crates/foxhound/goodfetch-frontier/src/identity/key.rs` *(new private submodule for pure RFC 3986 URL key & `Declared`/`Key`/`Fixed`)*
  - `crates/foxhound/goodfetch-frontier/src/identity/{chain_end.rs, merging.rs, tests.rs}`
  - `crates/foxhound/goodfetch-frontier/src/{admit.rs, behind.rs, bounds.rs, invariants.rs, learn.rs, metamorphic.rs, trap_links.rs}`
  - `crates/foxhound/goodfetch-crawl/src/{attempt_outcome.rs, delivery.rs, run_state/stored.rs, run_state/stored/lookup.rs}`
  - `crates/foxhound/goodfetch-foxhound/examples/compat-writer/run_state.rs`
- **Real Callers Verified (exhaustive workspace scan):**
  - `delivery.rs:983,1021,1022,1631` (`ensure_forget_indexes`, `stamp_unseen_visited`, `forget_stale`)
  - `attempt_outcome.rs:333,395,396` (`touch_visited`, `stamp_unseen_visited`, `forget_stale`)
  - `run_state/stored.rs:551,605,625` (`admit_reached`, `hold_reached`, `visit_pending`)
  - `run_state/stored/lookup.rs:51` (`read_lookup`)
  - `compat-writer/run_state.rs:728` (`stamp_unseen_visited`)
  - Pure key callers (unchanged signatures!): `work_items.rs:3112,3291` (`declared_key_of`, `canonical_identity`), `tier_choice/weighing.rs:69` (`url_key`), `handoff.rs:739` (`declared_key_of`), `fuzz_targets/url_key.rs:6` (`fuzz_url_key`).
- **Options Considered & Chosen Lowest-Complexity Design:**
  - *Option 1 (Rejected):* Introduce a `trait VisitedBackend` with SQLite + in-memory adapters. Violates `STYLE.md` ("SQLite in a temporary file is a stand-in, so it gets no trait").
  - *Option 2 (Chosen):*
    1. Keep pure URL-key/identity value functions (`url_key`, `canonical_identity`, `declared_key_of`, `fuzz_url_key`) in `identity/key.rs` (re-exported at `lib.rs` so non-SQL callers never churn).
    2. Introduce concrete `pub struct VisitedStore<'a> { connection: &'a Connection, unwritten: Option<&'a UnwrittenVisits> }` with constructors `VisitedStore::new(connection)` and `.with_unwritten(unwritten)`, absorbing the 11 public SQLite free functions (`read_lookup`, `ensure_forget_indexes`, `touch_visited`, `stamp_unseen_visited`, `forget_stale`, `redirect_hop`, `rewrite`, `redirect_reached`, `admit_reached`, `hold_reached`, `visit_pending`) into cohesive methods on `VisitedStore`.
    3. Replace all 5 external caller files in place (no compat aliases per `pre-release` policy).
    4. Preserve `#[inline(never)]` on `VisitedStore::admit_hop` (or keep the named `#[inline(never)]` frame) and verify `goodfetch-foxhound/examples/counts.rs` Callgrind symbol matching!
- **Test Baseline & Verification:**
  - `goodfetch-frontier` (188 tests) + `goodfetch-crawl` (265 tests) + `compat-writer`:
    - `cargo clippy -p goodfetch-frontier -p goodfetch-crawl -p goodfetch-foxhound --all-targets -- -D warnings`
    - `cargo nextest run -P quick -p goodfetch-frontier -p goodfetch-crawl`
    - `cargo run -p xtask -- modules`
    - `just counts --fast` (verify every `F3.*` row holds at 0 reads/prepares/transactions).
- **Quality Register & Anti-Regression Constraints:**
  - Resolves the 2nd and final failing Foxhound `deslop-please` check (`goodfetch_frontier::identity`).
  - Zero heap growth on `frontier.heap_per_url` (`<= 8`), `frontier.heap_before_spill` (`<= 95`), and `X40` (`VisitedStore<'a>` is a zero-allocation borrowed handle `(connection, Option<&UnwrittenVisits>)`, 16 bytes on stack!).

---

### 4. Items Requiring Owner Confirmation

1. **`CrawlRun::browser` permanent allowlist posture:** Confirm keeping `field-leak goodfetch_crawl::crawl_run::CrawlRun::browser` in `ci/deslop-please.allow` rather than introducing shallow pass-through wrappers (ADR 0145 explicitly defines `CrawlRun` as a record carrying `Arc<BrowserRun>`).
2. **`goodfetch-fetch-tier::driver` narrowed exports (Batch 2A):** Under `pre-release`, `goodfetch-fetch-tier` is an internal crate (not published in SDKs per `STYLE.md`). Confirm narrowing crate-internal-only `pub` items (`fetch`, `met`, `FetchBounds::of`, `Hop::idempotent`, `TransportFailure::{network_error, error}`) to `pub(crate)` is acceptable (zero external callers exist in the workspace).
3. **Quality Register Exceptions `X3` (`#2289`) & `X40` (`#3488`):** Explicitly kept out of Run 2 structural batches — both are tracked performance-optimization tickets, not architecture-entropy refactors; no register limit is loosened.
4. **Wave 2 sequencing (post-`#4290`/`#4280`/`#4117`):** Confirm whether coordinator should schedule Wave 2 (`delivery.rs` continuous/partition extraction, `attempt.rs` sampling extraction, `goodfetch-foxhound/src/crawl/context.rs` 7-entry allowlist sweep, and `coordinator.rs` 14-lock consolidation) once those three open PRs merge.

---

## Part 3 — SDKs, CLI, MCP & Adapters

- **Audited baseline:** `origin/main` @ `659ab8e9d5` (`#4288`, post-`#4287`) cross-referenced against open `PR #4290` (`origin/chore/deslop-and-lint-cleanup` @ `8ff38ce0be`) and sibling open PRs (`#4280`, `#4277`, `#4236`, `#4183`, `#4182`) for **zero duplication**.
- **Scope:** `crates/goodfetch-collie-client`, `crates/goodfetch-mcp`, `sdks/typescript/*`, `sdks/python/*`, `adapters/*` (CLI executable composition roots live in `crates/goodfetch-collie` [Run 1] and `crates/foxhound/goodfetch-foxhound` [Run 2]; shared client/MCP/SDK surfaces are mapped here).
- **Policy:** `pre-release` (`0.0.0`), 7 Engineering Properties + `codebase-design` Deletion Test + anti-over-abstraction guardrail; Gemini-only execution (`-nh` / `-nm`).

---

### 1. Architecture Map, Dependency Graph & State Ownership

```text
                       goodfetch-protocol (Wire Contracts & MCP Projection Rules)
                                          │
          ┌───────────────────────────────┼───────────────────────────────┐
          ▼                               ▼                               ▼
crates/goodfetch-collie-client     crates/goodfetch-mcp       xtask codegen -> JSON Schema
  (Rust async+blocking SDK core)   (Shared Collie+Foxhound)        │               │
  ├─ transport (sockets/stdio)     ├─ server (ServerHandler)       ▼               ▼
  ├─ rpc (+ again, relink)         ├─ engine (1-actor RPC)    sdks/typescript/  sdks/python/
  ├─ redirect (promoted in #4290)  ├─ profiles & projection   ├─ collie-client  ├─ collie-client
  ├─ call / raw_call / event_stream├─ resources & revisions   │  (runtime+gen)  │  (anyio+sync+gen)
  ├─ host / connection / run       ├─ oauth (RFC 9728 + JWT)  ├─ collie         ├─ collie
  ├─ published / blocking          └─ transports (stdio/HTTP) └─ foxhound       └─ foxhound
  └─ generated (events/handles)                                    │               │
                                                                   ▼               ▼
                                                              adapters/collie/* & adapters/foxhound/*
                                                              (ai-sdk, langchain [TS+Py], mastra, llamaindex [Py])
```

#### State Ownership & Concurrency Invariants
- **`crates/goodfetch-collie-client`**: Actor-owned RPC (`rpc::serve` task owns `Calls`, `DelayQueue`, write queue, and relinking state; callers communicate via channels so `Call`/`Query` futures run on any executor per ADR 0081). `PR #4290` already promoted `rpc/redirect.rs` -> top-level `src/redirect.rs` with `RedirectSlot`, eliminating the 6-item `rpc <-> rpc::redirect` tangle.
- **`crates/goodfetch-mcp`**: Strictly acyclic `modules.toml` (`server -> {engine, profiles, projection, resources, revisions, sync}`, `transports -> {engine, oauth, server}`). One actor task per MCP session owns its JSON-RPC engine link (`engine.rs`, 1,041L); `sync.rs` enforces ADR 0148 interrupted-lock semantics. Zero `deslop-please` gated violations.
- **`sdks/typescript/*`**: Shared runtime in `@goodfetch/collie-client` (`client-connection.ts` 1,601L, `rpc.ts` 1,173L, `decoding.ts` 1,013L, `run.ts` 927L, `engine-choice.ts` 648L, `product-connection.ts` 641L); thin Product facades (`collie.ts` 219L, `foxhound.ts` 534L) + Foxhound crawl runtime (`crawl-run.ts` 1,324L, `crawl.ts` 1,028L).
- **`sdks/python/*`**: `anyio` async core + hand-written sync twins running on a dedicated loop thread inside the same modules (`crawl_run.py` 2,337L, `crawl.py` 2,294L, `connection.py` 1,760L, `_rpc.py` 1,461L, `run.py` 1,323L, `foxhound.py` 1,090L, `collie.py` 947L).
- **`adapters/*`**: All 6 TS packages (`collie/{ai-sdk,langchain,mastra}` and `foxhound/{ai-sdk,langchain,mastra}`) are lean (`81`–`176L` each) and share `adapters/collie/shared/index.ts` (157L) + `adapters/foxhound/shared/index.ts` (128L) bundled cleanly by `tsdown` (zero published Collie dependency in Foxhound packages, ADR 0095). Python has 3 packages (`collie/langchain`, `foxhound/langchain`, `foxhound/llamaindex`).

---

### 2. Live Open-PR Overlap Matrix (Zero-Conflict Guardrail)

| Open PR | Branch | Run 3 Files Touched | Planning Impact |
|---|---|---|---|
| **`#4290`** | `chore/deslop-and-lint-cleanup` | `goodfetch-collie-client/{modules.toml, src/{call,connection,event_stream,host,lib,raw_call,redirect,rpc,run,run_view}.rs}`, `ci/deslop-please.allow` | **Rebase/sequence after `#4290`** before any `goodfetch-collie-client` batch; zero duplication of `redirect.rs` promotion. |
| **`#4280`** | `spec/611-service-runs` | `goodfetch-collie-client/src/settings.rs`, `sdks/python/{collie-client/{connection,run,run_view}.py, foxhound/{crawl_run,foxhound}.py, manifest.toml}`, `sdks/typescript/collie-client/src/runtime.ts`, MCP/adapter snapshots | Do **not** refactor Python `connection.py`/`run.py`/`crawl_run.py` until `#4280` lands. |
| **`#4277`** | `spec/576-locators` | `goodfetch-collie-client/src/{call.rs, generated/*}`, MCP & adapter snapshots | Coordinate `call.rs` edits if `#4277` is still open. |
| **`#4236`** | `spec/m2-3082-session-explain` | `goodfetch-collie-client/src/{blocking,connection_type,run}.rs`, `sdks/typescript/collie-client/src/{client-connection,connection}.ts`, `sdks/python/{connection,run,collie,foxhound}.py` | **Minor overlap** with `client-connection.ts` (`open()` lines 452–463 vs `#4236`'s `explainSettings` methods — disjoint regions, trivial merge). |
| **`#4183`** | `spec/m2-3079-python-websocket` | `sdks/python/collie-client/src/goodfetch_collie_client/{_opened,handle,listeners,run,schedules}.py`, `sdks/python/manifest.toml` | Do **not** touch Python listeners/handles until `#4183` lands. |
| **`#4182`** | `spec/m2-3225-vitest-signals` | `sdks/typescript/collie/src/collie.test.ts` (replaces `expect.poll`) | `collie.test.ts:187` fix lives primarily in `client-connection.ts` (zero conflict with `#4182`!). |

---

### 3. TS / Python / Rust Parity & Surface Deviations

Audited across all 5 SDK manifests (`sdks/typescript/manifest.toml` [487 members], `sdks/python/manifest.toml`, `crates/goodfetch-collie-client/manifest.toml`, `crates/goodfetch-collie/manifest.toml`, `crates/foxhound/goodfetch-foxhound/manifest.toml`), runtime entry points, and framework adapters:

1. **Catalog Coverage (`[[unreached]]`) — Near-100% Parity (60/61 identical):**
   - Out of 61 unique `[[unreached]]` catalog entries across TS, Python, and Rust, **60 match identically** across all three languages (operator/daemon/group/dataset/route/dialog/borrow/login entries intentionally deferred or CLI-only).
   - **Sole manifest delta (`1/61`):** `crawl.serve` is marked `[[unreached]]` in `sdks/python/manifest.toml` (with reason: sent internally by worker processes spawned by `start_crawl(..., workers=N)`), whereas TS (`startCrawl` `workers` option) and Rust (`StartCrawl::workers`) map `entry = "crawl.serve"`. Pure manifest annotation difference — **no missing runtime feature**; leave alone unless standardizing manifest annotations.
2. **Idiomatic Surface Differences (`only` entries — all justified by ADRs 0077/0081/0099):**
   - Rust uses fluent builders (`Start`, `StartCrawl`, `Call`, `Query`, `RawCall`), `EventStream` (no `on`/listener wrapper), and `blocking::*` twin modules; TS uses options objects, `AbortSignal`, `await using`, and `on()` -> `Subscription`; Python uses keyword arguments, `anyio` cancel scopes, and paired `Async<Name>` / `<Name>` classes. `xtask sdk-manifests` and `xtask sdk-exports` already gate every deviation (passing 100%).
3. **Runtime Behavioral Deviation — Cold-Start `traceContextHooks()` Ordering (TS-only bug!):**
   - **Python** (`_trace_context.py`) resolves optional `opentelemetry` synchronously on demand; **Rust** (`trace_context.rs`) reads a synchronous closure/seam.
   - **TypeScript** (`sdks/typescript/collie-client/src/client-connection.ts:455`) uniquely awaits an asynchronous dynamic `import("@opentelemetry/api")` **before** calling `connection.#hello(options)`. Because `hello` never carries `_meta.traceparent` in any SDK (verified across TS/Python/Rust), TS alone stalls the `hello` handshake and delays arming the `timeout.connect` timer behind module-loader I/O on the first connection in a process — directly causing the deterministic `collie.test.ts:187` failure below.
4. **Adapter Structural Deviation — Python LangChain Helper Duplication (`~100L`):**
   - **TypeScript adapters** (`adapters/foxhound/{ai-sdk,langchain,mastra}`) import shared JSON/error helpers from `adapters/collie/shared/index.ts` (bundled inline at build time by `tsdown`, preserving ADR 0095's no-cross-Product runtime dependency rule).
   - **Python adapters** (`uv_build`, unbundled) cannot depend on `goodfetch-collie-langchain` from `goodfetch-foxhound-langchain` (ADR 0095). As a result, `adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/tools.py` (396L) duplicates `_pascal`, `_python_type`, `_input_model_for`, and `_format_error` (~95 lines) verbatim from `adapters/collie/langchain/src/goodfetch_collie_langchain/tools.py` (247L).
   - Note: Both `goodfetch-collie-langchain` and `goodfetch-foxhound-langchain` already declare `goodfetch-collie-client==0.0.0` in `[project.dependencies]`, and `goodfetch-collie-client` already depends on `pydantic` and owns `generated/mcp_tools.py` (`McpToolSpec`) + `GoodfetchError`. However, because `goodfetch-collie-client` is a published SDK package (`xtask sdk-exports` gated), extracting adapter-only Pydantic/LangChain helpers into it requires careful surface evaluation (see Batch R3-3 below).
5. **Python Hand-Written Async+Sync Twin File Size (`crawl_run.py` 2,337L, `crawl.py` 2,294L):**
   - Cohesive dual-class modules (`AsyncCrawlRun` + `CrawlRun`, `AsyncCrawlContext` + `CrawlContext`), clean under `pyright --strict`, `mypy --strict`, and `ruff`. Active overlap with `PR #4280` and `#4236` -> **Leave alone** (fails Deletion Test to split artificially while PRs are in flight).

---

### 4. Root Cause & Minimal Fix: `sdks/typescript/collie/src/collie.test.ts:187`

#### Verified Reproduction (Read-Only)
Command run:
```bash
GOODFETCH_TEST_SUITE=quick pnpm exec vitest run --sequence.seed 3379421586839462000 sdks/typescript/collie/src/collie.test.ts
```
Observed result:
- Test `collie.test.ts:187` (`"fails connect() with deadline_exceeded once timeout.connect's default passes with hello unanswered"`) ran **1st out of 48** under seed `3379421586839462000` (`0/48` for 10.94s -> `1 failed` at `10009ms`, then all remaining 47 tests passed in `140ms`).

#### Exact Root Cause
1. In `sdks/typescript/collie-client/src/trace-context.ts:67-77`:
   ```ts
   let loading: Promise<TraceContextHooks> | undefined;
   export function traceContextHooks(): Promise<TraceContextHooks> {
     loading ??= import(/* @vite-ignore */ OPENTELEMETRY_API).then(hooksOf, () => NONE_HOOKS);
     return loading;
   }
   ```
   `loading` is a process-wide module-level cache initialized lazily via a real asynchronous dynamic `import("@opentelemetry/api")`.
2. In `sdks/typescript/collie-client/src/client-connection.ts:452-459`:
   ```ts
   static async open(options: ClientConnectionOptions): Promise<ClientConnection> {
     const connection = new ClientConnection(options);
     try {
       const hooks = await traceContextHooks();
       connection.#traceContext = hooks.source;
       connection.#traceRunner = hooks.run;
       await connection.#hello(options);
       await connection.#setLimits(options.limits ?? [], options.signal);
   ```
3. In `sdks/typescript/collie/src/collie.test.ts:191-197`:
   ```ts
   vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
   try {
     const played = playScript("connect/hello-never-answered.json");
     const connected = failure(connectOver(played.transport));
     await vi.advanceTimersByTimeAsync(30_000);
     const error = await connected;
   ```
4. **Why it is seed-dependent and 100% deterministic:**
   - When *any* earlier test called `connectOver(...)`, `loading` is already a resolved Promise -> `await traceContextHooks()` settles in 1 microtask -> `connection.#hello(options)` runs inside `advanceTimersByTimeAsync(30_000)` -> `within()` arms fake `setTimeout(..., 30_000)` -> fake timer fires -> **PASS (2ms)**.
   - Under `--sequence.seed 3379421586839462000`, test `:187` runs **first** while `loading === undefined`. Real dynamic `import("@opentelemetry/api")` performs real async module-resolution I/O (taking several real milliseconds), outliving all microtasks/macrotasks flushed by `await vi.advanceTimersByTimeAsync(30_000)`.
   - Consequently: (a) `advanceTimersByTimeAsync(30_000)` advances fake `Date.now()` by 30,000ms while **zero timers are armed** and returns immediately; (b) milliseconds later `import()` finishes and `connection.#hello()` finally runs, reads the already-advanced `Date.now()`, and arms a brand-new fake `setTimeout(..., 30_000)`; (c) nothing ever advances fake timers again, so `await connected` hangs until Vitest's 10,000ms real wall-clock timeout kills it!

#### Minimal Production Fix (Zero Polling, Fixes Cold-Connect Latency Too)
In `sdks/typescript/collie-client/src/client-connection.ts:452-463`, overlap `traceContextHooks()` with `#hello(options)` and await it immediately after `#hello` (before `#setLimits`):
```ts
  static async open(options: ClientConnectionOptions): Promise<ClientConnection> {
    const connection = new ClientConnection(options);
    try {
      const hooksLoading = traceContextHooks();
      await connection.#hello(options);
      const hooks = await hooksLoading;
      connection.#traceContext = hooks.source;
      connection.#traceRunner = hooks.run;
      await connection.#setLimits(options.limits ?? [], options.signal);
    } catch (error) {
      await connection.#end();
      throw error;
    }
```
Why this is strictly minimal, safe, and complete:
- `hello` **never** carries `_meta` trace context (`#hello()` calls `this.#channel.call("hello", this.#helloParams(options), { signal })` without `carry(...)`), and no incoming SDK-handler request can arrive before `hello` finishes.
- `traceContextHooks()` catches all errors internally (`.then(hooksOf, () => NONE_HOOKS)`), so `hooksLoading` can **never** produce an unhandled rejection if `#hello` throws!
- Because `connectOver` -> `openOver` -> `ClientConnection.open` -> `#hello` -> `#answerWithin` -> `within` now runs **synchronously up to `setTimeout(..., 30_000)` before the first `await`**, both `hello` enqueueing and the `timeout.connect` timer are armed immediately regardless of cold/warm `traceContextHooks()` cache state.
- `#setLimits` (`usage.set`) and every subsequent call / incoming handler still receive the loaded `#traceContext` and `#traceRunner`.
- Update the stale comment in `sdks/typescript/collie-client/src/trace-context.ts:7-8` ("loaded once, before a Connection's `hello`" -> "started when a Connection opens and awaited before its first post-`hello` call").
- Add a deterministic regression test (cold-module-cache `vi.resetModules()` or `collie.test.ts` verified under `--sequence.seed 3379421586839462000` and isolated `-t "fails connect\(\) with deadline_exceeded"`).

---

### 5. Concrete Closed-Loop Refactoring Batches (Run 3)

#### Batch R3-1 — Fix TS `collie.test.ts:187` Cold-Cache `traceContextHooks()` Race *(Priority: P0 — Active Test Failure)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — 3-line ordering fix in one async factory, zero wire/protocol/security change, deterministic reproducer.
- **Exact Files (3):**
  - `sdks/typescript/collie-client/src/client-connection.ts` (`ClientConnection.open`, lines 452–463)
  - `sdks/typescript/collie-client/src/trace-context.ts` (header doc comment lines 7–8)
  - `sdks/typescript/collie/src/collie.test.ts` (or a dedicated cold-import unit test in `sdks/typescript/collie-client/src/trace-context.test.ts` / `collie.test.ts` — keep `collie.test.ts` minimal to avoid conflict with `#4182`)
- **Callers Verified:** All callers of `ClientConnection.open` (`product-connection.ts`: `openEngine`, `openOver`, `openDaemon`, `openRemote`, `openWorkerTarget`). None rely on `#traceContext` during `hello`.
- **Options Considered:**
  1. *Chosen (Lowest Complexity):* Kick off `traceContextHooks()` before `#hello`, await it after `#hello` and before `#setLimits`. Fixes both the test race and real cold-start handshake latency in 3 lines with zero test-only seams.
  2. *Rejected:* Waiting/polling for `played.messages.length > 0` in `collie.test.ts:187` (violates `#4182`'s no-polling rule and leaves production `connect()` stalling `hello` behind optional `@opentelemetry/api` I/O).
  3. *Rejected:* Eager top-level `import("@opentelemetry/api")` (violates ADR 0078: importing the SDK must do no I/O).
- **Verification & Anti-Regression:**
  - `GOODFETCH_TEST_SUITE=quick pnpm exec vitest run --sequence.seed 3379421586839462000 sdks/typescript/collie/src/collie.test.ts`
  - `GOODFETCH_TEST_SUITE=quick pnpm exec vitest run -t "fails connect\(\) with deadline_exceeded" sdks/typescript/collie/src/collie.test.ts` (proves cold-cache pass when run completely alone!)
  - `GOODFETCH_TEST_SUITE=quick pnpm exec vitest run sdks/typescript/collie/tests/trace-context.test.ts sdks/typescript/collie/tests/sdk-handlers.test.ts`
  - `pnpm --filter @goodfetch/collie-client --filter @goodfetch/collie typecheck` + `oxlint`.

#### Batch R3-2 — Encapsulate Remaining Post-`#4290` `goodfetch-collie-client` Field Leaks *(Priority: P2 — Sequence After `#4290`)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — internal Rust client struct encapsulation in 3 files (`call.rs`, `rpc.rs`, `rpc/again.rs`); zero public API or wire change.
- **Exact Files (3–4, sequence AFTER `PR #4290` merges):**
  - `crates/goodfetch-collie-client/src/call.rs`: move `edit`, `try_edit`, `set_note`, `set_settled`, and `send_into_future` (reading `self.sender.trace_context()` internally) onto `impl<P> Request<P>` so `Call` and `Query` never access `self.request.{params, note, settled, sender}` directly (**resolves 4 allowlist entries**: `Request::{note, params, sender, settled}`).
  - `crates/goodfetch-collie-client/src/rpc.rs` & `crates/goodfetch-collie-client/src/rpc/again.rs`: add `pub(super) async fn next_expired(&mut self) -> i64` (or `poll_expired(&mut self, cx: &mut Context<'_>) -> Poll<Option<i64>>` + `expire_next`) on `Calls` so `serve` (`rpc.rs:1013`) and `meanwhile` (`rpc/again.rs:218`) never reach into `calls.deadlines` (**resolves 1 allowlist entry**: `Calls::deadlines`).
  - Optional in same batch (if `#4236` not conflicting): check `Host::id` — `run.rs:576` (`Run::explain_settings`) can move onto `Host::explain_settings(&self)` or keep `Host::id` allowlisted because `goodfetch-foxhound`'s `CrawlContext::enqueue_links` legitimately passes `Locator::id` across crates (if `Host::id` stays cross-crate, leave `Host::id` allowlisted rather than adding a cross-crate Foxhound coupling to Collie!).
- **Options Considered:**
  1. *Chosen:* Encapsulate `Request` (4 leaks) + `Calls::deadlines` (1 leak) = **5/6 remaining `goodfetch-collie-client` field-leaks retired** with zero cross-crate coupling; leave `Host::id` allowlisted (real cross-crate seam for `Locator::id` used by `goodfetch-foxhound`).
  2. *Rejected:* Hiding `Host::id` by pushing Foxhound-specific `enqueue_links` helpers into `goodfetch-collie-client` (violates ADR 0087: Collie crates never know Foxhound).
- **Verification:**
  - `cargo clippy -p goodfetch-collie-client --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p goodfetch-collie-client`
  - `cargo run -p xtask -- modules`
  - Allowlist shrink (`5` entries) batched at integration time only (with `Quality-change:` trailer).

#### Batch R3-3 — Optional Low-Priority Cleanup: Deduplicate Python LangChain Adapter Helpers *(Priority: P3 — Optional)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — pure Python helper extraction; zero protocol/runtime/security impact.
- **Exact Files (3):**
  - `sdks/python/collie-client/src/goodfetch_collie_client/_tool_adapter.py` *(new private-or-internal helper? Wait — check `STYLE.md` Python `__all__` rule!)*
  - `adapters/collie/langchain/src/goodfetch_collie_langchain/tools.py`
  - `adapters/foxhound/langchain/src/goodfetch_foxhound_langchain/tools.py`
- **Design Tradeoff (Apply Deletion Test Carefully!):**
  - **Option A:** Put `_input_model_for` and `_format_error` into a small `tool_support` submodule of `goodfetch-collie-client` (requires adding manifest entries + `xtask sdk-exports` upkeep for a public/semi-public helper whose ONLY users are two LangChain adapters, and couples `goodfetch-collie-client` to LangChain's `{"ok": False, "error": ...}` JSON envelope!).
  - **Option B (Recommended — Leave Alone unless a 3rd Python adapter needs it):** Keep the ~95-line `_pascal` / `_python_type` / `_input_model_for` / `_format_error` copy in `collie/langchain/tools.py` and `foxhound/langchain/tools.py` (with a 1-line comment linking the two, mirroring `goodfetch-mcp`'s error envelope). **Why:** Pushing framework-adapter JSON formatting into the core `goodfetch-collie-client` SDK violates separation of concerns and bloats the published SDK API for 2 callers (`codebase-design` Deletion Test). Only extract if a 3rd Python tool adapter (e.g., CrewAI/PydanticAI) is added.

---

### 6. Explicitly Evaluated & Left Alone (Anti-Over-Abstraction Guardrail)

| Target | Observed Metric | Verdict | Rationale (Deletion Test / ADR) |
|---|---|---|---|
| `goodfetch_collie_client::run` (`shallow-module`) | `Start` exposes 10 fluent builder methods | **Keep Allowlisted** | Standard Rust fluent builder (`Start::run_id`, `tags`, `limits`, `settings`, `timeout`, `plan`, `recording`, etc.); padding private helpers violates `codebase-design`. |
| `goodfetch_collie_client::generated` (`shallow-module` + `events <-> handles` `module-cycle`) | Generated code (`20` handles, `events <-> handles`) | **Keep Allowlisted** | Generated facade (`xtask codegen`); `events` emits typed handles (`Page`, `Session`, `WebSocket`) while handles expose `events()` returning `SessionEvent`/`PageEvent`. Artificial trait-boxing just to silence SCIP would degrade public Rust SDK ergonomics. |
| `crates/goodfetch-mcp` (`src/tests.rs` 4,087L) | `0` gated deslop issues; 36 tests in 1 test file | **Leave Alone** | Informative `long-file` on test-only file; production `goodfetch-mcp/src/*.rs` is strictly acyclic and cleanly split (`server`, `engine`, `oauth`, `transports/http`, `profiles`, `projection`, `resources`). Splitting `tests.rs` has low ROI now. |
| `sdks/typescript/collie-client/src/client-connection.ts` (1,601L) & `sdks/python/foxhound/src/goodfetch_foxhound/crawl*.py` (2,337L / 2,294L) | Large cohesive runtime files | **Defer / Leave Alone** | Active overlap with `#4236` and `#4280`; TS/Python files already pass `oxlint`, `tsc`, `pyright --strict`, `mypy --strict`, and `ruff` cleanly. |
| `adapters/collie/*` vs `adapters/foxhound/*` (TS) | 81–176L per adapter | **Clean — No Action** | Already share `adapters/collie/shared/index.ts` and `adapters/foxhound/shared/index.ts` via `tsdown` with zero runtime cross-Product dependency (ADR 0095). |

---

## Part 4 — Tooling & Harnesses

- **Audited baseline:** `origin/main` @ `659ab8e9d5` (`#4288`, post-`#4287`) cross-referenced against open `PR #4290` (`origin/chore/deslop-and-lint-cleanup` @ `8ff38ce0be`), `PR #4289` (`chore/post-retro-docs-lints`), `PR #4282` (`spec/4144`), `PR #4278` (`spec/4143`), `PR #4269` (`spec/4142`), and the post-`#4184` repo-fixes notes.
- **Scope (Focused / Light):** `xtask/`, `crates/goodfetch-test-support/`, `crates/goodfetch-simulation/`, `proving-ground/`, `goodfetch-bench/`.
- **Policy:** Light pass only — fix real cycles/tangles, post-`#4282` visibility cleanup, and high-leverage static checks; do **not** spam shallow getters on pure IR/DTO structs or collide with active Layer 1/2/3 benchmark PRs (`#4269`/`#4278`/`#4282`).

---

### 1. Crate Inventory & Live Open-PR Overlap Matrix

| Crate | Size / Structure | Post-`#4290` Gated Findings | Active Open-PR Overlap | Pass Verdict |
|---|---|---|---|---|
| **`xtask/`** | 152K LOC, 151 top-level entries | **3** unallowlisted (`Row::today`, `Today::value`, `compare::trials` — all deleted/resolved by `#4282`) + **1 NEW** (`xtask::runners` `shallow-module` 16/24) + **24** allowlisted (`codegen::layer` 19, `environment` 2, `metadata` 3) | `#4290` (codegen/counts/register/manifest/sdk_manifests), `#4282` (deletes `xtask/src/compare/**`), `#4183` (`codegen/python/handle_classes*.rs`) | **Targeted Light Pass** (Batches R4-1, R4-2, R4-3, R4-4). |
| **`crates/goodfetch-test-support/`** | 42K LOC, 120 top-level entries | **1 NEW** unallowlisted (`certified_fake_cdp.rs` 6-item tangle from merged `#4287`) + **2** allowlisted (`ObservationLog::records`, `ProvingGround::description`) | `#4280` (`src/fork.rs`, `modules.toml`), `#4278`/`#4282` (`src/lib.rs`, `src/proving_ground_format.rs`) | **Targeted Fix** (`certified_fake_cdp` tangle in Batch R4-1 — zero overlap!). |
| **`crates/goodfetch-simulation/`** | 925 LOC, 5 files (`harness`, `swarm`, `network`, `seeds`, `lib`) | **0** findings (strictly acyclic `modules.toml`) | None | **Clean — No Action.** |
| **`proving-ground/`** | 43K LOC, 93 top-level entries, `modules.toml` (190L) | **0** gated findings (only informative `wide-directory`) | None blocking | **Clean — No Action** (wide-directory is informative per ADR 0126). |
| **`goodfetch-bench/`** | 5.9K LOC on `main` (`backend`, `gate`, `identity`, `lock`, `platform`, `types`) | **0** findings (strictly acyclic `modules.toml`) | **`#4269`**, **`#4278`**, **`#4282`** actively rewrite/expand `goodfetch-bench/**` | **Hands Off** until Layer 1/2/3 stack (`#4269` -> `#4278` -> `#4282`) lands! |

---

### 2. Deep Assessment of Specific Run 4 Targets

#### 2A. `xtask/src/codegen/layer.rs` (19 of 24 Active `xtask` Allowlist Entries)
- **What `deslop-please` currently allowlists:** `Layer::{collie_definitions, definitions, error_codes, error_groups, events, operations, plugin_kinds, product, protocol_failure_groups, protocol_version, setting_defaults, settings, shared_types}` (13) and `Operation::{class, deprecated, description, name, params, result}` (6). Note `PluginKind::methods` was **already encapsulated in `PR #4290`** via `single_method()` / `shape()` / `type_names()`.
- **Access density audit across `xtask/src/codegen/**/*.rs`:**
  - High-fan-out pure IR data fields: `Layer.product` (77 reads / 8 files), `Layer.events` (47 / 15 files), `Layer.definitions` (40 / 11 files), `Layer.settings` (30 / 10 files), `Layer.operations` (22 / 8 files), `Layer.plugin_kinds` (18 / 5 files), `Layer.error_codes` (14 / 4 files), `Layer.error_groups` (12 / 4 files), `Layer.shared_types` (8 / 2 files).
  - Low-fan-out single/dual-caller fields with real lookup semantics: `Layer.setting_defaults` (**1** external site: `python/handle_classes.rs`), `Layer.collie_definitions` (**1** external site: `python.rs:165`), `Layer.protocol_failure_groups` (2 sites: `python.rs`, `typescript/errors.rs`).
- **Architectural Verdict (Deletion Test + `deslop-please` mechanics):**
  - `Layer` and `Operation` are **read-only deserialized compiler IR structs** shared across 4 codegen backends (`handles`, `rust`, `typescript`, `python`), identical in role to `xtask::environment::Environment` and `xtask::metadata::Package`.
  - **TRAP TO AVOID:** Converting all 19 fields into trivial pass-through getters (`fn operations(&self) -> &[Operation]`) **fails both `codebase-design` AND `deslop-please`** (which tracks leaks `through Type::getter`!).
  - **What IS worth doing (light, genuine deepening — Batch R4-3):** Only encapsulate the 2–3 genuinely stateful/computed queries on `Layer` (`Layer::definition(&self, name: &str) -> Option<&Value>`, `Layer::definition_with_collie(&self, name: &str) -> Option<&Value>` eliminating raw `collie_definitions` access, and `Layer::setting_default(&self, key: &str) -> Option<&Value>` eliminating raw `setting_defaults` access), and **explicitly keep the remaining pure IR fields of `Layer`, `Operation`, `Environment`, and `Package` allowlisted**.

#### 2B. Post-`#4282` Cleanup: Dropping `pub(crate)` on `Row::today` & `Today::value`
- **Verified in `PR #4290` (`xtask/src/register/manifest.rs`):**
  - All 5 non-`compare/` callers of `Row::today` and `Today::value` were **already migrated** onto domain methods (`Row::{today_worsened_from, figure_over_contract, has_kind, write_markdown_row, today_display, today_value}`) by `PR #4290`.
  - Lines `352` (`pub(crate) value: Option<f64>`) and `532` (`pub(crate) today: Today`) remain `pub(crate)` **solely** because `xtask/src/compare/collie/section.rs:202,204` still reads them until `PR #4282` (`spec/4144`) deletes `xtask/src/compare/**`.
  - Once **both** `#4290` and `#4282` land on `main`:
    1. Drop `pub(crate)` -> private on `Today::value` (`manifest.rs:352`) and `Row::today` (`manifest.rs:532`).
    2. `xtask::compare::trials` (`shallow-module`, 20/21) automatically disappears with `xtask/src/compare/**`.
    3. Zero remaining `register/manifest.rs` `deslop-please` failures!

#### 2C. Two Newly Introduced Unallowlisted Findings on `main` (Post-`#4287` / `#4288`)
1. **`crates/goodfetch-test-support/src/certified_fake_cdp.rs` — 6-Item `tangle` across 2 modules (`certified_fake_cdp` <-> `certified_fake_cdp::ws`):**
   - Introduced by merged `PR #4287`.
   - **Cause:** `CertifiedFakeCdp` (`certified_fake_cdp.rs:205,216,227`) has 3 thin forwarding methods (`start_ws`, `start_ws_with_hook`, `start_ws_factory`) calling `ws::CertifiedFakeCdpWs::{start, start_factory}`, while `ws.rs` imports `CertifiedFakeCdp`, `CdpPipeHook`, `CdpPipeAction`, `RecordedCdpCommand` and calls `CertifiedFakeCdp::maybe_hook`.
   - **SCIP Trap to Avoid:** Splitting `protocol.rs` while leaving inherent `impl CertifiedFakeCdp { pub fn start_ws(...) }` in `certified_fake_cdp.rs` does **not** break the SCIP symbol cycle because SCIP binds inherent methods to `CertifiedFakeCdp`'s defining module!
   - **Clean Lowest-Complexity Fix (Batch R4-1):** Make `CertifiedFakeCdpWs::{start(cdp), start_with_hook(cdp, hook), start_factory(factory)}` `pub` on `CertifiedFakeCdpWs` (already re-exported at `goodfetch_test_support::CertifiedFakeCdpWs`), delete the 3 pass-through methods from `CertifiedFakeCdp`, and update the 15 test call sites in `goodfetch-page` (14) and `goodfetch-conformance` (1). Dependency becomes strictly one-way: `ws -> certified_fake_cdp`.
2. **`xtask/src/runners.rs` — `shallow-module` (`16/24` functions public):**
   - Surfaced after `is_heavy_test` was added to `xtask/src/runners.rs` (`#4205`/`#4214`).
   - **Cause:** `PLAYWRIGHT_AROUND` and `playwright_alternative` are `pub(crate)` ONLY for a single caller (`xtask/src/repeat.rs:235,277`), and `alternation` is called directly by 4 files (`flake_check.rs`, `repeat.rs`, `quarantine.rs`, `test_slice.rs`) to hand-assemble runner regexes.
   - **Clean Deepening Fix (Batch R4-1):** Move chunked Playwright regex assembly (`playwright_patterns_within(tests, max_bytes)`) and `vitest_pattern(tests)` into `xtask/src/runners.rs`, making `PLAYWRIGHT_AROUND` and `playwright_alternative` private (and reducing direct `alternation` boilerplate in callers). Drops public ratio cleanly below 50% while improving Locality!

#### 2D. Optional Static Checks from Post-`#4184` Repo Fixes
1. **`.expect("invariant: …")` prefix check in non-test production code — HIGH VALUE (Gap Confirmed):**
   - `clippy.toml` bans `.unwrap()` outside tests, but does **not** check `.expect(...)` message prefixes required by `STYLE.md:68` & `AGENTS.md`.
   - **Live audit across `crates/**/*.rs` (excluding tests/benches/examples/test-support/conformance/simulation/compile-fail):** `852` total production `.expect("...")` calls, of which **`62` lack the `"invariant: "` prefix** (`goodfetch-frontier`: 25, `goodfetch-sink`: 13, `goodfetch-fetch-tier`: 8, `goodfetch-protocol`: 6, `goodfetch-extractor`: 4, `goodfetch-collie-client`: 3, `goodfetch-partitioned-crawl`: 1, `goodfetch-engine`: 1, `goodfetch-scripted-model`: 1).
   - **Design (Batch R4-4):** Follow the exact `syn::visit::Visit` pattern of `xtask/src/interrupted_locks.rs` (`< 1s` runtime): scan non-test production Rust files (stopping at `#[cfg(test)]` items/modules), flag any `.expect(lit)` whose string literal does not start with `"invariant: "` (with an explicit allowlist/remediation of the 62 existing sites — fixing the 62 sites directly in the same or prerequisite commit avoids adding another allowlist file!).
2. **`std::env::var` outside `main`/env boundaries — ALREADY COVERED BY CLIPPY (Narrow Audit Only!):**
   - **Verified in `clippy.toml:67-70`:** `std::env::{var, var_os, vars, vars_os}` are **already banned workspace-wide** via `disallowed-methods` (`reason = "only main reads the environment (ADR 0059)"`).
   - **Remaining gap worth checking:** Live scan of `crates/` non-test `src/` found only **3** non-`main`/non-`build.rs` modules using `std::env::var*` under `#[expect(clippy::disallowed_methods)]`:
     - `crates/goodfetch-collie/src/{linked.rs:280, testing.rs:221}` (documented in `STYLE.md:189` as the single SDK `connect()` exception).
     - `crates/goodfetch-engine/src/plugin_host/instance.rs:1647` (`GOODFETCH_BROKER_ATTESTATION`) and `crates/goodfetch-page/src/{cdp/launch.rs:972, profile_directory.rs:288-365}` (`HOME`/`XDG_CONFIG_HOME`/`LOCALAPPDATA` — these sit in modules that have broader `#[expect(clippy::disallowed_methods)]`!).
   - **Verdict:** Do **not** build a redundant standalone `xtask` checker that duplicates `clippy.toml:67-70`; instead, either tighten those 2 `#[expect(clippy::disallowed_methods)]` scopes (moving `std::env::var` reads into injected `Environment` values — Run 1 scope) OR add a 15-line `syn` guard inside `xtask` that refuses `#[expect(clippy::disallowed_methods)]` combined with `std::env::var*` outside an explicit 3-path boundary list (`main.rs`, `build.rs`, `goodfetch-collie/src/linked.rs`).
3. **Pre-queue `git merge-tree --write-tree` conflict check script after each merge — LOW COST, HIGH OPS LEVERAGE:**
   - Pure shell/ops helper (`scripts/` or local operator tooling — check whether it belongs in tracked `ci/`). Runs `git merge-tree --write-tree origin/main <branch>` read-only across open PR branches after each merge so conflicting PRs are surfaced immediately before entering the `just merge` queue.

---

### 3. Concrete Closed-Loop Refactoring Batches (Run 4)

#### Batch R4-1 — Fix New Post-`#4287`/`#4288` Tangle & Shallow Module (`certified_fake_cdp` + `xtask::runners`) *(Priority: P1 — Ready Immediately, Zero PR Overlap)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — mechanical one-way constructor move on test-support stand-in + cohesive regex builder in `xtask/src/runners.rs`.
- **Exact Files:**
  - *Part A (`certified_fake_cdp` tangle):*
    - `crates/goodfetch-test-support/src/certified_fake_cdp.rs` (delete `start_ws`, `start_ws_with_hook`, `start_ws_factory`)
    - `crates/goodfetch-test-support/src/certified_fake_cdp/ws.rs` (make `start`, `start_with_hook`, `start_factory` `pub`)
    - 15 test call sites: `crates/goodfetch-conformance/tests/it/cdp_conformance.rs`, `crates/goodfetch-page/tests/it/{lending,root_events_lost,cdp_session,human_pause,page_events_lost,secrets_and_auth}.rs`, `crates/goodfetch-page/src/{sessions/tests,cdp/launch}.rs`.
  - *Part B (`xtask::runners` shallow-module):*
    - `xtask/src/runners.rs` (add `playwright_patterns_within` / `vitest_pattern`; make `PLAYWRIGHT_AROUND` & `playwright_alternative` private)
    - `xtask/src/repeat.rs` (call `runners::playwright_patterns_within` instead of hand-assembling `PLAYWRIGHT_AROUND` + `playwright_alternative`)
    - Optional cleanup in `xtask/src/{flake_check,quarantine,test_slice}.rs` to use `runners::vitest_pattern` / `playwright_pattern`.
- **Verification:**
  - `cargo clippy -p goodfetch-test-support -p goodfetch-page -p goodfetch-conformance -p xtask --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p goodfetch-test-support -p xtask`
  - Targeted `goodfetch-page` / `goodfetch-conformance` `CertifiedFakeCdp` tests (`cargo nextest run -P quick -p goodfetch-page -E 'test(cdp) | test(lending)'`).
  - `cargo run -p xtask -- modules`.

#### Batch R4-2 — Post-`#4282` + Post-`#4290` `Row::today` / `Today::value` Visibility Lock-Down *(Priority: P2 — Blocked Until BOTH `#4290` & `#4282` Merge)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — 2-line visibility narrowing + compile/test verification.
- **Exact Files (1):**
  - `xtask/src/register/manifest.rs` (remove `pub(crate)` from `Today::value` and `Row::today`).
- **Precondition:** Verify `xtask/src/compare/collie/section.rs` no longer exists on `main` (deleted by `#4282`) and `PR #4290` has merged.
- **Verification:**
  - `cargo clippy -p xtask --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p xtask`
  - `cargo run -p xtask -- register check`

#### Batch R4-3 — Light `xtask/src/codegen/layer.rs` Lookup Encapsulation *(Priority: P3 — Sequence After `#4290` & `#4183`)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — narrow lookup helpers with byte-identical `xtask codegen --check`.
- **Exact Files (3):**
  - `xtask/src/codegen/layer.rs`: add `Layer::definition_with_collie(&self, name: &str) -> Option<&Value>` and `Layer::setting_default(&self, key: &str) -> Option<&Value>`; make `collie_definitions` and `setting_defaults` private (**retires 2 allowlist entries** cleanly without getter-spam).
  - `xtask/src/codegen/python.rs` (1 site: line 165)
  - `xtask/src/codegen/python/handle_classes.rs` (1 site)
- **Anti-Over-Abstraction Rule:** Do **NOT** wrap the remaining 11 `Layer` fields or 6 `Operation` fields in trivial slice/field getters.
- **Verification:**
  - `cargo clippy -p xtask --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p xtask`
  - `cargo run -p xtask -- codegen --check` (must produce zero generated diff).

#### Batch R4-4 — Lightweight `xtask` `.expect("invariant: …")` Check & Pre-Queue `merge-tree` Helper *(Priority: P3 — Optional Post-`#4184`)*
- **Gemini Model Score:** **`gemini-4-neon-medium` (`-nm`)** — standalone `syn` AST check mirroring `xtask/src/interrupted_locks.rs` + tiny shell check.
- **Exact Files:**
  - *Part A (`xtask expect-invariant`):*
    - `xtask/src/expect_invariant.rs` *(new, ~120L `syn::visit::Visit` mirroring `interrupted_locks.rs`)*
    - `xtask/src/main.rs` + `xtask/modules.toml` + `justfile` (wire into `just lint`) + `.githooks/pre-push` (optional `< 1s` hook)
    - Fix the `62` existing non-`"invariant: "` `.expect(...)` messages in production crates (split as a prerequisite or companion commit touching only string literals in those 9 crates — coordinate with Run 1 & Run 2 batches so zero file overlap!).
  - *Part B (`std::env::var` bypass check — optional 20L addition):*
    - Only add if Run 1 cleans up `goodfetch-engine/src/plugin_host/instance.rs:1647` and `goodfetch-page/src/{cdp/launch.rs,profile_directory.rs}` first; otherwise Clippy `clippy.toml:67-70` already enforces `std::env::var` everywhere without module-level suppression.
  - *Part C (Pre-queue `git merge-tree --write-tree` conflict check):*
    - Add a read-only script in `ci/check-pr-conflicts.sh` (or as an untracked local operator helper) that iterates open PR branches and runs `git merge-tree --write-tree origin/main origin/<branch>`.
- **Verification:**
  - `cargo clippy -p xtask --all-targets -- -D warnings`
  - `cargo nextest run -P quick -p xtask`
  - `cargo run -p xtask -- expect-invariant` (0 findings, `< 1s`).

---

### 4. Explicitly Evaluated & Left Alone (Light-Pass Guardrail)

| Target | Observed State | Verdict | Rationale |
|---|---|---|---|
| `Layer` (remaining 11 fields), `Operation` (6), `Environment` (2), `Package` (3) | Pure read-only IR / metadata DTOs in `xtask` | **Keep Allowlisted** | Trivial getters fail both `codebase-design` Deletion Test and `deslop-please` (`through Type::getter`). |
| `ObservationLog::records`, `ProvingGround::description` in `goodfetch-test-support` | 2 allowlisted test-support accessors | **Keep Allowlisted** | Deliberate public test-harness inspection methods (`invariants.rs`, `journey_run.rs`); zero architectural entropy. |
| `xtask/src/` (151 entries), `goodfetch-test-support/src/` (120), `proving-ground/src/` (93) | Informative `wide-directory` (>15) | **Leave Alone** | Informative only (ADR 0126); bulk folder reshuffling creates massive merge conflicts for zero behavioral payoff. |
| `xtask/src/counts.rs` (2,775L) & `xtask/tests/it/*.rs` | Informative `long-file` (>2,000L) | **Leave Alone** | `counts.rs` already encapsulated in `PR #4290`; splitting test files has no leverage. |
| `goodfetch-bench/**` | Active Layer 1/2/3 development | **Hands Off** | Owned by draft stack `#4269` -> `#4278` -> `#4282`. |
| `crates/goodfetch-simulation` & `proving-ground` | Acyclic `modules.toml`, 0 gated findings | **Clean — No Action** | Well-factored as-is. |
