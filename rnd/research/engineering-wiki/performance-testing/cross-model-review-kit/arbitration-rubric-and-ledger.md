# Cross-Model Arbitration Rubric & Triangulation Ledger

This document defines the binding **Primary-Source Tie-Breaker Protocol** and **TP / FP / Refinement Ledger** used to arbitrate the `12` blind review reports (`3` model families: Gemini, GPT/Codex, Claude × `4` thematic prompts `P01`–`P04`) without falling prey to majority-vote hallucination or reviewer rubber-stamping.

---

## 1. Core Arbitration Principle: Primary Evidence Beats Consensus

**RULE 0 (Anti-Majority-Vote Invariant):** Consensus across 2 or even 3 frontier LLMs **NEVER** establishes factual truth.
- A **1-vs-2 minority finding** backed by a live RFC, upstream source line, GitHub API response, Crossref DOI record, or executed Python counterexample **OVERRIDES** a 2-model consensus.
- Conversely, a **3-0 unanimous critique** based on stale training cutoffs or textbook folklore (e.g., all 3 models claiming a late-2026 release or `RFC 10024` is fabricated, or claiming `pymalloc` `16 KiB` pools started in `3.12+`) MUST be ruled **`FP_REFUTED`** once disproved by primary evidence.

---

## 2. Primary-Source Tie-Breaker Hierarchy

When arbitrating any finding (`P01`–`P04`), resolve disputes strictly in descending tier order. Stop only when the highest applicable tier yields a definitive answer:

| Tier | Authoritative Evidence Class | Concrete Examples & Executable Verification Commands |
| :-: | :--- | :--- |
| **Tier 1A** | **Executable Proof, Live Upstream Code, Formal Standards & Registries** | • Self-contained Python 3 exact/rational/numerical counterexample (`fractions.Fraction`, `math`, `scipy`)<br>• Upstream source/LICENSE/release via GitHub REST API (`gh api repos/<o>/<r>`, `.../releases/latest`, `.../contents/LICENSE`)<br>• PyPI (`pypi.org/pypi/<pkg>/json`) & npm (`registry.npmjs.org/<pkg>`) APIs<br>• Published RFC (`rfc-editor.org/rfc/rfcNNNN.txt`), NIST FIPS, ISO/IEC standard (`ISO/IEC 21031:2024`), W3C spec<br>• Official silicon/OS docs (Intel SDM, AMD PPR, ARM ARM, Apple Developer Metal/Darwin, Linux `docs.kernel.org`, NVIDIA CUDA/Datasheets) |
| **Tier 1B** | **Peer-Reviewed Literature & Official Release Notes** | • Live Crossref (`api.crossref.org/works/<doi>`) / Handle (`doi.org/api/handles/<doi>`) / `export.arxiv.org` metadata + full-text paper equation/table verification<br>• Official language/runtime release announcements (`go.dev`, `ruby-lang.org`, `php.net`, `postgresql.org`, `ziglang.org`, `swift.org`, `llvm.org`, Python PEPs, OpenJDK JEPs) |
| **Tier 2** | **Verified First-Party Engineering Blogs & Canonical Wikis** | • Authoritative vendor/team technical posts with reproducible measurements (Cloudflare Blog, V8 Blog, AWS Builders' Library, Chromium/Firefox Perf Docs, Brendan Gregg, *Rust Performance Book*, Sustainable Web Design / Green Web Foundation `CO2.js` repo) |
| **Tier 3** | **Unverified Model Assertion / Secondary Summaries (NON-BINDING)** | • Uncited LLM claims, memory-only version/date guesses, blog summaries contradicting primary source code. **Tier 3 can NEVER override Tier 1A/1B/2 and can NEVER sustain a `TP_CRITICAL` verdict.** |

---

## 3. Strict Arbitration Verdict Taxonomy

Every deduplicated finding from Pass 1 receives **exactly one** verdict:

| Verdict Code | Exact Decision Criterion | Mandatory Downstream Action |
| :--- | :--- | :--- |
| **`TP_CRITICAL`** | **True Positive — Critical Defect.** Proven by Tier 1A/1B/2 evidence to be factually wrong, mathematically invalid, schema-illegal, a virtualization/privilege-wall impossibility, a silent baseline regression, an active recommendation of an archived tool, or a broken citation/license. | **Mandatory patch** before publication; must be re-verified after edit. |
| **`TP_MODERATE`** | **True Positive — Moderate Refinement.** Target claim is not flatly false, but omits a material domain boundary (e.g., $\alpha=1$, $\xi=0$, $\lambda=0$, known-$\sigma$ `mSPRT` small-$n$ caveat, $G/G/1$-only bound), overclaims precision/scope, or uses an imprecise `PARTIAL(...)` qualifier. | **Apply surgical tightening** in Phase 3 / final synthesis unless explicitly waived with rationale. |
| **`FP_REFUTED`** | **False Positive — Refuted by Primary Evidence.** Reviewer critique is disproved by Tier 1A/1B/2 evidence (common causes: stale training cutoff rejecting real 2025–2026 facts, textbook folk-law overriding primary code/paper, misreading an explicit scope clause already present in the text). | **Reject patch**; log exact primary-source refutation to prevent future regression or re-litigation. |
| **`FP_DUPLICATE`** | **Duplicate of Already-Tracked Finding.** Identical root defect raised by another prompt/model (merged onto the canonical Ledger ID while recording multi-model discovery attribution). | Merge into parent `LEDGER_ID`; count once in unique defect totals. |
| **`DEFERRED_UNVERIFIABLE`** | **Cannot Be Verified Live.** Neither the target claim nor the reviewer's counter-claim can be verified against Tier 1A/1B/2 (e.g., proprietary closed-source runtime overhead with no public benchmark). | **Tag target claim `[UNVERIFIED — MEMORY]`** in text and queue in `§10`; never fabricate certainty. |

---

## 4. Arbitration Procedure (Step-by-Step)

1. **Ingest & Cluster:** Parse all `12` blind review outputs (`gemini-p01..p04`, `gpt-p01..p04`, `claude-p01..p04`). Group findings targeting the same `(Card/Section, Mechanism)` into a single canonical Ledger Row (`TR-001`, `TR-002`, ...), recording which model(s) flagged it (`G`, `O`, `C`).
2. **Pre-Screen Stale-Cutoff Alarms:** Immediately batch-verify all `[NEEDS_LIVE_CHECK]` version, date, RFC, DOI, arXiv, archive, and SPDX license challenges using automated scripts (`gh api`, `api.crossref.org`, `export.arxiv.org`, PyPI, npm, `rfc-editor.org`).
3. **Execute Math & Edge-Case Probes:** For every mathematical, queueing, or statistical challenge, run a fresh standalone Python script testing both nominal inputs AND boundary inputs ($\alpha=1$, $\xi=0$, $\lambda=0$, tied ranks, complete separation, $n=5$ vs $n=12$, non-convex Pareto, constant hazard $h$).
4. **Rule & Document Reversals:** Whenever the arbitrator overturns a 2-model or 3-model consensus (`FP_REFUTED` on a majority finding) OR upholds a 1-model minority finding (`TP_CRITICAL`), highlight it explicitly in the **Arbitrator Reversals & Minority Saves** table with verbatim primary-source proof.
5. **Apply & Re-Verify:** After applying all `TP_CRITICAL` and `TP_MODERATE` patches to the frozen snapshot, re-run:
   - `100%` of executable `W*-F*` Python formula blocks (`0` failures);
   - `7`-column support-matrix regex & virtualization/privilege-wall check (`0` parenthesized-FULL syntax violations, `0` unflagged privileged DaemonSet `FULL` cells);
   - `0` active recommendations of archived repos;
   - `0` unresolved cross-reference placeholders and `0` duplicate glossary/tool/paper headwords;
   - `0` cosmetic `PASS` badges and `0` AI authorship lines.

---

## 5. Triangulation Ledger Template

### 5.1 Master Finding Arbitration Table

*(Populate one row per deduplicated finding across all `12` blind runs.)*

| Ledger ID | Prompt | Target Location (`Section / Card / Line`) | Flagged By (`G / O / C`) | Reviewer Severity | Core Claim / Challenge Summary | Primary-Source Verification Evidence (`Tier 1A/1B/2`) | Final Verdict | Patch Commit / Target Edit |
| :-: | :-: | :--- | :-: | :---: | :--- | :--- | :---: | :--- |
| `TR-001` | `P01` | `<e.g. Ch. 3 / W11-F03>` | `G, C` | `CRITICAL` | `<concise defect statement>` | `<exact RFC/DOI/API/Python proof>` | `TP_CRITICAL` | `<exact edit applied>` |
| `TR-002` | `P02` | `<e.g. Ch. 4 / W3-F11>` | `O` | `CRITICAL` | `<concise defect statement>` | `<exact Coles 2001 / Python proof>` | `TP_CRITICAL` | `<exact edit applied>` |
| `TR-003` | `P01` | `<e.g. Ch. 3 / §6.3 RFC 10024>` | `G, O` | `CRITICAL` | `<reviewer claimed RFC 10024 nonexistent>` | `Fetched rfc-editor.org/rfc/rfc10024.txt (Aug 2026)` | `FP_REFUTED` | `No edit (consensus reversed)` |

### 5.2 Arbitrator Reversals & Single-Model Minority Saves

*(Explicit audit trail of high-value arbitration decisions where majority voting would have failed.)*

| Ledger ID | Pattern | Vote Split (`G / O / C`) | Why Majority Vote Would Have Failed | Binding Tier-1 Proof |
| :-: | :--- | :-: | :--- | :--- |
| `TR-___` | `Consensus Reversed (FP)` | `2-0` or `3-0` | `<e.g. shared training-cutoff blind spot>` | `<exact URL / API output / derivation>` |
| `TR-___` | `Minority Save (TP)` | `1-0` | `<e.g. subtle mathematical singularity missed by 2 models>` | `<exact counterexample / source line>` |

### 5.3 Raw Model-Family Triangulation Scorecard (No Cosmetic Badges)

*(Compute strictly from the adjudicated Master Table above; never emit qualitative grades or `PASS` badges.)*

| Model Family | Raw Findings Submitted | Unique `TP_CRITICAL` | Unique `TP_MODERATE` | `FP_REFUTED` | `DEFERRED` | Empirical Precision `(TP_C + TP_M) / (TP_C + TP_M + FP)` | Exclusive Minority Saves (`1`-of-`3` TPs) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Gemini (`G`)** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **GPT / Codex (`O`)** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **Claude (`C`)** | `0` | `0` | `0` | `0` | `0` | `—` | `0` |
| **Deduplicated Union (`G ∪ O ∪ C`)** | **`0`** | **`0`** | **`0`** | **`0`** | **`0`** | **`—`** | **`0`** |

### 5.4 Machine-Readable Ledger Entry Schema (Optional JSONL Export)

For automated tracking in scripts or CI pipelines, mirror each ledger row as one JSON object per line (`arbitration-ledger.jsonl`):

```json
{
  "ledger_id": "TR-001",
  "prompt": "P01",
  "location": "Chapter 3 / W11-F03",
  "flagged_by": ["gemini", "claude"],
  "reviewer_modes": {"gemini": "tool-enabled", "gpt": "context-only", "claude": "tool-enabled"},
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
