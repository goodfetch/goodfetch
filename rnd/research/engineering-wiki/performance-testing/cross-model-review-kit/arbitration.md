# Three-way arbitration

The operator keeps a different randomized A/B/C family assignment per domain. The adjudicator sees the domain question, identical packet hash, up to three anonymized records, source locators, reported limits, and receipt hashes. Only the operator sees model identifiers and the private assignment key. A repeat within one family does not fill a second family slot. Record actual tools and inputs in each return’s method/scope fields. Three independent assessments are required to label the external campaign complete.

## Decision procedure

1. Restate one precise proposition with era, version, host/target, event boundary, unit and population. Compare the three answers at that scope. Mark a change in estimand or observation protocol as a scope difference.
2. Test the most consequential contrary claim against implementation at revision, vendor specification, registered metadata plus article text, or a reproduced experiment with its inputs. A package tag can establish package identity. A distribution's legal terms govern the named components. A calculation proves arithmetic conditional on its model. Match the authority to the asserted property. If conflicting contemporary primary sources cannot be resolved, leave that field explicitly unverified.
3. **3–0 agreement** still requires a controlling source and an honest contrary test. **2–1 split** requires recording the minority's strongest evidence and explaining the disposition. **1–1–1 or incompatible scopes** requires separating claims or identifying the missing disambiguating evidence. **Abstention, inaccessible target or no result** is distinct from a ruling against the claim. A majority never substitutes for the evidence and never overrides a demonstrated counterexample. These rules also apply where the adjudicator overturns unanimous claims.
4. Record CONFIRMED when the scoped canonical text is supported. CORRECTED means the old wording needs a narrower, different or repaired claim. REMOVED_HALLUCINATION retires a spurious attribution or an unsupported invented record while retaining its provenance. UNVERIFIED_TAGGED preserves precisely what is unknown and which observation could settle it. Keep a second reader's signed-off revision in an appeal record, including the original ruling, the contrary evidence and affected pages. Here “signed-off” means dated editorial acceptance and no AI authorship credit.
5. A question may yield several scientific claims. Preserve the granular rulings and verdicts in the rationale, attach individual sources and edits, and classify the top-level row by the most material action required. Closely related findings in two questions share a canonical issue in the rationale. Keep both receipts, have exactly one question own each text replacement and cross-reference the owner in the other decision. Record dissent even when the old wording already matches the primary source.

## Working template for each question

| Field | Record |
|---|---|
| Question / evidence / edition | Domain, question ID, packet SHA-256 and source revision |
| Claim to resolve | Exact old text, wiki page, section, unit, time/population/target |
| Anonymous A | Supported/qualified/refuted/insufficient answer, method, cited locator, counterexample, scope and receipt SHA-256 |
| Anonymous B | Same fields |
| Anonymous C | Same fields |
| Conflict | Scope difference, contradicted fact, missing evidence or observed agreement |
| Evidence ruling | Controlling source with precise locator and date; reproduced check and limitations; adjudicator's explanation of rejected alternatives |
| Decision | One of four canonical statuses, remaining uncertainty, alias-specific dissent |
| Merge | For every edited page record its relative path, original SHA-256, unique old passage and exact new passage. Record downstream affected claims and any report/catalog edit in rationale. |
| Appeal | Dated challenge, evidence, original versus revised decision and changed pages |

The JSON equivalent is [decisions.template.json](decisions.template.json). An edit uses `{"page":"05-scientific-methodology-and-statistics.md","base_sha256":"<64 lowercase hex characters>","old":"<unique passage>","new":"<replacement>"}`. Read digests with `shasum -a 256 PATH` or `sha256sum PATH`. Use an empty edit list for an established text that already expresses the ruling. An unresolved ruling that changes a page includes the explicit uncertainty tag in its replacement. A dismissal or source withdrawal can delete the old passage with an empty replacement, while the arbitration log retains it.
