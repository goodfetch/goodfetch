# Issue tracker: GitHub

Issues and specs for this repo live as GitHub issues. Use the `gh` CLI for all operations.

## Conventions

- **Create an issue**: `gh issue create --title "..." --body "..."`. Use a heredoc for multi-line bodies.
- **Check a draft before publishing / sweep open issues**: run `just check-issue-draft <file> [--spec]` offline before creating an issue, and `just triage-sweep` on demand to sweep open issues.
- **Read an issue**: `gh issue view <number> --json number,title,body,labels,comments`.
- **List issues**: `gh issue list --state open --json number,title,body,labels,comments --jq '[.[] | {number, title, body, labels: [.labels[].name], comments: [.comments[].body]}]'` with appropriate `--label` and `--state` filters.
- **Before claiming no ticket covers a gap or opening a new spec/ticket**: dump all issues (`--state all`, untruncated/paginated) into a scratchpad file (never loose in the repo root) and search bodies locally — GitHub search misses differently worded or closed/ADR-linked issues.
- **Make an issue a sub-issue of a parent**: `gh issue create --parent <parent> ...`, or `gh issue edit <parent> --add-sub-issue <child>` afterwards (`gh` 2.94+). Without sub-issues, put `Part of #<parent>` at the top of the child body.
- **Comment on an issue**: `gh issue comment <number> --body "..."`
- **Apply / remove labels**: `gh issue edit <number> --add-label "..."` / `--remove-label "..."`
- **Close**: `gh issue comment <number> --body "..."`, then `gh issue close <number>`.
- **Blocking**: `gh issue edit <child> --add-blocked-by <blocker>`.
- **Count open blockers**: `gh api repos/{owner}/{repo}/issues/<n> --jq .issue_dependencies_summary.blocked_by`.

Infer the repo from `git remote -v`; `gh` does this automatically when run inside a clone.

## Ticket sizing

Size each ticket by cohesive deliverable rather than by a mechanical acceptance-criterion count (owner decision `COD-05`, 2026-12-14). The unwritten `"owner's ruling of 2026-11-21"` (splitting any ticket with 6 or more acceptance criteria into `part K of M` fragments) is retired: do not shatter a cohesive ticket solely to stay under an acceptance-criterion threshold, and do not introduce `part K of M` fragments unless each slice is an independently verifiable deliverable in its own right.

## Pull requests as a triage surface

**PRs as a request surface: no.** _(Set to `yes` if this repo treats external PRs as feature requests; `/triage` reads this flag.)_

GitHub shares one number space across issues and PRs, so a bare `#42` may be either: resolve with `gh pr view 42` and fall back to `gh issue view 42`.

## When a skill says "publish to the issue tracker"

Create a GitHub issue.

## When a skill says "fetch the relevant ticket"

Read it as in **Read an issue** above.

## Wayfinding operations

Used by `/wayfinder`. The **map** is a single issue with **child** issues as tickets.

- **Map**: a single issue labelled `wayfinder:map`, holding the Notes / Decisions-so-far / Fog body. `gh issue create --label wayfinder:map`.
- **Child ticket**: an issue linked to the map as a GitHub sub-issue (see **Make an issue a sub-issue of a parent**). Where sub-issues aren't enabled, add the child to a task list in the map body and put `Part of #<map>` at the top of the child body. Labels: `wayfinder:<type>` (`research`/`prototype`/`grilling`/`task`). Once claimed, the ticket is assigned to the driving dev.
- **Blocking**: GitHub's **native issue dependencies**, the canonical, UI-visible representation. Add an edge as in **Blocking** above; **Count open blockers** reads open blockers only, the live gate. Where dependencies aren't available, fall back to a `Blocked by: #<n>, #<n>` line at the top of the child body. A ticket is unblocked when every blocker is closed.
- **Frontier query**: list the map's open children (`gh issue list --state open`, scoped to the map's sub-issues / task list), drop any with an open blocker (`issue_dependencies_summary.blocked_by > 0`, or an open issue in the `Blocked by` line) or an assignee; first in map order wins.
- **Claim**: `gh issue edit <n> --add-assignee @me`, the session's first write.
- **Resolve**: `gh issue comment <n> --body "<answer>"`, then `gh issue close <n>`, then append a context pointer (gist + link) to the map's Decisions-so-far.

