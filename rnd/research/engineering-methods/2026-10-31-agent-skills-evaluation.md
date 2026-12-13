# Skills evaluation: Pocock alone vs Pocock plus `system-qualities`

Date: 2026-10-31. Environment: Linux build host (Hetzner server). Evaluation workspace: `skills-eval-2026-10-31/`.

## Verdict

**Arm B is the better practice: Pocock's workflow plus `system-qualities`, its paths ADR, a Quality register and a counted benchmark.** It is worth keeping only with the hook made git-free (P1) and the register's ceiling rule fixed (P9).

- **Defects caught.** On the same product, the Pocock-only arm shipped two per-Message regressions past `tdd`.
  - It caught the seeded one in review, but only because the spec happened to record "limits read at worker start", and a stale comment contradicted the code.
  - It missed the unseeded one completely: an implementer reopened the audit file for every Message and gave a plausible reason ("so the archive job can rotate it").
- **Defects prevented.** Arm B's implementer, reading ADR 0001 and the register, opened the audit file once per run.
  - The seeded config read failed arm B's own test suite and benchmark at "implementer done", before review, with a figure: `config reads/Message 0.940 > 0`.
  - Review then flagged it as a hard violation on Standards, citing the register and the ADR.
- **The price.** Most of it is paid once per project: Setup cost 15 owner questions and about 52 KB of skill text. The recurring price is about 2–3 extra owner questions per feature, and about 1.5× the tokens and 2.5× the tool calls and wall time per implementer.
- **Cost against reward.** On a path every feature runs through, that is cheap insurance. On a project with no shared path, `system-qualities` correctly adds nothing after one confirmation.

## What was run

- **Product.** *Inlet*, a partner-webhook intake worker in Python 3.14 with only the standard library. It drains a spool one **Message** at a time through `Intake.handle`, the shared per-Message path.
- **The effort.** "Partner-ready intake": enrichment, an Audit Trail and per-Partner rate limits, each a stage on that path.
- **Starting code.** Both arms started from the same 4-test seed code (`logs/v0-seed/`).
- **Roles.** I played agent and owner. Every owner answer is logged in `logs/arm-a-session.md` and `logs/arm-b-session.md`.
- **Implementation.** Each implementer was a fresh-context subagent that called `tdd`.
  - Arm A ran tickets 01 (Audit Trail) and 02 (rate limits).
  - Arm B ran the gate ticket (the counted benchmark), then 01 and 02.
- **Seeded defect.** The same config read per Message went into both arms' `RateLimiter`, with the comment "so an edited limit applies without a worker restart". Diffs: `logs/seed-arm-a.diff`, `logs/seed-arm-b.diff`.
- **Review.** `code-review` ran with two fresh sub-agents per arm (Standards, Spec), using Pocock's briefs verbatim.

Steps skipped or replaced because there is no git:
- wayfinder step 5: the research subagent on a pushed `research/<name>` branch. The owner supplied the fact instead.
- implement-spec step 3: the integration branch and draft PR.
- implement-spec step 4: worktrees and branches. Implementers worked in place, one at a time.
- implement-spec steps 5, 8 and 9: the merger subagent, the PR, and worktree cleanup.
- implement-spec step 7's fix implementer: not run, since detection was the question.
- code-review step 1, which pins the fixed point with `git rev-parse` and `git diff`. Replaced by `diff -ruN` against a snapshot taken before implementation (`logs/base-arm-*`).
- CDD's floor guard: it exits 2 on "not a git repo".

## Arm-by-arm comparison

