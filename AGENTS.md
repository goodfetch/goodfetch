# Goodfetch

Goodfetch ships two Products from one repository: Collie (browser automation) and Foxhound (crawling, which contains Collie; ADR 0084). `rnd/` is R&D material for inspiration only (no adopted terms, decisions, or process; run lab commands from `rnd/lab/`, see [`rnd/lab/README.md`](rnd/lab/README.md)). `docs/` holds Product docs, ADRs (`docs/adr/`), [`TESTING.md`](TESTING.md) sections (`docs/testing/`), and agent configuration (`docs/agents/`).

## Release status

Release status: `pre-release`. Follow the global pre-release policy. Nothing is published yet, so no contract format changes version before the first publish (ADR 0066). Product-promised compatibility follows ADRs 0030, 0041, and 0047 (versioned format readers, `upgrade-files`, published-version semantics).

- **Previews and nightlies:** both count as publication. Once a preview is published while `pre-release` remains set, breaks between previews follow ADR 0030's 2026-11-11 note: the next preview's `upgrade-files` upgrades every file the previous preview wrote, its release PR lists every break for owner approval, a preview patch breaks nothing, and the seven add-only (`FrozenMajor`) formats only add. Nightlies freeze nothing (ADR 0066) and get no upgrade of their own.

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

- **Stdout/stderr:** keep stdout clean for the JSON-RPC channel (Attached engines, stdio MCP) and CLI `--json` output; only the protocol transport, the CLI output writer, and the `tracing` subscriber write stdout/stderr (exceptions in [`STYLE.md#lints-formatting-and-toolchain`](STYLE.md#lints-formatting-and-toolchain)).
- **Contracts & codegen:** change contracts in `goodfetch-protocol` Rust types, run `xtask codegen`, and commit generated output in the same change; never hand-edit `generated/` folders, the JSON Schema bundle, or the catalog file.
- **Tasks & panics:** spawn tasks through the owner's tracker (`TaskTracker`); return typed errors outside tests rather than panicking on input (`STYLE.md` details Clippy-enforced rules).
- **Settings, not features:** make every capability a setting (sensible default, zero-cost off state), never a Cargo feature.
- **Crate boundary:** outside `crates/foxhound/`, only `xtask` and `goodfetch-bench` may depend on crates inside it (ADR 0087, 2026-11-30 amendment).
- **Vocabulary:** name public contract, CLI, MCP, SDK identifiers and user-facing docs with [`GLOSSARY.md`](GLOSSARY.md) terms, never their `_Avoid_` terms (internal variables and standard Rust/TS/Python terminology are exempt).

## Merging

When merging a PR, running a gate, or changing gate/CI settings, read [`docs/testing/merging.md`](docs/testing/merging.md).

- **Implementer vs gate split:** implementers run touched-package quick checks (or `just test-slice`) plus `just counts --fast` on Shared paths ([Checks by role](docs/testing/checks-by-role.md)); `.githooks/pre-push` runs static checks only on non-`main` branches, leaving full-workspace gates to `just merge`. `just deslop-please` is on-demand only when the owner asks, never in the implementer loop or merge gate.
- **One spec = one branch (`spec/<n>`) = one PR = one gate:** commit each ticket locally on `spec/<n>` (push at end-of-PR, or on `[relay]` only when switching worktrees), run `code-review` + fresh `disprove` at end-of-spec (plus mid-spec every ~8–10 tickets on `15+` ticket specs), and split into two PRs only when another spec actively needs the code now. On the coordinator host, an active owner-directed campaign (such as a Merge Train) may override batching and push timing in `.claude/handoff/owner-standing-rules.md`.
- **Merge only via `just merge <number>`:** merge stacked PRs bottom-first; `--full` (`T3`) and `--quick=<reason>` (`T1` override) are owner-only (`--past-cap` is an advisory compatibility note only). Event-driven `T3` safety net (`just t3-run` / `just t3-triage`, zero server crons) tracks merges since last green `T3`.
- **Closing keywords:** keep closing keywords out of commit messages; put every closed issue on its own `Closes #<n>` line in the PR body (`just merge` refuses mismatches before locking).
- **GitHub Actions:** Release suite (`just release-ci`) is the only active workflow; keep all others disabled unless an ADR enables one.
- **Repository settings:** change repository settings in the same PR as their doc/ADR edit, never after.

## Authorship

Sign off every commit (`git commit -s`) as the human signer.

## Agent skills

- **Swarm coordinators:** on the coordinator host (when present), read `.claude/handoff/owner-standing-rules.md` at session start and after every compaction.
- **Repository override of Pocock skills & `~/.agents/docs/pocock-overrides.md`:** agent work follows Matt Pocock's skills as written (ADR 0133), except where [Checks by role](docs/testing/checks-by-role.md) overrides test scope, ready gates, and concurrency:
  - Implementer concurrency defaults to 3–15 disjoint slots (up to 20 total concurrent swarm agents including zero-Cargo reviewers when `.claude/handoff/owner-standing-rules.md` directs).
  - A `/implement-spec` run uses one implementer for the whole spec in one slot worktree instead of per-ticket implementers and mergers (ADR 0133, 2026-11-11). See [Implementation loop](docs/agents/issue-tracker.md#implementation-loop).

### Issue tracker

GitHub Issues, with sub-issues, native dependencies, and milestones: [`docs/agents/issue-tracker.md`](docs/agents/issue-tracker.md).

### Triage labels

Canonical label mapping, `Existing code` lists, and `just load-proofs`: [`docs/agents/triage-labels.md`](docs/agents/triage-labels.md).

### Domain docs

Single-context (`GLOSSARY.md` and `docs/adr/`): [`docs/agents/domain.md`](docs/agents/domain.md).

## Stack skills

Where a skill differs from Goodfetch's ADRs, `STYLE.md`, or `TESTING.md` (e.g., Standard Schema in SDKs; no runtime validation of engine responses beyond protocol version), repository rules win. Project-local skills live in [`.agents/skills/`](.agents/skills/README.md).

### Rust

- When writing, reviewing, or debugging Rust ownership, lifetimes, traits, generics, error propagation, or Edition 2024 semantics, read and follow [rust-stable](.agents/skills/rust-stable/SKILL.md).
- Before writing or auditing `unsafe` Rust, raw pointers, memory layout, or C/ObjC FFI boundaries and callbacks, read and follow [rust-unsafe-ffi](.agents/skills/rust-unsafe-ffi/SKILL.md).
- When designing Rust integration tests, daemon/IPC process tests, or `cargo test` isolation strategies (within the repo's TDD seams), read and follow [rust-testing](.agents/skills/rust-testing/SKILL.md).

### TypeScript, Python, and benchmarking

- When writing or reviewing any typed code (Rust, TypeScript, Python), read and follow [principle-type-system-discipline](.agents/skills/principle-type-system-discipline/SKILL.md).
- Before reading or editing `.ts` or `.tsx` files, read and follow [typescript-best-practices](.agents/skills/typescript-best-practices/SKILL.md).
- When working with Python code, packages, or tools, read and follow [ruff](.agents/skills/ruff/SKILL.md) and [uv](.agents/skills/uv/SKILL.md).
- When running, planning, or triaging timed benchmarks or host-metrology workloads, read and follow [quiet-benchmarking](.agents/skills/quiet-benchmarking/SKILL.md).