## Delivery milestones

V1 is delivered in seven GitHub milestones (ADR 0058, amended 2026-11-29): `M1 Core`, `M2 Client surfaces`, `M3 Browser automation`, `M4 AI & Agent`, `M5 Operations & Scheduling`, `M6 Extensibility & Integrations` and `M7 Release & V1 Polish`, with ADR 0037's held Cloud/Platform work separated into `Platform / Kept Ready` outside the V1 active queue. (`features/stories/*.toml` and `goodfetch_protocol::journey::Milestone` keep the four-value report enum `M1`–`M4`, where `M4`–`M7` map to `M4`.) A milestone is ticket metadata that names the delivery checkpoint covering the ticket; work selection and any owner-directed milestone sequencing follow [How work is picked](rollout-order.md).

- **Assign**: every ticket carries one milestone: `gh issue create --milestone "<name>" ...`, or later `gh issue edit <n> --milestone "<name>"`.
- **Frontier**: a run's frontier is its spec's open tickets with no open blocker and no assignee that carry `ready-for-agent`, with the `flaky-test` and `live-check` issues attached to the spec that carry no triage label or `ready-for-agent` (ADR 0144, amending ADR 0136). A `ready-for-human` or `needs-triage` ticket is never on it, and neither is any ticket of a spec that itself lacks `ready-for-agent`. A ticket blocked by another spec's open ticket waits until that ticket closes.
- **Gate**: `M1 Core` (`#289`), `M2 Client surfaces` (`#290`), and `M3 Browser automation` (`#291`) each hold a `ready-for-human` owner testing issue, with no blocking links (GitHub allows at most 50 per issue); `M4 AI & Agent` through `M7 Release & V1 Polish` (split from the original `M4` on 2026-11-29, ADR 0058) carry no separate owner testing issues today and end at the V1 release gates (`Platform / Kept Ready` sits outside the V1 active queue). An owner testing issue is ready for the owner once it is the only open issue of its milestone, and the frontier skips `ready-for-human` issues, so no agent takes it. It is a checkpoint: no ticket waits for it to close unless the owner directs milestone sequencing ([How work is picked](rollout-order.md)). A ticket's milestone no longer moves with its blockers' (owner, 2026-11-23), so when a ticket waits on a later milestone's ticket, its own milestone's testing issue waits for that one too.

## Implementation loop

Each `/implement-spec` run is one whole spec, every open ticket of that spec whatever its milestone (ADR 0136). The run follows the skill as written except for who builds its tickets (below), with the checks and implementer limit of `TESTING.md`'s [Checks by role](../testing/checks-by-role.md).

