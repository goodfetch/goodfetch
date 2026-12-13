# Matt Pocock's skills: ticket size, wayfinder, speed and token cost

Research date 2026-11-23. Read-only. Every claim is cited by a local path and line or a URL. Downloaded content was handled as untrusted data. "U:" is the upstream clone of `mattpocock/skills` at HEAD `abeeaf9` (2026-11-19, package version 1.3.2), from `https://github.com/mattpocock/skills`. Local paths are under `~/.agents/skills/`.

## 1. Local skill text

### Versions

`~/.agents/.skill-lock.json` records the source as `mattpocock/skills`.

| Skill | skillFolderHash | Installed | Updated |
|---|---|---|---|
| to-spec | 136b9651… | 2026-10-05 | 2026-10-05 |
| to-tickets | 2dee20ad… | 2026-10-05 | 2026-10-07 |
| implement | 4804b466… | 2026-10-05 | 2026-10-07 |
| implement-spec | 407c196f… | 2026-10-05 | 2026-10-31 |
| wayfinder | 25da74ea… | 2026-07-09 | 2026-10-31 |
| triage | 4cb951d6… | 2026-06-23 | 2026-10-05 |

`diff -r` between all six local folders and the upstream HEAD returned nothing, so the local text equals upstream 1.3.2. Every SKILL.md sets `disable-model-invocation: true`.

### to-tickets/SKILL.md

- **L3:** "Break a plan, spec, or the current conversation into a set of tracer-bullet tickets, each declaring its blocking edges…"
- **L9:** "**tickets**: tracer-bullet vertical slices, each declaring the tickets that **block** it."
- **L23, prefactoring:** "'Make the change easy, then make the easy change.'"
- **L29–36, vertical-slice rules:**
  - "Each slice cuts a narrow but COMPLETE path through every layer (schema, API, UI, tests): vertical, NOT a horizontal slice of one layer"
  - "A completed slice is demoable or verifiable on its own"
  - "**Each slice is sized to fit in a single fresh context window**"
  - "Any prefactoring should be done first"
- **L40, the only batching rule:** wide refactors are sequenced as expand–contract. The skill says to "migrate the call sites over in batches sized by blast radius (per package, per directory), each batch its own ticket blocked by the expand". When even the batches can't stay green alone, they "share an integration branch that all block a final integrate-and-verify ticket".
- **L50–56, the quiz shown to the user:**
  - "Does the granularity feel right? (too coarse / too fine)"
  - "Are the blocking edges correct…"
  - "**Should any tickets be merged or split further?**"
  - "Iterate until the user approves the breakdown."
- **L62:** local trackers get "one ticket per file, never a single combined file".
- **L65:** "Work the **frontier**: any ticket whose blockers are all done."

### implement/SKILL.md (17 lines)

- **L11:** "Call the Skill tool with 'tdd' where possible, at pre-agreed seams."
- **L13:** "Run typechecking regularly, single test files regularly, and the full test suite once at the end."
- **L15:** "Once done, call the Skill tool with 'code-review'…"
- **L17:** "Commit your work to the current branch."

The skill has no sizing rule. Its upstream doc places one ticket per run (§2).

### implement-spec/SKILL.md (42 lines)

- **L11:** the "entire spec implemented on a single **integration branch**".
- **L15:** "Start every subagent with a fresh context window."
- **L17:** communication between agents is "sparse", using "**context pointers**".
- **L19:** "run in the background where possible for maximum concurrency".
- **L29–32:** "Use a fresh **implementer subagent** for each ticket, each in its own worktree on its own branch". Each implementer:
  - confirms its base;
  - calls `tdd`;
  - "merges the integration branch tip into its own branch before reporting done".
- **L34:** "Once an implementer subagent completes, merge its work to the integration branch with a **merger subagent**."
- **L36:** start more implementers as the frontier changes, "for maximum concurrency".
- **L38:** "Once all tickets are complete, call… `code-review` on the integration branch. Fix all issues raised by the code review in a single fresh **implementer subagent**."
- **L42:** clean up the worktrees.

### to-spec/SKILL.md (75 lines)

- **L7:** "Do NOT interview the user".
- **L15, on seams:** "The fewer seams across the codebase, the better - the ideal number is one."
- It says nothing on size.

### wayfinder/SKILL.md (128 lines): what the skill is

