# Engineering Methods & Agent Workflows

Research on agentic software engineering practices, code maintainability, task granularity, cross-cutting quality enforcement, skill evaluation, and operator tooling for building Goodfetch.

> **Status:** R&D material under `rnd/`. Documents here record empirical studies, local code probes, and design proposals; adopted repository rules live in [`AGENTS.md`](../../../AGENTS.md), [`STYLE.md`](../../../STYLE.md), [`TESTING.md`](../../../TESTING.md), and [`docs/adr/`](../../../docs/adr/).

## 1. Code Maintainability & Slop Audits

| Date | Document | Focus & Key Findings |
|---|---|---|
| 2026-11-25 | [Maintainable agent code best practices](2026-11-25-maintainable-agent-code.md) | Ranked mechanical and process controls against agent-introduced defects: shared atomic-save deduplication, diff-aware `jscpd` new-clone detection (1.63 s replay catching the confirmed `file_saving.rs` clone), Clippy restriction lints, Oxlint `any`/`no-unsafe-*` rules, Ruff blind-except rules, Sashiko code-proof review rule, and making code authoritative over stale instruction files. |
| 2026-11-25 | [Existing code slop pass](2026-11-25-existing-code-slop-pass.md) | Whole-tree audit of 2,071 findings from `ddslop` 1.11.1 (1,687) and `deslop-please` 0.1.4 (384) on `spec/3772` (`8d37c6f0d`): 633 findings checked against code, 52 worth changing (~38 distinct fixes across duplicated rules, repeated constants, dead code, and parameter clumps), with precision analysis showing neither tool is suitable as an unconditional merge gate. |

## 2. Task Granularity & Agent Workflow Economics

| Date | Document | Focus & Key Findings |
|---|---|---|
| 2026-11-23 | [Task granularity for LLM coding agents](2026-11-23-agent-task-granularity.md) | Literature synthesis on merging versus splitting tickets: METR time horizons (80% horizon 4–10× shorter than 50%), test-passing vs. maintainer-mergeable gap (~24 pp), patch-size and file-count decay, long-context degradation (NoLiMa, RULER, Context Rot), multi-task session consistency drops, and input-token re-read economics. |
| 2026-11-23 | [Matt Pocock's skills analysis](2026-11-23-pocock-skills-analysis.md) | Primary-source inspection of `mattpocock/skills` (`v1.3.2`, commit `abeeaf9`) across `to-spec`, `to-tickets`, `implement`, `implement-spec`, `wayfinder`, and `triage`: vertical-slice sizing rules, expand–contract batching, worktree/subagent orchestration, speed, and token cost trade-offs. |

## 3. Cross-Cutting Qualities & Skills Evaluation

| Date | Document | Focus & Key Findings |
|---|---|---|
| 2026-10-31 | [Locally correct, globally slow: cross-cutting quality failures](2026-10-31-llm-planning-cross-cutting-failures/report.md) | Five-strand study of *unowned cross-cutting quality drift* in agent-built software, prompted by Foxhound's per-page crawl cost (`#1577`). Surveys 22 agent harnesses and proposes hot-path ownership ADRs, blocking structural counts, fixed-baseline drift gates, and whole-composition benchmarks. |
| 2026-10-31 | [Integration design: owning system qualities in the Pocock workflow](2026-10-31-llm-planning-cross-cutting-failures/integration-design.md) | Design proposal integrating `system-qualities`, a paths ADR, and a Quality register into the Matt Pocock workflow without adding extra process steps (ADR 0133). |
| 2026-10-31 | [Cross-cutting failures: sources & research strands](2026-10-31-llm-planning-cross-cutting-failures/sources.md) | Full source ledger (`sources.md`) plus supporting strands: [A — empirical evidence](2026-10-31-llm-planning-cross-cutting-failures/strands/a-evidence.md), [B — engineering concepts](2026-10-31-llm-planning-cross-cutting-failures/strands/b-concepts.md), [C — agent harnesses](2026-10-31-llm-planning-cross-cutting-failures/strands/c-harnesses.md), [D — effective practices](2026-10-31-llm-planning-cross-cutting-failures/strands/d-practices.md), [E — Goodfetch codebase scan](2026-10-31-llm-planning-cross-cutting-failures/strands/e-codebase-scan.md), [F — published skills scout](2026-10-31-llm-planning-cross-cutting-failures/strands/f-skills-scout.md), and [V — primary-source fact-check](2026-10-31-llm-planning-cross-cutting-failures/strands/v-verification.md). |
| 2026-10-31 | [Skills evaluation: Pocock alone vs. Pocock plus `system-qualities`](2026-10-31-agent-skills-evaluation.md) | Controlled A/B evaluation (`arm-a` vs. `arm-b` / `arm-b2` on *Inlet*, plus Round 2 on *Minnow*) measuring defect prevention, seeded regression detection at implementer-done and code-review, hook behavior without git, register ceiling deadlock fixes (P1–P10), and token/turn overhead. |

## 4. Operator Tooling & Multi-Agent Interfaces

| Date | Document | Focus & Key Findings |
|---|---|---|
| 2026-10-14 | [Tabbed Claude Code interfaces](2026-10-14-tabbed-claude-code-interfaces.md) | Survey (as of October 13, 2026) of whether any plugin, mod, GUI, IDE extension, or terminal multiplexer provides interactive per-sub-agent tabs for Claude Code. Explains the structural read-only boundary of Task-tool sub-agents and the mods API, comparing native desktop panes, experimental agent teams (`tmux`/`iterm2`), `cmux`, Superset, and VS Code/Zed integrations. |
| 2026-10-14 | Companion research notes (`2026-10-14-tabbed-claude-code-notes/`) | Four category deep dives: [terminal and TUI tools](2026-10-14-tabbed-claude-code-notes/terminal_tools.md), [desktop and web GUIs](2026-10-14-tabbed-claude-code-notes/desktop_guis.md), [IDE integrations](2026-10-14-tabbed-claude-code-notes/ide_integrations.md), and [plugins and mods](2026-10-14-tabbed-claude-code-notes/plugins_and_mods.md). |