- **To start** a run: `/implement-spec #<spec>`. Its integration branch is `spec/<n>`, where `<n>` is the spec's issue number, created by the skill's step 3.
- **One branch, one pull request, one gate:** every ticket commits locally on `spec/<n>` (push at end-of-PR, or on `[relay]` only when switching worktrees). Its pull request lists `Closes #<n>` and one `Closes #<ticket>` line per ticket and merges into `main` through `just merge` ([Merging](../testing/merging.md)). `code-review` with a fresh disprove pass (then one fresh implementer for its fixes) runs at end-of-spec before `just merge`, and mid-spec every ~8–10 tickets on `15+` ticket specs (still one branch, one PR, one gate). Only when another spec actively needs its code before the rest is done does a spec land in two PRs, each reviewed the same way before its gate (ADR 0136); on the coordinator host, an active owner-directed campaign (such as a Merge Train) may override batching and push timing in `.claude/handoff/owner-standing-rules.md`.
- **When a performance acceptance ticket misses its target,** the pull request has no `Closes` line for it: the ticket takes `ready-for-human`, and the owner closes it on reading the write-up (owner, 2026-11-10).
- **Every issue a pull request's merge closes** has its own `Closes #<n>` line, and only those: [Merging](../testing/merging.md) says what `just merge` refuses.
- **Before a run or relay takes a ticket,** `just load-proofs <n>` passes on it (`triage-labels.md`, what a fix's acceptance asks).
- **To pick the next spec or ticket:** the ticket graph picks it, as [How work is picked](rollout-order.md) says: no open blocked-by link, no file in work, milestone-aware sequencing when directed by the owner, and the most open tickets unblocked first among equally eligible work.
- **To fill the gate host's slot worktrees,** concurrency defaults to 3–15 disjoint implementer slots (up to 20 total concurrent swarm agents including zero-Cargo reviewers when `.claude/handoff/owner-standing-rules.md` directs), running several specs and relays side by side when their tickets share no file and none waits for another in the tracker; Checks by role and `.claude/handoff/owner-standing-rules.md` govern host sizing. A ticket whose blockers are all built in a ready (non-draft) pull request does not wait for its merge: its run starts on that PR's branch and merges only after it. Any wait a run discovers that the tracker does not show becomes a native blocked-by link on the ticket the same hour.

One implementer builds the whole spec (ADR 0133, 2026-11-11; spawning no helper agents of its own), replacing the skill's step 4 (per-ticket implementer) and step 5 (per-ticket merger). It works in one slot worktree on `spec/<n>`, taking tickets one after another in dependency order: ending each with Checks by role's implementer checks and a local commit with a ~5-line summary note (in the commit or on the ticket), then re-reading the next ticket's text before starting it. Context stays fresh by runtime: in Claude Code, context compacts at 40 %; in Antigravity `/swarm`, the coordinator triggers proactive `[relay]` / `[stop-relay]` notices at the thresholds set in host-local `.claude/handoff/owner-standing-rules.md` so the worker finishes its current ticket, commits locally in its persistent warm slot (pushing only when switching worktrees), writes a handoff note, and hands off to a fresh worker. A second slot joins only when a slot is free and the spec has 30+ open tickets with two ready and file-disjoint (ADR 0136, 2026-11-12): it works off `spec/<n>`, pulls `origin/spec/<n>` after each ticket, runs its checks on that tree, and pushes back to `spec/<n>`.

A recorded lot (ADR 0133, 2026-11-11) is two open tickets of one spec, recorded on the owner's approval by a `Lot` section in both tickets' bodies and a `Lots` list in the spec's body (above `Existing code`, which ADR 0144 keeps last). One implementer builds them back to back in order; in a relay of `/implement` that is one worktree, one final `just quick`, and one PR closing both (in a `/implement-spec` run, where one implementer already builds the whole spec, a lot changes nothing).

## Automation labels

Three labels, applied by CI's automation (ADRs 0064 and 0035), never by triage. While the flaky-test scan (`TESTING.md`, After merge) and every workflow but the Release suite (`AGENTS.md`, Merging) are off, none opens on its own. `xtask/src/issues.rs` (invoked by `xtask results scan`, `xtask perf drift`, `xtask t3-triage`, `xtask register`, `xtask watchlist`, and related `xtask` checks) files a new one as a sub-issue of the spec whose ticket added its test, in that ticket's milestone (ADR 0136): the ticket is the one a merged pull request that added the test closes with a `Closes #<n>` line. When several such tickets of one spec carry different milestones, the issue gets no milestone. When it finds no such ticket, or tickets of two specs, it adds `needs-triage` and no milestone: triage attaches it to the spec that owns its test before that spec's run.

- **`flaky-test`**: one issue per flaky test, with the runs that differed; the test's quarantine-list entry links it. Its handling is `TESTING.md`'s [A flaky test found after merge](../testing/flaky-tests-and-live-checks.md#a-flaky-test-found-after-merge): the test is quarantined the same day, and the fix takes its turn on the ticket graph like any ticket ([How work is picked](rollout-order.md)).
- **`watchlist`**: one issue per bot-protection, challenge or CAPTCHA vendor webappanalyzer or Scrapfly's Antibot-Detector lists that no block-detection rule covers, formerly opened by the weekly watchlist workflow (story 61; archived in `#4234` while non-Release workflows stay off) with `needs-triage` and no milestone. Keep the `watchlist` label on it: the job finds its issues, open or closed, by it. Close it once a rule covers the vendor, or as `wontfix` when the vendor refuses no automated client; the job never opens it again.
- **`live-check`**: one issue per Live check whose last run failed, or was inconclusive three times in a row. Its handling is `TESTING.md`'s [Flaky tests and Live checks](../testing/flaky-tests-and-live-checks.md).