- **L3:** "Plan a huge chunk of work (more than one agent session can hold) as a shared map of decision tickets on your issue tracker, and resolve them one at a time until the way to the destination is clear."
- **L7:** its tickets are "questions whose resolution is a decision, not slices of a build to execute".
- **L11–13:** "Plan, don't do".
- **L21:** a map issue labelled `wayfinder:map`, with the tickets as child issues.
- **L57:** a ticket's body is "the question, sized to one 100K token agent session".
- **L65:** four ticket types: research, prototype, grilling and task.
- **L75–80:** each type is either HITL (human in the loop) or AFK (away from keyboard).
- **L82–93, fog of war:** "Don't pre-slice the fog into ticket-sized pieces".
- **L105:** "**never resolve more than one ticket per session**, with the exception of research tickets."
- **L112:** if there is no fog, no map is needed; the skill stops and asks.
- **L116:** "charting is one session's work".

### triage

- `triage/SKILL.md`, `AGENT-BRIEF.md` and `OUT-OF-SCOPE.md` contain no sizing rule.
- `AGENT-BRIEF.md` says to describe behaviour rather than procedure, with explicit scope, and that "The agent will explore the codebase fresh".

## 2. Upstream current text and history

### Current docs (mirrored at aihero.dev/skills-*)

**U:`docs/engineering/to-tickets.md`**
- **L5:** the skill "sizes each ticket to fit in a single fresh context window, because a session that has never seen your spec will pick the ticket up."
- **L15:** "The whole change fits in one context window → implement, skip the tickets".
- **L29:** "One team ran a 26-ticket stack sliced by layer… roughly twenty agent runs per closed ticket, about three quarters of them rework…" The post-mortem traced the failures to horizontal slicing. No public source exists; commit `c33ce1c` says it was taken from Matt's wiki.
- **L58–59:** "It produced twelve tickets for a three-line change. **Over-decomposition is the most reported problem with this skill**, and many users see it. The model defaults to atomic units and loses the grouping that would make them meaningful. The quiz step is where you fix this. **Ask it to merge tickets, and it will.** There is also a lower limit. If the whole change fits in one context window, you don't need this skill at all."

**U:`docs/engineering/implement.md`**
- **L41:** "One run covers one ticket… sized to fit a single fresh context window… clear context, implement one ticket, commit, clear again."
- **L69–71:** "One ticket burned 150k tokens. Am I using it wrong? Probably not. The ticket is more likely too big… a non-trivial ticket exceeding 100k tokens is normal… Right-size the tickets… If a single ticket keeps going over, split it rather than raising the effort level."
- **L83:** the diff should be "one ticket's worth of change… not several tickets swept together."

**U:`docs/engineering/implement-spec.md`**
- **L22:** "on a harness that runs subagents one at a time, it is only a slower `implement`".
- **L48:** a five-ticket feature where "the review and fix loop took roughly four hours". This is a user report.
- **L56:** when parallel tickets collide on shared files, add a blocking edge.
- **L64:** "For work that is truly AFK, a deterministic loop (Sandcastle, a shell script, a CI job) is faster, cheaper, and more reliable".

**U:`docs/engineering/wayfinder.md`**
- **L11:** wayfinder is the "heaviest flow"; the effort "must be larger than one agent session".
- **L60:** "grilling is cheaper and better, and wayfinder is slower and denser for that case".
- **L71–72:** "I charted 27 tickets, and by the time I got to the thirteenth, the rest no longer made sense". The advice is to scope the map to a bounded destination.

