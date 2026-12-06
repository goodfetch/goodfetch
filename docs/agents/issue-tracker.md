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

Each `/implement-spec` run is one whole spec, every open ticket of that spec whatever its milestone (ADR 0136). The run follows the skill as written but for who builds its tickets (below), with the checks and the implementer limit of `TESTING.md`'s [Checks by role](../testing/checks-by-role.md).

- **To start** a run: `/implement-spec #<spec>`. Its integration branch is `spec/<n>`, where `<n>` is the spec's issue number, created by the skill's step 3.
- **One branch, one pull request, one gate:** every ticket of the spec commits locally on `spec/<n>` (push on `[relay]` or at end-of-PR rather than after every ticket; owner, 2026-11-30). Its pull request lists `Closes #<n>` and one `Closes #<ticket>` line per ticket and merges into `main` through `just merge` ([Merging](../testing/merging.md)). `code-review` with a fresh disprove pass runs at the end of the spec before its one gate, and mid-spec every ~8–10 tickets on `15+` ticket specs (owner, 2026-11-30; still one branch `spec/<n>`, one pull request, one gate at the end). The full `T3` gate runs only when the owner asks for it ([Merging](../testing/merging.md)). Only when another spec needs its code before the rest is done does a spec land in two pull requests, the first reviewed the same way before its gate (ADR 0136's notes of 2026-11-25 and 2026-11-26).
- **When a performance acceptance ticket misses its target,** the pull request has no `Closes` line for it: the ticket takes `ready-for-human`, and the owner closes it on reading the write-up (owner, 2026-11-10).
- **Every issue a pull request's merge closes** has its own `Closes #<n>` line, and only those: [Merging](../testing/merging.md) says what `just merge` refuses.
- **Before a run or relay takes a ticket,** `just load-proofs <n>` passes on it (`triage-labels.md`, what a fix's acceptance asks).
- **To pick the next spec or ticket:** the ticket graph picks it, as [How work is picked](rollout-order.md) says: no open blocked-by link, no file in work, milestone-aware sequencing when directed by the owner, and the most open tickets unblocked first among equally eligible work.
- **To fill the gate host's slot worktrees,** from 3 to 9 as host-local `.claude/handoff/run/slot-target` sets them from CPU, memory and storage pressure (the owner's decisions of 2026-11-26 and 2026-11-28/29, ADR 0136's notes of those days), several runs, and relays of `/implement`, go side by side when the tickets they take share no file and none waits for another's in the tracker; Checks by role decides when each implementer is added. A ticket whose blockers are all built in a ready (non-draft) pull request does not wait for its merge: its run starts on that pull request's branch and merges only after it (coordinator, 2026-11-23: spec 2256 sat idle about 15 hours while its blocker #2262 waited in spec 2255's ready pull request for the full gate). A wait a run finds that the tracker does not show becomes a native blocked-by link on the ticket the same hour, so the next pick sees it.

One implementer builds the whole spec (ADR 0133's second note of 2026-11-11; spawning no helper agents of its own), in place of the skill's step 4, a fresh implementer for each ticket, and its step 5, a merger for each ticket. It works in one slot worktree on `spec/<n>` and takes the tickets one after another in dependency order. Context stays fresh by runtime: in Claude Code, context compacts at 40 % (owner, 2026-11-26); in Antigravity `/swarm`, the coordinator triggers a proactive `[relay]` at `>= 180K` tokens (~35 % of 512K) so the worker finishes its current ticket, commits and pushes, writes a handoff note, and hands off to a fresh worker (owner, 2026-11-27, 2026-11-29, and 2026-11-30). The implementer ends each ticket with Checks by role's implementer checks and a local commit on `spec/<n>` with a note of about five lines in the commit or on the ticket (pushing on `[relay]` or at end-of-PR rather than after every ticket; owner, 2026-11-30), and starts the next by reading that ticket's text again. A second slot, with its own implementer, joins when a slot is free and the spec has 30 open tickets or more, two of them ready and sharing no file (ADR 0136's note of 2026-11-12). That implementer works on its own branch off `spec/<n>`, takes only tickets that share no file with the first's current ticket, and after each ticket brings `origin/spec/<n>` in, runs its checks on that tree and pushes it to `spec/<n>`. The skill's step 7, `code-review` with its fresh disprove pass then one fresh implementer for its fixes, runs at the end of the spec on the whole pull request before `just merge` — and mid-spec every ~8–10 tickets on `15+` ticket specs (owner, 2026-11-30; still one branch `spec/<n>`, one pull request, one gate at the end) — and on a first pull request another spec needs before the rest is done, each before its `just merge`.

A recorded lot (owner, 2026-11-11, « Oui, envoie », ADR 0133's first note of that day) is two open tickets of one spec, recorded on the owner's approval by a `Lot` section in both tickets' bodies and a `Lots` list in the spec's body (above the `Existing code` list where the issue has one, which ADR 0144 keeps last). One implementer builds them back to back in the order given. In a relay of `/implement` that is one worktree, one final `just quick` and one pull request that closes both, in place of a fresh implementer for each. In a run, where one implementer builds every ticket anyway and the spec's pull request runs its gate once via `just merge` ([Merging](../testing/merging.md)), a lot changes nothing.

## Automation labels

Three labels, applied by CI's automation (ADRs 0064 and 0035), never by triage. While the flaky-test scan (`TESTING.md`, After merge) and every workflow but the Release suite (`AGENTS.md`, Merging) are off, none opens on its own. `xtask/src/issues.rs` (invoked by `xtask results scan`, `xtask perf`, and `xtask register`) files a new one as a sub-issue of the spec whose ticket added its test, in that ticket's milestone (ADR 0136): the ticket is the one a merged pull request that added the test closes with a `Closes #<n>` line. When several such tickets of one spec carry different milestones, the issue gets no milestone. When it finds no such ticket, or tickets of two specs, it adds `needs-triage` and no milestone: triage attaches it to the spec that owns its test before that spec's run.

- **`flaky-test`**: one issue per flaky test, with the runs that differed; the test's quarantine-list entry links it. Its handling is `TESTING.md`'s [A flaky test found after merge](../testing/flaky-tests-and-live-checks.md#a-flaky-test-found-after-merge): the test is quarantined the same day, and the fix takes its turn on the ticket graph like any ticket ([How work is picked](rollout-order.md)).
- **`watchlist`**: one issue per bot-protection, challenge or CAPTCHA vendor webappanalyzer or Scrapfly's Antibot-Detector lists that no block-detection rule covers, formerly opened by the weekly watchlist workflow (story 61; archived in `#4234` while non-Release workflows stay off) with `needs-triage` and no milestone. Keep the `watchlist` label on it: the job finds its issues, open or closed, by it. Close it once a rule covers the vendor, or as `wontfix` when the vendor refuses no automated client; the job never opens it again.
- **`live-check`**: one issue per Live check whose last run failed, or was inconclusive three times in a row. Its handling is `TESTING.md`'s [Flaky tests and Live checks](../testing/flaky-tests-and-live-checks.md).