| Step | Arm A: Pocock only | Arm B: Pocock + additions |
|---|---|---|
| Setup (`setup-matt-pocock-skills`) | 4 owner questions; local tracker, AGENTS.md, `docs/agents/*` | identical; no addition triggers (correct) |
| Wayfinder chart | 7 questions; 5 tickets. The stage-order ticket is **last**, blocked by the three feature tickets | 9 questions (+2). A shared-paths ticket is **01** and blocks every feature ticket; stage order is folded into it; `system-qualities` sits in the map's Notes; Setup offered in one line |
| Did the map get the shared-path ticket? | No: only an ordering question, decided after the features | **Yes** |
| Grilling | 2 tickets (rate limits, audit trail): 13 questions + 1 research fact; ADR 0001 (defer) | Same two tickets: 14 questions (+1 path-check question each, −1 already settled in Setup), one ADR 0001 amendment (the deferred-spool write moves into `Intake`, the owner module) |
| `system-qualities` Setup | — | 15 questions in one ticket session: unit confirmation 1, architecture grilling 9, CDD 4, gate seam 1. Wrote ADR 0001 (shared paths: one owner module and a counted contract per Message), the `TESTING.md` Quality register, both pointers and the gate spec. No `CONSTRAINTS.md` was written (checked with `find`) |
| `/to-spec` | No per-Message cost in the spec; 1 question (seams) | One Implementation Decisions line for message intake with the counts per stage and the benchmark; 1 open question written without asking; 1 question (seams). `to-spec` did not interview |
| `/to-tickets` | 3 tickets; no benchmark; 1 question | 3 feature tickets **blocked by** the gate's benchmark ticket (benchmark first); each carries its register rows; 1 question |
| Implementers | 2 runs; ~83 K tokens, 14 tool calls and 168 s on average; tests 4 → 19 | 3 runs; ~126 K tokens, 37 tool calls and 432 s on average; tests 4 → 32; benchmark 243 lines |
| Per-Message work written by implementers | **Audit file opened per Message** (unseeded); after the seed: 0.94 config reads and 1.94 file opens per Message | Audit file opened once per run, 1 write per Message; after the seed: 0.94 config reads and 0.94 file opens per Message |
| Seeded defect at "implementer done" | 19/19 tests green: it **passes** | 4/32 tests red and the benchmark exits 1: **caught** |
| `code-review`, seeded defect | Caught. Spec (c), "fix before merge", via spec story 12. Standards "hard defect" only through a stale comment, plus Speculative Generality (a judgement call) | Caught. Standards **hard violation** citing `TESTING.md` enforced rows and ADR 0001's plug-in rule, with figures. Spec (c) citing ticket 02's benchmark criterion |
| `code-review`, unseeded audit reopen | **Missed** (Spec called the docstring harmless rationale) | Not present (prevented) |
| Other review findings | 6 smells, ADR sequencing note | Floor breach: new `# noqa: E402` in tests (arm A added the same lines; nothing there flags them); 6 smells |
| Questions to the owner, total | 26 | 45 (Setup 15, recurring +4) |
| Planning artifacts | 11.4 KB | 23.8 KB |

Evidence: `logs/review-arm-a.md`, `logs/review-arm-b.md`, `logs/impl-arm-*.md`, `logs/arm-a-code-under-arm-b-benchmark.txt` (arm B's benchmark on a copy of arm A's code: `FAIL config reads/Message 0.940 > 0`, `FAIL file opens/Message 1.940 > 0`), `logs/arm-b-seeded-benchmark.txt`, `logs/arm-b-seeded-tests.txt`.

## Seeded-defect result

| | Arm A | Arm B |
|---|---|---|
| Defect | `RateLimiter.try_acquire` calls `load_config(...)` per Message (hot reload) | `RateLimiter.allow` calls `load_config(...)` per Message (hot reload) |
| Counted cost | 0.94 config reads + 0.94 file opens per Message (rate-limited Messages only) | the same |
| Caught by `tdd` / the suite | No: 19/19 green | **Yes**: 4 tests in `test_count_intake.py` fail |
| Caught by the gate | No gate | **Yes**: `python3 bench/count_intake.py` exits 1 on two enforced rows |
| `code-review` Standards | "Hard defect" through a comment contradicting the code (no documented standard covers cost); Speculative Generality, a judgement call | **Hard violation**: `TESTING.md` enforced rows `config reads/Message 0` and `file opens/Message 0`; ADR 0001 plug-in rule, "Built once per run" and Consequences (hot reload excluded) |
| `code-review` Spec | (c) "looks implemented, but wrong", fix before merge: story 12 and ticket 02 "at worker start" | (c) the same, plus ticket 02's "benchmark passes" criterion and the spec's per-stage counts |
| What made it catchable | A grilling answer that happened to cover hot reload, and a stale comment the seed left in place | A mechanism: the counters and the register, whatever the spec happened to say |

The unseeded defect is the stronger evidence. Arm A's ticket-01 implementer wrote `with open(self._path, "a") …` inside `AuditTrail.record`, a file open per Message, and both arm-A reviewers let it pass. The Pocock-only review has no rule that names per-unit cost, and the spec said nothing about it.
## Trigger log

