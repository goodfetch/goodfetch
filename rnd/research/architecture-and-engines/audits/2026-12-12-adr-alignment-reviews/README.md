# Foxhound and Collie · Parallel ADR reviews · 12 December 2026

**Consolidated.** See the 136 decisions mapped to specifications, 48 published or amended specifications and ticket alignment. The delivery record tracks the published children, subsequent corrections and the documentation PR. The 16 review documents (`A01/review.md`–`A16/review.md`) below preserve the original ADR alignment evidence promoted into the research hub.

The owner requested parallel linked grill-with-docs interviews. All 16 are direct forks of the coordinating conversation. All 16 completed and were archived on 12 December 2026. The coordinating conversation remains open. Each row links to the archived conversation, its scope, the recorded decisions and the supporting review. The 217 distinct passages have one owner each, covering 463 references across 30 published specs. Scopes are disjoint by ADR. Cross-cutting consequences may appear in several specs. I02 is included in A16 as a related check and has no separate note in the index.

| Linked session | Source ADRs | Passages | Related specs | Recorded answers |
|---|---|---:|---|---|
| A01 · Comparative evidence and reporting | 0025 | 13 | S01, S05 | 8 answers · [Review](A01/review.md) |
| A02 · Quality register, ceilings and Exceptions | 0134, 0140 | 21 | G01, G02, G03, G04, G05, S01, S02, S03, S05, S06, S07 | 8 answers · [Review](A02/review.md) |
| A03 · Page analysis and crawl costs | 0138 | 13 | S02, S06 | 8 answers · [Review](A03/review.md) |
| A04 · Batches, recovery and partition handoff | 0142 | 16 | I01, S02, S04 | 7 answers · [Review](A04/review.md) |
| A05 · Run lifecycle, completion and Verdict | 0029, 0102 | 20 | G04, R01 | 10 answers · [Review](A05/review.md) |
| A06 · Dataset delivery, identity and effective settings | 0103, 0083 | 11 | I01, R02 | 10 answers · [Review](A06/review.md) |
| A07 · Guard, browser actions and navigation | 0019, 0085 | 19 | G01, G02, S03 | 9 answers · [Review](A07/review.md) |
| A08 · Sessions, lending and identity isolation | 0089, 0092, 0143 | 10 | G03, G05, S01, S04 | 9 answers · [Review](A08/review.md) |
| A09 · Consent, site preferences and Politeness | 0048, 0053 | 12 | R03, S04, S07 | 8 answers · [Review](A09/review.md) |
| A10 · HTTP, retries and offline replay | 0118, 0105 | 11 | R03, R07 | 8 answers · [Review](A10/review.md) |
| A11 · Traces, captures and file durability | 0031, 0116, 0122 | 14 | G01, G02, G03, R07 | 11 answers · [Review](A11/review.md) |
| A12 · Documents, fields and source citations | 0007, 0119, 0123 | 13 | P02, P03, R04, R05, R06 | 7 answers · [Review](A12/review.md) |
| A13 · Guided actions, approvals and Effects | 0014, 0091, 0100, 0101 | 9 | G04, G05, P02 | 7 answers · [Review](A13/review.md) |
| A14 · Data disclosure and Plugins | 0016, 0033 | 16 | G05, P01, R04 | 12 answers · [Review](A14/review.md) |
| A15 · SDK contracts and MCP operations | 0038, 0081 | 11 | I06, I07 | 8 answers · [Review](A15/review.md) |
| A16 · Notifications, integrations and V1 scope | 0026, 0027, 0037, 0055 | 8 | I03, I04, I05, I08, P01, P02, P03, I02 | 6 answers · [Review](A16/review.md) |

## Decision handling

On 12 December 2026 JB asked the coordinator to answer “oui à tout” in every linked session. All 16 conversations received the answer and acknowledged it. The answer covers the recommendations presented for 136 questions in this round. The counts from A01 through A16 are 8, 8, 8, 7, 10, 10, 9, 9, 8, 8, 11, 7, 7, 12, 8 and 6 respectively. The final replies reported no further questions for this round. The coordinator matched every question ID in each review to its decision record and verified that all 217 assigned passage keys occur in the corresponding reviews or decisions. The archive history contains all 16 linked sessions. No further answer was needed. Reconcile cross-session dependencies before applying any conclusions to ADRs or tickets.

Each linked session handles its own owner questions and records its review and decisions in its own folder. A confirmation applies only to questions shown in that conversation. No answer is inferred from silence or the earlier tracker publication. Collect references to decisions owned by another lane without repeating the question. Use the original ADR plus dated amendments and the verified source before recommending any change. Keep proposals in these local folders until an explicit decision authorizes further work. No GitHub, readiness, tracked file, release or implementation action follows from launching the interviews.

The authoritative local map is lanes.json. The publication record and decision log hold the previous decisions. Human sign-off only, zero AI author, co-author, contributor, trailer, generated-by line or attribution link. Repeat this rule in every brief.
