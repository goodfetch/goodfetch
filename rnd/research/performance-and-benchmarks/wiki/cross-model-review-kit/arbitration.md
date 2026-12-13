# Three-Way Arbitration & Primary-Source Rubric

The operator keeps a different randomized A/B/C family assignment per domain. The adjudicator sees the domain question, identical packet hash, up to three anonymized records, source locators, reported limits, and receipt hashes. Only the operator sees model identifiers and the private assignment key. A repeat within one family does not fill a second family slot. Record actual tools and inputs in each return's method/scope fields. Three independent assessments are required to label the external campaign complete.

*(Consolidated from `arbitration.md` and `arbitration-rubric-and-ledger.md`: combines the `review.mjs` blinded three-way adjudication procedure with Rule 0, the Tier 1A–3 primary-source hierarchy, finding-level `TP`/`FP` verdict taxonomy, and triangulation ledger templates.)*

---

## 1. Rule 0 — Primary Evidence Beats Consensus

**Anti-Majority-Vote Invariant:** Consensus across 2 or even 3 frontier LLMs **never** establishes factual truth.
- A **1-vs-2 minority finding** backed by a live RFC, upstream source line, GitHub API response, Crossref DOI record, or executed Python counterexample **overrides** a 2-model consensus.
- Conversely, a **3–0 unanimous critique** based on stale training cutoffs or textbook folklore (e.g., all 3 models claiming a late-2026 release or `RFC 10024` is fabricated, or claiming `pymalloc` `16 KiB` pools started in `3.12+`) **must** be ruled `FP_REFUTED` once disproved by primary evidence.

---

## 2. Primary-Source Tie-Breaker Hierarchy

Resolve disputes strictly in descending tier order. Stop only when the highest applicable tier yields a definitive answer:

