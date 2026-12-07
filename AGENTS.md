# Goodfetch

The repository of Goodfetch's two Products: Collie, for browser automation, and Foxhound, for crawling, which contains Collie (ADR 0084). `rnd/` is R&D material kept for inspiration only: nothing in it is an adopted term or decision, and it sets no process. Run the lab's commands from `rnd/lab/` (see its `README.md`). `docs/` holds the Products' final documentation, the ADRs, the sections of `TESTING.md` (`docs/testing/`) and the agent configuration.

## Release status

Release status: `pre-release`. Follow the global pre-release policy.
Nothing is published yet, so no contract format changes version before the
first publish (ADR 0066).
Product-promised compatibility follows ADRs 0030, 0041 and 0047, including
versioned format readers, upgrade commands and published-version semantics.
Nightlies and previews count as publication: if any channel is published while
this status remains pre-release, ask the owner before a breaking change.

From the first preview, the owner's answer of 2026-11-11 (ADR 0030's note of
that day) is the owner's word for every break between previews. The next
preview's `upgrade-files` must upgrade every file the previous preview
wrote, and its release pull request lists each break for the owner's approval.
A patch of a preview breaks nothing, and the five add-only files only add.
Nightlies freeze nothing (ADR 0066) and get no upgrade of their own.

## Money

Goodfetch has no revenue: spend nothing until the owner says so (ADR 0076). For every runner, credit, account, service or assessment, choose the free tier or a local alternative and record the paid option as declined; never create, enable or list as pending anything that bills. Live model calls go through the Vercel AI Gateway's free tier. The owner approved renting one Hetzner Cloud CCX53 server by the hour (€1.017 an hour including VAT; the owner rescaled it from a CCX43 on 2026-11-26, ADR 0076), with its Primary IPv4 and a 500 GB volume (about €25 a month; the owner's size since 2026-11-12, ADR 0076), for the implementation and its gate, until the owner ends it. While it is rented, the fuzzing run, started by hand, runs on it too, which is no reason to keep it. Each published version's comparison report also comes from it while the owner rents it (ADR 0025). The owner also approved (2026-11-21) a payment method on the GitHub organization, under budgets that stop usage when reached: $20 a month for Actions beyond its included minutes (raised from $10 the same day) and $0 for every other metered product (ADR 0076); raising a budget or removing a stop is the owner's.

## Secrets

Local secrets live in the git-ignored `.env`, filled by `scripts/env-setup.sh` from `.env.example`. Run a `justfile` recipe's lines by hand without `bash -x` or `set -x`, and search their logs for error text: recipes such as `just lint` expand `$(gh auth token)`, so a shell trace prints the live `GITHUB_TOKEN`. On the gate host, the fuzzing run (`just fuzz-nightly`) builds and runs the fuzz targets as the system user `goodfetch-fuzz`, which `ci/fuzz-user.sh` set up and which cannot read the job user's home, gh's `hosts.yml` or `.env` (#2564); keep `.env` mode 600.

## Code style

Write every repository and tracker artifact (ADRs, specs, tickets, glossary entries, `STYLE.md`/`TESTING.md` edits, pull request bodies) in English, even when the owner talks in French; owner quotes may keep their language.

Code follows [`STYLE.md`](STYLE.md), and the contracts follow ADR 0038. Tests follow [`TESTING.md`](TESTING.md): read its Contents, then only the sections for what you touch. The checks each role runs, implementer, merger or pull request, are its [Checks by role](docs/testing/checks-by-role.md); an orchestrator's brief points there and lists none.

This file's rules are decisions, and its commands, paths, names and accounts of what the code does are facts: where a fact here disagrees with the code, the code is right, so follow it and correct this file in the same change.

