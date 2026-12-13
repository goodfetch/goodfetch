# A13 · Guided actions, approvals and Effects

12 December 2026 · **Round 1 complete.** JB accepted A13-Q1 through A13-Q7. The decision record covers two product decisions and nine confirmed readings. No tracker or tracked document changes.

Assignment and nine full source links · Lane index · Published work · Owner decisions Q51–53 · Acceptance boundaries · Q61 C9 · Q63 and publication scope

## Evidence and scope

The read-only slot, origin/main and GitHub main agreed at [40b9b917b5](https://github.com/goodfetch/goodfetch/commit/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b). The root checkout and its local main were 90 commits behind at 298e8911b2. The review uses the pinned tree. I compared the live titles, states and bodies for the three parents, eight children, [#4783][i4783] and nine related amendments against the GitHub readback. All 21 matched. Additional linked tickets were read separately. The [rollout rule](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/agents/rollout-order.md#L43-L48) separates the nine owner readings recorded here from the previous publication decision.

| Owner question | Source passages | Consequence for the published work |
|---|---|---|
| A13-Q1 | Decision on a conflict between [ADR 0009](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0009-compiled-plans-verified-before-the-first-effect.md#L23), [#1003][i1003] and [#4804][i4804] | Scope of additional inference during replay. No note counted here. |
| A13-Q2 | Decision on a missing case in [ADR 0101](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L70-L80) | Incomplete measurements on a sent request. No note counted here. |
| A13-Q3 | [0014-6](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L4-L6) | G04 [#4762][i4762] and G05 [#4763][i4763]. Separate ordinary reads from model input. |
| A13-Q4 | [0014-10](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L10), [0014-12](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L12), [0014-14](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L14) | G04 and G05. Host policy, authority, Chromium interception and its limits. |
| A13-Q5 | [0091-41](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0091-collies-ai-verbs-live-on-the-page-replay-from-a-plan-file-the-run-names-and-expect-runs-a-success-check.md#L35-L42), [0091-85](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0091-collies-ai-verbs-live-on-the-page-replay-from-a-plan-file-the-run-names-and-expect-runs-a-success-check.md#L80-L89) | G04. Views, bounded observations and recognition of a target. |
| A13-Q6 | [0100-5](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md#L5), [0100-7](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md#L7) | G04. Step loop and evidence needed to consider another default. |
| A13-Q7 | [0101-64](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L40-L68) | G05 and P02 [#4773][i4773]. Temporary failure and duration on each surface. |

Q1 and Q2 each stand alone. Q3–Q7 confirm reading of the stated passages in the light of later amendments. They leave the previous product choices in force. Each draft paragraph below is proposed consolidation text. A response here cannot mark a passage from another lane, change the tracker or start implementation.

## A13-Q1 · An exact replay with a Decision provider enabled

**Recommendation.** Keep a matching step free of inference even with a calibrated Decision provider configured. Restrict its additional target assessment to explicitly model-assisted work outside a clean replay. A deterministic mismatch or insufficient scope cannot be converted into a match by confidence. Preserve the independent rules for Consent prompts in A09.

**Conflict resolved by A13-Q1.** [The original Plan decision](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0009-compiled-plans-verified-before-the-first-effect.md#L3-L7) promises no call. Its [later paragraph](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0009-compiled-plans-verified-before-the-first-effect.md#L23) and [#601][i601] and [#1003][i1003] also describe checking a resolved target through a Decision provider. The [earlier design input for #1003](https://github.com/goodfetch/goodfetch/issues/1003#issuecomment-6455888198) includes a calibrated same-target assessment and excludes choosing an Effect. [ADR 0091](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0091-collies-ai-verbs-live-on-the-page-replay-from-a-plan-file-the-run-names-and-expect-runs-a-success-check.md#L23-L30), [ADR 0101](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L72-L75), [#865][i865], [#990][i990], [#1349][i1349] and [#4804][i4804] promise zero calls for a match. [The glossary](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/GLOSSARY.md#L723-L733) counts a Decision provider as a Model provider. Even [#1011][i1011]'s local inference counts as a call at a zero price.

**Counterexample.** Only the CSS class of a named Select button changes. The same row, role, name and frame still match. With a remote Decision provider enabled, inspect the request list, Usage, disclosure audit and step source. Expect no provider work and zero calls. A missing fingerprint match remains Drift. [#899][i899] already forbids any provider under `plan.frozen`. This question addresses a normal replay with no separate model-dependent task.

**Trade-off.** A second opinion cannot catch a subtle error on a clean match. Revisit only if an independently graded case demonstrates a gain and the user deliberately requests additional work whose disclosure and Usage can be shown separately.

> Proposed clarification for ADR 0091 and [#1003][i1003]. A step reported as resolved by the Plan incurs zero model calls. A configured Decision provider cannot turn a matching step into an implicit model request. A separate model-assisted assessment observes all applicable permissions, Limits and Model allowances, records every attempt and cannot authorize an ambiguous target or a repeated Effect. Frozen replay permits no such assessment.

## A13-Q2 · A provider stream ends before its token counts

**Recommendation.** Count each known dispatched attempt, retain known quantities by Model reference and identify the missing measurement on results, errors and aggregates. If an unknown quantity prevents computing the list-price total, show an unknown total. Keep known priced parts available. Show the amount reserved or ultimately charged against the Limit separately. A value known to be zero stays zero.

**Evidence.** [The provider interface](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-model-provider/src/call.rs#L12-L39) can fail after text but before [the final counts](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/model.rs#L161-L202). [#938][i938] includes a cut stream. [ModelCounts](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/run/report.rs#L358-L389) has integer counts and a nullable price for missing rates or prices. It has no measurement-completeness indicator. [ADR 0041](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0041-limits-across-runs-through-a-per-user-usage-ledger.md#L79-L85), [the Reservation definition](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/GLOSSARY.md#L279-L281), [#232][i232] and [the ledger implementation](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/ledger/charging/live.rs#L618-L684) already determine the conservative charge. An outstanding reservation remains charged at its worst case at end or reclamation. This decision only addresses what the Client can claim to have measured.

**Counterexample.** The first attempt produced text and no token counts. A subsequent authorized attempt reported 120 tokens. The result shows two known attempts and 120 known tokens with incomplete coverage. It cannot assert an exact total of 120, or add the first reservation as observed Usage. Reversing the attempt order preserves the same distinction on the error. A refusal before dispatch contributes no attempt. If a crash leaves only a reservation, its existence alone cannot establish dispatch.

**Trade-off.** [#951][i951], [#1349][i1349], [#965][i965], [#1110][i1110] and [#4841][i4841] need consistent reporting on errors, per-model subtotals and combined results. Reconsider the indication when an authoritative final measurement can be recovered for each interrupted attempt without another disclosure. No new billing lookup is proposed.

> Proposed addition to ADR 0101. Where a sent attempt ends without a complete measurement, retain its known Usage and mark affected totals incomplete. Report the list-price estimate only where it can be determined. Expose a Reservation charged at its worst case distinctly from measured Usage. A later successful attempt does not fill the missing measurement.

## A13-Q3 · What the eight-character rule covers

[ADR 0014](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L3-L9) concerns returned text and events. For ordinary resolved values, eight characters or more trigger masking by value. A shorter value is masked in a read of the field into which it was typed. An unrelated price matching the same digits remains readable. [ADR 0092](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0092-sessions-open-from-their-source-page-pause-waits-for-a-person-and-a-secret-is-a-placeholder-bound-to-domains.md#L102-L103), [#619][i619] and [the implementation](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/mask.rs#L554-L565) classify a one-time code of any length as short. The [eight-digit code case](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/mask/tests.rs#L83-L115) makes a blanket “all values of eight or more” inaccurate. A08 owns that exception and the three storage scopes. [#734][i734] registers codes. [#658][i658] remains open for linking typed fields to short-value masking. A helper test alone does not establish full coverage of field reads.

**Boundary.** The existing [mask module description](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/mask.rs#L7-L20) associates model input with ordinary returns. A six-digit code echoed in a separate banner is a counterexample to using that scope alone. [ADR 0016](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0016-security-safe-by-default-compliance-switchable.md#L34), [#824][i824], [#838][i838], [#923][i923], [#1246][i1246], [#4801][i4801], [#4802][i4802] and [#4806][i4806] require stricter treatment for guided input. Test the echoed value in an observation, an alternative, an image, a tool result, feedback and a retry. Remove protected content or withhold the payload if isolation cannot be proved. The engine may compare material details privately. Transport credentials are sent only as authorized authentication to their configured destination.

**Trade-off.** Ordinary reads preserve useful short numbers. A model observation may lose context or be refused. Revisit the ordinary-read wording if a field can no longer be identified safely. A08 owns any change to how one-time codes are classified.

> Proposed reading of 0014-6. Apply the eight-character rule to ordinary resolved values in returned text and events, with the one-time-code rule of ADR 0092. Keep the stronger protection of internal records and the existing, narrowly scoped output exception of ADR 0016. Guided work uses placeholders in model input, Plans, logs and exported traces. An ordinary page read alone does not establish that content may be sent to a model.

## A13-Q4 · Host policy on each request

- [0014-10](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L10) and [#620][i620]. The engine [judges a site request](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/egress.rs#L689-L730) before its lookup, after [normalizing the host](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/host_name.rs#L13-L59). A blocked host stays blocked after changing case or adding a root dot. International names and equivalent address spellings receive the same decision. A path, port or wildcard label cannot stand in for a host. An unjudgeable request is refused. Preserve the actual rule, omit a nonexistent remedy and expose observed background failures through `page.request_failed`.
- [0014-12](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L12) and [#624][i624] replace the temporary authority in line 10. The [settings resolver](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/settings/resolve.rs#L1816-L1825) compares [host coverage](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/settings/hosts.rs#L27-L76). For a Recipe or a Client acting for a model, allowing `WWW.Scope.Test.` within `scope.test` is possible. Removing an inherited block or admitting siblings beyond the existing allowance yields `setting_locked`. The [block list wins](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/egress.rs#L501-L510). [#979][i979] adds a navigation constraint for an Agent. Its wildcard cannot elevate the Run's policy.
- [0014-14](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0014-ai-safety-enforced-by-the-engine.md#L14) and [#632][i632]. [Chromium interception](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/interception.rs#L2058-L2148) holds separate frames and workers before they run. The Page handles dedicated workers and its frames. The Session handles shared and service workers. The old description of the proxy script is historical for a default launched Session. [ADR 0017](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0017-one-egress-policy-and-one-endpoint-rule.md#L53-L61), [#634][i634], [#2435][i2435] and [#1609][i1609] now describe the authenticated relay, including WebSockets and WebRTC over TCP, and the weaker interception-only cases. [The actual opening path](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/sessions.rs#L6234-L6274) excludes Borrowed browsers. [The proxy code](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/proxy.rs#L1082-L1109) chains HTTPS despite an old comment tracked by [#3753][i3753]. Avoid an unconditional promise that a browser never preconnects or emits an event for every blocked connection.

[ADR 0017](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0017-one-egress-policy-and-one-endpoint-rule.md#L3) and [the engine HTTP client](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/http_client.rs#L329-L343) distinguish configured endpoints from addresses a page may reach. A trusted local provider address does not give a page access to loopback. A site allowlist cannot authorize disclosure to a model. [#923][i923] should make both examples explicit.

**Trade-off.** Hosts and request kinds can be refused, and a launched Session needs relay enforcement on paths interception cannot see. Reassess coverage if a new transport evades the responsible check or if a borrowed browser gains an equally enforceable network layer.

> Proposed reading of 0014-10, 12 and 14. Judge normalized site destinations before engine lookup. Recipes and Clients acting for models can only narrow the effective host policy. Hold Chromium frames and workers before execution and apply the current relay and interception rules of ADR 0017. Record the protection actually available.

## A13-Q5 · An observation, a reference and a target

[Browser Use 1.0's migration guide](https://github.com/browser-use/browser-use/blob/1.0.0/MIGRATING.md#L155) lists history replay as removed. The five-level comparison in [0091-41](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0091-collies-ai-verbs-live-on-the-page-replay-from-a-plan-file-the-run-names-and-expect-runs-a-success-check.md#L40-L41) belongs to the older implementation. The same historical qualification applies to [the comparison in ADR 0100](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md#L145). Goodfetch keeps its own locator ladder, frame and origin checks and [Target fingerprint](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/GLOSSARY.md#L671-L685). An [Element reference](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/GLOSSARY.md#L743-L745) only identifies a live element. Neither a reference nor a unique selector establishes the caller's intent.

The phrase “neither mode is built yet” in [0091-85](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0091-collies-ai-verbs-live-on-the-page-replay-from-a-plan-file-the-run-names-and-expect-runs-a-success-check.md#L82-L89) describes November. [#2464][i2464] closed, and [the current protocol](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/page/aria_snapshot.rs#L1-L21) already exposes the default view. [The formatter](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/aria_snapshot.rs#L279-L306) masks alternatives before truncation. [#824][i824], [#1333][i1333], [#1364][i1364], [#1372][i1372] and [#2465][i2465] still cover the AI view, references and smaller views. [#2466][i2466] separately introduces model-backed operations.

**Counterexample.** The controls-only view contains one Archive button but the row heading is hidden and the list is incomplete. [#4801][i4801] cannot infer uniqueness. Return only authorized, masked alternatives. A named row or unique caller scope can establish intent. If a pair of rows swaps, [#865][i865] uses the named entity. A position alone cannot rescue a mismatch. A matching view supplies no blanket authority to send its contents under [#4805][i4805] or [#4806][i4806].

**Trade-off.** The caller may have to narrow an instruction or request a bounded subtree. Reconsider the presentation only if an alternative preserves the scope, references, omission signals and disambiguating evidence.

> Proposed reading of 0091-41 and 85. The historical comparison has no normative force. The SDK keeps the ordinary view by default. MCP and the CLI agent command use the bounded AI view with untrusted page text, omissions indicated and controls only available on request. The default AI view covers the authorized page scope. No implicit scroll, external disclosure or target selection follows.

## A13-Q6 · The Agent loop

[0100-5 and 7](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md#L5-L7), [#957][i957] and [#1373][i1373] put steps first. [#1039][i1039] supplies Code mode. The proposed setting `agent.loop` would offer `steps` by default and `program` as a later alternative with the same bounds and Effect journal. The [migration guide](https://github.com/browser-use/browser-use/blob/1.0.0/MIGRATING.md#L3-L5) supplies context only. No ticket in the reviewed set implements that second mode. [#1078][i1078] supplies Evaluation tasks.

**Reading.** Use the same Proving ground tasks and independent oracle, three trials each per method and model, on at least one small and one larger eligible model through the Vercel AI Gateway free tier. [ADR 0065](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0065-ai-features-are-tested-without-live-models-and-measured-by-oracle-graded-evaluations.md#L85-L89) and [ADR 0076](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md#L38-L43) govern correctness and completion. A trial cut short by free-tier exhaustion is inconclusive. A conclusion must await complete coverage on both sizes and applies only to the evaluated models. More verified tasks, zero false successes and no safety violations are required to bring a proposed change to the owner.

**Trade-off.** The comparison takes longer and can remain inconclusive. A win on a single model cannot change the default.

> Proposed reading of 0100-5 and 7. Build the bounded step loop first. Reserve the proposed program option for work after Code mode. Only a separate owner decision after the specified Evaluation may change the default. This reading starts no Evaluation.

## A13-Q7 · A wait reported by a Model provider

[0101-64](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L52-L68), [#3167][i3167] and [the wire type](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/model.rs#L232-L276) agree. After bounded retries, `model_unavailable` carries an open reason set with `unreachable`, `server_error` and `rate_limited`. Unknown reasons survive reading. `retry_after` is a whole-millisecond duration or `null` if no wait was specified. A zero duration is representable. It is distinct from the absolute time under `blocked` in [ADR 0118](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0118-every-fetch-tier-follows-redirects-as-the-browser-does-fails-a-cut-body-and-resends-only-what-a-site-never-processed.md#L137-L141). TypeScript reads milliseconds, Python a `timedelta`, Rust a [Duration](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-collie/tests/it/sdk/complete_error_details.rs#L327-L340). [#938][i938] and [#1345][i1345] must retain that information alongside the Model reference and any available provider status and request ID. A provider with no response has no HTTP metadata to invent.

**Counterexample.** A temporary 429 can carry a 1,500 ms wait. When authority expires during that wait, [#4805][i4805] prevents a later request. Preserve earlier Usage and report the applicable refusal. A provider reporting exhausted funds with the same HTTP status is terminal. [ADR 0127](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0127-a-failure-from-a-party-goodfetch-did-not-write-becomes-a-typed-error-in-one-module-per-boundary-and-no-other-code-reads-its-text.md) assigns classification to the adapter. A refusal to disclose occurs before contact. [ADR 0079](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0079-failures-raise-grouped-typed-errors-and-expected-outcomes-are-values.md#L113-L116) gives no SDK permission to repeat a whole Effect because an underlying model error was retryable.

**Trade-off.** Each Client must distinguish durations from dates, unknown reasons from known ones and a provider failure from a local refusal. Revisit only if a provider or a supported Client needs a different timing contract that a duration cannot express.

> Proposed reading of 0101-64. Present a temporary provider failure with its reason and optional relative wait. Treat that wait as guidance within current permissions, deadlines and limits. It grants no authority for a new disclosure or site action.

## Consequences already settled by the owner

### Intent, authority, possible delivery and proof

| Stage | Required outcome and remaining ticket alignment |
|---|---|
| Before the first input | [#824][i824] → [#829][i829] → [#834][i834] → [#4801][i4801]. Two indistinguishable controls require scope even if one model reference was returned. Preserve ordinary locator waiting for transient duplicates. Distinguish an expired reference from a wrong kind and a changed document. [The navigation watch](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/turns.rs#L163-L192) already distinguishes a verb from an Agent step. |
| Before a required confirmation | [#929][i929], [#1096][i1096], [#1138][i1138] and [#4802][i4802]. Classify conservatively using both engine facts and model signals. A member can confirm under the existing rights, with Step-up where required. A Live view grant or the model cannot answer. A generic payment fixture in [#929][i929] must honor [Collie's payment refusal](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0088-collie-carries-every-capability-except-those-only-many-pages-need.md#L79-L83) before prompting. Keep Consent allowances distinct. [#1699][i1699] and [#1700][i1700] classify recorded actions and preview stops independently. A preview or frozen Plan alone establishes no external result. |
| Immediately before dispatch | Match the current Session, intended operation, entity, recipient and material values. Reject unavailable facts, expired, changed, withdrawn or cancelled decisions. Reconfirm a changed recipient. Preserve valid approval after a cosmetic change while checking the actual target again. A decline ends the task. Approval never proves delivery. |
| After possible site input | The [Guard marks before dispatch](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/guard.rs#L1175-L1202) and [can loop after interception](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-page/src/guard.rs#L795-L807). This is a conservative boundary. In [#4783][i4783] and [#4804][i4804] a save on pointer down followed by replacement and a lost reply must produce at most one external submission. Only proven neutralization permits automatic gesture retry. An ordinary undeclared program click has no new restart guarantee. |
| After a declared Effect | [#1550][i1550] and [#3510][i3510] provide the [journal transitions](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/effect/lifecycle.rs#L172-L211). A failure inside a non-repeatable declared body after send leaves uncertainty. A later failed check outside a successfully closed body cannot reopen it. Keep cancellation semantics, explicit repeatability and human Reconciliation under [ADR 0106](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0106-a-program-declares-an-effect-as-a-keyed-block-whose-output-the-effect-journal-keeps-judged-by-what-the-engine-sent.md#L29-L45), [#1032][i1032], [#1064][i1064] and [#1068][i1068]. A recorded decision that it did not happen can permit readmission and still requires fresh confirmation where applicable. |
| When judging the result | [#853][i853], [#1332][i1332] and [#4803][i4803]. An ordinary final-state condition can already be true. The opt-in action-specific Success check instead needs the pre-input baseline and fresh, correlated evidence for the intended Page, operation and entity. A prior banner or another tab's new reference fails. No automatic resend follows from a missing result. An independently counted server submission is a test oracle. |
| On fallback | [#893][i893] gives a drifted verb at most one rechecked Repair. [#971][i971], [#990][i990] and [#4804][i4804] give an Agent the live continuation in [ADR 0100](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0100-collies-agent-is-one-bounded-call-on-a-page-judged-by-the-programs-success-check-and-replayed-whole-from-the-plan.md#L139-L154), within its bounds, only where authorized. Fresh observation or a distinct safe unsent action can remain possible after failed proof. The specific terminal [effect_uncertain](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/effect.rs#L289-L296) rule overrides generic PageError feedback in [#971][i971] and [#1341][i1341]. The model cannot try a second route around a refusal or a possibly completed action. A finished frozen replay with a failed check is rejected. |
| At reporting | [#858][i858] and [#1110][i1110] separate a model's claim, ending, Usage and Verdict. A declared check that failed yields `rejected` even with a separate uncertainty reason, as [RunReport](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/run/report.rs#L160-L169) preserves. Uncertainty alone warrants review and independently blocks readmission. No per-step Verdict. Preserve [ADR 0117](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0117-what-coding-agents-misread-is-reshaped-an-ai-result-holds-its-answer-in-how-it-ended-resource-types-are-blocked-by-a-setting-and-a-start-names-its-run-id.md) on complete output and grounded partial values. |

> Proposed clarification for ADRs 0091 and 0100. A confirmation authorizes the material action as rechecked before dispatch. The first possible input protects against repeating it. A Success check for that action requires a newly observed result tied to the intended action. Failure to establish the result cannot authorize new input. A terminal uncertain Effect ends the task even when raised inside a Success check.

### Provider and research consequences

- [#829][i829]'s broad run-layer prohibition conflicts with its own registry description. Apply [ADR 0101](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L16-L23) and [#1345][i1345]. Trusted program code can configure a provider address and credentials subject to policy. A Recipe or a Client acting for a model cannot. Configuration, price approval and confirmation of an Effect grant no independent disclosure authority.
- [#4805][i4805] and [#4806][i4806] enforce actual recipient, caller scope, task, fields, expiry and revocation on every outgoing attempt, including delegated routing, Agent feedback, schema changes, resume and retry. A page containing title, price and email cannot be sent whole on a title-and-price decision. Reject an unprovable route, an unpartitionable screenshot or excessive tool context. Recheck [#881][i881] and [#923][i923]. A matching journal result performs no provider initialization. Inspect [actual requests](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-scripted-model/src/scripted.rs#L103-L105) across [#934][i934], [#947][i947], [#985][i985] and [#1348][i1348] when those routes land.
- [ADR 0101](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0101-a-model-is-named-provider-slash-model-its-capabilities-and-prices-are-declared-and-every-ai-result-carries-its-priced-usage.md#L26-L38), [#943][i943] and [#951][i951]. One Model reference per call. Provider rejection of a strategy or schema feature can change the strategy. Failed validation follows the bounded correction rule with no silent model switch. Count dispatched attempts, Repairs and retries. Distinguish a known zero price at a local built-in's default address from an unknown price after redirection. A missing price or conversion under a currency Limit or price allowance refuses the configured Run at start unless frozen, and a per-call override at use. Configuration alone controls price overrides.
- [ADR 0107](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0107-a-runs-model-allowance-refuses-its-model-calls-once-spent-while-the-run-goes-on.md#L18-L35), [#965][i965], [#1351][i1351], [#1102][i1102], [#1115][i1115] and [#1119][i1119]. A refused disclosure incurs no new provider work or charge. Reserve before each authorized dispatch. An exhausted Model allowance refuses a model-dependent verb, stops an Agent task with its partial result and leaves the Run running. A task starting after exhaustion stops with no step. Ordinary deterministic Plan steps can still run. A crawl request whose handler lets that refusal escape is skipped and affects Completeness. A concurrent exhausted Limit wins and stops the Run. Step, stall and timeout bounds in [#979][i979] stay separate.
- P02 keeps [#4840][i4840]'s deterministic comparison independent of model work. [#4841][i4841] depends on [#1035][i1035]. Keep [#841][i841] and [#1338][i1338]'s bounded validation and [Grounding](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0013-ai-success-is-never-judged-by-a-model-alone.md#L3-L7) for each requested cell and source version. A swapped quote, unsupported cell or wrong version stays unresolved without erasing supported neighbors. Stop extra calls on refusal, cancellation or exhausted allowance. Prior Usage and evidence survive under their retention rules. A provider failure after steps carries the task evidence on the error. A table alone grants no verified Verdict. The same disclosure rule must hold for research even though [#4841][i4841] has no direct dependency on [#4805][i4805]. This is a conformance check, with no change to the published dependency graph.

## Domain wording and interfaces with other lanes

Use the existing [domain terms](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/GLOSSARY.md#L279-L297). Approval, a journal mark and a new site reference answer different questions. Do not create another Verdict, a second Effect key, or a new kind of Limit. The proposed addition to the existing **Usage** entry follows A13-Q2.

> A **Reservation** retained against a **Limit** can exceed the **Usage** a **Run** can measure.

| Lane | Handoff for consolidation only |
|---|---|
| A05 | Preserve Verdict precedence, independent Reconciliation and Run totals. Carry A13-Q2 through reporting. |
| A06 | Apply settings authority by actual caller and layer. Keep a trusted provider setting separate from permission to disclose. |
| A07 | Supplies physical neutralization and possible-input evidence through [#4783][i4783]. Preserve the document and navigation boundary. |
| A08 | Owns ADR 0092 line 103, typed-field handling and the one-time-code exception. Retain Borrowed and Lent browser limits. |
| A09 | Preserve Consent instructions and site preferences through recovery and model-assisted work. |
| A10 | Keep an absolute site wait distinct from a Model provider's relative duration. |
| A11 | Preserve masked exported evidence, including error paths and the protections of guided placeholders. |
| A12 | Supplies version-specific citations and typed transforms, with unsupported cells visible. |
| A14 | Owns trusted disclosure decisions, revocation, audit and Plugin authority. A13 covers the actual model attempt and its Usage. |
| A15 | Project supported types, error details and rights without widening agent authority. Preserve the distinction between ordinary and action-specific checks. |
| A16 | Keep C9 and the existing capability decisions separate. No new exclusion, paid route or model judge. |

## Checkpoint

Static source and issue checks only. The examples describe acceptance cases. No implementation, test suite, live provider, browser run, benchmark, gate, publication or fleet operation ran. All seven answers are recorded. No further A13 question remains. The coordinating session owns consolidation. Human sign-off only, zero AI author, co-author, contributor, trailer, generated-by line or attribution link. Repeat this rule in every brief.

[i232]: https://github.com/goodfetch/goodfetch/issues/232
[i601]: https://github.com/goodfetch/goodfetch/issues/601
[i619]: https://github.com/goodfetch/goodfetch/issues/619
[i620]: https://github.com/goodfetch/goodfetch/issues/620
[i624]: https://github.com/goodfetch/goodfetch/issues/624
[i632]: https://github.com/goodfetch/goodfetch/issues/632
[i634]: https://github.com/goodfetch/goodfetch/issues/634
[i658]: https://github.com/goodfetch/goodfetch/issues/658
[i734]: https://github.com/goodfetch/goodfetch/issues/734
[i824]: https://github.com/goodfetch/goodfetch/issues/824
[i829]: https://github.com/goodfetch/goodfetch/issues/829
[i834]: https://github.com/goodfetch/goodfetch/issues/834
[i838]: https://github.com/goodfetch/goodfetch/issues/838
[i841]: https://github.com/goodfetch/goodfetch/issues/841
[i853]: https://github.com/goodfetch/goodfetch/issues/853
[i858]: https://github.com/goodfetch/goodfetch/issues/858
[i865]: https://github.com/goodfetch/goodfetch/issues/865
[i881]: https://github.com/goodfetch/goodfetch/issues/881
[i893]: https://github.com/goodfetch/goodfetch/issues/893
[i899]: https://github.com/goodfetch/goodfetch/issues/899
[i923]: https://github.com/goodfetch/goodfetch/issues/923
[i929]: https://github.com/goodfetch/goodfetch/issues/929
[i934]: https://github.com/goodfetch/goodfetch/issues/934
[i938]: https://github.com/goodfetch/goodfetch/issues/938
[i943]: https://github.com/goodfetch/goodfetch/issues/943
[i947]: https://github.com/goodfetch/goodfetch/issues/947
[i951]: https://github.com/goodfetch/goodfetch/issues/951
[i957]: https://github.com/goodfetch/goodfetch/issues/957
[i965]: https://github.com/goodfetch/goodfetch/issues/965
[i971]: https://github.com/goodfetch/goodfetch/issues/971
[i979]: https://github.com/goodfetch/goodfetch/issues/979
[i985]: https://github.com/goodfetch/goodfetch/issues/985
[i990]: https://github.com/goodfetch/goodfetch/issues/990
[i1003]: https://github.com/goodfetch/goodfetch/issues/1003
[i1011]: https://github.com/goodfetch/goodfetch/issues/1011
[i1032]: https://github.com/goodfetch/goodfetch/issues/1032
[i1035]: https://github.com/goodfetch/goodfetch/issues/1035
[i1039]: https://github.com/goodfetch/goodfetch/issues/1039
[i1064]: https://github.com/goodfetch/goodfetch/issues/1064
[i1068]: https://github.com/goodfetch/goodfetch/issues/1068
[i1078]: https://github.com/goodfetch/goodfetch/issues/1078
[i1096]: https://github.com/goodfetch/goodfetch/issues/1096
[i1102]: https://github.com/goodfetch/goodfetch/issues/1102
[i1110]: https://github.com/goodfetch/goodfetch/issues/1110
[i1115]: https://github.com/goodfetch/goodfetch/issues/1115
[i1119]: https://github.com/goodfetch/goodfetch/issues/1119
[i1138]: https://github.com/goodfetch/goodfetch/issues/1138
[i1246]: https://github.com/goodfetch/goodfetch/issues/1246
[i1332]: https://github.com/goodfetch/goodfetch/issues/1332
[i1333]: https://github.com/goodfetch/goodfetch/issues/1333
[i1338]: https://github.com/goodfetch/goodfetch/issues/1338
[i1341]: https://github.com/goodfetch/goodfetch/issues/1341
[i1345]: https://github.com/goodfetch/goodfetch/issues/1345
[i1348]: https://github.com/goodfetch/goodfetch/issues/1348
[i1349]: https://github.com/goodfetch/goodfetch/issues/1349
[i1351]: https://github.com/goodfetch/goodfetch/issues/1351
[i1364]: https://github.com/goodfetch/goodfetch/issues/1364
[i1372]: https://github.com/goodfetch/goodfetch/issues/1372
[i1373]: https://github.com/goodfetch/goodfetch/issues/1373
[i1550]: https://github.com/goodfetch/goodfetch/issues/1550
[i1609]: https://github.com/goodfetch/goodfetch/issues/1609
[i1699]: https://github.com/goodfetch/goodfetch/issues/1699
[i1700]: https://github.com/goodfetch/goodfetch/issues/1700
[i2435]: https://github.com/goodfetch/goodfetch/issues/2435
[i2464]: https://github.com/goodfetch/goodfetch/issues/2464
[i2465]: https://github.com/goodfetch/goodfetch/issues/2465
[i2466]: https://github.com/goodfetch/goodfetch/issues/2466
[i3167]: https://github.com/goodfetch/goodfetch/issues/3167
[i3510]: https://github.com/goodfetch/goodfetch/issues/3510
[i3753]: https://github.com/goodfetch/goodfetch/issues/3753
[i4762]: https://github.com/goodfetch/goodfetch/issues/4762
[i4763]: https://github.com/goodfetch/goodfetch/issues/4763
[i4773]: https://github.com/goodfetch/goodfetch/issues/4773
[i4783]: https://github.com/goodfetch/goodfetch/issues/4783
[i4801]: https://github.com/goodfetch/goodfetch/issues/4801
[i4802]: https://github.com/goodfetch/goodfetch/issues/4802
[i4803]: https://github.com/goodfetch/goodfetch/issues/4803
[i4804]: https://github.com/goodfetch/goodfetch/issues/4804
[i4805]: https://github.com/goodfetch/goodfetch/issues/4805
[i4806]: https://github.com/goodfetch/goodfetch/issues/4806
[i4840]: https://github.com/goodfetch/goodfetch/issues/4840
[i4841]: https://github.com/goodfetch/goodfetch/issues/4841
