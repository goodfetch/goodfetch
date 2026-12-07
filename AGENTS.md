# Goodfetch

Goodfetch ships two Products from one repository: Collie (browser automation) and Foxhound (crawling, which contains Collie; ADR 0084). `rnd/` is R&D material for inspiration only (no adopted terms, decisions, or process; run lab commands from `rnd/lab/`, see [`rnd/lab/README.md`](rnd/lab/README.md)). `docs/` holds Product docs, ADRs (`docs/adr/`), [`TESTING.md`](TESTING.md) sections (`docs/testing/`), and agent configuration (`docs/agents/`).

## Release status

Release status: `pre-release`. Follow the global pre-release policy. Nothing is published yet, so no contract format changes version before the first publish (ADR 0066). Product-promised compatibility follows ADRs 0030, 0041, and 0047 (versioned format readers, `upgrade-files`, published-version semantics).

- **Previews and nightlies:** both count as publication. Once a preview is published while `pre-release` remains set, breaks between previews follow ADR 0030's 2026-11-11 note: the next preview's `upgrade-files` upgrades every file the previous preview wrote, its release PR lists every break for owner approval, a preview patch breaks nothing, and the five add-only files only add. Nightlies freeze nothing (ADR 0066) and get no upgrade of their own.

## Money

Goodfetch has no revenue: spend nothing beyond owner-approved items in [ADR 0076](docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md).

- Choose free tiers or local alternatives for every runner, credit, account, service, or assessment; record paid options as declined and never create, enable, or list as pending anything that bills.
- Live model calls use the Vercel AI Gateway free tier.
- Approved spend (ADR 0076): one hourly Hetzner Cloud CCX53 with Primary IPv4 and a 500 GB volume (implementation, gates, manual fuzzing, and ADR 0025 comparison reports while rented; fuzzing is no reason to keep it), and a GitHub org payment method capped at $20/month for Actions beyond included minutes and $0 for every other metered product. Raising a cap or removing a stop is the owner's.

## Secrets

- Local secrets live in git-ignored `.env` (mode `600`), populated by [`scripts/env-setup.sh`](scripts/env-setup.sh) from [`.env.example`](.env.example).
- When running `justfile` / `ci/just/*.just` recipe lines by hand, never use `bash -x` or `set -x` (search logs for error text instead): recipes such as `just release-ci`, `just existing-code`, and `just load-proofs` expand `$(gh auth token)`, so a shell trace prints the live `GITHUB_TOKEN`.
- On the gate host, `just fuzz-nightly` runs as system user `goodfetch-fuzz` (set up by [`ci/fuzz-user.sh`](ci/fuzz-user.sh)), which cannot read the job user's home, `gh` `hosts.yml`, or `.env` (#2564).

## Code style

