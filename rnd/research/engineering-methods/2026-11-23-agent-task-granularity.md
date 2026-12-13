# Task granularity for LLM coding agents: evidence and practice

Research for the question "would merging small tickets into larger ones speed implementation?" Gathered 2026-11-23 with WebSearch and WebFetch (Exa was not available in this session). Every claim carries its URL; MEASURED items give the number, population and method; OPINION items are vendor or practitioner guidance. Figures relayed from secondary sources are marked as such.

## Measured

### 1. Success rate falls with task length (METR time horizons)

- MEASURED. Agents succeed almost always on tasks that take humans under 4 minutes, and under 10% of the time on tasks over about 4 hours (original 2025 suite: HCAST, RE-Bench and short software tasks, human baseliners; logistic fit of success against human task length). https://metr.org/blog/2025-03-19-measuring-ai-ability-to-complete-long-tasks/
- MEASURED. The 80% horizon is about 5x shorter than the 50% horizon (Claude 3.7 Sonnet: 50% horizon 59 minutes, 80% horizon about 15 minutes). A 1-point increase in task "messiness" lowers mean success by about 8.1% on HCAST. https://arxiv.org/html/2503.14499v1 (paper now at v4, 2026-07-10: https://arxiv.org/abs/2503.14499)
- MEASURED. Time Horizon 1.1 (2026-01-29; suite grew from 170 to 228 tasks): overall doubling time 196 days (7 months) since 2019; 131 days since 2023; 89 days since 2024. https://metr.org/blog/2026-01-29-time-horizon-1-1/
- MEASURED, secondary. Early-2026 frontier figures reported by third parties (not readable on METR's own page, which says it "is no longer actively updated" as of 2026-09-08 and that measurements above 16 h are unreliable): Claude Opus 4.6 about 12 h at 50% (after a correction) and about 1 h at 80%; GPT-5.4 about 5.7 h at 50% and about 54 min at 80%; an early Claude Mythos Preview at least 16 h at 50%. The 80% horizon is 4 to 10 times shorter than the 50% horizon across these models. https://www.lesswrong.com/posts/WacuyurbABwNv8ziq/estimating-metr-time-horizons-for-claude-opus-4-6-and-gpt-5 ; https://metr.org/time-horizons/
- MEASURED. Per-task outcomes are lumpy: for GPT-5 on tasks taking humans 90 min to 3 h, about one third succeed every time, one third fail every time, the rest are mixed. https://metr.org/time-horizons/

Reading: success is a logistic function of task length. Merging tickets moves the task to the right on that curve; how much it costs depends on where the merged task lands relative to the 80% horizon (the relevant bound for unattended work), not the 50% one.

### 2. Test-passing is not mergeable, and the gap is in exactly what bigger tasks add

- MEASURED. METR, 18 real issues (stdlib-js, hypothesis), Claude 3.7 Sonnet: 38% pass maintainer tests, 0 of 15 reviewed PRs mergeable as-is; average 42 min of human fix-up (26 min for test-passing runs). Failures among test-passing runs: test coverage 100%, docs 75%, lint/format/types 75%, other quality 50%, core functionality 25%. https://metr.org/blog/2025-08-12-research-update-towards-reconciling-slowdown-with-time-horizons
- MEASURED. METR, 296 SWE-bench Verified PRs reviewed by 4 maintainers (scikit-learn, Sphinx, pytest), 5 models: roughly half of grader-passing PRs would not be merged; grader scores average 24.2 pp above maintainer merge decisions (normalized). Claude Sonnet 4.5's 50% horizon is about 50 min by grader and about 8 min by maintainer review. https://metr.org/notes/2026-03-10-many-swe-bench-passing-prs-would-not-be-merged-into-main/

### 3. Success falls with patch size and files touched

- MEASURED. SWE-Bench Pro (reference patches average 107.4 lines over 4.1 files; 1-10 line edits excluded): "Models maintain relatively stable performance for single-file problems but exhibit sharp declines as file count increases"; frontier models stay above 10% only for 10+ file problems (buckets of 20-30 items, high variance). Exact per-bucket numbers are only in a figure. https://arxiv.org/html/2509.16941v2 ; leaderboard (top public score 61.5%, 2026): https://labs.scale.com/leaderboard/swe_bench_pro_public
- MEASURED. Agentic PRs on GitHub (33,596 PRs from Codex, Copilot, Devin, Cursor, Claude Code; 71.48% merged): not-merged PRs are larger (Cliff's delta: LOC -0.17, files -0.10, failed CI checks -0.24); all logistic-regression size coefficients negative; the authors recommend small, focused PRs limited to one coherent change. https://arxiv.org/html/2601.15195
- MEASURED. SWE-bench Verified is saturated for small tasks in 2026: top models resolve 94-98% of "<15 min" and "15 min-1 h" tasks and 90-100% of "1-4 h" tasks (only 42 tasks in that bucket). So it no longer discriminates by size. https://www.vals.ai/benchmarks/swebench (updated 2026-09-01)
- Not found: SWE-Lancer pass rates by price band appear only in a figure; the text says harder tasks pay more and higher reasoning effort helps most on harder, more expensive tasks (Claude 3.5 Sonnet 26.2% on IC SWE Diamond). https://arxiv.org/html/2502.12115

### 4. Long contexts degrade quality

- MEASURED. NoLiMa (ICML 2025): at 32K tokens, 11 of 13 models fall below 50% of their short-context score when the needle needs inference rather than literal matching; GPT-4o 99.3% to 69.7%; drops already visible at 2K-8K. https://arxiv.org/abs/2502.05167
- MEASURED. RULER: of models claiming 32K+ windows, only about half keep satisfactory performance at 32K; near-perfect needle retrieval hides large drops on harder tasks. https://arxiv.org/abs/2404.06654
- MEASURED. Chroma "Context Rot" (2025-07-14, 18 models incl. Claude 4, GPT-4.1, Gemini 2.5): performance "grows increasingly unreliable as input length grows" even on simple tasks; distractors compound it; LongMemEval focused prompts (~300 tokens) beat full prompts (~113k tokens) across all families (exact accuracies not in the page text). https://www.trychroma.com/research/context-rot
- MEASURED. "Lost in the Middle" (TACL 2024): U-shaped accuracy by position of relevant information; mid-context information can score below the no-document baseline for GPT-3.5-Turbo. https://arxiv.org/abs/2307.03172

### 5. Several tasks in one session: no gain on average, less consistency

- MEASURED. "No Reset, Emergent Behaviors" (NeurIPS 2026): GAIA2 and SWE-Bench Pro run as task sequences in one persistent session. Frontier models (Opus 4.6, GPT-5.4) stay close to isolated baselines; DeepSeek v4 Pro drops 5.9 pp; consistency (pass^k) declines even where averages hold; agents produce up to 60% fewer output tokens and skip exploration, and weaker models carry harmful state into later tasks. https://neurips.cc/virtual/2026/170521
- MEASURED. SWE Context Bench (arXiv 2602.08316v3, 99 related tasks, Claude Sonnet 4.5): giving the agent the best prior full trajectory (~25.6k tokens) moved resolve rate 26.26% to 27.27% (one task); a correctly selected ~217-token summary moved it to 34.34%; agent-retrieved summaries fell to 22.22%. Across 5 agents, oracle summaries added +1.1 to +5.3 pp and cut tokens. "Context learning is beneficial only when the reused context is both compact and correctly selected." https://arxiv.org/html/2602.08316v3

Reading: the knowledge one ticket builds can help the next, but the benefit comes from a short, accurate handoff, not from keeping the raw history in the same context.

### 6. Cost: tokens grow with turns and are dominated by re-read context

- MEASURED. Token consumption on SWE-bench Verified (8 frontier models, OpenHands; arXiv 2604.22750v3, 2026-10-02): agentic tasks use about 1000x the tokens of code chat; input tokens drive cost; cache reads dominate cost in every phase even though output is priced about 80x higher per token; same-task runs differ up to 30x; tasks costing more input tokens have lower accuracy, and accuracy peaks at intermediate cost. Rounds by phase (Sonnet 4.5): setup 9.98%, explore 30.37%, fix 33.53%, validate 16.59%, closeout 9.53%. https://arxiv.org/abs/2604.22750
- STATED premise (not measured) plus MEASURED turn limits. "More with Less" (100 SWE-bench Verified tasks; Claude 4 Sonnet, Gemini 2.5 Pro, GPT-4.1): prompt size grows "often quadratically (O(n^2))" with turns because history is resent; median 41-58 turns per instance for five leading agents; a 75th-percentile turn cap cut cost 24-68% for -8.1% to +3.2% relative solve rate (Claude 4 Sonnet 75% to 71% at -23.6% cost). https://arxiv.org/html/2510.16786v2
- MEASURED (vendor). Anthropic multi-agent research: agents use about 4x the tokens of chat, multi-agent systems about 15x; token usage alone explains 80% of BrowseComp variance. https://www.anthropic.com/engineering/multi-agent-research-system
- PRICING FACT. Cache reads cost 0.1x base input on most models and 0.05x on Opus 5.5 and Sonnet 5.5; 5-min cache writes 1.25x, 1-h writes 2x; 1M-token window at standard rates for 4.6+ models. https://platform.claude.com/docs/en/about-claude/pricing
- VENDOR FACT. Claude Code "sends your full conversation with every request"; a session holding three unrelated tasks "re-reads all three on every turn of the fourth"; `/compact` is itself a large request; `/clear` costs nothing. https://code.claude.com/docs/en/costs ; https://code.claude.com/docs/en/best-practices

Illustrative arithmetic (MODEL, not measured; computed with a script): with a 30k-token fixed prefix, +2k tokens per turn, 10 orientation turns and 40 work turns per ticket, merging N tickets into one uncleared session (3 re-orientation turns per extra ticket) re-reads 1.42x (N=2), 1.87x (N=3) and 2.77x (N=5) the input tokens of separate sessions, while saving only 7-11% of turns; peak context grows from 130k to 216k/302k/474k. Clearing between tickets removes the penalty but also most of what merging was meant to keep.

### 7. Per-task fixed overhead

- MEASURED. Setup plus closeout are about 20% of agent rounds and exploration another 30% on SWE-bench Verified (above, 2604.22750). This is an upper bound for repeated orientation: SWE-bench starts each task cold in an unfamiliar repository, and exploration partly serves the fix itself.
- MEASURED (benchmark design). METR's SWE-bench time estimates exclude codebase familiarization time. https://metr.org/blog/2025-03-19-measuring-ai-ability-to-complete-long-tasks/
- VENDOR. Anthropic's long-running harness begins each session with `pwd`, reading the progress file and git log, and a basic end-to-end test; it reports the init script "saves Claude some tokens in every session" (no numbers). https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents
- Not found: any published measurement of per-ticket overhead for sequential tickets in a warm repository, or of how much prompt caching lowers it across sessions (a new session re-writes its cache).

## Vendor guidance (OPINION)

- Anthropic, long-running agent harness (2025-11-26): the agent "tended to try to do too much at once—essentially to attempt to one-shot the app"; fix: "work on only one feature at a time", commit and update a progress file after each; failure modes when too much is in flight: declaring victory early, running out of context mid-feature and leaving it "half-implemented and undocumented". https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents
- Anthropic, context engineering (2025-09-29): context rot and an "attention budget" (n^2 pairwise relationships); find "the smallest possible set of high-signal tokens"; compaction, structured note-taking and sub-agents returning 1,000-2,000-token summaries for long-horizon work. https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- Anthropic, building effective agents (2024-12-19): prompt chaining trades latency "for higher accuracy, by making each LLM call an easier task"; agents bring "higher costs, and the potential for compounding errors". https://www.anthropic.com/engineering/building-effective-agents
- Claude Code best practices (current): with a 1M window and auto-compaction "running out is rare", but "/clear between tasks is still worth doing, because a focused context gets you better answers and costs less"; after two failed corrections, `/clear` and re-prompt; write the spec in one session, "start a fresh session to build from it". https://code.claude.com/docs/en/best-practices
- OpenAI, How OpenAI uses Codex (2026-01-14): "Codex works best with well-scoped tasks that would take you or a teammate about an hour to complete or a few hundred lines of code"; "As models improve, expect the size of the tasks it can take on to increase"; large changes start with a plan. https://openai.com/business/guides-and-resources/how-openai-uses-codex/
- GitHub Copilot cloud agent: "better results when assigned clear, well-scoped tasks"; keep for humans "Broad-scoped, context-rich refactoring" and "Large changes to a codebase requiring design consistency"; batch review comments with "Start a review" so the agent handles the whole review at once. https://docs.github.com/en/copilot/tutorials/cloud-agent/get-the-best-results
- Devin: "if a task would take you three hours or less, Devin can most likely do it. For longer tasks, break them into smaller sessions"; keep sessions XS/S/M; repeated usage limits signal a task that is too complex; incremental migrations, not all-at-once. https://docs.devin.ai/essential-guidelines/when-to-use-devin ; https://docs.devin.ai/use-cases/best-practices
- Cognition, "Don't build multi-agents" (2025-06-12): share full context and traces; "Actions carry implicit decisions"; a single-threaded linear agent keeps context continuous but very large tasks overflow it. Argues against splitting one task across parallel agents, not against splitting work into sequential tasks. https://cognition.com/blog/dont-build-multi-agents
- Amp (Sourcegraph): "Breaking into short threads == breaking into small tasks"; "Long threads are not just worse, they also cost more"; example feature = 13 threads averaging about 80k tokens. Both pages are now marked archived, saying auto-compaction makes longer threads work well. https://ampcode.com/notes/200k-tokens-is-plenty ; https://ampcode.com/guides/context-management
- Cursor (2026-01-09): start a new conversation when "You've finished one logical unit of work" or moving to a different task; continue when iterating on the same feature; "Long conversations can cause the agent to lose focus". https://cursor.com/blog/agent-best-practices
- Aider: "Break your goal down into bite sized steps... Do them one at a time"; "Too much irrelevant code will distract and confuse the LLM". https://aider.chat/docs/usage/tips.html
- Factory Missions: more granular milestones "can prevent drift and reduce expensive rework later"; one validation per milestone; no sizing numbers. https://docs.factory.com/features/missions/planning

Consensus: one coherent, verifiable unit per session or thread, roughly an hour (OpenAI) to three hours (Devin) of human work; fresh context between units with a written handoff. The 2026 trend is to relax context-length worries (1M windows, auto-compaction), not to recommend bigger tasks.

## Human-team batch economics

- Reinertsen, The Principles of Product Development Flow (2009): B11 "Economic batch size is a U-curve optimization"; B12 "Reducing transaction cost per batch lowers overall costs"; B8 "Large batches cause exponential cost and schedule growth"; B9 "Large batches lead to even larger batches"; B10 "The entire batch is limited by its worst element"; B19 "Good infrastructure enables small batches"; B22 adjust batch size dynamically. (Principle list from an unofficial wiki: https://schuchert.github.io/wikispaces/pages/PrinciplesOfProductDevelopmentFlow.ReducingBatchSize .) Optimum = where per-batch transaction cost and holding cost (delayed feedback, inventory decay, delayed value) balance: https://www.informit.com/articles/article.aspx?p=2928185&seqNum=6 . The "long flat bottom" of U-curves (rough estimates are enough) is secondhand: https://productdevelopment101.substack.com/p/productivity-in-product-development-4bb
- DORA (survey-based, predictive models): working in small batches predicts software delivery and organizational performance; it "amplifies the positive impact of AI adoption on product performance" and counters AI-driven instability; a batch taking longer than a week to finish and check is too big; pitfall: "Working in small batches but then regrouping the batches before sending them downstream". https://dora.dev/capabilities/working-in-small-batches/
- DORA 2024 (MEASURED, survey; association, not causation): rising AI adoption accompanied by an estimated 1.5% lower delivery throughput and 7.2% lower stability (secondary write-ups say per 25% rise in adoption); DORA points to "the basics ... like small batch sizes and robust testing". https://cloud.google.com/blog/products/devops-sre/announcing-the-2024-dora-report
- Google code review (MEASURED, 9M reviewed changes, ICSE-SEIP 2018): median change 24 lines; over 35% touch one file, about 90% fewer than 10; median first feedback under 1 h for small changes, about 5 h for very large ones; whole review under 4 h; prior studies find useful comments decrease and latency increases with change size; Google strongly encourages small, incremental changes. https://research.google/pubs/modern-code-review-a-case-study-at-google/ (PDF: https://sback.it/publications/icse2018seip.pdf)
- SmartBear/Cisco (MEASURED, vendor-run, 2,500 reviews of 3.2M LOC, 50 developers): review under 200-400 LOC at a time, under 300-500 LOC/hour, under 60-90 minutes; defect detection falls beyond these. No independent replication found. https://smartbear.com/learn/code-review/what-is-code-review/ ; https://agileconnection.com/article/largest-case-study-code-reviews-ever

## Implications for "merge small tickets into bigger ones"

Frame it as Reinertsen's U-curve. Per-ticket transaction cost = what is paid once per ticket regardless of size: agent orientation (reading spec, code, progress notes; up to about 20-50% of rounds on cold benchmark tasks), tracker and PR bookkeeping, gate runs, review setup, merge. Cost of size = what grows faster than linearly with ticket size: lower success and mergeability (logistic success curve, SWE-Bench Pro, agentic-PR merge odds), longer and noisier contexts (context rot; quadratic re-read cost without clearing), weaker review per line (Google, SmartBear), and a bigger blast radius per failure (B10: the batch is limited by its worst element).

Merging helps when:

1. The per-ticket overhead is mostly process, not agent work: separate PRs, separate gate runs, separate tracker steps, idle waits between tickets. Merging tickets that touch the same files and would be reviewed and gated together anyway removes that cost. Lowering the overhead itself (B12, B19: batching gates, reusing check results, a short handoff note) achieves the same without growing tasks, and is the option the evidence favours.
2. Tickets are too thin to be independently verifiable: a slice with no test of its own, or two tickets that edit the same function so the second must re-learn and re-touch what the first did.
3. The merged task stays well inside the model's 80% horizon (about 1 h of human work for early-2026 frontier models per secondary reports; 50% horizons are hours), within vendors' "about an hour / a few hundred lines" (OpenAI) to "three hours" (Devin), and within a reviewable diff (a few hundred lines).

Merging hurts when:

1. The merged task crosses the 80% horizon: success drops along the logistic curve and failures get costlier, since one failure now loses several tickets of work (B10).
2. The diff grows past a few hundred lines or many files: lower mergeability (agentic-PR study), sharp declines with file count (SWE-Bench Pro), weaker and slower review (Google, SmartBear), and METR's gap between test-passing and mergeable code (tests, docs, quality) grows with the amount of code.
3. The session carries several tickets' raw history: no average gain for frontier models and lower consistency (No Reset); raw prior trajectories add about nothing while compact summaries add up to 8 pp (SWE Context Bench); input-token cost grows superlinearly (illustrative 1.4x to 2.8x for 2 to 5 tickets without clearing).
4. It delays feedback: DORA names regrouping small batches before testing or release as a pitfall.

Net reading: the evidence does not support merging tickets as a general speed-up. It supports (a) keeping each agent task one coherent, verifiable unit of at most about an hour of human work and a few hundred lines, (b) cutting per-ticket transaction cost directly (batched gates, reused checks, short written handoffs between tickets, `/clear` or a fresh session per ticket), and (c) merging only tickets so thin or so coupled that they are not independently verifiable, while keeping the merged unit under those limits. To decide, measure the project's own split: time and tokens per ticket spent on orientation and process versus implementation, and success or rework rate by ticket size.

## Sources

- METR, Measuring AI Ability to Complete Long Tasks (blog): https://metr.org/blog/2025-03-19-measuring-ai-ability-to-complete-long-tasks/
- METR paper (arXiv 2503.14499, v4 2026-07-10): https://arxiv.org/abs/2503.14499 ; HTML v1: https://arxiv.org/html/2503.14499v1
- METR, Time Horizon 1.1 (2026-01-29): https://metr.org/blog/2026-01-29-time-horizon-1-1/
- METR, time horizons page: https://metr.org/time-horizons/
- Secondary horizon estimates (LessWrong): https://www.lesswrong.com/posts/WacuyurbABwNv8ziq/estimating-metr-time-horizons-for-claude-opus-4-6-and-gpt-5
- METR, Algorithmic vs Holistic Evaluation (2025-08-12): https://metr.org/blog/2025-08-12-research-update-towards-reconciling-slowdown-with-time-horizons
- METR, Many SWE-bench-passing PRs would not be merged (2026-03-10): https://metr.org/notes/2026-03-10-many-swe-bench-passing-prs-would-not-be-merged-into-main/
- SWE-Bench Pro paper: https://arxiv.org/html/2509.16941v2 ; leaderboard: https://labs.scale.com/leaderboard/swe_bench_pro_public
- Where Do AI Coding Agents Fail? (agentic PRs): https://arxiv.org/html/2601.15195
- Vals.ai SWE-bench Verified by difficulty: https://www.vals.ai/benchmarks/swebench
- SWE-Lancer: https://arxiv.org/html/2502.12115
- NoLiMa: https://arxiv.org/abs/2502.05167
- RULER: https://arxiv.org/abs/2404.06654
- Chroma, Context Rot: https://www.trychroma.com/research/context-rot
- Lost in the Middle: https://arxiv.org/abs/2307.03172
- No Reset, Emergent Behaviors (NeurIPS 2026): https://neurips.cc/virtual/2026/170521
- SWE Context Bench: https://arxiv.org/html/2602.08316v3
- How Do AI Agents Spend Your Money?: https://arxiv.org/abs/2604.22750
- More with Less (turn control): https://arxiv.org/html/2510.16786v2
- Anthropic, multi-agent research system: https://www.anthropic.com/engineering/multi-agent-research-system
- Anthropic, effective context engineering: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
- Anthropic, effective harnesses for long-running agents: https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents
- Anthropic, building effective agents: https://www.anthropic.com/engineering/building-effective-agents
- Claude Code best practices: https://code.claude.com/docs/en/best-practices
- Claude Code costs: https://code.claude.com/docs/en/costs
- Claude API pricing: https://platform.claude.com/docs/en/about-claude/pricing
- OpenAI, How OpenAI uses Codex: https://openai.com/business/guides-and-resources/how-openai-uses-codex/
- GitHub Copilot cloud agent, get the best results: https://docs.github.com/en/copilot/tutorials/cloud-agent/get-the-best-results
- Devin, when to use Devin: https://docs.devin.ai/essential-guidelines/when-to-use-devin ; best practices: https://docs.devin.ai/use-cases/best-practices
- Cognition, Don't build multi-agents: https://cognition.com/blog/dont-build-multi-agents
- Amp, 200k tokens is plenty: https://ampcode.com/notes/200k-tokens-is-plenty ; context management: https://ampcode.com/guides/context-management
- Cursor, agent best practices: https://cursor.com/blog/agent-best-practices
- Aider tips: https://aider.chat/docs/usage/tips.html
- Factory Missions planning: https://docs.factory.com/features/missions/planning
- Reinertsen principles list (unofficial wiki): https://schuchert.github.io/wikispaces/pages/PrinciplesOfProductDevelopmentFlow.ReducingBatchSize
- U-curve excerpt (SAFe/InformIT): https://www.informit.com/articles/article.aspx?p=2928185&seqNum=6
- Flat-bottom note (secondary): https://productdevelopment101.substack.com/p/productivity-in-product-development-4bb
- DORA, working in small batches: https://dora.dev/capabilities/working-in-small-batches/
- DORA 2024 announcement: https://cloud.google.com/blog/products/devops-sre/announcing-the-2024-dora-report
- Google, Modern Code Review: https://research.google/pubs/modern-code-review-a-case-study-at-google/ ; PDF: https://sback.it/publications/icse2018seip.pdf
- SmartBear/Cisco review study: https://smartbear.com/learn/code-review/what-is-code-review/ ; https://agileconnection.com/article/largest-case-study-code-reviews-ever
