# Foxhound comparison and review record

12 December 2026. Research on Goodfetch `40b9b917b5`. The [decision report](FOXHOUND.md) reconciles the reviews with local experiments and earlier measurements. It is the controlling interpretation of the results. The [method](METHOD.md) describes the installations, controls and reproducible evidence.

| Comparison | Decision and runtime tests | Full source and operation inventory |
|---|---|---|
| Firecrawl Local and self-hosted API | [Firecrawl vs Foxhound](FIRECRAWL.md) | Two deployments, process trees, capabilities and contracts (`review/firecrawl-source.md`) |
| Webclaw 0.7.7 | [Webclaw vs Foxhound](WEBCLAW.md) | CLI, server, streams, failure modes, connectors and off-state checks (`review/webclaw-source.md`) |
| Spider 2.54.9 and historical 2.53.9 | [Spider vs Foxhound](SPIDER.md) | Version changes, execution paths, features and comparator limitations (`review/spider-source.md`) |

## Review execution

The dispatch (`protocol/dispatch.md`) specified F, W and S for the three source inventories, X for cross-product cost attribution and D for challenges. Its SHA-256 (`evidence/dispatch.sha256`) identifies the shared text. Some invocations appended a specific assignment or delivery instructions. The review inputs contained pinned sources. The host retained responsibility for installations and independent experimental observations. This table records execution settings to support replication.

| Requested pass | Execution evidence and scope |
|---|---|
| Astra 6.3, max | Three independent fresh assignments for F, W and S used `gpt-6.3-astra` with max effort. A separate read-only Codex CLI invocation explicitly assigned X and D confirmed that model and effort and exited successfully. Cross-system trace (`review/cross-check.md`). A separate challenge (`review/disproof.md`) examined the evidence and proposed the queue counterexample. |
| Claude Code Fable 5.2, extra high | The command requested `claude-fable-5-2` and `--effort xhigh`. The sanitized result metadata (`evidence/cli-review.json`) identifies that model, a successful completion and 55 turns. The independent review (`review/independent-cli.md`) reports three separate delegated passes. One attempted read of an intermediate task output was denied. The output does not independently attest every child's effort. |
| Antigravity Neon, extra high | Login succeeded and the installed CLI listed `gemini-4-neon-xhigh`. The interactive `agy` 1.5.30 session requested that model and `--effort xhigh`. It used all four pinned repositories, including the complete 11,052-path Goodfetch snapshot, plus historical Spider. No excerpts were supplied in that session. Three delegated reviews were displayed. The lead reported truncated messages and completed source checks directly. The reconciled review (`review/neon.md`) covers the three rivals and both cross-cutting assignments. Execution metadata (`evidence/neon-review.json`) separates this run from the supplementary 32-file packet and empty CLI replies. |

The earlier source studies and CLI returns are independent working documents. The Neon appendix reports the checked conclusions. Both original Neon returns are fingerprinted and kept separately in the host lab. Statements about their own scope, unperformed experiments and next steps refer to those passes. They predate some host controls. Use the decisions below when interpreting differences. None of the review logs, credentials or authorization links is required to reproduce the functional results.

## Reconciled findings

- **Completion and format.** [New controls](METHOD.md#h-does-a-successful-command-deliver-what-was-requested) showed why exit codes and named formats are insufficient. One quiet Spider crawl exited without a request, Webclaw returned Markdown in HTML mode, and Firecrawl Local accepted a click without observable effect. [Foxhound adapter controls](METHOD.md#g-what-survives-a-warm-request) observed four different attached engines and a missing article above the single-page response limit.
- **Default behavior.** The benchmark's default axis still controls HTTP and origin settings. It cannot represent a user's full adaptive configuration. Forced HTTP also requires checking for a separate consent probe. Agree on rendered effects and count real launches.
- **Discovery.** A named map operation is a useful interface gap. The fixture showed that Foxhound's existing link projection can already supply the seed candidates. Including a prohibited candidate in an inventory differs from fetching it. The two Firecrawl deployments produced different maps.
- **Delivery.** The verified 429 Run follows the three-axis reporting contract. It had zero yield. An explicit retry and resume recovered one Record. Webclaw recovered automatically under both tested delays. A 503 on robots and a 429 on a document test different policies.
- **Durability.** The old instruction-count result quoted in the independent CLI review used another commit. It cannot locate the current bottleneck. A [live byte-threshold control](METHOD.md#f-does-the-row-byte-threshold-make-a-record-visible) confirmed a more specific accounting problem. Neither it nor the archived CPU ratio justifies removing the existing clean-stop, SQL or delivery guarantees.
- **Distribution.** Production writers often run outside an entered runtime, weakening a simple full-mailbox loss claim. The [queue experiment](METHOD.md#e-partition-forwarding-under-a-zero-credit-grant) reproduced the sender state after the coordinator's zero-credit action. No peer failure, spinning task or lost user URL was observed on a cluster.
- **Comparison.** Pagination, aggregate observation and absent real callbacks are three separate issues. The cold process timer includes the Spider collector drain. The old 2.53.9 comparator's permit handling differs from the newer 2.54.9 CLI. No current four-product speed ranking follows.
- **Coverage.** A registered operation, a stored schedule, a provider-backed feature and a locally delivered result carry different evidence. The reviews distinguish source-only functionality, executable controls, untested hosted features and proposals. No paid crawl provider or commercial deployment was evaluated.

## How to verify

Use a copy of this directory and the [replay instructions](METHOD.md#2-lab-and-reproduction). The offline derivation checks retained observations, including the three row-visibility controls. For new evidence include all four follow-up sections E through H. Preserve the controls and their separate evidence as specified there. With the pinned sources available and `L` set to the lab, `node protocol/recreate-input.mjs` verifies the three Neon input variants offline. A changed behavior should be investigated before updating an assertion. The original source snapshots and executable installations stay in the local lab. The portable report contains their identities, evidence and replay scripts.