The quality bar lives in the Quality register of [`TESTING.md`](TESTING.md#quality-register); the project has no `CONSTRAINTS.md`. Read the register before writing code on a Shared path (ADR 0140). Change a limit only by the register's rules: tighten it in the same pull request, loosen it with the owner, except for a temporary Exception that an open ticket removes, which the coordinator decides and reports (the register's rule of 2026-11-21).

Traps that break things, each explained in `STYLE.md`:

- Write to stdout or stderr only from the protocol transport, the CLI's output writer and the `tracing` subscriber's writer; everything else logs through `tracing`. Stdout is the JSON-RPC channel when the binary is an Attached engine started by an SDK, or the stdio MCP server. Test-only executables are exceptions: `goodfetch-scripted-engine` (ADR 0069), `goodfetch-test-env` (ADR 0062), `goodfetch-toy-plugin` and `goodfetch-scripted-plugin` (ADR 0033), `goodfetch-mcp-fixture-server` (ADR 0070) and the counts benchmarks that `xtask counts` reads (`counts-engine`, `counts-page` and `counts-foxhound` at `examples/counts.rs` of `goodfetch-engine`, `goodfetch-page` and `goodfetch-foxhound`, and the last's `examples/counts-extraction.rs`, ADR 0140) and `just bench compare`'s handled program (`examples/compare-handled.rs` of `goodfetch-foxhound`, ADR 0025) write their own stdout, and none ships in a Product.
- Change contracts in `goodfetch-protocol`'s Rust types, then run `xtask codegen` and commit its output in the same change; generated code (`generated/` folders, the committed JSON Schema bundle and catalog file) is never edited by hand.
- Spawn every task through its owner's tracker, never with a bare `tokio::spawn` or `spawn_blocking`. Outside tests, return an error or `expect("invariant: …")` rather than `unwrap()`. Silence a lint with `#[expect(lint, reason = "…")]`, never `#[allow]`.
- Make a capability a setting, never a Cargo feature. Outside `crates/foxhound/`, only `xtask` and `goodfetch-bench` depend on crates inside it (ADR 0087, 2026-11-30 amendment).
- Name identifiers with `GLOSSARY.md` terms, never their `_Avoid_` terms.

## Merging

Merging a PR, running a gate, or changing gate/CI settings: read [`docs/testing/merging.md`](docs/testing/merging.md).

- **Tiered gates (`T0`–`T4`, Spec `#4187`):** implementers run touched-package quick checks (or `just test-slice`) plus `just counts --fast` on Shared paths, leaving full-workspace gates to `just merge`. `just deslop-please` stays on-demand only (requires `GOODFETCH_RUN_DESLOP=1`); no `just preflight` or `just batch-check` is required before `just merge`.
- **One spec = one branch (`spec/<n>`) = one PR = one gate:** commit every ticket locally on `spec/<n>` (push on `[relay]` or end-of-PR), list one `Closes #<n>` line per closed issue in the PR body, and run `code-review` + fresh `disprove` at end-of-spec before `just merge` — plus mid-spec every ~8–10 tickets on `15+` ticket specs. Split into two PRs only when another spec actively needs the code now.
- **Merge only via `just merge <number>`:** `xtask affected` picks `docs`, `quick` (`T1`), or `t2` (`T2` no-new-red ratchet); `--full` (`T3`), `--quick` (`T1` quick-gate override skipping `t2-suite`, `stress`, and `smoke-journeys`), and `--past-cap` are owner-only options (`t3-debt` still tracks `--quick` merges toward `T3`). Event-driven `T3` safety net (`just t3-run` / `just t3-triage`, zero server crons, `D3` regression bisect) tracks `N/10 merges since last green T3`. In a stack of PRs, merge the bottom one first.
- **No closing keywords in commit messages** outside the PR body's `Closes #<n>` lines (`just merge` refuses mismatches before locking).
- **Release suite is the only active GitHub Actions workflow:** dispatch with `just release-ci`; keep every other workflow disabled unless an ADR turns it on (obsolete workflows removed in `#4234`; `xtask nextest-parity` in `just lint-documents` / `just lint` enforces `.config/nextest.toml` parity with `docs/testing/`).
- **Repository settings change together with their doc/ADR edit** in the same PR, never after.

## Authorship

Sign off every commit (`git commit -s`) as the human signer; existing commits on
`main` are not rewritten for attribution cleanup.

## Language skills

Before writing or reviewing code in a language below, load its skills when your host has them. Those in bold are vendored at pinned commits in [`.agents/skills/`](.agents/skills/README.md), so every agent has them. The ADRs, `STYLE.md` and `TESTING.md` win where a skill differs: for example, the SDKs accept Standard Schema instead of depending on a schema library, and engine responses are not validated at runtime beyond the protocol version check.

| Code | Skills |
|---|---|
| Any typed code: Rust, TypeScript, Python | **`principle-type-system-discipline`** |
| TypeScript (`.ts`, `.tsx`) | **`typescript-best-practices`** |
| Python | **`ruff`**, **`uv`** |
| The PostgreSQL and Supabase Sinks | `postgres`, `supabase-postgres-best-practices` |

Rust has no Rust-specific skill: its section of `STYLE.md` and the references it names are the guide.

## Agent skills

Swarm coordinators: read `.claude/handoff/owner-standing-rules.md` at session start and after every compaction.

Agent work follows Matt Pocock's skills as written; the repository adds standards, not process steps (ADR 0133). Where a skill or `~/.agents/AGENTS.md` asks for other checks, gates or implementers at once than `TESTING.md`'s [Checks by role](docs/testing/checks-by-role.md) allows, such as `/implement`'s full test suite at the end, a ready gate on the pull request to `main`, `/implement-spec`'s maximum concurrency or the global file's "at most 5 live implementers, start with 3", Checks by role wins: implementers run from 3 to 9 at once, the number `run/slot-target` sets from CPU, memory and storage pressure (the owner's decisions of 2026-11-26 and 2026-11-28/29), and the full gate runs only on the owner's `--full`. One departure from a skill is the owner's (2026-11-11, ADR 0133's notes of that day): a `/implement-spec` run has one implementer for the whole spec, in one slot worktree, in place of the skill's implementer and merger for each ticket, and several runs may go side by side. [The Implementation loop](docs/agents/issue-tracker.md#implementation-loop) says how such a run goes.

### Issue tracker

GitHub Issues, with sub-issues, native dependencies and milestones. See `docs/agents/issue-tracker.md`.

### Triage labels

The default triage label vocabulary, and what an issue needs before `ready-for-agent`: its `Existing code` list and the load-proofs check. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/`. See `docs/agents/domain.md`.