- Write every repository and tracker artifact (ADRs, specs, tickets, glossary entries, `STYLE.md`/`TESTING.md` edits, PR bodies) in English, even when the owner talks in French; owner quotes may keep their language.
- Follow [`STYLE.md`](STYLE.md) (contracts: ADR 0038) and [`TESTING.md`](TESTING.md) (read its Contents, then only sections for what you touch). Role checks live in [Checks by role](docs/testing/checks-by-role.md); orchestrator briefs point there and list none.
- When a fact in this file (command, path, name, code behavior) disagrees with the code, the code is authoritative — follow it and update this file in the same change.
- **Quality register:** before changing a Shared path (ADR 0140), read [`TESTING.md#quality-register`](TESTING.md#quality-register) (no `CONSTRAINTS.md`). Tighten limits in the same PR; loosening requires the owner, except a temporary Exception removed by an open ticket, which the coordinator decides and reports.

High-cost traps (full rules and exceptions in [`STYLE.md`](STYLE.md)):

- **Stdout/stderr:** write only from the protocol transport, the CLI output writer, and the `tracing` subscriber; everything else logs through `tracing` (stdout is the JSON-RPC channel for Attached engines and stdio MCP). Test-only and benchmark executables are listed in [`STYLE.md#lints-formatting-and-toolchain`](STYLE.md#lints-formatting-and-toolchain).
- **Contracts & codegen:** change contracts in `goodfetch-protocol` Rust types, run `xtask codegen`, and commit generated output in the same change; never hand-edit `generated/` folders, the JSON Schema bundle, or the catalog file.
- **Tasks, panics, lints:** spawn tasks through the owner's tracker (never bare `tokio::spawn` or `spawn_blocking`); outside tests, return errors or `expect("invariant: …")` rather than `unwrap()`; silence lints with `#[expect(lint, reason = "…")]`, never `#[allow]`.
- **Settings & crate boundary:** make every capability a setting (sensible default, zero-cost off state), never a Cargo feature. Outside `crates/foxhound/`, only `xtask` and `goodfetch-bench` may depend on crates inside it (ADR 0087, 2026-11-30 amendment).
- **Vocabulary:** name identifiers with [`GLOSSARY.md`](GLOSSARY.md) terms, never their `_Avoid_` terms.

## Merging

When merging a PR, running a gate, or changing gate/CI settings, read [`docs/testing/merging.md`](docs/testing/merging.md).

- **Tiered gates (`T0`–`T4`, Spec `#4187`):** implementers run touched-package quick checks (or `just test-slice`) plus `just counts --fast` on Shared paths, leaving full-workspace gates to `just merge`. `just deslop-please` is on-demand only (host coordinator shim skips it unless `GOODFETCH_RUN_DESLOP=1`); neither `just preflight` nor `just batch-check` is required before `just merge`.
- **One spec = one branch (`spec/<n>`) = one PR = one gate:** commit each ticket locally on `spec/<n>` (push on `[relay]` or end-of-PR), list one `Closes #<n>` line per closed issue in the PR body, and run `code-review` + fresh `disprove` at end-of-spec before `just merge` (plus mid-spec every ~8–10 tickets on `15+` ticket specs). Split into two PRs only when another spec actively needs the code now.
- **Merge only via `just merge <number>`:** `xtask affected` emits `docs`, `quick`, or `full`, which `just merge` maps to `docs`, `quick` (`T1`), or `t2` (`T2` no-new-red ratchet). `--full` (`T3`), `--quick` (`T1` override), and `--past-cap` are owner-only (`t3-debt` still counts `--quick` merges toward `T3`). Event-driven `T3` safety net (`just t3-run` / `just t3-triage`, zero server crons, `D3` regression bisect) tracks `N/10 merges since last green T3`. Merge stacked PRs bottom-first.
- **Closing keywords:** keep closing keywords out of commit messages; put every closed issue on its own `Closes #<n>` line in the PR body (`just merge` refuses mismatches before locking).
- **GitHub Actions & settings:** Release suite (`just release-ci`) is the only active workflow; keep all others disabled unless an ADR enables one (`xtask nextest-parity` in `just lint-documents` / `just lint` enforces `.config/nextest.toml` parity with `docs/testing/`). Change repository settings in the same PR as their doc/ADR edit, never after.

## Authorship

Sign off every commit (`git commit -s`) as the human signer; existing commits on `main` are not rewritten for attribution cleanup.

## Stack skills

Where a skill differs from Goodfetch's ADRs, `STYLE.md`, or `TESTING.md` (e.g., Standard Schema in SDKs; no runtime validation of engine responses beyond protocol version), repository rules win. Project-local skills live in [`.agents/skills/`](.agents/skills/README.md).

### Rust

- When writing, reviewing, or debugging Rust ownership, lifetimes, traits, generics, error propagation, or Edition 2024 semantics, read and follow [rust-stable](.agents/skills/rust-stable/SKILL.md).
- Before writing or auditing `unsafe` Rust, raw pointers, memory layout, or C/ObjC FFI boundaries and callbacks, read and follow [rust-unsafe-ffi](.agents/skills/rust-unsafe-ffi/SKILL.md).
- When designing Rust integration tests, daemon/IPC process tests, or `cargo test` isolation strategies (within the repo's TDD seams), read and follow [rust-testing](.agents/skills/rust-testing/SKILL.md).

### TypeScript, Python, SQL, and benchmarking

- When writing or reviewing any typed code (Rust, TypeScript, Python), read and follow [principle-type-system-discipline](.agents/skills/principle-type-system-discipline/SKILL.md).
- Before reading or editing `.ts` or `.tsx` files, read and follow [typescript-best-practices](.agents/skills/typescript-best-practices/SKILL.md).
- When changing Vercel AI SDK adapters (`adapters/*/ai-sdk`, `adapters/*/mastra`), read and follow [ai-sdk](.agents/skills/ai-sdk/SKILL.md).
- When editing `website/` React components or Vercel configs (`website/vercel.json`, `proving-ground/deploy/botid/vercel.json`), load your host's React (`vercel-react-best-practices`, `writing-react-effects`, `vercel-composition-patterns`) and Vercel (`deploy-to-vercel`, `vercel-cli-with-tokens`, `vercel-optimize`) skills when installed.
- When working with Python code, packages, or tools, read and follow [ruff](.agents/skills/ruff/SKILL.md) and [uv](.agents/skills/uv/SKILL.md).
- When working on the PostgreSQL or Supabase Sinks (`crates/foxhound/goodfetch-sink/`), load `postgres` (and `supabase-postgres-best-practices` when installed on your host).
- When running, planning, or triaging timed benchmarks or host-metrology workloads, read and follow [quiet-benchmarking](.agents/skills/quiet-benchmarking/SKILL.md).

## Agent skills

- **Swarm coordinators:** on the coordinator host (when present), read `.claude/handoff/owner-standing-rules.md` at session start and after every compaction.
- **Repository override of Pocock skills & `~/.agents/docs/pocock-overrides.md`:** agent work follows Matt Pocock's skills as written (ADR 0133), except where [Checks by role](docs/testing/checks-by-role.md) overrides test scope, ready gates, and concurrency:
  - Implementer concurrency is 3 to 9 (set dynamically in host-local `.claude/handoff/run/slot-target` from CPU, memory, and storage pressure; overrides `pocock-overrides.md`'s 3–5 cap).
  - The full `T3` gate runs only on the owner's `--full`.
  - A `/implement-spec` run uses one implementer for the whole spec in one slot worktree instead of per-ticket implementers and mergers (ADR 0133, 2026-11-11). See [Implementation loop](docs/agents/issue-tracker.md#implementation-loop).

### Issue tracker

GitHub Issues, with sub-issues, native dependencies, and milestones: [`docs/agents/issue-tracker.md`](docs/agents/issue-tracker.md).

### Triage labels

Canonical label mapping, `Existing code` lists, and `just load-proofs`: [`docs/agents/triage-labels.md`](docs/agents/triage-labels.md).

### Domain docs

Single-context (`GLOSSARY.md` and `docs/adr/`): [`docs/agents/domain.md`](docs/agents/domain.md).