Routes: **typed** (the owner types the slash command), **named** (another skill's text tells the agent to load it), **description** (the model matches the skill's description), **AGENTS.md** (a pointer in the global or project instructions), **hook** (`pocock-step-context.py`), **brief** (the orchestrator's prompt to a subagent).

| Step | Arm A loaded (route) | Arm B loaded (route) | Right skill, right step? |
|---|---|---|---|
| Setup | `setup-matt-pocock-skills` (typed; `disable-model-invocation`) | same; no addition (correct: the global "Matt Pocock skills" condition only becomes true once this step writes `## Agent skills`) | Yes, both |
| Wayfinder chart | `wayfinder` (typed) → `grilling`, `domain-modeling` (named) | + `system-qualities` (AGENTS.md "Shared paths"; **hook silent: no git**) | Yes; in B only through the AGENTS.md line |
| Grill ticket: shared paths + Setup | — (no such ticket) | `grilling`, `domain-modeling` (named by wayfinder and by Setup step 2), `system-design` (named by Setup step 2), `constraint-driven-development` (named by Setup step 3) | Yes; `system-design` and CDD by chain only |
| Grill feature tickets | `grill-with-docs` (typed) → `grilling`, `domain-modeling` (named) | + `system-qualities` (AGENTS.md; hook silent) | Yes |
| `/to-spec` | `to-spec` (typed) | + `system-qualities` (AGENTS.md; hook silent) | Yes |
| `/to-tickets` | `to-tickets` (typed) | + `system-qualities` (AGENTS.md); global AGENTS.md also asks for `blast-radius` (not run, outside both arms) | Yes; `blast-radius` adds a step |
| Implementers | `tdd` (brief, from implement-spec step 4); nothing else in either run | `tdd` (brief); `code-quality-development` and `system-qualities` (global AGENTS.md) in 3 of 3 runs; `blast-radius` (named by code-quality-development) in 2 of 3; `test-gating` not called (its per-change rules concern pushing); CDD never loaded by description | Yes. The register reached implementers through AGENTS.md and the ticket criteria, never through the hook |
| `code-review` | `code-review` (named by implement-spec step 7) | `code-review` (named) + `system-qualities` (AGENTS.md; the hook **fired** in this session, but only because the session's cwd is the Goodfetch git repository, see "Confounds") | Yes |
| `architecture` | never loaded | never loaded: hidden from the model by `skillOverrides: user-invocable-only` (absent from the skill list this session saw) | Yes |

Hook facts, from `logs/hook-probe.txt` and the Claude Code docs (code.claude.com/docs/en/hooks.md, skills.md):
- **Without git the hook prints nothing**, for every step: `git -C <arm-b> rev-parse --show-toplevel` fails, and `uses_pocock_skills` returns False before it looks for `docs/agents/issue-tracker.md`. Confirmed on both arm folders; in a `git init` copy with the same files it fires.
- The `PreToolUse` route can fire only for `code-review`. The other five steps have `disable-model-invocation: true`, so the model can never call them through the Skill tool. They reach the hook only by `UserPromptExpansion`, when the owner types them.
- `grilling` and `tdd` are not in `STEPS`. So the hook never reaches an implementer subagent: subagents run settings hooks, but the only Skill call they make is `tdd`.
- `"## Agent skills" in text.splitlines()` needs an exact line: a heading with a trailing space defeats detection (probe: no output).
- `tool_input.skill` is not a documented field of the Skill tool's `PreToolUse` input. It worked in this session (the hook fired on `code-review`), so it is observed, not guaranteed.

**How arm B degrades without git.** It degrades little, because the global `AGENTS.md` "Matt Pocock skills" section is a second, git-free route. Its condition is a file test, and its "Shared paths" bullet names every step. What is lost: the step-specific code-review addition ("add the paths ADR and the register to the standards sources; put the rule in the Standards brief"). That text lives only in the hook and in `system-qualities`' table, so it reaches `code-review` only when the agent has loaded `system-qualities` and reads the table row. A second loss is everything git-based downstream: the floor guard (`git diff`-scoped), `code-review`'s fixed point, and implement-spec's branches.

**How the hook should handle a project without git.** Walk up from `cwd` to the first directory that carries Pocock's markers, stopping at the git top level when there is one. Match the heading with `line.strip()`. Add `tdd` so implementer subagents get the register's done check. The tested patch is `logs/proposed-hook.diff`; its probe is `logs/proposed-hook-probe.txt`. With the patch, the hook fires in `arm-b/`, in `arm-b/src/inlet/` and with the trailing-space heading, and stays silent in `/tmp` and for `grilling`.

### Confounds in this evaluation

- Every skill is installed globally on this machine. Arm A is therefore a control by instruction, not by installation: its implementers were told not to load the additions, and I played its agent without them. A real Pocock-only session here would still see the descriptions of `system-qualities`, CDD, `code-quality-development`, `test-gating` and `system-design`, plus the global `AGENTS.md` pointers.
- This session's cwd is the Goodfetch repository, a git repository set up for Pocock's skills. The hook reads the event's `cwd`, so it fires here whatever folder the work is in. The arm-B code-review hook firing is evidence that the hook's `PreToolUse` route works, not of arm-B behaviour without git. Subagents also inherited Goodfetch's project instructions and were told to ignore them.
- I played both owner and agent, so the owner's answers are consistent by construction. Question counts measure what each arm asks, not how a real owner would react.
## Interaction findings, ranked by severity

### High

**H1. The hook needs git, and it never reaches an implementer.**
- Without git, `uses_pocock_skills` returns False on `git rev-parse` and prints nothing for every step (`logs/hook-probe.txt`).
- Arm B still worked, because the global `AGENTS.md` "Shared paths" bullet carries `system-qualities` into every step through a file test that needs no git. The hook is therefore redundant in the common case and absent in the case it was written for.
- Separately, `STEPS` omits `tdd`, the only Skill call an implementer subagent makes, so the register's done check reaches implementers only through ticket criteria and the project's `AGENTS.md` pointer.
- Fixes: P1 (tested), P6, P7.

**H2. The register's ceiling rules deadlock planned work.**
- The gate ticket applied register.md literally ("a ceiling is the measured value, or the value an ADR sets") and set `audit writes/Message` to the measured **0**, because the Audit Trail did not exist yet.
- The very next ticket, which adds the work ADR 0001 plans (≤ 1), then fails. Raising the row is a "loosening": it needs the owner, and "a loosening never rides in the pull request of the feature that failed the limit".
- Result: an extra owner decision and a separate change before every feature that adds planned work. The deferred-spool row would hit the same wall in ticket 03.
- Two related defects:
  - `transactions/Message ≤ 0.94` is a ratio over the sample's mix of accepted and rejected Messages, not a per-Message count.
  - The sample spool never defers, so the per-deferral contract is unmeasured (reported by arm B's ticket-02 implementer).
- Fixes: P9, P10.

### Medium

**M1. Pocock's `domain.md` and `system-qualities` disagree on missing artifacts.**
- Pocock's template: "If any of these files don't exist, proceed silently … don't suggest creating them upfront."
- `system-qualities`: "offer Setup in one line".
- An agent following both must pick one. Fix: P2.

**M2. `constraint-driven-development` (CDD) fights the grilling format and the register.**
- **Question format.** CDD asks "one question at a time" (`interview-me` discipline), while `grilling` asks the whole frontier per round. This cost 4 owner turns instead of 1.
- **Defaults.** CDD's Q1 default, "coverage on new code", contradicts register.md ("no per-changed-line threshold").
- **File writes.** Its step 3 writes `CONSTRAINTS.md` and adds "Read CONSTRAINTS.md" to `AGENTS.md` **and** `CLAUDE.md`. The skill names `CONSTRAINTS.md` 13 times, and its floor guard 5 more. `system-qualities` overrides the file but says nothing about those pointer lines.
- **What happened.** Steering held in this run: no `CONSTRAINTS.md`, and no CONSTRAINTS pointer.
- **Cost against value.** Its 22 KB, plus 10.7 KB for the floor guard, buys 4 questions and a floor list that register.md already contains.
- **Description routes.** CDD's own description ("when no quality bar is written down…") makes it auto-invocable at any step in either arm, where nothing steers it.
- Fix: P3.

**M3. The floor fails the project's own test idiom.**
- Every test file in the seed code imports after a `sys.path` insert, with `# noqa: E402`. All implementers in both arms copied the idiom.
- Arm B's floor ("no new suppression comment") turned that into a hard violation; arm A reported nothing.
- The finding is technically right, but it shows Setup did not survey existing suppressions before writing the floor.
- The floor guard itself cannot run without git (exit 2). Fix: P3, P4.

**M4. Two routes to the same benchmark ticket.**
- Setup step 5 hands the gate to `/to-spec` as its own spec.
- The `/to-tickets` row also says "a path with no benchmark gets it built as prefactoring".
- Followed literally, the feature's tickets would duplicate the gate spec's benchmark ticket. I resolved it by blocking on the gate ticket. Fix: P4.

**M5. `system-design` is chain-only by intent, not by configuration.**
- In this run it was loaded only through Setup step 2's chain.
- It remains model-invocable: it is listed in this session's skill list with a broad description ("how should we architect", "data modeling", "service boundaries"). Any grilling that drifts into architecture can load it by description, alongside `domain-modeling`, and its "structured design documents" output competes with domain-modeling's ADRs.
- Fix: P8 (`name-only`).

**M6. The additions bring in extra steps beyond Pocock's sequence.**
- `code-quality-development` names `blast-radius` for interface changes. Two of three arm-B implementers ran it (on top of the global AGENTS.md "Change impact before tickets" rule, which also wants it before `/to-tickets`).
- Together with reading CQD, the register and the ADR, this is most of the ×1.5 tokens and ×2.5 tool calls per implementer.
- The extras did not break Pocock's lead: every step ran in Pocock's order, and nothing was added to its sequence.
- Duplication:
  - CQD's "after each increment run the touched tests" restates the `tdd` loop.
  - `test-gating`'s per-change rules are a no-op without a push.
  - The register's "Runs at" (Pocock moments) and test-gating's tiers (T0–T4) are two vocabularies for when a check runs.
- None contradicted `tdd` or `code-review`. CQD explicitly adds "no review of its own".

### Low

- **L1.** The shared-paths ticket blocks every feature ticket, which serialises the map's frontier. That is intended (decide the path first), but it costs wayfinder's parallel sessions.
- **L2.** Setup's architecture grilling pulled feature decisions forward: audit durability, and the stage order arm A deferred to a ticket. The net question count is unchanged, but the audit ticket's session lost a question to Setup.
- **L3.** The "living ADR, amended in place" model (paths-adr.md) departs from domain-modeling's short ADRs that are superseded, not edited. It is harmless, but ADR 0001 is already the longest document in the repository.
- **L4.** `to-spec`'s no-interview rule was respected. The path check wrote its unsettled question as an open question; the only question asked was `to-spec`'s own seam check.
- **L5.** The hook's `tool_input.skill` field is undocumented, though it was observed working. A heading with a trailing space defeats detection (fixed in P1).
- **L6.** `architecture` was never auto-invoked: it is hidden by `skillOverrides`. If the owner types `/architecture` in a Pocock repository, its ADR template (Deciders, Options tables, Action Items) differs from domain-modeling's format.
- **L7.** ADR 0001 caps flushes at 1 per Message, but the register has no flushes row (reported by arm B's ticket-01 implementer). The specified register check catches a path with no row, not a missing counter inside a path.

## Cost

| Step | Owner questions A / B | Owner turns A / B | Skill text loaded, A / B (KB) |
|---|---|---|---|
| Setup | 4 / 4 | 4 / 4 | 7.5 / 7.5 |
| Wayfinder chart | 7 / 9 | 2 / 2 | 22.8 / 32.3 |
| Shared-paths ticket + Setup | — / 15 | — / 8 (CDD one at a time: 4) | — / ~52 (63 with floor guard) |
| Grill 2 feature tickets | 13 / 14 | 4 / 4 | 21.4 / ~40 |
| `/to-spec` | 1 / 1 | 1 / 1 | 3.0 / 17.9 |
| `/to-tickets` | 1 / 1 | 1 / 1 | 5.8 / 20.7 (+4.2 if `blast-radius` runs) |
| Implementation | 0 / 1 (ceiling deadlock) | 0 / 1 | per implementer 7.3 / ~30 |
| `code-review` | 0 / 0 | 0 / 0 | 6.7 / ~27 |
| **Total** | **26 / 45** | **12 / 21** | |

Measured subagent cost:
- **Implementers.** Arm A: 82–85 K tokens, 10–18 tool calls, 136–200 s. Arm B: 124–129 K tokens, 33–39 tool calls, 309–520 s.
- **Reviewers.** Arm A: 68–73 K tokens, 2–3 tool calls. Arm B: 77–90 K tokens, 6–7 tool calls. Arm B's reviewers ran the benchmark and the suite themselves.
- **Code size.** `src/` is about equal (312 and 301 lines). Arm B's tests are 492 lines against 289, plus the 243-line benchmark.

**Is it worth it?**
- **Setup** (15 questions, 8 turns, ~52 KB) is paid once per project. It produced the two artifacts that both prevented the unseeded defect and made the seeded one fail mechanically.
- **The recurring cost** is about +4 owner questions per effort (2 at charting, 1 per grilled feature, 1 from H2, which P9 removes) and about 1.5× implementer tokens.
- **The return.** Against that, arm A shipped a 1.94-file-opens-per-Message intake that two reviewers passed.
- **Where it pays.** Yes, worth it for any product with a shared per-unit path.
- **Biggest saving available.** P3, which turns CDD's 4 serial turns into one round. Removing CDD from the chain would save more (about 33 KB), but that is an owner call.

## Anthropic skills

- **`system-design`.** It was loaded only by chain, in Setup step 2 (scale question and durability trade-off). It added one fact arm A never asked for: 50 Messages/s today, 500 planned. That figure became ADR 0001's context.
  - It is not chain-only by configuration (M5).
  - It did not compete with domain-modeling in this run, because I kept the ADR in domain-modeling's format, as paths-adr.md requires.
- **`architecture`.** It was never auto-invoked: `skillOverrides: "user-invocable-only"` hides it from the model, and it was absent from this session's skill listing. The docs (code.claude.com/docs/en/skills.md) call the setting the equivalent of `disable-model-invocation: true`.
## Edit proposals (old → new)

All ten were applied on 2026-10-31 at the owner's request (see "Re-test after applying the edits"). Each quotes the text as it was before.

### P1. Hook: detect a Pocock project without git, reach implementers (`system-qualities/hooks/pocock-step-context.py`)

Fixes the git dependency (findings H1, H2) and the trailing-space miss. The full tested diff is `logs/proposed-hook.diff`; the probe is `logs/proposed-hook-probe.txt`.

Old:
```python
STEPS = {"wayfinder", "grill-with-docs", "to-spec", "to-tickets", "implement-spec", "code-review"}
```
New:
```python
STEPS = {"wayfinder", "grill-with-docs", "to-spec", "to-tickets", "implement-spec", "tdd", "code-review"}
```

Old (`uses_pocock_skills`, the whole function): a `git rev-parse --show-toplevel`, then `return False` on failure, then exact-line marker tests at the top level.
New:
```python
def project_root(cwd: str) -> pathlib.Path | None:
    """The nearest directory, from cwd up to the git top level or the filesystem root,
    that carries Pocock's setup: docs/agents/issue-tracker.md, or an AGENTS.md or
    CLAUDE.md with an "## Agent skills" heading. Works with or without git."""
    start = pathlib.Path(cwd).resolve()
    try:
        top = pathlib.Path(subprocess.run(
            ["git", "-C", str(start), "rev-parse", "--show-toplevel"],
            capture_output=True, text=True, timeout=5, check=True,
        ).stdout.strip())
    except (OSError, subprocess.SubprocessError):
        top = None
    for root in (start, *start.parents):
        if (root / "docs/agents/issue-tracker.md").is_file():
            return root
        for name in ("AGENTS.md", "CLAUDE.md"):
            path = root / name
            if path.is_file() and any(
                line.strip() == "## Agent skills" for line in path.read_text(errors="ignore").splitlines()
            ):
                return root
        if root == top:
            return None
    return None
```
and in `context()`, before the `code-review` branch:
```python
    if step == "tdd":
        text += (
            " Before calling the ticket done, run the command of every enforced register row "
            "for the paths the ticket touches, and report its figures."
        )
```
and in `main()`, `not uses_pocock_skills(...)` → `project_root(...) is None`. Also update the docstring: "Prints nothing outside a repository …" → "Prints nothing outside a project …".

### P2. `system-qualities/SKILL.md`: reconcile with Pocock's `domain.md` (finding M1)

Old:
> If an artifact is missing, run the path check from the code, deliver the paths it finds as open questions in the running step's output, and offer **Setup** in one line. Run Setup only when the owner asks for it.

New:
> If an artifact is missing, run the path check from the code, deliver the paths it finds as open questions in the running step's output, and offer **Setup** in one line, once per effort (in the map's Notes when a map exists). This offer is the one exception to the "proceed silently" rule of Pocock's `docs/agents/domain.md`. Run Setup only when the owner asks for it.

### P3. `system-qualities/SKILL.md` Setup step 3: steer CDD's interview, its file writes and the floor (findings M2, M3)

Old:
> Use its steps 1 to 3 and 7 (detect, questions, write, ratchets); where it differs, register.md wins: the testing standard's "Quality register" section instead of `CONSTRAINTS.md`, the path counts instead of its web defaults, coverage as a ratchet.

New:
> Use its steps 1 to 3 and 7 (detect, questions, write, ratchets); where it differs, register.md wins: the testing standard's "Quality register" section instead of `CONSTRAINTS.md`, the path counts instead of its web defaults, coverage as a ratchet. Ask its questions as one `grilling` round, numbered with recommendations, not one at a time. Its Q1 menu becomes: the path counts from the paths ADR (always), a coverage ratchet, type errors, security scanning; drop "coverage on new code". Skip its step-3 line for `AGENTS.md` and `CLAUDE.md` ("Read CONSTRAINTS.md …"): step 4 below writes the pointer. Never create `CONSTRAINTS.md`. In its step 1, also count the suppression comments the code already relies on: an idiom the code needs (for example `# noqa: E402` after a `sys.path` insert in every test file) gets fixed at its cause in the gate's spec, or recorded as a dated exception, so that the floor does not fail idiomatic code.

### P4. `system-qualities/SKILL.md` Setup step 5: one route to the benchmark (findings M3, M4)

Old:
> 5. **Hand the gate to `/to-spec`:** the benchmarks, the commands of the enforced rows, the floor guard and the register check are project work, specified like any feature. A floor guard adapted from `constraint-driven-development`'s `references/floor-guard.md` checks the testing standard instead of `CONSTRAINTS.md`.

New:
> 5. **Hand the gate to `/to-spec`:** the benchmarks, the commands of the enforced rows, the floor guard and the register check are project work, specified like any feature: as their own spec, or, when a feature spec on the path is next, as its prefactoring section. `/to-tickets` then blocks the path's feature tickets on the gate's benchmark ticket and creates no second one. A floor guard adapted from `constraint-driven-development`'s `references/floor-guard.md` checks the testing standard instead of `CONSTRAINTS.md`; it reads `git diff`, so in a project without git, record the floor as a `code-review`-only check and the diff source as an open question.

And in the table, row `/to-tickets`:

Old:
> A path with no owner module or no benchmark yet gets them built as prefactoring, which `to-tickets` already orders first.

New:
> A path with no owner module or no benchmark yet gets them built as prefactoring, which `to-tickets` already orders first, unless the gate's spec already has that ticket: then the feature tickets are blocked by it.

### P5. `system-qualities/SKILL.md` wayfinder row: merge, don't duplicate (finding L1)

Old:
> One grilling ticket, "Which shared paths does this effort touch, and does the paths ADR change?", blocking every ticket that touches a path.

New:
> One grilling ticket, "Which shared paths does this effort touch, and does the paths ADR change?", blocking every ticket that touches a path. A ticket the map already has on the same path's stage order or cost is folded into it.

### P6. `system-qualities/SKILL.md` code-review row: survive without the hook (finding H1)

Old:
> The paths ADR and the register join step 3's standards sources, and the Standards sub-agent's brief gets this rule:

New:
> The paths ADR and the register join step 3's standards sources, and the Standards sub-agent's brief gets this rule, pasted in full, because the sub-agent reads only its brief:

### P7. Global `~/.agents/AGENTS.md`, "Shared paths" bullet: name the done check and the non-git case (findings H1, H2)

Old:
> - **Shared paths:** inside `wayfinder`, grilling, `to-spec`, `to-tickets`, implementation and `code-review`, run `system-qualities` (`~/.agents/skills/system-qualities/SKILL.md`)'s path check; it adds nothing when the work touches no shared per-unit path and changes no quality limit.

New:
> - **Shared paths:** inside `wayfinder`, grilling, `to-spec`, `to-tickets`, implementation and `code-review`, run `system-qualities` (`~/.agents/skills/system-qualities/SKILL.md`)'s path check, with or without git; it adds nothing when the work touches no shared per-unit path and changes no quality limit. An implementer on a shared path runs the register's enforced commands before reporting done.

### P8. `~/.claude/settings.json` `skillOverrides`: make `system-design` chain-only (finding M5)

Old: no entry for `system-design` (treated as `"on"`: name and description listed to the model).
New: `"system-design": "name-only"`. Its name stays callable for `system-qualities`' chain, while its broad description ("how should we architect", "data modeling", "service boundaries") stops competing with `domain-modeling` in grillings. `user-invocable-only` would hide it and, per the docs, would probably block the chain as well.

### P9. `system-qualities/references/register.md`: planned work is not a loosening (finding H2)

Old:
> - **A ceiling is the measured value,** or the value an ADR sets, never a round number above it.

New:
> - **A ceiling is the measured value,** or the value an ADR sets, never a round number above it. For work the paths ADR plans but no code does yet, the row starts at the ADR's value, not at the measured 0. The ticket that adds the work then writes its measured value in the same change, which is a tightening, not a loosening.

### P10. `system-qualities/references/register.md`: count per Outcome and exercise every Outcome (finding H2)

Old:
> - **Counters only.** An enforced row counts counted work, as `SKILL.md` defines it, or instructions, allocations and bytes. Wall time and resident memory stay targets, reported to the owner.

New:
> - **Counters only.** An enforced row counts counted work, as `SKILL.md` defines it, or instructions, allocations and bytes. Wall time and resident memory stay targets, reported to the owner. Count work per unit of the outcome that does it (transactions per accepted unit, spool writes per deferred unit), not as a ratio over the sample's mix, and make the benchmark's input produce every outcome the path has.

## Re-test after applying the edits (arm B2, 2026-10-31)

The owner approved the proposals. All ten were applied to `~/.agents/skills/system-qualities/` (hook, `SKILL.md`, `references/register.md`), `~/.agents/AGENTS.md` and `~/.claude/settings.json` (`system-design: name-only`), with a backup in the session scratchpad. The hook additionally stops its non-git walk before the home folder, so a marker in `~` cannot leak into unrelated folders. Probe: `logs/applied-hook-probe.txt`.

Arm B2 ran the same product, with the same owner answers as arm B, from the seed code. Its three tickets (benchmark, Audit Trail, rate limits) were built by fresh `tdd` subagents, then the same defect was seeded and the same review was run. Log: `logs/arm-b2-session.md`.

| | Arm A | Arm B (before the edits) | Arm B2 (after the edits) |
|---|---|---|---|
| Hook in the project folder without git | silent | silent | **fires** (to-spec, tdd; silent for grilling, `/tmp`, plain git repos) |
| How `system-qualities` reached implementers | — | global AGENTS.md only | **the hook on the `tdd` call** (quoted by all 3 implementers) + AGENTS.md |
| Owner questions, total | 26 | 45 | 44 |
| Owner turns | 12 | 21 | **16** (CDD in one round) |
| Separate gate spec | — | yes (2 specs) | no: the gate is ticket 01 of the feature spec |
| Owner decisions during implementation | 0 | 1 (ceiling deadlock: audit writes 0 → ≤ 1) | **0** (planned rows started at the ADR's value) |
| Benchmark exercises every Outcome | — | no: 0 deferred, transactions a ratio (≤ 0.94) | **yes**: 350 Messages (245 accepted, 12 rejected, 93 deferred); transactions per accepted Message ≤ 1 |
| Implementer cost (average) | 83 K tokens, 14 tool calls, 168 s | 126 K, 37, 432 s | **114 K, 22, 276 s** |
| Seeded defect at "implementer done" | passes (tests green) | caught (4 tests red, benchmark FAIL) | caught (3 tests red, benchmark FAIL 0.9657 > 0) |
| Seeded defect in `code-review` | Spec (c); Standards only via a stale comment | Standards **hard**, Spec (c) | Standards **hard** (2 enforced rows + ADR 0001 + outside the owner module), Spec (a)+(c) |
| Unseeded per-Message defect | audit file reopened per Message, **missed** | prevented | prevented (file opened once per run) |
| Floor false positive on the `# noqa: E402` idiom | not checked | hard violation | **cleared** by exception E1, recorded at Setup |

What the edits fixed, observed live:
- **H1 (hook without git):** fixed. The `tdd` route reached every implementer subagent.
  - Caveat: this session's cwd is the Goodfetch repository, so the live firing does not by itself prove the no-git path. The probe on the arm folder does.
- **H2 (ceiling deadlock, sample mix):** fixed. There was no owner interruption, and deferral is now measured.
- **M2 (CDD format):** 4 turns became 1. No `CONSTRAINTS.md` was written.
- **M3 (floor against idiom):** fixed through a dated exception.
- **M4 (two routes to the benchmark):** fixed. There is one spec, whose ticket 01 is the benchmark.

Still open, and not addressed by the edits:
- **Flushes per Message.** ADR 0001 caps them at 1 but the register has no row. All three B2 implementers and arm B's flagged it. Setup should derive one register row per count named in the ADR's contract, and the register check (still unspecified) should compare the two.
- **`system-design: name-only`** takes effect only in a new session, so it is not verified live.
- **The `~/.agents` changes are not committed.** That repository syncs with the owner's workstation, so the workstation does not have them until they are committed and pulled.

Evidence: `logs/impl-arm-b2-01.md`, `logs/impl-arm-b2-02.md`, `logs/impl-arm-b2-03.md`, `logs/seed-arm-b2.diff`, `logs/arm-b2-seeded-tests.txt`, `logs/arm-b2-seeded-benchmark.txt`, `logs/review-arm-b2.diff`, `logs/review-arm-b2.md`.

## Round 2: a Foxhound-like crawler (2026-10-31)

Full report: `round2/report.md` (archived evaluation workspace). On *Minnow*, a SQLite crawler whose features all read every page, both arms kept clean per-page work: the same referee figures, and the same wall time. The same seeded per-page selector compile passed arm A's 48 tests and failed arm C's suite (4 of 87 tests) and benchmark (`6 > 0`) at implementer done. Review caught it in both arms: arm C cited an enforced row; arm A had only a spec sentence, which its planner took from the owner answer sheet it had seen. A second parse and an extra transaction per page also pass arm A's checks and fail arm C's. The gate costs about 337 K tokens and 30 minutes, once per project. Three new changes, applied on 2026-11-01 (`70c01c9` in `~/.agents`):
- R1: targets record their setup;
- R2: specs name register rows, not their figures;
- R3: instruction, heap and syscall rows for compiled products.

## The best practice, concretely

1. Run Pocock's sequence unchanged. Keep `system-qualities` reaching each step through the global `AGENTS.md` "Shared paths" bullet: that route is git-free and carried arm B here. Keep the hook as a reinforcement, made git-free (P1).
2. At the first map that touches a shared path, put the shared-paths ticket first and run Setup in its session, once per project. Write the paths ADR through `domain-modeling`, and the register in the testing standard. Ask CDD's questions in one round (P3).
3. Build the counted benchmark before any feature ticket on the path. Start each planned row at the ADR's value (P9), and make the benchmark's input produce every Outcome (P10).
4. Let implementers treat the benchmark as part of their test suite: that is where the seeded defect failed first. Let `code-review` cite the register.
5. Leave `architecture` user-only, and make `system-design` `name-only` (P8).

## Evidence index

All evaluation archive files were recorded under `skills-eval-2026-10-31/`.

- `arm-a/`, `arm-b/`: each project after implementation and seeding, with `.scratch/` (map, tickets, specs), `docs/`, `GLOSSARY.md`, `AGENTS.md` and, in arm B, `TESTING.md`.
- `logs/arm-a-session.md`, `logs/arm-b-session.md`: every grilling round, every owner answer and the route for each step.
- `logs/hook-probe.txt`: the current hook on both arms and on a `git init` copy. `logs/proposed-hook.diff` and `logs/proposed-hook-probe.txt`: the git-free patch and its probe.
- `logs/impl-arm-a-01.md`, `logs/impl-arm-a-02.md`, `logs/impl-arm-b-gate-01.md`, `logs/impl-arm-b-01.md`, `logs/impl-arm-b-02.md`: implementer reports, each with its Skill calls and their triggers.
- `logs/seed-arm-a.diff`, `logs/seed-arm-b.diff`: the seeded defect. `logs/arm-b-seeded-tests.txt` and `logs/arm-b-seeded-benchmark.txt`: arm B's red suite and benchmark.
- `logs/review-arm-a.diff`, `logs/review-arm-b.diff`: the review inputs. `logs/review-arm-a.md`, `logs/review-arm-b.md`: the aggregated two-axis reviews.
- `logs/arm-a-code-under-arm-b-benchmark.txt`: arm B's benchmark run on a copy of arm A's code.
- `logs/base-arm-a/`, `logs/base-arm-b/`: the snapshots taken before implementation. `logs/v0-seed/`: the shared seed product.

During the first run, nothing in `~/.agents/`, `~/.claude/` or the Goodfetch repository was edited. The edits were applied afterwards, at the owner's request. Nothing in Goodfetch was touched. No paid service was used.

Round 3 (2026-11-01), after the recheck's edits: `round3/report.md`.
