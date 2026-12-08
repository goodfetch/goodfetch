# The token-service and sensor-data adapters join the Private component, the wording list grows, and the framework takes no solving logic

ADR 0035 placed Goodfetch's own solving logic in the Private component. It kept the token-service and sensor-data adapters in the public framework, rated Medium, and asked for a review of the legal note before V1. That review answered the note's questions 1, 2, 4, 17 and 19 on 2026-11-30, from primary sources, in a private record. It found the following:

- **A public adapter is "a component, or part thereof".** An adapter whose only job is to forward a challenge to a solving service and inject the token it returns plausibly meets 17 U.S.C. §1201(a)(2)(A). An adapter to a sensor-data service is closer still: it produces the signals a bot-detection script checks.
- **The framework's other items stay where they are.** Fingerprint consistency, TLS impersonation, the Challenge solver Plugin kind, the Human pause and the typed stop are all outside the three prongs. That holds while they are built and described as consistency, privacy and testing, and never marketed as a way past a site's defences.
- **Marketing is its own prong.** It is in §1201(a)(2)(C), InfoSoc art. 6(2) and CPI L.335-3-1 II 4°. Both live cases turned on a provider's own words.

The owner took the review's proposals the same day.

## Decision

- **The adapters move.** The token-service adapters (CapSolver, 2Captcha, CapMonster) and the sensor-data adapters (such as Hyper Solutions) join the Private component. In ADR 0035's placement table, their row now reads "Private component".
  - No adapter had been written, so no code moves.
  - The public framework keeps the Challenge solver Plugin kind, the Human pause, block detection and the typed stop `challenge_unsolved`.
- **Step 4 of the ladder** runs only through a Challenge solver Plugin: the Private component, or a Plugin the user brings. A self-hoster without the Private component still keeps steps 4 and 5, through their own Plugin or a licensed copy.
- **The Proving ground's stand-ins stay public** (`proving-ground/src/solvers/`). They answer as the paid services' APIs do, on the Proving ground's own pages, and solve nothing. Any solver Plugin is tested against them, the Private component's included.
- **The wording list grows** (`wording.toml`, read by `xtask wording`). The terms land in a change of their own, since editing the list runs the whole workspace's Quick suite. The new terms:
  - "unblock", "unblocks", "unblocked" and "unblocking";
  - "CAPTCHA solver";
  - "avoid getting blocked", "never get blocked", "without getting blocked" and their variants;
  - "beat", "defeat", "evade" or "get past" followed by "bot detection", "bot protection" or "bot management";
  - "works on", "works against", "passes" or "beats" followed by a bot-detection or challenge vendor's name.

  A success rate against a named defence cannot be matched as a term, so the review before V1 reads each Product's stealth page for it. Neither Product describes a solver as anything but challenges on domains the user controls or may access, for testing and authorised automation.
- **"Unblocker" renamed to `remote_fetch_vendor`.** The legacy Plugin permission `unblocker` carried the word in its key and in the prose generated from it, against the glossary's `_Avoid_` rule. It is replaced in place under pre-release rules (ADR 0066) by `remote_fetch_vendor`, and `wording.toml` enforces `words = "unblock"` with `every_form = true` so `unblocker`, `unblockers`, and every form of `unblock` fail `xtask wording` across all published prose, contracts, schemas, skills, and package manifests.
- **No solving logic in contributions.** The contribution guide says the framework accepts no solving logic: no scripted challenge steps, no puzzle solving, no code that computes the sensor data a bot-detection script expects, and no adapter to a solving service. Maintainers close such a pull request and point to the rule. Such logic is written only for the Private component, by people under contract.
- **Session health stays Session health.** A crawl's Session pool still retires a Session whose error score crosses its threshold, and may open another at the next tier (ADRs 0035 and 0088). No text describes this as a way past a block, and the wording list holds that line. Where Goodfetch itself runs the engine, its own records add that a Session never rotates on a block or a challenge.
- **The legal note** left this repository: its branch was deleted on 2026-11-30, and the note is kept in a private record. ADRs 0084 and 0097 name it without a link.

## Considered Options

- **Keep the adapters public, as Crawlee and Spider publish theirs:** rejected. An adapter's only function is the solving service's function, and that others publish one shows only that they have not been sued yet.
- **Move the Proving ground's stand-ins with the adapters:** rejected. They solve nothing. Kept public, every solver Plugin is tested against the same pages.
- **Rewrite only the permission's prose and keep its key:** rejected. The key would still publish the word in every settings file, against the glossary's rule for identifiers.
- **Forbid the Session pool from retiring a blocked Session:** rejected. On a user's own engine it is Session health, which ADR 0035 rates Medium, and the risk sits in how it is described.

## Consequences

- **ADR 0035:** the placement table's adapter row, ladder step 4 and the wording policy's list change as above. Until `wording.toml` takes the new terms, the review before V1 reads for them by hand. The counsel review it asks for before V1 still reads both Products' stealth pages against the full list.
- **Recheck triggers:** ADR 0035's triggers stand. On 9 November 2026, *Google v. SerpApi* (N.D. Cal. 4:25-cv-10826, ECF 62) dismissed the amended §1201 claims with leave to amend, and the second amended complaint is due on 10 December 2026. A ruling on it, or on Oxylabs' motion in *Reddit v. SerpApi*, reopens the placement table.
- **Local Saved-identity vs. Goodfetch Cloud cookie-replay boundary (2026-12-08, [#4598](https://github.com/goodfetch/goodfetch/issues/4598)).** Following *Amazon v. Perplexity* (N.D. Cal. ECF 142, 2026-11-30), local user-directed browser automation retains a distinct legal boundary from cloud virtual browsers replaying third-party authenticated cookies after revocation. [ADR 0056](0056-a-login-is-brought-in-through-one-session-source-read-by-the-browser-that-owns-it.md) (with cross-referenced notes in [ADR 0035](0035-stealth-is-a-settable-catalog-led-by-a-goodfetch-built-chromium.md) and [ADR 0015](0015-secret-references-and-caller-held-run-keys.md)) therefore keeps local Collie and Foxhound Saved identities, `session.source` imports, and `age`-encrypted session export bundles unchanged on user-owned machines, while enforcing a default-deny boundary on Goodfetch Cloud virtual-browser authenticated cookie replay: Goodfetch Cloud permits authenticated sessions only via the customer's own local Browser host (keeping cookies on the user's device and egress on the user's network) or on domains with verified Tenant domain ownership or recorded written target-operator authorization, backed by a gateway-enforced revoked-domain kill switch with Cloud Audit log entries. Open-source Collie and Foxhound executables remain unmodified and tenant-agnostic (ADRs 0001, 0018, and 0096).