**Other upstream files**
- **U:`skills/engineering/ask-matt/SKILL.md` L40:** the "smart zone… (~150k tokens on state-of-the-art models)".
- **U:`docs/engineering/research.md` L35:** "One reporter measured a single research task costing roughly 450k tokens across three overlapping runs" (issue #530).
- **U:`docs/engineering/resolving-merge-conflicts.md` L35:** "Zoning files off between parallel tasks costs more than it saves".

### History of the sizing guidance (git log)

| Date | Commit | Change |
|---|---|---|
| 2026-02-20 | `8e51ff7` | `prd-to-issues` said "Prefer many thin slices over few thick ones" and "The first slice should be the simplest possible end-to-end path". Its quiz already asked whether to merge or split. |
| 2026-06-03 | `788b5c3` | **Removed "Prefer many thin slices over few thick ones"** and the HITL/AFK slice typing. Added prefactoring first. |
| 2026-07-01 | `93f7319` | `to-plan`: phases "sized to fit a single fresh context window". |
| 2026-07-02 | `386d4ff` | Merged into `/to-spec` and `/to-tickets`. Added "Each slice is sized to fit in a single fresh context window". |
| 2026-07-07 | `a0329ba` | Expand–contract, with batches sized by blast radius. |
| 2026-10-29 | `7f566a6` (#1341, #1342) | Fresh-context subagents ("Some Codex models fork the parent conversation… defeats the point of a subagent"); "a fresh implementer subagent per ticket". |

## 3. Issues and discussions (`github.com/mattpocock/skills`)

Method:
- All 1,291 issues and PRs and all 170 discussions were dumped and searched by keyword.
- **No issue or discussion asks to merge or batch implementation tickets for speed.** The near-misses are the agent suggestion in #826 and Matt's own #1469, which is about review fixes.

### Issues

| # | Date | Gist | Matt / maintainer reply |
|---|---|---|---|
| [#826](https://github.com/mattpocock/skills/issues/826) | 2026-08-09 | `/to-tickets` "consumed 2 whole sessions… 1.5M+ tokens". It ran 14 enumerator agents at 90k–156k tokens each. The agent itself suggested "batch 2–3 tickets per enumerator". A commenter: "a smaller controller context is not evidence that the total workflow is cheaper". | Matt, 2026-10-06 (AI-assisted triage): the fan-out came from the user's repository instructions, not the skill. Closed. |
| [#894](https://github.com/mattpocock/skills/issues/894) | 2026-08-18 | "/implement \| /tdd cost a lot of tokens". One commenter: the blocking review subagent lets the prompt cache expire. | Matt, 2026-10-07: moved to Discussions. Closed. |
| [#323](https://github.com/mattpocock/skills/issues/323) | 2026-06-10 | Asks for a configurable detail level to cut cost. | Matt, 2026-10-06: "keep the skills opinionated rather than configurable… ask for that when you run /to-tickets". Closed. |
| [#380](https://github.com/mattpocock/skills/issues/380) | 2026-06-26 | Asks for `tdd` to use subagents, because many issues in one go fill the context. | **Matt, 2026-06-27: "Sounds like your issues need to be smaller. I disagree that /tdd needs subagents".** |
| [#888](https://github.com/mattpocock/skills/issues/888) | 2026-08-16, OPEN | A wayfinder ticket grew past 300k tokens through appended updates. "The sizing guarantee… is enforced exactly once — when a ticket is written." | Matt, 2026-10-07: a design call. |
| [#973](https://github.com/mattpocock/skills/issues/973) | 2026-08-26 | Wayfinder research used about 70% of a 5-hour Codex allowance in about 8 minutes, with 3 subagents on high effort. | Matt: configure it in your harness. Closed. |
| [#1062](https://github.com/mattpocock/skills/issues/1062) | 2026-09-09, OPEN | Wayfinder's 100K limit and one-ticket-per-session rule are outdated: "one grill session now closes several decision tickets". | No reply. |
| [#1261](https://github.com/mattpocock/skills/issues/1261) | 2026-10-12, OPEN | `implement-spec` with 6–7 parallel agents: load average about 140, and a ~4-minute suite took ~19 minutes. The reporter's fix: cap at 3 implementers, merge one at a time, light gate per implementer, full suite at the merger. | No reply. |
| [#1291](https://github.com/mattpocock/skills/issues/1291) | 2026-10-16, OPEN | No size check between wayfinder and to-spec; one spec was 68k characters covering 15 areas. | Matt: a design call. |
| [#1329](https://github.com/mattpocock/skills/issues/1329) | OPEN | A 23-ticket run with up to 4 implementers: 26 subagents made 1,560 Bash calls, 174 of them refused. | — |
| [#991](https://github.com/mattpocock/skills/issues/991) | OPEN | From a nine-ticket run: merge the tip so the merge fast-forwards, and serialise tickets that share a surface. | Matt, 2026-11-18, added a case where three frontier tickets edited the same files. |
| [#1446](https://github.com/mattpocock/skills/issues/1446) | **2026-11-18, by Matt**, OPEN | "merger subagents are no-ops once implementers merge the tip". In a ten-ticket run, all 10 mergers reported "no conflicts, no fix commits", using about 95 tool calls between them. Proposal: the implementer fast-forwards (`--ff-only`), and a merger runs only if that fails. | (Matt's own) |
| [#1469](https://github.com/mattpocock/skills/issues/1469) | **2026-11-22, by Matt**, OPEN | About 25 review findings went to one fixer, which reached about 530 messages and roughly 500K tokens. Proposal: "Group findings into batches of at most about five related findings", one fresh implementer per batch, in parallel. | (Matt's own) |
| [#530](https://github.com/mattpocock/skills/issues/530) | closed | Research subagent recursion: about 450k tokens across three runs. | — |
| [#716](https://github.com/mattpocock/skills/issues/716) | closed | Matt: "I only change skills in response to a failure seen in a real session". | Matt |

Other related issues:
- #498: an `/implement` review-and-fix loop ran three cycles.
- #687, #787 and #838: requests for parallel `/implement`, answered by `implement-spec` in 1.3.0.
- #856: field notes on running a "wave" of tickets in one worktree.
- #325: condensed skill variants to save tokens. Closed.

### Discussions

| # | Date | Gist | Matt reply |
|---|---|---|---|
| [#1136](https://github.com/mattpocock/skills/discussions/1136) | 2026-09-28 | afk.sh runs `/implement` on one ticket per fresh headless session. "Last run: 10 tickets, all green on the first attempt, $20.40, 62 minutes." Three tickets were set aside because they all touched the same test file. Across 173 sessions, `tdd` was called 0 times. | None |
| [#1091](https://github.com/mattpocock/skills/discussions/1091) | 2026-09-17 | `/implement` overnight: the review runs before the commit, so it reviews an empty diff, and bare skill names resolve to built-ins. Confirmed with the counts from #1136. | None |
| [#1296](https://github.com/mattpocock/skills/discussions/1296) | 2026-10-18 | `implement` runs the whole repository's suite at the end of every ticket; "Sometimes I even use up my entire usage limit on a single ticket." | None (community answers) |
| [#1289](https://github.com/mattpocock/skills/discussions/1289) | 2026-10-16 | A custom orchestrator that runs a code review after each ticket "performs better than /implement-spec", which reviews once at the end. | None |
| [#382](https://github.com/mattpocock/skills/discussions/382) | 2026-06-26 | Nested skills add input-token round trips. | None |
| [#701](https://github.com/mattpocock/skills/discussions/701) | 2026-07-30 | Enterprise use: a small change "shouldn't cost 200K tokens of grill→blueprint→tdd→integrate", so the user added a `/quick` bypass. | None |
| [#484](https://github.com/mattpocock/skills/discussions/484) | 2026-07-09 | Wayfinder needs "a lot more babysitting, and a lot more tokens" than grilling. A later comment says ticket scope is not defined precisely enough. | None |
| [#1459](https://github.com/mattpocock/skills/discussions/1459) | 2026-11-20 | On an empty repository, minimal per-slice code accumulates into inconsistent module internals. | None |

Matt replied in none of the relevant discussions.

## 4. Matt's own statements

**Talk "Full Walkthrough: Workflow for AI Coding", AI Engineer Europe 2026**
- Video: https://www.youtube.com/watch?v=-QFHIoCo-Ko
- Transcript: https://sozai.app/transcript/full-walkthrough-workflow-ai-coding-matt-pocock/index.md
- Quotes:
  - "around 100K is kind of my new marker for this" (~04:03)
  - "we kind of want to size our tasks in a way that sticks within the smart zone" (~04:30)
  - "We don't want the AI to bite off more than it can chew" (~04:43)
  - "Keep your tasks small so that you as a developer, a human developer, don't freak out" (~04:52)
  - "AI loves to code horizontally… layer by layer" (~42:59)
  - "thin slices of functionality that cross all of the layers" (~43:54)
  - "it can get feedback on its entire flow" (~44:05)
  - "you can start to parallelize… agents working at the same time on these tasks" (~50:02)
  - "a sequential plan can really only be picked up by one agent" (~51:13)
  - "tokens are pretty cheap and AI is actually really good at reviewing stuff" (~65:33)

**aihero, "11 Tips For AI Coding With Ralph Wiggum"**
- URL: https://www.aihero.dev/tips-for-ai-coding-with-ralph-wiggum (updated 2026-01-08; written in the first person, author not named)
- Quotes:
  - "Breaking work into smaller chunks means tighter feedback loops"
  - "For AFK Ralph, keep PRD items small. You want the agent on top form when you're not watching."
  - "**Smaller tasks mean higher quality, but slower progress**"
  - "context rot - the longer you go, the stupider the output"
  - "Build features end-to-end rather than layer by layer."
  - "These tokens are spent per-loop."

**Latent Space, "The /wayfinder Skill", 2026-08-20**
- URL: https://latent.space/p/wayfinder-skill
- Quote: "For stuff where you don't know the path ahead, for stuff where you can feel the fog of war in front of you, use wayfinder."
- It says nothing on size or cost.

**Pragmatic Engineer interview, 2026-09-17**
- URL: https://newsletter.pragmaticengineer.com/p/ai-skills-with-matt-pocock
- The fetched text has no direct quote from Matt on ticket size, speed or cost.

**GitHub replies:** see #380 (smaller issues), #323 (opinionated, not configurable), #716 (changes only for an observed failure), and his own issues #1446 and #1469.

**Not reached:**
- aihero's smart-zone dictionary page returned 404. A search summary says it gives 125K–150K tokens and credits the term to Dex Horthy (secondary, unverified).
- The aihero changelog page with a reported "63% token reduction" returned 404 (unverified).
- No X/Twitter posts by Matt on ticket size or cost were retrieved.

## 5. User reports outside GitHub

- Reddit: searches found no thread on this workflow's speed or token cost.
- Hacker News: no thread was confirmed directly; the libhunt aggregation (https://www.libhunt.com/r/mattpocock/skills) shows only positive general comments.
- Medium, "The AI Coding Repo That Went Viral Because It Adds Friction": blocked with HTTP 403, not read.
- Aside from those, the substantive user reports are the GitHub ones in §3.

## 6. Measured vs opinion

### Measured: user-reported numbers, single runs, no controls

| Source | Measurement |
|---|---|
| #826 | 1.5M+ tokens for one `/to-tickets` run; 14 subagents at 90k–156k each |
| #1469 (Matt) | one review-fix implementer: about 530 messages, about 500K tokens, about 25 findings |
| #1446 (Matt) | 10 of 10 mergers did nothing, using about 95 tool calls |
| #1261 | load average about 140 with 6–7 implementers; suite went from 4 to 19 minutes |
| #888 | a wayfinder ticket over 300k tokens |
| #973 | about 70% of a 5-hour quota in about 8 minutes |
| #530 | about 450k tokens for one research task |
| #1329 | 174 of 1,560 Bash calls refused (23 tickets, up to 4 implementers) |
| Discussion #1136 | 10 tickets, one session each: $20.40, 62 minutes, all green; `tdd` called 0 times in 173 sessions |
| `implement-spec.md` L48 | a five-ticket review-and-fix loop took about four hours |
| `implement.md` L69–71 | a ticket over 100k tokens is "normal" (a stated norm, not a measurement) |
| `to-tickets.md` L29 | 26 tickets, about 20 runs per closed ticket, about 75% rework. Unsourced anecdote. |

**Not found:** no controlled before-and-after comparison of ticket size against wall-clock time or tokens. Nothing measures merged tickets against split ones.

### Opinion and design rationale

- Small tickets keep each session in the "smart zone" (Matt says about 100k; ask-matt says about 150k).
- A fresh session that has never seen the spec picks up the ticket.
- Vertical slices give feedback on the whole flow and allow work in parallel.
- Smaller tasks bring higher quality "but slower progress".
- Over-decomposition is the most reported problem, fixed at the quiz by asking the agent to merge tickets.
- The upstream line "Prefer many thin slices" was removed on 2026-06-03.
- Batching is prescribed only for expand–contract migrations and, in Matt's open proposal #1469, for review fixes in groups of about five.

## 7. Sources

Local:
- `~/.agents/.skill-lock.json`
- `~/.agents/skills/to-tickets/SKILL.md`
- `~/.agents/skills/implement/SKILL.md`
- `~/.agents/skills/implement-spec/SKILL.md`
- `~/.agents/skills/to-spec/SKILL.md`
- `~/.agents/skills/wayfinder/SKILL.md`
- `~/.agents/skills/triage/{SKILL.md,AGENT-BRIEF.md,OUT-OF-SCOPE.md}`

Upstream at `abeeaf9`:
- `docs/engineering/{to-tickets,implement,implement-spec,wayfinder,research,resolving-merge-conflicts}.md`
- `skills/engineering/ask-matt/SKILL.md`
- commits `8e51ff7`, `788b5c3`, `93f7319`, `386d4ff`, `a0329ba`, `7f566a6`, `c33ce1c`

GitHub issues:
- https://github.com/mattpocock/skills/issues/{826,894,323,380,888,973,1062,1261,1291,1329,991,1446,1469,530,716,498,687,787,838,856,325}

GitHub discussions:
- https://github.com/mattpocock/skills/discussions/{1136,1091,1296,1289,382,701,484,1459}

Web:
- https://www.youtube.com/watch?v=-QFHIoCo-Ko
- https://sozai.app/transcript/full-walkthrough-workflow-ai-coding-matt-pocock/index.md
- https://www.aihero.dev/tips-for-ai-coding-with-ralph-wiggum
- https://latent.space/p/wayfinder-skill
- https://newsletter.pragmaticengineer.com/p/ai-skills-with-matt-pocock
- https://www.libhunt.com/r/mattpocock/skills