| Tier | Authoritative Evidence Class | Concrete Examples & Executable Verification Commands |
| :-: | :--- | :--- |
| **Tier 1A** | **Executable Proof, Live Upstream Code, Formal Standards & Registries** | • Self-contained Python 3 exact/rational/numerical counterexample (`fractions.Fraction`, `math`, `scipy`)<br>• Upstream source/`LICENSE`/release via GitHub REST API (`gh api repos/<o>/<r>`, `.../releases/latest`, `.../contents/LICENSE`)<br>• PyPI (`pypi.org/pypi/<pkg>/json`) & npm (`registry.npmjs.org/<pkg>`) APIs<br>• Published RFC (`rfc-editor.org/rfc/rfcNNNN.txt`), NIST FIPS, ISO/IEC standard (`ISO/IEC 21031:2024`), W3C spec<br>• Official silicon/OS docs (Intel SDM, AMD PPR, ARM ARM, Apple Developer Metal/Darwin, Linux `docs.kernel.org`, NVIDIA CUDA/Datasheets) |
| **Tier 1B** | **Peer-Reviewed Literature & Official Release Notes** | • Live Crossref (`api.crossref.org/works/<doi>`) / Handle (`doi.org/api/handles/<doi>`) / `export.arxiv.org` metadata + full-text paper equation/table verification<br>• Official language/runtime release announcements (`go.dev`, `ruby-lang.org`, `php.net`, `postgresql.org`, `ziglang.org`, `swift.org`, `llvm.org`, Python PEPs, OpenJDK JEPs) |
| **Tier 2** | **Verified First-Party Engineering Blogs & Canonical Wikis** | • Authoritative vendor/team technical posts with reproducible measurements (Cloudflare Blog, V8 Blog, AWS Builders' Library, Chromium/Firefox Perf Docs, Brendan Gregg, *Rust Performance Book*, Sustainable Web Design / Green Web Foundation `CO2.js` repo) |
| **Tier 3** | **Unverified Model Assertion / Secondary Summaries (NON-BINDING)** | • Uncited LLM claims, memory-only version/date guesses, blog summaries contradicting primary source code. **Tier 3 can never override Tier 1A/1B/2 and can never sustain a `TP_CRITICAL` verdict.** |

---

## 3. Decision Procedure (`review.mjs` Claim-Level Adjudication)

1. Restate one precise proposition with era, version, host/target, event boundary, unit and population. Compare the three answers at that scope. Mark a change in estimand or observation protocol as a scope difference.
2. Test the most consequential contrary claim against Tier 1A/1B/2 authority: implementation at revision, vendor specification, registered metadata plus article text, or a reproduced experiment with its inputs. A package tag can establish package identity. A distribution's legal terms govern the named components. A calculation proves arithmetic conditional on its model. Match the authority to the asserted property. If conflicting contemporary primary sources cannot be resolved, leave that field explicitly unverified.
3. **3–0 agreement** still requires a controlling source and an honest contrary test. **2–1 split** requires recording the minority's strongest evidence and explaining the disposition. **1–1–1 or incompatible scopes** requires separating claims or identifying the missing disambiguating evidence. **Abstention, inaccessible target or no result** is distinct from a ruling against the claim. A majority never substitutes for the evidence and never overrides a demonstrated counterexample. These rules also apply where the adjudicator overturns unanimous claims.
4. Record `CONFIRMED` when the scoped canonical text is supported. `CORRECTED` means the old wording needs a narrower, different or repaired claim. `REMOVED_HALLUCINATION` retires a spurious attribution or an unsupported invented record while retaining its provenance. `UNVERIFIED_TAGGED` preserves precisely what is unknown and which observation could settle it. Keep a second reader's signed-off revision in an appeal record, including the original ruling, the contrary evidence and affected pages. Here "signed-off" means dated editorial acceptance and no AI authorship credit.
5. A question may yield several scientific claims. Preserve the granular rulings and verdicts in the rationale, attach individual sources and edits, and classify the top-level row by the most material action required. Closely related findings in two questions share a canonical issue in the rationale. Keep both receipts, have exactly one question own each text replacement and cross-reference the owner in the other decision. Record dissent even when the old wording already matches the primary source.

### Post-Patch Verification Checklist

After applying all accepted edits to the staged wiki snapshot, re-verify:
- `100%` of executable `W*-F*` Python formula blocks (`0` failures);
- `7`-column support-matrix regex & virtualization/privilege-wall checks (`0` parenthesized-`FULL` syntax violations, `0` unflagged privileged DaemonSet `FULL` cells);
- `0` active recommendations of archived repositories;
- `0` unresolved cross-reference placeholders and `0` duplicate glossary/tool/paper headwords;
- `0` cosmetic `PASS` badges and `0` AI authorship lines.

---

## 4. Finding-Level Verdict Taxonomy (`TP` / `FP` / `DEFERRED`)

When tracking individual deduplicated findings across reviewers (and mapping them onto the four `review.mjs` claim-level dispositions in `decisions.json`), assign **exactly one** verdict code:

| Verdict Code | Exact Decision Criterion | Mandatory Downstream Action | `review.mjs` Mapping |
| :--- | :--- | :--- | :--- |
| **`TP_CRITICAL`** | **True Positive — Critical Defect.** Proven by Tier 1A/1B/2 evidence to be factually wrong, mathematically invalid, schema-illegal, a virtualization/privilege-wall impossibility, a silent baseline regression, an active recommendation of an archived tool, or a broken citation/license. | **Mandatory patch** before publication; must be re-verified after edit. | `CORRECTED` or `REMOVED_HALLUCINATION` |
| **`TP_MODERATE`** | **True Positive — Moderate Refinement.** Target claim is not flatly false, but omits a material domain boundary (e.g., $\alpha=1$, $\xi=0$, $\lambda=0$, known-$\sigma$ `mSPRT` small-$n$ caveat, $G/G/1$-only bound), overclaims precision/scope, or uses an imprecise `PARTIAL(...)` qualifier. | **Apply surgical tightening** unless explicitly waived with rationale. | `CORRECTED` |
| **`FP_REFUTED`** | **False Positive — Refuted by Primary Evidence.** Reviewer critique is disproved by Tier 1A/1B/2 evidence (stale training cutoff rejecting real 2025–2026 facts, textbook folklore overriding primary code/paper, misreading an explicit scope clause already in the text). | **Reject patch**; log exact primary-source refutation to prevent re-litigation. | `CONFIRMED` |
| **`FP_DUPLICATE`** | **Duplicate of Already-Tracked Finding.** Identical root defect raised by another packet/model (merged onto the canonical Ledger ID while preserving multi-model discovery attribution). | Merge into parent `LEDGER_ID`; count once in unique defect totals. | Cross-reference owner claim |
| **`DEFERRED_UNVERIFIABLE`** | **Cannot Be Verified Live.** Neither the target claim nor the reviewer's counter-claim can be verified against Tier 1A/1B/2 (e.g., proprietary closed-source runtime overhead with no public benchmark). | **Tag target claim `[UNVERIFIED — MEMORY]`** in text and queue in Page 12 §1.4; never fabricate certainty. | `UNVERIFIED_TAGGED` |

---

## 5. Working Template & Triangulation Ledger Schemas

### 5.1 Per-Question Working Template (`review.mjs`)

| Field | Record |
|---|---|
| Question / evidence / edition | Domain, question ID, packet SHA-256 and source revision |
| Claim to resolve | Exact old text, wiki page, section, unit, time/population/target |
| Anonymous A | Supported/qualified/refuted/insufficient answer, method, cited locator, counterexample, scope and receipt SHA-256 |
| Anonymous B | Same fields |
| Anonymous C | Same fields |
| Conflict | Scope difference, contradicted fact, missing evidence or observed agreement |
| Evidence ruling | Controlling source with precise locator and date; reproduced check and limitations; adjudicator's explanation of rejected alternatives |
| Decision | One of four canonical statuses (`CONFIRMED` / `CORRECTED` / `REMOVED_HALLUCINATION` / `UNVERIFIED_TAGGED`), remaining uncertainty, alias-specific dissent |
| Merge | For every edited page record its relative path, original SHA-256, unique old passage and exact new passage. Record downstream affected claims and any report/catalog edit in rationale. |
| Appeal | Dated challenge, evidence, original versus revised decision and changed pages |

The JSON equivalent is [decisions.template.json](decisions.template.json). An edit uses `{"page":"05-scientific-methodology-and-statistics.md","base_sha256":"<64 lowercase hex characters>","old":"<unique passage>","new":"<replacement>"}`. Read digests with `shasum -a 256 PATH` or `sha256sum PATH`. Use an empty edit list for an established text that already expresses the ruling. An unresolved ruling that changes a page includes the explicit uncertainty tag in its replacement. A dismissal or source withdrawal can delete the old passage with an empty replacement, while the arbitration log retains it.

### 5.2 Master Finding Arbitration Table

*(Populate one row per deduplicated finding across a blind campaign.)*

| Ledger ID | Packet | Target Location (`Page / Section / Card`) | Flagged By (`A / B / C`) | Reviewer Severity | Core Claim / Challenge Summary | Primary-Source Verification Evidence (`Tier 1A/1B/2`) | Final Verdict | Patch Commit / Target Edit |
| :-: | :-: | :--- | :-: | :---: | :--- | :--- | :---: | :--- |
| `TR-001` | `W03` | `<e.g. Page 04 / W11-F03>` | `A, C` | `CRITICAL` | `<concise defect statement>` | `<exact RFC/DOI/API/Python proof>` | `TP_CRITICAL` | `<exact edit applied>` |
| `TR-002` | `W05` | `<e.g. Page 05 / W3-F11>` | `B` | `CRITICAL` | `<concise defect statement>` | `<exact Coles 2001 / Python proof>` | `TP_CRITICAL` | `<exact edit applied>` |
| `TR-003` | `W03` | `<e.g. Page 04 / §6.2 RFC 10024>` | `A, B` | `CRITICAL` | `<reviewer claimed RFC 10024 nonexistent>` | `Fetched rfc-editor.org/rfc/rfc10024.txt (Aug 2026)` | `FP_REFUTED` | `No edit (consensus reversed)` |

### 5.3 Arbitrator Reversals & Single-Model Minority Saves

*(Explicit audit trail of high-value arbitration decisions where majority voting would have failed.)*

| Ledger ID | Pattern | Vote Split (`A / B / C`) | Why Majority Vote Would Have Failed | Binding Tier-1 Proof |
| :-: | :--- | :-: | :--- | :--- |
| `TR-___` | `Consensus Reversed (FP)` | `2-0` or `3-0` | `<e.g. shared training-cutoff blind spot>` | `<exact URL / API output / derivation>` |
| `TR-___` | `Minority Save (TP)` | `1-0` | `<e.g. subtle mathematical singularity missed by 2 models>` | `<exact counterexample / source line>` |

### 5.4 Raw Model-Family Triangulation Scorecard (No Cosmetic Badges)

*(Compute strictly from the adjudicated Master Table after unblinding; never emit qualitative grades or `PASS` badges.)*

| Model Family | Raw Findings Submitted | Unique `TP_CRITICAL` | Unique `TP_MODERATE` | `FP_REFUTED` | `DEFERRED` | Empirical Precision `(TP_C + TP_M) / (TP_C + TP_M + FP)` | Exclusive Minority Saves (`1`-of-`3` TPs) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Gemini** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **Codex / GPT** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **Claude** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **Deduplicated Union** | **`0`** | **`0`** | **`0`** | **`0`** | **`0`** | **`—`** | **`0`** |

### 5.5 Machine-Readable Ledger Entry Schema (Optional JSONL Export)

For automated tracking in scripts or CI pipelines, mirror each ledger row as one JSON object per line (`arbitration-ledger.jsonl`):

```json
{
  "ledger_id": "TR-001",
  "packet": "W03",
  "location": "04-memory-caches-os-io-network-energy.md / W11-F03",
  "flagged_by": ["gemini", "claude"],
  "reviewer_modes": {"gemini": "tool-enabled", "codex-gpt": "context-only", "claude": "tool-enabled"},
  "reviewer_severity": "CRITICAL_DEFECT",
  "quoted_claim": "...",
  "challenge_summary": "...",
  "evidence_tier": "Tier-1A",
  "primary_evidence": "...",
  "verdict": "TP_CRITICAL",
  "consensus_reversal": false,
  "minority_save": false,
  "patch_status": "APPLIED_AND_REVERIFIED"
}
```
