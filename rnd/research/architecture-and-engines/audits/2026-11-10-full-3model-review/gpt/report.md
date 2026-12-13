# Goodfetch: ownership review of the code, decisions and plan

**Model:** Codex, GPT-6 as identified by this session.  
**Reasoning effort:** the runtime does not expose its configured level to the agent; I cannot truthfully supply a more specific value.  
**Reviewed commit:** `b4c35e5d57aa7f42aebfeab77433004032e1e362` (`b4c35e5d5`).  
**Date:** 10 November 2026, Europe/Paris.

`git fetch origin` completed before review; `origin/main` and checkout `HEAD` both resolved to that commit, so no review worktree or checkout movement was needed. Every Goodfetch source location in this report refers to that commit. Tracker evidence is a separately saved snapshot, not commit-pinned source. Four internal readers helped this one reviewer; none consulted another independent reviewer or an earlier review report.

This is a broad, source-based ownership review, **not a claim that every source line, every ADR paragraph, or every feature ticket has been exhaustively audited**. All 61 open specs received a disposition; all 157 direct tickets of the ten refactor specs were read in full. Source and ADR depth varies and is recorded in section 7. That is a material shortfall against the requested literal all-code/all-ADR reading, rather than a concealed assertion of completion. No build, test or benchmark ran.

## 1. Verdict and the ten findings that matter most

I would keep the one-engine/two-Product architecture, explicit composition, canonical Rust contracts, staged attempt writes, exact duplicate checking, typed failures and the move to owned Session/Page/browser state. They can support leading Products. I would not commit to the present order unchanged: common protocol liveness and attempt authority still have real defects; several proposed guarantees contradict their mechanisms; the public SDKs cannot yet exercise the promised browser/crawl object model; and no current-tree comparative measurement establishes a lead. My first objective would be a correct, resource-bounded ordinary Page program and a correct typed Crawl, backed by retained equal-work measurements. Then I would grow the complete feature set from those proven interfaces. Universal superiority is not a result this architecture, these documents, or the recorded historical figures establish.

Severity distinguishes a present code defect from a proposed design problem. “Verified” below means a source trace or a counterexample to the written contract, **not an executed reproduction**.

### F01 — RPC input admission can deadlock one Connection

At 256 long-lived `events.subscribe` calls waiting for credits, `rpc/connection.rs:662–675` disables the only frame reader. Later credits, cancellation, reverse-request replies and EOF cannot be processed. `rpc/stream.rs:43–51` and `events.rs:350–370` have no deadline that rescues those zero-credit streams.

Keep a progressing control/reply lane and bound application-call admission separately. External owner cancellation can recover; this is not an immortal engine-wide deadlock. Controls already decoded in the same batch may still run. Create a specific repair under #213.

Full locations:

- `crates/goodfetch-engine/src/rpc/connection.rs:94,662–675,1126–1183`
- `crates/goodfetch-engine/src/rpc/stream.rs:43–51`
- `crates/goodfetch-protocol/src/events.rs:179–191`

A fresh disproof attempt retained the scoped finding.

### F02 — Concurrent handlers can give an auxiliary Page another attempt’s authority

The normal initial browser open is task-local protected, but the fallback selects the most recent hand-over for the entire Run. A opens another Page after B’s hand-over and receives B’s Lease, Navigation gate and readers. That can apply the wrong lifetime and Label policy.

Bind one explicit attempt throughout. **#2288 already specifies the repair; do not duplicate it.**

Sources:

- `crates/foxhound/goodfetch-fetch-tier/src/tiers.rs:1860–1870,1947–1988`
- `crates/goodfetch-page/src/sessions.rs:608,617–623`

### F03 — An attempt panic bypasses settlement

`filter_map(Result::ok)` discards its join failure, while handler capacity, Session use and domain admission are released only through settlement of a returned Attempt. The live Run can stall after a panic.

**#2286 then #2285 already cover the needed typed, exactly-once ending.**

Source: `crates/foxhound/goodfetch-crawl/src/delivery.rs:493–500,1047,1318,1334,1385`. Ordinary cancellation has separate cleanup at `:459–462`.

### F04 — The last Politeness check fails open

A failed `started_at_send` transaction warns and returns success-shaped unit, then the driver fetches. Essential Storage failures have a separate safe-stop path, so this claim is specifically the other transaction/closed failures, not all disk errors.

Propagate a typed refusal and make the #2170/#2171 rewrite explicitly preserve fail-closed semantics.

Sources:

- `crates/foxhound/goodfetch-fetch-tier/src/gate.rs:296–306,783–784`
- `crates/foxhound/goodfetch-fetch-tier/src/chain.rs:266–268`
- `crates/goodfetch-engine/src/politeness.rs:668–711`
- `crates/goodfetch-engine/src/runs.rs:1794–1811`

### F05 — Planned replay identity can click the wrong entity

#865 permits a unique CSS fallback and compares role/name while ignoring landmark/text when those are present. Two `Buy` buttons exchange rows: the semantic rung remains ambiguous, positional CSS remains unique, and the wrong product’s button has the same fingerprint. A later generic Success check cannot undo that Effect.

Require persisted entity scope/identity and an oracle case for reordered identical controls in #601/#865.

#902 also needs a distinct extraction rule: when a changing field uses text fallback, its new value causes Drift; the role mapping is unspecified, so this price example is conditional, not a proved universal span behavior.

These are **unbuilt-spec defects**, not current Rust bugs.

Evidence: [#865](https://github.com/goodfetch/goodfetch/issues/865), [#902](https://github.com/goodfetch/goodfetch/issues/902), and #601’s `target` and `plan` decisions.

### F06 — #2196’s hard memory promise is unsatisfiable as written

One accepted 32 MiB body cannot fit a 16 MiB `all_bodies` budget. Counting downloaded chunks and withholding new Leases does not pause already admitted bodies or spill them, and #2194 explicitly defers spilling while promising oversized pages still crawl.

Choose a truthful soft admission threshold, or build bounded streaming/spill before advertising a hard cap. Keep #2195’s soft-bound design.

Evidence: #2194 Testing Decisions/Out of Scope and #2196 acceptance. No implementation defect asserted.

### F07 — #2171’s accepted timestamp reservation weakens Politeness without a bounded error

With a 1,000 ms delay and concurrency above one, reserve A at 0 and B at 1,000; delay A before its send path until 990; B reaches its send path at 1,000 before either outcome. The gap is 10 ms.

Reopen this **already owner-accepted tradeoff**, retain actual send-start eligibility arbitration, and prove the delayed-before-send case. This concerns logical send authorization, not remote packet-arrival spacing.

Current recheck:

- `crates/foxhound/goodfetch-frontier/src/politeness.rs:614–679`
- Called by `crates/foxhound/goodfetch-fetch-tier/src/gate.rs:287–308`

Arithmetic and issue text are saved; no timed experiment ran.

### F08 — A TypeScript writer failure can strand the first Connection

`#write` discards writable rejections; automatic transport-failure rejection depends on the readable ending. An allowed uncoupled transport can reject writes and leave reading open, so even `hello` never finishes.

Treat writer failure as terminal and causal, without retrying an Effect; extend #606/#609.

Sources:

- `sdks/typescript/collie-client/src/rpc.ts:104–117,150–174`
- `sdks/typescript/collie-client/src/client-connection.ts:136–147,211–217`
- Actual public route: `sdks/typescript/collie/src/collie.ts:108–115`

A fresh disproof attempt confirmed no owning handshake deadline. Explicit abort or an actual readable end can still settle ordinary pending calls.

### F09 — The merge gate can have two lock owners

A creates the lock directory and pauses before publishing its pid. B treats the missing pid as stale, deletes/recreates the directory, and both then publish and proceed. Both can force-checkout/clean the same worktree.

Use a process-held lock or atomic owner publication; create a dedicated correctness repair under #130.

Sources:

- `ci/gate-worktree.sh:46–53,87–105,113–119`
- `ci/merge-pr.sh:173–175`

The caller’s traps do not remove this interleaving. A fresh challenge retained it.

### F10 — CDP’s count bounds do not establish a safe memory bound

One frame may be 256 MiB and one subscription can retain 4,096 distinct parsed events. `Arc` shares one event between readers; it does not bound the sum of distinct events.

Add byte quotas and explicit oversized-event/overflow semantics to #2264/#2302.

Sources:

- `crates/goodfetch-cdp/src/framing.rs:13`
- `crates/goodfetch-cdp/src/connection.rs:40–44,329–330,509–512,538`

The constants permit 1 TiB of raw-message capacity arithmetically; that is **not measured RSS or proof of a reachable 1 TiB allocation**. Large retained events are the relevant mechanism to prove with controlled fixtures.

## 2. The code and decisions, area by area

### Architecture I would keep

**One engine with explicit Product composition is right.** The engine consumes a Composition and derives handlers, stores, providers and gates from it:

- `crates/goodfetch-engine/src/engine.rs:117–143`
- `crates/goodfetch-engine/src/composition.rs:477–499,522–576`

Keep Foxhound containing Collie and enforce the dependency direction. A second engine would duplicate the hardest ownership and cancellation rules. The seven Foxhound crate manifests and the root workspace boundary are inventoried in `evidence/package-inventory.tsv`.

**Canonical contracts and projections are right.** The Rust-first codegen entry projects separate Product outputs: `xtask/src/codegen.rs:1–35,100–126`.

The intended benefit is coordinated operations, errors and settings, not a claim that generation proves every SDK semantics. Keep unknown result information and declared error codes; runtime validation of every engine response is intentionally not the SDK contract. Do not add a second independent type owner to fix a projection error.

**Owners, staged effects and one driver per varying implementation are right.** Child tokens and tracked task termination are explicit:

- `crates/goodfetch-engine/src/tasks.rs:79–88,117–123,286–292,321–335`

Dataset writes stage validated/masked Records under the transaction:

- `crates/foxhound/goodfetch-dataset/src/records.rs:95–146`

Driver-owned redirect/body/failure semantics are preferable to repeating them in each transport. ADRs 0038, 0127–0129 and 0146 therefore point in the right direction. Their presence does not prove all code follows them: F01–F04 are concrete counterexamples at lifecycle boundaries.

### Engine, Run state, protocol and Secrets

Keep the Run-state writer’s savepoints and explicit storage failure signaling:

- `crates/goodfetch-engine/src/run_state.rs:1301–1323,1369–1392`
- Run watcher: `crates/goodfetch-engine/src/runs.rs:1794–1811`

They disprove the tempting but false generalization that every failed outcome write is silently ignored. Other generic SQLite/Fenced/Closed paths still deserve a precise fault trace; I have not promoted all of them into demonstrated lost-data findings.

The pending reverse-request map has another lifetime gap: cancellation sends a notice without retiring the entry, and a late handler waiter may end when its Run ends while its Connection survives.

Sources:

- `crates/goodfetch-engine/src/rpc/connection.rs:607,825,828–854`
- `crates/goodfetch-engine/src/client.rs:192–194`
- `crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs:1535–1538,1560–1578`

**F11:** distinguish intentional waiting for a late lease-checked reply from abandonment; bound/retire the latter. A bounded outgoing mailbox does not bound already-sent pending requests.

I support ADR 0145 and #2255’s narrowing of the Run handle, particularly moving slow start/resume work outside the registry loop. Keep their simultaneous-start/stop/drain model proof. Resolve #2299 before rewriting callers.

“Read-only identity” must be described honestly: a TaskOwner can start or cancel work:

- `crates/goodfetch-engine/src/tasks.rs:93–107,260–292`

Immutable fields holding effectful handles are not a security capability boundary. Keep run identity small, put the governor, charging, stores and reporting in their owner modules, and keep staging tied to an attempt.

**F16:** finish #2168/#2169’s explicit unresolved consistency decisions before implementation:

- Acknowledged writes versus file readers.
- Collie’s crash charging/reclaim.
- Bounds/Scope/Payload/seed/sitemap state.
- Budget zero versus amortized batching counts.

Recommendation: control reads see the actor’s acknowledged generation; committed Record visibility follows its declared durability/visibility contract; crash loss and reclaim never arise from an undocumented shortcut. Budget zero gets truthful file-first counts instead of pretending to meet memory-batch counts.

Secrets have real sound boundaries:

- One driver/provider contract and typed redacted errors: `crates/goodfetch-engine/src/secrets.rs:64–142`.
- Per-Run configuration/masking: `secrets.rs:518–546,575–583`.
- Bounded provider endpoint responses: `crates/goodfetch-engine/src/secret_endpoint.rs:28–30,82–93`.
- Separately classified configured endpoints.

Keep these. A private configured provider address is not evidence that an arbitrary page target bypasses egress. Detailed provider/OS behavior, filesystem permissions, complete sandbox confinement and all egress combinations were not independently proved here.

**F27:** tracking a task is not supervising a panic: the ordinary spawn drops its JoinHandle:

- `crates/goodfetch-engine/src/tasks.rs:102–108`

#2285 is about attempts, and #2255 explicitly excludes actor/delivery-loop panic. Decide the owner-task failure contract: terminal observable Run failure with cleanup/recovery, or engine failure with explicit reconciliation. An owner must not disappear silently while its children wait.

### Crawl, Frontier, fetch tiers and pools

Keep exact duplicate identity, typed scope refusals and atomic redirect identity updates:

- `crates/foxhound/goodfetch-frontier/src/identity.rs:509–568,609–636`

The new full-identity choice in #2169 correctly rejects calling a finite fingerprint equality “exact.” The 95 B/URL figure must remain tied to its benchmark’s identity lengths and pending state, not a promise for arbitrarily long URL/Payload inputs.

**F17:** learning’s growing evidence is a real scaling mechanism, not a measured speed number: it collects historical residues/pairs and rereads them:

- `crates/foxhound/goodfetch-frontier/src/rules.rs:911–929,995–1031,1108–1124,1151–1163`

#2287 already addresses it. Keep its bound and the ability to notice later contradictions. An index alone cannot fix an unbounded result set.

**F18:** admission still invokes evidence recording unconditionally:

- `crates/foxhound/goodfetch-frontier/src/admit.rs:233`
- `crates/foxhound/goodfetch-frontier/src/rules.rs:589–598,641–646`

Integer query parameters therefore cause learning writes even with learning disabled. #2169 explicitly recognizes this missing gate. Its off-state proof must use query-bearing URLs; an all-path fixture cannot establish zero evidence work.

The HTTP driver already judges content type before reading, bounds bytes while reading, checks decoded failures and uses a whole navigation deadline:

- `crates/foxhound/goodfetch-fetch-tier/src/driver.rs:595–705,744–856`

I found no basis to call that path “unbounded decompression.” Its errors and decoding policy should remain shared across tiers. The hidden hop-page seam preserves browser cookie/fingerprint behavior:

- `crates/foxhound/goodfetch-fetch-tier/src/page_value.rs:145–173`

#2294’s reuse follows Page ownership, rather than bypassing it.

The Session pool currently grows eagerly until its maximum:

- `crates/foxhound/goodfetch-session-pool/src/pool.rs:288–337`

#2178 changes behavior and therefore needs an explicit fresh-identity requirement on escalation. Affinity may choose only among eligible identities. Keep one Session as one browsing identity; do not swap cookie jars through concurrently shared contexts in pursuit of a smaller process count.

### Pages, browsers and CDP

ADR 0146’s ownership repair is justified. Keep a Page reader that does not block the connection, own page/Session/browser teardown separately, and replace request-owned state when a physical page is reused.

Current CDP dispatch sends only to matching sessions:

- `crates/goodfetch-cdp/src/connection.rs:522–549`

Claiming every subscription receives every session’s event would be false. The present scan/lock and multiple readers are still unnecessary work for the planned indexed owner model.

Browser placement currently walks memory while opening a page:

- `crates/goodfetch-page/src/pool.rs:564–619`

#2179 correctly consumes the governor’s existing samples. Keep #2177’s scripted launcher and #2263’s counters so actor ownership does not silently add multiple hops per read/action. Measure actual action latency as well as commands: a count ceiling alone does not bound scheduler delay.

**F19:** #2182’s Spare pages retain governor permits, but its unresolved `RunShare::waits` signal sees only one Run. Define engine-wide reclaimable-spare signaling and a two-Run progress test.

**F20:** decide what `spare_page: live` permits the old document to do while idle. A fresh Page ID stops stale Client calls, not a site’s timers or network activity. `blank` and `live` should describe this tradeoff and be measured. I would select blank when “no old-document background work” is the guarantee; I would not prescribe a generic freeze, whose visibility problems ADR 0143 already records. Reuse is unbuilt, so these are design decisions, not claims of an observed current reuse leak.

Do not design Firefox/WebKit as CDP transports. ADR 0146 already corrects that error: keep a concrete narrow browser-driver interface, and shape the multi-backend trait with #739’s real second driver. Chromium raw CDP, a Lent page and a Borrowed browser retain their explicitly different guard/ownership guarantees.

### Extraction, Clean-up rules, Datasets and SQL

Demand-planned formats and one-tree readers are sound:

- `crates/goodfetch-extractor/src/formats.rs:112–123,196–235`
- `crates/goodfetch-extractor/src/plan.rs` — Reader/Plan interfaces.

Returning no Main content rather than silently substituting the whole page preserves meaning. Keep #2185’s equivalence proof for indexed Clean-up rules and #2186’s generic-hide/per-URL fallback; host caching cannot assume a URL-dependent policy is host-invariant.

**F25:** pair #2191’s speed with #818’s already-planned WebMainBench quality evidence and #2136’s equal extraction work. #2190’s single-attempt option must expose changed fallback/quality, preserving the existing retry choice.

Static accessibility approximations on HTTP documents need a declared fidelity boundary and escalation, rather than treating “no layout” as proof of every browser accessible-name result (#603/#1097). I have not independently reimplemented the accessibility standard in this review.

Production Export paginates and makes the required table-column passes:

- `crates/foxhound/goodfetch-dataset/src/pipeline.rs:25–157`

The corpus/benchmark helper’s whole Vec is not proof that production exports retain the entire Dataset. Keep staged sequence assignment, masking and schema checks; #1897 already owns the per-Record copy/lookups.

SQL is correctly on Foxhound’s side and has read-only openers, limits and interrupt-on-drop:

- `crates/foxhound/goodfetch-sql-tab/src/lib.rs:63–136`

The complete DuckDB sandbox/C boundary was not audited.

### SDKs, CLI, MCP and package surfaces

The gap is an absent **Product SDK API**, not an absent generated wire catalog.

TypeScript explicitly says Page/Session/Locator remain future types:

- `sdks/typescript/collie-client/src/index.ts:1–5,13–35`

The Python package roots expose docstrings without runtime exports:

- `sdks/python/collie-client/src/goodfetch_collie_client/__init__.py:1–6`
- `sdks/python/foxhound/src/goodfetch_foxhound/__init__.py:1–5`

The Rust Collie library exports composition/artifacts instead of that object API:

- `crates/goodfetch-collie/src/lib.rs:16–24`

**F13:** bring a complete ordinary Page flow and typed Crawl flow forward through existing #604–#611 tickets after their ownership prerequisites. Add cancellation/error/cleanup cases before seven integrations project an unfinished runtime.

Existing TypeScript Run close-before-abort/finally-forget ownership is coherent:

- `sdks/typescript/collie-client/src/run.ts:100–112`

As is closing Runs before the Connection:

- `sdks/typescript/collie-client/src/client-connection.ts:281–295`

Known and unknown error codes retain their typed grouping:

- `sdks/typescript/collie-client/src/errors.ts:27–51`
- `sdks/typescript/collie-client/src/goodfetch-error.ts:23–57`

Preserve these while repairing F08.

**F14:** `sdks/typescript/collie-client/src/framing.ts:100–114` copies each accumulated prefix plus the new chunk and copies the remainder again; fixed-size fragments of one long frame therefore produce quadratic copying.

`sdks/typescript/collie-client/src/rpc.ts:61–62,104–116,150–154` has no bound on pending calls or queued write bytes.

Existing Key-value Base64 transfer, at `client-connection.ts:115–134`, makes large frames a current path. Use bounded call/byte admission and linear accumulation, with explicit overflow/failure.

**F15:** a silent executable also strands initial hello without any broken write:

- `sdks/typescript/collie/src/collie.ts:21–31,58–74`
- `sdks/typescript/collie-client/src/client-connection.ts:211–217`

#1259/#606/#609 already plan connect timeout/cancellation; land them in the first usable flow.

Keep CLI/MCP projections from the same catalog, model/person distinctions and eventual conformance through real platform clients. This review did not prove the complete current MCP server or every adapter end to end; several are planned, not yet a verified alternative to browser-use/Stagehand.

ADR 0137 and #1749 already remove the bundled Console. Preserve required person operations through #1937, then remove the obsolete UI path rather than extending it during each domain refactor.

Kennel remains its own workspace/tool: its manifest depends on protocol/platform/client pieces rather than an engine library:

- `kennel/crates/goodfetch-kennel/Cargo.toml:1–29`

Its UI/platform branches were inventoried, not fully audited.

### Test infrastructure, xtask, CI and measurements

The independent Proving ground oracle, Scripted engine and shared result constructors are valuable.

The conformance writer checks declared suite/case/capability/host and accounts for missing cases:

- `crates/goodfetch-conformance/src/writer.rs:55–121`

The Scripted engine rejects unused script steps and checks actual messages:

- `crates/goodfetch-test-support/src/player.rs:46–76,100–157`

Keep these seams. Their existence is not evidence that a planned scenario currently passes.

`goodfetch-recording-gate`, `goodfetch-test-client`, `goodfetch-stub-gateway`, `goodfetch-counted-work` and `goodfetch-workspace-hack` are in the inventories; only selected interfaces and callers, not all helper branches, were traced.

Exact-head gating is the right intent:

- `ci/merge-pr.sh:138–167,345–348`

It is undermined under concurrency by F09’s publication race.

Keep the module/dependency checks:

- `xtask/src/modules.rs:67–129`

But do not confuse an acyclic allowed graph with good responsibility boundaries or complete macro/reference resolution.

**F12/F23:** `ci/perf-reference.toml:1–8` contains no pinned revision.

`TESTING.md:1441–1486` records, among others, allocation/body ratio 234.45 and Spider instruction ratio 22.799 from older work; #2281 says no reading exists at today’s main. Those figures justify investigation, not a claim about this commit’s speed.

The absent `ci/performance-target-gaps.toml` was also observed; #1931–#1933 are explicitly unfinished. Do not treat merged optimization code as accepted performance.

**F21/F22:** keep #2199/#2200’s measured allocator/thread mechanisms and the new separate analysis threads. Take #2202’s static-PIE/ASLR verification independently of a memory win. Expand #2203’s raw-only training to representative startup, TLS/HTTP2, extraction and browser work, validating separate held-out workloads and both Products.

No current executable was inspected, so the historical ET_EXEC statement is not a fresh artifact finding.

**F29:** #1749 still tells agents every removal ticket gets a full gate, whereas current `AGENTS.md:38–41` and `ci/merge-pr.sh:250–287` encode the owner’s later quick/finished-spec policy. Refresh the instruction; this report proposes no silent policy reversal.

## 3. The specs and tickets

### Tracker coverage and what the numbers mean

The saved open dump has **1,439 issues, including 61 `Spec:` issues**.

The ten refactor specs’ native direct subissues total **157: 42 closed, 115 open**. All 157 bodies were read across the readers and root.

Direct subissue metadata was also fetched for all 61 specs without pagination omissions; there are 1,555 direct subissue memberships including closed work. Memberships are not a count of distinct open implementation tasks.

The 157-ticket native dependency snapshot has 217 edges to open blockers and no cycle within the captured graph. External blockers were recorded; their transitive graph was not fully certified. In particular, do not infer “acyclic everywhere” from this bounded audit.

The graph, raw issue bodies, and per-spec disposition TSVs are under `evidence/` and `notes/`. Searches used bodies, not titles, before the specific absence claims in the findings.

### Refactor ticket shape

- **#1577: keep the closed cuts and finish #1931–#1933’s evidence.** Do not reopen superseded closed tickets merely because their original text predates changed decisions. A merged implementation and a measured acceptance are separate facts.
- **#1838: keep its owner-specific repairs.** #2133/#2134, #1886/#1888 and #1890/#1898 are coherent prerequisites; Page/CDP cuts follow #2256. #2289 should use the actual post-change profile. SDK framing is expressly outside this spec, so extending #606/#609 is necessary.
- **#2138: keep exact memory-first state, write-behind and the early actor-overhead experiment.** The admission split #2243–#2246/#2167 is justified. Keep #2286 before #2285; settle F07 and F16 before starting #2171/#2168/#2169. #2287 bounds evidence before #2169. Do not force exactness, no reads, tiny fixed fingerprints and arbitrary-size identities into one impossible representation.
- **#2255: keep the split identity/charging/powers tickets #2257/#2297/#2298.** Resolve #2299 now. #2258’s slow-start concurrency proof is distinct from moving signatures; #2259–#2262 must remove the broad handle, not leave a service locator under a new name.
- **#2256: keep one owner/reader and narrow concrete browser primitives.** #2263’s counters before the move, #2264’s event routing, #2273–#2278’s owner tree/removal and #2279’s end acceptance are sensible slices. Extend #2264/#2302 with F10 bytes. Preserve #2300/#2303’s exact before/after commits.
- **#2139: keep the eight-ticket shape.** #2177 test seam; #2178 on-demand identities; #2179 sampled recycling; #2180 cache verification; #2181 off-path close; #2182 request-safe reuse; #2294 hop reuse; #2183 acceptance. Resolve fresh-identity escalation, cross-Run spare reclamation and live-document idle work before calling reuse complete.
- **#2164: keep its ten tickets.** #2136 equalizes extraction; #2184 measures; #2185/#2186 index/cache with semantic proof; #2187–#2189 stream/reduce handoffs; #2190 exposes fallback policy; #2288 repairs attempt authority. Pair #2191 with #818 quality, not speed alone.
- **#2194: keep #2195 and #2197; change #2196 first.** Its three-ticket size is reasonable; its hard-cap contract is not. Pending body bytes also exclude parse/tree amplification and therefore cannot be sold as a total analysis-memory cap.
- **#2165: keep all eight, with separate security and tuning acceptance.** #2200’s thread/pool correction invalidates carrying forward an old combined memory estimate unmeasured. #2201 must establish the shipped profile, page-cache state and sizes; #2203 must not overfit raw crawl; #2208 must prove real allocator override rather than equating the research shim with the Cargo feature.
- **#2212: keep #2213 first and the five Rust arms.** #2281 is baseline evidence, #2282 builds a browser cell, #2300/#2303 read particular commits. Preserve that distinction. #2283/#2284 improve realism. Reuse #180/#181 for Colly/self-hosted Firecrawl where the refactor claim includes them, and label unsupported cells. Keep #2099’s dev-profile path repair separate from timing claims.

### Per-spec disposition

“Keep” preserves intended capabilities; “reorder” changes what is proved first. The feature-spec bodies and non-refactor tickets were structurally reviewed and sampled, not all semantically read in full.

The table’s attached counts come from native direct membership at capture time. Multipart spec issues remain one conceptual contract; their numbering is not a reason to duplicate ownership or declare an entire part independently usable.

| Spec | Attached open/total | Disposition | Reason and tickets |
|---|---:|---|---|
| #130 — Repository, CI and release | 31/51 | Keep; change; split | Keep canonical codegen and exact-head gates; fix lock initialization race as dedicated correctness work; reconcile old review and CI wording with current owner policy. Tickets: create gate-lock publication ticket; #132. |
| #152 — Proving ground and conformance | 27/45 | Keep; extend measurements | Preserve independent oracle and same-work rejection; distinguish browser, crawl and AI proof; promote real SDK comparative evidence before leadership claims. Tickets: #186, #2049, #2282, #2300, #2303. |
| #213 — Engine runtime | 49/69 | Keep; change; reorder | Keep explicit runtime ownership and one protocol; repair saturated control-lane and reverse-request retirement before adding consumers; prove single-engine SDK lifecycle before group breadth. Tickets: create RPC control saturation/retirement; #1274, #2258. |
| #325 — Test infrastructure, part 1 | 14/37 | Keep | Keep per-test isolation, seeded dependencies, model and crash tooling, and derived result outcomes; make them serve complete SDK user programs. Tickets: #329, #350, #362. |
| #326 — Test infrastructure, part 2 | 23/46 | Keep; change | Keep Scripted engine and Client conformance; remove Console-only harness with its removal; add independent writer-failure, bounded-queue and split-frame cases. Tickets: #1749, #394, #396, #399, #401. |
| #327 — Test infrastructure, part 3 | 35/54 | Keep; reorder | Retain hostile-input, skew/corpus, primitive-count and native artifact verification; treat a harness specification separately from results. Tickets: #1931, #1932, #1933. |
| #563 — Security and egress, Collie, part 1 | 12/21 | Keep | Keep default-on egress and secret-boundary controls with explicit off provenance; judge bypasses by complete callers, not configuration presence. Tickets: #622, #617. |
| #564 — Security and egress, Collie, part 2 | 42/57 | Keep; change | Keep shared Secret/egress drivers and provider interfaces; update person-only/Console references to Client operations and test supported real provider credential modes. Tickets: #1937, #1943. |
| #565 — Security and egress, Foxhound | 21/24 | Keep; change | Keep per-hop policy and staged handler writes; use typed failures and memory-first authority consistently, avoiding a second policy rule. Tickets: #2286, #2244, #2167. |
| #576 — Site access, Collie, part 1 | 5/5 | Keep; build a small usable Page path sooner | User stories are a coherent page API, but consumers need actual Page/Locator objects to validate ergonomics. Prioritize #721/#724/#722 once owners are stable; #703 must preserve event failure/credit semantics. |
| #577 — Site access, Collie, part 2 | 50/67 | Keep; reorder and split by runnable behavior | Huge implementation shard of one spec, not 47 independent feature goals. Ownership #2256 first; #739 adds the second backend only after concrete primitives are proven. Sources/imports #735–#745, lending #749/#750 and Browser host #753–#756 need separate complete usage flows. Keep #2293 as a Windows blocker, not a Linux-speed footnote. |
| #578 — Site access, Collie, part 3 | 1/1 | Keep with #576/#577 | Same spec’s settings/tests shard; do not build it as independent architecture. #728 must prove off states and invalid scope, not duplicate another Session resolution path. |
| #579 — Site access, Foxhound | 36/48 | Keep; change attempt binding | The attempt-authority finding is already #2288. Prioritize #763 correctness and #769/#768 cross-tier cookies/choice before paid-access capability #779–#781. That is evidence/dependency order, not implementation-expense reasoning. |
| #580 — Collection, Collie | 24/33 | Keep; reorder quality proof | Keep shared formats/cache/WARC/Key-value substrate. Bring #818’s extraction-quality reading alongside #2191 speed, and #807’s virtualized-list oracle before claiming Collection completeness. Cache privacy #795 precedes browser-cache interception #796 and replay #799. |
| #581 — Collection, Foxhound, part 1 | 20/50 | Keep; delay distributed claims until local invariants are proved | Domain scope #840, atomic staged writes #869, robots/use signals #883 and revisitable outcomes should precede #1111 distributed handoff. Continuous crawl #1836 should consume the same Frontier and no independent scheduler authority. |
| #582 — Collection, Foxhound, part 2 | 47/53 | Split/reorder; keep promised destinations | One issue is a Collection/Sink/export implementation shard. Finish SQLite delivery tracer #1121, crash/fencing #1173 and common write modes #1133/probes #1128 before broad destination families #1156–#1200. Destination breadth is not proof of correctness, and does not establish crawling leadership. No feature cut proposed. |
| #583 — Self-hosted deployment and operations, Collie | 24/26 | Keep; change; reorder | Keep tested sandbox-on target templates; refresh obsolete Console/account ownership and prove simplest supported direct deployment before group/edge breadth. Tickets: #1937, #1943. |
| #584 — Self-hosted deployment and operations, Foxhound | 10/10 | Keep; reorder | Keep shared template projection and safe upgrades; run distributed deployment after one-engine crawl and SDK behavior is proved. Tickets: #583, #2173. |
| #586 — Cloud-readiness contracts, Collie | 24/25 | Keep; change; reorder | Keep unmodified-engine protocol conformance; replace Console and Stub-gateway screen assumptions after ADR 0137; do not delay first public SDK path for future cloud completeness. Tickets: #1749, #1937. |
| #587 — Cloud-readiness contracts, Foxhound | 11/11 | Keep; change; reorder | Keep epoch/data-forwarding semantics; update obsolete Console assumptions and put partitioned gateway routing after public local behavior; prove saturated callback/control progress. Tickets: #586; create RPC control saturation. |
| #588 — Scheduling, Collie, part 1 | 20/20 | Keep; change; reorder | Keep occurrence idempotency, DST, overlap and catch-up; update Console surface lists; build publicly usable Run/Recipe starts before recurring orchestration. Tickets: #1937, #589. |
| #589 — Scheduling, Collie, part 2 | 6/6 | Keep; change | Keep transactional schedule mutations and authoritative store; replace obsolete area-12 screen ownership with current Client operations. Tickets: #1937, #588. |
| #590 — Scheduling, Foxhound | 7/7 | Keep; reorder | Keep complete-only soft deletion and cause-aware changes; make Dataset change tracking usable without requiring scheduling first. Tickets: #588, #589. |
| #594 — Site access, Collie, state tables | 0/1 | Keep | Explicit Session/Page tables are useful. #2256 changes owner, not semantics, except approved event-loss close and later Spare lifecycle #2182. Update that table with those events exactly once. |
| #595 — Plugin protocol, Collie, part 1 | 0/0 | Keep; split; reorder | Keep narrow extension primitives; separate trusted program handlers from untrusted process distribution/confinement and do not block first SDK on all 11 kinds plus OCI index. Tickets: #596, #597. |
| #596 — Plugin protocol, Collie, part 2 | 56/56 | Keep; change | Keep separate callback credits and confinement refusal; add saturated control/reply proof and refresh Console approval references. Tickets: #595, #1937; create RPC control saturation. |
| #597 — Plugin protocol, Foxhound | 15/15 | Keep; reorder | Keep driver-owned per-hop policy and guarantee probes; prove program fetch/Sink handlers before bridge/container/registry breadth. Tickets: #595, #596. |
| #598 — Stealth and Challenge solving, Collie, part 1 | 15/16 | Keep; reorder around reproducible Access evidence | Treat with #599 as one spec. #925/#933/#949/#969 need known pinned binaries and oracle/server observations, not stealth marketing. #1114 should report controls/false blocks/build age; do not extrapolate one lab site to universal access. |
| #599 — Stealth and Challenge solving, Collie, part 2 | 31/34 | Keep with #598; preserve errors and privacy | The state-machine ladder #1058, classified proxy-vs-site failures #871 and bounded service stand-ins #1080/#1086 are substantive. Broad identity modes must not outrun #1118 controls and version currency #1028. |
| #600 — Stealth and Challenge solving, Foxhound | 15/19 | Keep after Collie’s access contracts | Pool escalation #1137/#1141 and identities #1170/#1175/#1178 must consume one Block/identity model. Prioritize mixed-tier/session fidelity and limits over a list of provider adapters. Measure crawl families #1197/#1201, including strict same-work checks. |
| #601 — AI and agent, Collie, part 1 | 27/27 | Keep; change target semantics | Separate action-entity identity from variable extraction-value shape. #865 fingerprints can accept the wrong repeated Buy control; changing values can cause Drift when text fallback is used in #902. Keep grounded extraction, caller Success checks and model-free replay. Tickets: #865, #893, #902, #858. |
| #602 — AI and agent, Collie, part 2 | 25/25 | Keep; split proof | Prove ordinary verbs and safe deterministic replay independently of Agent, Code mode and provider breadth; update stale Console dependencies to person Clients. Keep declared Usage and driver-owned retries. Tickets: #865, #893, #902, #998. |
| #603 — AI and agent, Foxhound | 9/9 | Keep; change cross-tier equivalence | Unify handler AI with the attempt-bound Page and repair variable-value fingerprints; distinguish static accessibility approximation from browser semantics, with explicit escalation on unsupported reads. Tickets: #1097, #902, #1969. |
| #604 — Client surfaces, Collie, part 1 | 1/1 | Keep; reorder | Bring usable Page/Session/Locator object path and connect deadlines into first complete SDK slice; preserve all intended behavior. Tickets: #1259, #1266, #1267. |
| #605 — Client surfaces, Collie, part 2 | 14/14 | Keep; reorder | Bring borrowing, CLI/MCP and tested examples through proven runtime; broad workflow integrations follow first usable browser program. Tickets: #1266, #1356, #1301. |
| #606 — Client surfaces, Collie, part 3 | 37/38 | Keep; change | Make half-close failure, writer backpressure, outstanding-call bounds and frame accumulation explicit runtime contracts. Tickets: #1218, #1221, #1223, #1259, #1266. |
| #607 — Client surfaces, Collie, part 4 | 54/54 | Keep; split acceptance | Prove ordinary Page automation independently of AI orchestration while retaining complete final surface; refresh Stagehand v4 comparison. Tickets: #1301, #1248, #2049. |
| #608 — Client surfaces, Collie, part 5 | 52/57 | Keep; reorder | Establish generated browser CLI/MCP flow before integration breadth; preserve person-only exclusions and shared runtime security. Tickets: #1400, #1356. |
| #609 — Client surfaces, Collie, part 6 | 13/13 | Keep; extend tests | Add writer-only failure, silent hello, bounded send queue and large split-frame tests; retain real executable and packed-install evidence. Tickets: #1259, #1266, #1267, #1301. |
| #610 — Client surfaces, Foxhound, part 1 | 8/8 | Keep; reorder | Deliver one typed Crawl with two Labels, validated Records and cancel/resume early; keep all later surface features. Tickets: #1484, #1489, #1504. |
| #611 — Client surfaces, Foxhound, part 2 | 64/67 | Keep; split acceptance | Separate complete Crawl/handler/Dataset behavior from adapter breadth and measure handler round trips, not only code-free crawl. Tickets: #1484, #1489, #1504. |
| #1577 — Optimization pass, ADR 0138 | 3/42 | Keep closing evidence | Keep measured acceptance #1931–#1933; distinguish landed cuts from comparative leadership and accepted exceptions; do not reopen superseded closed work by title alone. |
| #1749 — Take the Console out of both Products and the engine | 8/8 | Keep; reorder; update | Perform owner-decided Console removal before new surface generation and avoid reworking obsolete Console state; update old per-ticket full-gate sentence. Tickets: #1750–#1757. |
| #1836 — Continuous crawl, Foxhound | 21/21 | Keep; reorder after local memory/attempt correctness | Valuable fresh-data capability with fixed/adaptive revisit, conditional requests, feeds and bounded retention. #1839/#1841 first, then retries #1843 and source fairness #1847; #1867 run-file boundedness before long-running deployment claims; #1878 handoff only after ordinary revisit semantics. |
| #1838 — Shared paths at their Cost contracts, ADR 0140 | 25/27 | Keep; partition by owners | Keep cheap path cuts and charging/store ownership; finish Page/CDP cuts against new Page owners; SDK framing explicitly remains outside this spec. Tickets: #2133, #2134, #1886, #1888, #1890, #1892, #1894, #1895, #1898, #2071, #2289. |
| #1937 — A person acts through a Client, with no Console | 50/50 | Keep; reorder | Keep person operations without bundled UI; build pause/approval/reconciliation with first relevant workflows, then accounts/passkeys/group propagation. Tickets: #1749, #1943. |
| #1943 — Client relay, allowed origins and a check bound to a key | 18/18 | Keep; reorder | Keep secure remote-access constraints; place optional relay and foreign-origin pairing after one usable public Product and direct remote-transport proof. Tickets: #1937, #1642, #1946. |
| #1957 — Attended Sessions | 12/12 | Keep; change integration proof | Full spec read. Existing #1958–#1968 already slice turn ownership, stop, privacy, reconnect and restart; no missing-ticket claim. Integrate with #2256’s Page/Session owners, and explicitly test input drain before person’s first input across two Pages, held-modifier cleanup and dropped model calls. The spec honestly allows a program’s evaluate and physical headful input outside guarantees: make that limit visible. |
| #1969 — A crawl drafted from a prompt, surveyed and checked by the engine | 9/9 | Keep; pair coverage with oracle accuracy | Full spec read. #1972/#1973 field ladder has no value fingerprint and therefore does not fix #865/#902 compiled-extract fingerprint conflict. #1974’s held-out check and #1976 no-model crawl are valuable; report `checked` as coverage only, never semantic accuracy. Keep #1712’s choice-quality evaluation alongside it. |
| #1978 — Evaluations for the Building conversation | 17/17 | Keep; change ordering | Run the five non-conversation evaluation jobs through the same driver before Building-conversation breadth; keep false-success stops, held-out tasks, task-clustered intervals and refusal to spend. No live-model default is proved by scripted tests. Tickets: #1980, #1712, #1716. |
| #1995 — Working copies of Recipes, merged live by a CRDT | 12/12 | Separate optional authoring concern; keep guarantees | Keep collaborative Recipe data where the owner chose to host it, but isolate CRDT storage/merge lifecycle from Run execution. Preserve process confinement, authenticated authors and save-time validation; do not make core Crawl/Page usability depend on live collaborative authoring. Tickets: #1689, #1663, #1667. |
| #2006 — Building conversation and outside agents | 18/18 | Reorder; separate authoring driver | Keep proposal-only model rights, human acceptance and explicit AI turn; deliver ordinary Page/typed Crawl and verified act/extract first. Keep conversation orchestration optional through the public catalog rather than another authority over execution. Tickets: #1697, #1707, #1710, #1715, #1716. |
| #2023 — Host gate | 13/13 | Keep; reorder | Keep Host gate as a distinct host-wide enforcement seam; prove absent no-op path and saturated callback progress alongside first deployment, not as first SDK blocker. Tickets: #2034; create RPC control saturation. |
| #2138 — Memory-first Run state, ADR 0142 | 17/17 | Keep; change; decide | Keep exact memory-first state and early actor 1% comparison; settle read-your-writes, reclaim, memory-zero and remaining authoritative state; reopen reserved-send tradeoff; repair at-send fail-open. Tickets: #2166, #2243–#2246, #2167–#2176, #2285, #2286. |
| #2139 — Browser pool grows with concurrency, ADR 0143 | 8/8 | Keep; change #2182 and resolve open semantics | All eight direct ticket bodies read in full. #2177 prefactor/test seam first, #2178 on-demand Sessions, #2179 sampled recycling, #2180 cache metadata, #2181 off-path close, #2182 request-safe reuse, #2294 hop reuse, #2183 acceptance. Decide global spare reclamation, served-request counting and fresh identity on escalation before implementation. |
| #2164 — Extraction path indexing, caching and streaming | 10/10 | Keep; change measurement breadth | All ten child bodies read. #2136 repairs unfair extraction comparison; #2184 measures before cuts; #2185/#2186 index/cache preserve removal semantics; #2187/#2188 stream; #2189 consolidates handoffs; #2190 optional single attempt; #2288 lifetime/authority guard. Pair #2191 with #818 quality and varied page sizes/hosts. A synthetic article does not establish broad extraction leadership. |
| #2165 — Foxhound peak memory, threads, allocator, PGO and static-PIE | 8/8 | Keep; split correctness from tuning | Land static-PIE/ASLR independently of memory-lead acceptance. Preserve #2200’s own analysis threads; train #2203 on representative startup/TLS/extraction/browser work and validate untouched workloads, not raw crawl alone. Historical ~21 MiB is a target, not current evidence. Tickets: #2199–#2205, #2208. |
| #2194 — Analysis byte budget and host fairness | 3/3 | Change | All three ticket bodies read. Keep soft #2195 and indexed fewest-in-flight #2197; repair #2196’s contradiction. Byte counts explicitly exclude HTML/tree amplification, so do not present pending-body budget as a bound on total analysis memory. |
| #2212 — Honest Spider comparison and reputed Rust crawler arms | 13/14 | Keep; make evidence precede dependent claims | #2213 first, then retained baseline #2281 before changing measured paths. Keep old pinned rows for continuity and add current versions explicitly. Reuse #180/#181 for Colly and self-hosted Firecrawl; #2214–#2218 already cover five Rust crawlers. Other tickets: #2282–#2284, #2300, #2303. |
| #2255 — Run identity and powers, ADR 0145 | 9/9 | Keep; decide | Keep module-owned powers and nonblocking start registry; resolve all nine uncategorized capabilities now and clarify read-only identity versus effectful TaskOwner authority. Tickets: #2257, #2297–#2299, #2258–#2262. |
| #2256 — Session, Page and browser ownership, ADR 0146 | 19/19 | Keep; change byte-budget proof | Full spec and 19 child bodies read. One owner and one reader are justified by existing lifecycle/event teardown. Extend #2264/#2302 with bytes and overflow semantics. Retain staged tracer #2263 and end acceptance #2279; concrete narrow primitives are suitable before a trait adds second driver #739. |

### Per-spec reading limit

The recommendations above are concrete dispositions, not a representation that every word of all 61 large specs was read or every non-refactor ticket semantically checked. The full refactor ticket bodies were read; feature-spec and other-ticket depth varies.

## 4. The order I would build in

The current rollout is much better than a flat list: it names ownership prerequisites, isolates before/after readings, separates #2282’s instrument from #2300’s reading, and repairs stale evidence after #2256. I would preserve that work. I would change the following order, following native dependencies rather than starting a whole spec while one of its outcome decisions is still open.

1. **Settle the incompatible contracts and known owner decisions first.** Decide #2171 send authorization, #2196 soft versus hard bytes, #2168/#2169 consistency/budget-zero rules, #2299 capabilities, and #2182 global spare reclamation. Update #865/#902’s target identity before that feature is implemented. These choices change what correctness means.

2. **Make the evidence instrument trustworthy and take the baseline before its subjects change.** #2213 first; archive #2281 at a named commit/configuration before #2133/#2134/#1896 and #2138 alter its paths. Where a cell is not built yet, archive its first usable version and never compare unlike cell versions as though they isolate one change. #2280 is already closed. Retain reports, raw trials, pins and profile/configuration; do not keep the only evidence in a temporary directory.

3. **Fix the shared liveness/failure boundaries.** F01/F08/F09 and callback retirement are independent correctness work, not performance acceptance. Fold F02/F03/F04 into their existing owner/admission tickets and prove them before the user flow exposing those paths is declared ready. A missed speed target is not a reason to tolerate wrong Lease authority, a stranded cancellation, or warn-and-send policy failure.

4. **Keep the HTTP ownership foundation and the narrow Run refactor.** #2133/#2134/#1896 → #1886/#1888 as required, #2287 before #2169; #2138’s split admission and consistency work → #2255, with #2258’s registry progress proof. Read the acceptance afterward without pretending a missed target was met. Give #2202’s shipped safety proof its own earlier lane; its security meaning is independent of winning #2205.

5. **Keep the exact browser rework bracket.** Build #2177/#2282, take #2300 on its specified post-#2262/pre-#2256 commit, perform #2256 with F10 byte bounds, take #2303, then repair downstream evidence via #2304. Perform the CDP cuts against that owner model, then #2139’s reuse/recycling with F19/F20 resolved. Do not move the first reading after the refactor it is supposed to explain.

6. **In parallel with independent measured path work, prove complete Product programs.** Use #604–#611’s existing pieces: ordinary connect → Run → Session → Page → Locator → action/read → close in TypeScript/Python/Rust; then a typed two-Label Crawl that stages Records, handles failure, pauses and resumes. Use the real executable and the existing Scripted engine seam. Underlying ownership dependencies remain prerequisites; broad notification/integration/provider matrices are not prerequisites to discovering an unusable object lifetime. Include a code-free and an SDK-handler crawl in performance evidence.

7. **Finish the measured cuts and close evidence.** #2164 plus #818 quality; corrected #2194; #2165 with representative PGO validation; the remaining #1838 profile-directed work. Capture complete current instrument versions, then #1931/#1932/#1933 with honest gaps and the owner’s actual ceilings. Existing enforced counts remain enforced; pending acceptance is not a passing result.

8. **Grow features from those same interfaces.** Ordinary browser parity, collection/replay and trusted handlers first; verified AI compile/replay with entity identity and explicit Success checks next; Continuous crawl and required deployment/distribution thereafter. Keep optional authoring (#1995/#2006), remote relay breadth, broad Sink destinations and integrations behind their proven core contracts. This is a proof order, not a recommendation to discard promised functionality.

A baseline is a reproducible state, not necessarily the last commit on main: if work has already moved, retain and measure the earlier revision with the corrected instrument in an isolated comparison, stating the instrument change. The recommendation does not authorize running that benchmark in this review; no run was made.

## 5. Competition, features and proof of a lead

### What comparison can honestly prove

“Outperform every existing one” is not one scalar. A raw fetch with no Records, no learning and no durability does different work from a durable typed handler with cleanup, extraction and staged output. Default Politeness intentionally limits one domain; disabling it is not proof that safe defaults match an unchecked crawler.

Keep three separate, public configuration classes:

- **Defaults**
- **Equal-work fast**
- **Declared durable guarantees**

Show each feature enabled, disabled or unsupported. A correctness/safety failure disqualifies a cell rather than improving its timing.

The existing plan already contains much of the necessary measurement work:

- #180/#181 build crawler competitor adapters in `bench/`.
- #186 covers SDK browser campaigns.
- #187 and #2049 cover AI/browser locality and Stagehand/Browser Use.
- #818 covers extraction quality.
- #2214–#2218 add five Rust arms.
- #2282/#2300/#2303 measure ordinary Collie.

I am **not** claiming those are un-ticketed. What is missing now is usable implementation/results on the reviewed commit and a link between the broader campaigns and the refactor instrument’s narrower claims.

The tables below use primary repository snapshots fetched at named commits. They record capability declarations, not an independently executed audit of competitors or acceptance of their advertised speed numbers.

Goodfetch’s current comparison pins differ:

- Spider 2.53.9: `xtask/compare-spider/Cargo.toml:16`
- Crawlee 3.18.2: `xtask/compare-crawlee/package.json:7–9`
- Scrapy 2.19.0: `xtask/compare-scrapy/pyproject.toml:13–17`

Keep those rows for continuity and add clearly labeled current-version rows; never silently change the denominator of a claimed improvement.

### Foxhound

| Competitor, primary source and reviewed version | What Foxhound must match or decide | What would prove a lead |
|---|---|---|
| [Spider, 896231b7](https://github.com/spider-rs/spider/blob/896231b72b7cf1eb9f114910b7771e59c578a775/README.md) | Concurrent Rust crawl, streamed pages, adaptive HTTP/browser use, content formats. Local crate and hosted Spider Cloud are different comparisons. | #2213’s corrected lossless subscription; documented allocator/features; raw, default polite, extraction and browser cells; cold/warm startup, CPU/instructions per verified page, tree RSS/PSS and large-site growth. No current Foxhound win has been measured here. |
| [Scrapy, f7b1fd3f](https://github.com/scrapy/scrapy/blob/f7b1fd3f2f57c9d01f45276c1c3194f58cb0c1ea/docs/topics/jobs.rst) | Proven request/response/middleware/feeds workflow and ordinary clean pause/resume. Its own job docs explicitly warn about unclean-stop corruption and serialization limits. | Complete typed-handler ergonomics and middleware/Hook coverage, then fewer resources per equivalent result. Crash-safe resumption beyond its documented guarantee is a separate correctness advantage, not an ordinary throughput result. |
| [Crawlee, 80ec5016](https://github.com/apify/crawlee/blob/80ec50162041cac8f85edbcc0031466ae4b68541/README.md) | One interface for HTTP/browser crawling, persistence, automatic concurrency, Sessions/proxies and browser management. Broad usable workflow is already part of the comparison. | Real SDK handlers and Browser/HTTP tier transitions on the same work, not only code-free raw crawl; settings/default mappings, session fidelity, autoscaling stability, no lost requests and resource curves. Preserve the 3.x historical arm while evaluating the current pinned implementation separately. |
| [Firecrawl, 603d3ec4](https://github.com/firecrawl/firecrawl/blob/603d3ec4a7f7ef7e0b1c3e5c8ec5a514bca8e1b7/README.md) | API-first search/map/scrape/crawl, structured/clean content and actions. Its README mixes hosted-service claims with open source; do not attribute all hosted access performance to a self-hosted build. | Reuse #180’s self-hosted adapter and explicitly classify unavailable hosted features. Compare content recall/fidelity, structured-field accuracy, tail latency and verified pages per CPU/byte under equal browser/model/proxy conditions. |
| [Colly, d42a1f44](https://github.com/gocolly/colly/blob/d42a1f44c086ea74c375361a0199247cdfebe31b/README.md) | An ordinary short Go callback program, per-domain limits, cookies, encoding, caching and robots support. | Reuse #181, give it its documented async configuration, and compare HTTP callback throughput/CPU/memory and matched semantics. A missing browser backend is unsupported, not a browser-cell defeat. |
| [crawlee-rs, 07dd6329](https://github.com/apify/crawlee-rs/blob/07dd6329cdb38dc8558ace457359aa10561a25dd/README.md) | Early but usable typed Rust HTTP/HTML crawlers, one lazy DOM, streaming links, transactional handler writes and session/storage conventions. Its published CPU/page number is its own fixture, not ours. | #2214 on the same fixture/configuration, with typed handlers, duplicate-heavy links and expensive parsing. Probe actual crash guarantees before labeling its durable cell supported. Its README explicitly leaves browser crawlers for later. |
| [pagesift 1.2.4, 07a7053e](https://github.com/YOLOW92/pagesift/blob/07a7053e5e8f86aed122e34eca549dd815e0c9d7/README.md) | Rust single-binary content, schema extraction, browser actions, MCP/APIs and document inputs including OCR/Office. Its benchmark claims make content quality a substantive competitive axis. | #2215 plus independent held-out content/field recall and fidelity, malformed/large-input behavior, process-tree memory and browser work. Decide whether non-HTML document ingestion belongs in Foxhound’s claim; an HTML crawl win cannot establish that broader lead. |
| [OpenSpider, ec77e471](https://github.com/wojcikdominik/openspider/blob/ec77e471a4ac18aa93b55fbcd3b0a9677dbeab96/README.md) | Disk-first open SQLite crawl files, technical SEO analyses and reported crash-resume/large-site behavior. It is not merely another raw downloader. | #2216 with repeated kill/restart, exact URL coverage, saved-data/checkpoint semantics and scale. SEO analysis breadth is a separate product-scope decision. Do not compare its saved/audited crawl to an unpersisted raw cell. |
| [fastCRW, 4d45920c](https://github.com/us/crw/blob/4d45920c498e0222d14dbb189fab11110dc06b59/README.md) | Local Rust/API-first search, scrape, map, crawl and schema extraction; a managed service is also offered. Source repository redirects to fastcrw/crw; the packaging wrapper was excluded. | #2217’s resident server plus job polling must include startup/server/children and completed output. Independently grade its claimed truth recovery and match latency/resource work; do not reuse advertised figures as our measurement. |
| [crawlberg, 68904f52](https://github.com/xberg-io/crawlberg/blob/68904f524aefe8a4dc684888eef5b0724f07b57a/README.md) | Rust content/metadata, browser fallback, SSRF defaults, streaming and many language bindings. Its public traits and platform matrix are part of usability. | #2218 with actual browser/format/SSRF semantics, plus install and idiomatic-program proofs. Three working Goodfetch SDKs matter more than generated type counts; bindings unsupported on a target must be labeled. |

**Proof still needed for Foxhound:**

- Retained baseline and after readings.
- Raw versus default versus full-work handler throughput.
- Exact crash/resume and stale-Lease correctness.
- Extraction quality.
- Cold startup and long-run process-tree memory.
- High-domain fairness.
- CPU-heavy and network-bound TLS/HTTP2 workloads.
- Slow Sinks/clients.
- Heterogeneous body/URL sizes and parse amplification.
- Multiple Runs competing for resources.

The existing counts and quality register are useful mechanisms but do not substitute for those measured outcomes. #2284 improves realism but is one profile, not all live-site or platform behavior.

### Collie

| Competitor, primary source and reviewed version | What Collie must match or decide | What would prove a lead |
|---|---|---|
| [Playwright, 62e11d73](https://github.com/microsoft/playwright/blob/62e11d73d23ba19fc6747fa73f4f2f0f05d79183/README.md) | A usable Page/Locator model, actionability, concurrent pages, multiple browser backends, real debugging/test tools. | #2282/#2300/#2303 for the same pinned Chrome, then #186 through SDKs. Measure commands/bytes, CPU, p50/p95/p99 latency, 16-Page contention and full process tree. Add frames, popups, dialogs, routes, workers, cancellation and backend parity; a fast raw CDP send is not equivalent to a guarded action. |
| [Puppeteer, c3604cf7](https://github.com/puppeteer/puppeteer/blob/c3604cf757ecca3facc23c831a7d08e1b11da323/README.md) | Chrome/Firefox automation and direct browser capabilities. [Official BiDi documentation](https://pptr.dev/webdriver-bidi) at 25.16.0 explicitly distinguishes remaining feature gaps. | Equal-work ordinary automation, network/body streaming, startup, memory, cancellation and concurrency. Keep raw versus guarded calls separate and specify the multi-browser capability matrix. |
| [Stagehand v4 family, 4b0dc711](https://github.com/browserbase/stagehand/blob/4b0dc711b33f15ecd42f6f2afd9f59a091eb087f/README.md) | AI act/observe/extract, its own driver, local/hosted use, self-healing and caching; its README also declares batching and deeper locator capabilities. | #2049/#187: same model/task/browser/start state, verified versus false success, first compile versus replay, drift/identity changes, model calls/tokens, latency and imposed browser-link RTT. Replay and natural-language verbs are not unique differentiators. Do not generalize an older Playwright-integration limit to the current product. |
| [browser-use, 693ddd20](https://github.com/browser-use/browser-use/blob/693ddd2069d50b41baa3dd48335c9a2265379db8/README.md) | A usable agent loop, structured outputs, custom tools, local/cloud execution and domain-scoped secrets with documented guard limitations. | Same task oracle/model and repeated trials: correct, unsafe and falsely successful outcomes, steps/tokens/time, hostile-page exfiltration and stopping behavior. Engine-bound Secret placeholders can be an advantage only once their complete path is proved. #2049 already owns this comparison. |
| [chromiumoxide, afcc3a43](https://github.com/mattsse/chromiumoxide/blob/afcc3a4313f2087249b4490d94e54bf8e3bfaccf/README.md) | Async Rust CDP, generated raw commands and caller-polled Handler. | A real idiomatic Rust flow, correct owner cancellation and no orphan Handler/process; compare framing/routing overhead, bytes and operation latency at identical browser behavior. |
| [headless_chrome, 0a5c307a](https://github.com/rust-headless-chrome/rust-headless-chrome/blob/0a5c307a85debc450378a1f19e4dac1838d7b22d/README.md) | Sync Rust automation, interception, screenshots/PDF and browser capabilities. | Goodfetch sync/async composability and parallel programs, lifecycle/resource cleanup and matched operations. Rust implementation alone is no evidence of better performance or completeness. |

**Proof still needed for Collie:**

- Ordinary public SDK usability.
- Real-engine action rather than prototype timing.
- Guard reliability and latency under imposed RTT.
- Cancellation and bidirectional callback saturation.
- Resource use under event-heavy/large-payload pages.
- All advertised backend capabilities.
- AI task correctness/false success and semantic replay identity.

#2282 starts this; #2049 covers the broader AI/remote comparison. A command-count non-regression cannot prove user-perceived latency or lead.

## 6. Decisions for the owner

These are recommendations, not questions that pause this run. Previously accepted choices are explicitly identified when I recommend reopening them. The consequences below are behavior/performance/authority tradeoffs, never reasons based on implementation expense.

### Meaning of a lead

**What reference systems do:** Spider emphasizes concurrent fetch; Scrapy/Colly callbacks; Crawlee workflows; Playwright automation; Stagehand/browser-use agents; pagesift document content.

**Options:** one raw ratio is easy to rank but excludes most promised work. A workload/guarantee frontier exposes wins and losses.

**Recommendation:** publish separate evidence for the two Products and equal-work modes, including quality and failure behavior. Keep every unsupported cell explicit.

Sources: pinned competitor table; ADR 0025; #180/#181/#186/#2049/#2212.

### Exact Politeness versus fewer actor messages

**What reference systems do:** Colly and Crawlee expose per-domain pacing; current Goodfetch rechecks at send authorization.

**Options:** early reservations avoid a later decision but admit unbounded scheduling error. At-send arbitration preserves the logical policy but adds the necessary coordination work.

**Recommendation:** reopen #2171’s owner-accepted reservation. Keep exact logical authorization for the promised setting; explicitly approve any counter/contract change needed for correctness.

Sources: F07, #2171, ADRs 0086/0142; pinned Colly/Crawlee docs.

### Hard memory guarantee

**What reference systems do:** other crawlers expose concurrency/resource controls; those declarations are not proofs of a universal body-memory cap.

**Options:** a soft threshold preserves all admitted pages with a documented overshoot. A hard budget requires pausing/spilling/streaming ownership; refusing large pages loses the promised behavior.

**Recommendation:** make #2196 a truthful soft mode now, with exact accounting; select hard mode only once bounded spill/streaming preserves large bodies. Separately bound parsed/event amplification.

Sources: #2194/#2196 and F10.

### Replay entity identity

**What reference systems do:** Playwright strict Locators and Stagehand self-healing address targeting, but no source declaration proves semantic identity after list reordering.

**Options:** generic fingerprints are permissive for repeated controls; explicit entity scope rejects uncertain actions. Value-text equality rejects legitimate extraction changes.

**Recommendation:** separate action identity from field-extraction structure, persist entity scope, and fail with Drift before acting when identity cannot be established. Prove reordered Buy rows and changing fields.

Sources: #601/#865/#902, pinned Playwright/Stagehand.

### Durability, read-your-writes and reclaim

**What reference systems do:** Scrapy documents clean-stop persistence limits; OpenSpider declares crash-safe crawl files; Crawlee exposes persistence/handler transactions.

**Options:** memory-first acknowledged state gives throughput with an explicit crash-loss window. File-visible-only reads may be stale; conservative blanket charging can overcharge unrelated reservations.

**Recommendation:** actor-generation control reads, explicit committed Record visibility, per-level crash guarantees and reservation-based reclaim. Budget zero has a separate measured contract.

Sources: #2168/#2169, ADR 0142, pinned Scrapy jobs/OpenSpider/Crawlee-rs.

### Run capabilities and panic supervision

**What reference systems do:** chromiumoxide makes Handler polling explicit; Goodfetch already has owner modules and task trees.

**Options:** a universal handle is convenient but carries unrelated authority. Narrow powers clarify dependencies; unobserved owner panic leaves ambiguous live state.

**Recommendation:** resolve #2299 by module ownership:

- Staging on attempts.
- Scoped body/file stores.
- Governor/Politeness/site-preference services.
- Lifecycle/index/report authority at their owners.

Distinguish task-spawn authority from identity observation. Define terminal owner failure.

Sources: ADR 0145, #2255/#2299, `tasks.rs` citations in section 2.

### Browser reuse when no handler owns a page

**What reference systems do:** the reference tools make different pooling/identity choices; a retained tab is not an inert tab. ADR 0143 already records why generic freezing changes visibility.

**Options:** live retains state and avoids a blank navigation, with possible old-document work. Blank suppresses that work and pays another navigation. Local-only reclaim can starve another Run.

**Recommendation:** keep both settings with explicit semantics, use blank for a no-background-work guarantee, and make reclaim engine-wide. Measure the full idle/next-request tradeoff.

Sources: #2182/#2294, ADR 0143, F19/F20.

### Direct guard versus mature browser backend

**What reference systems do:** Playwright supplies actionability/backends; Puppeteer supports CDP/BiDi; raw Rust libraries expose different semantics.

**Options:** a direct driver may win protocol work and control; a mature backend brings established behavior with its own latency/process boundary.

**Recommendation:** keep direct CDP provisionally and #739’s real second-backend seam; use #2300/#2303/#2049 to decide with equal behavior, rather than defending ADR 0019 from prototype evidence.

Sources: pinned browser table, ADR 0146.

### Scope of content and authoring

**What reference systems do:** Firecrawl/pagesift include content/document APIs; Stagehand/browser-use provide agent workflows. None makes collaborative Recipe authoring a prerequisite to a browser Page.

**Options:** putting every adjacent workflow in core expands shared authority. Optional authoring/ingestion modules keep one public execution contract while retaining capability.

**Recommendation:** keep #1995/#2006 isolated and optional, after usable execution and verified AI. Decide PDF/OCR/Office ingestion explicitly and add it as an optional ingestion/Plugin concern if the broad content claim includes it.

Sources: those specs and pinned pagesift/Firecrawl.

### When counts become proof

**What reference systems do:** competitor marketing numbers are fixture-specific; the project’s own register records targets, Exceptions and historical values.

**Options:** one-fixture ratchets catch known repeated work, but can be overfit and miss tails/new shapes. Independent held-out workloads reveal displaced work and quality loss.

**Recommendation:** keep counted contracts, representative training plus held-out validation, current matched measurements and retained raw reports. Correctness must not be traded for a count ceiling.

Sources: ADR 0140; `TESTING.md:1239–1246,1441–1486`; #2203/#2281/#1931.

## 7. What I could not check, and the evidence left behind

### Coverage that was actually achieved

- Pinned source at the exact requested main, fetched first; 56 package manifests inventoried, including the root Cargo/pnpm/Python workspaces, SDK packages, nested test/tool crates and the separate Kennel boundary. The inventory is `evidence/package-inventory.tsv`. A manifest inventory is not semantic verification of every implementation in that package.
- Deep static traces through engine composition/task/RPC/Run-state/Secrets, crawl admission/attempt settlement/Frontier learning and identities, HTTP body/redirect/decode, Page/Session/CDP ownership, extraction demand planning, Dataset/SQL interfaces, TypeScript transport/Connection/Run lifecycle, codegen/module checking and CI gate callers. Detailed source paths and areas not read deeply are in `notes/engine-protocol.md`, `notes/crawl-page.md` and `notes/sdk-tooling.md`.
- All 61 open specs have a concrete disposition. All 157 direct refactor ticket bodies were read in full: 69 across #1577/#1838; 26 across #2138/#2255; 40 across #2139/#2164/#2194/#2256; 22 across #2165/#2212. The 42 closed tickets were included; closed does not mean every historical sentence still applies.
- All open issue bodies were dumped once and searched locally before specific missing-coverage claims. Native direct child metadata for all 61 specs and blocker edges for the 157 refactor tickets were saved. The first oversized metadata query exceeded GitHub’s per-query resource bound; smaller read-only batches succeeded. No account limit or plan was changed.
- Competitor primary READMEs/docs saved at named commits. The generic fastCRW packaging wrapper was distinguished from its upstream. No competitor was installed, run, or evaluated through a paid service. No paid option was enabled.
- Three high-impact findings received a fresh disproof reading, and the replay fingerprint counterexamples were challenged by another area reader. The price-span example was narrowed after that challenge because generic-role representation is unspecified. These checks improve static confidence; they are not executed regressions.

### Material limits

**The requested literal exhaustive reading was not achieved.**

The repository has 147 ADR files covering 146 numbered decisions—two files are numbered 0037. ADRs were inventoried and relevant decisions read with varying depth. Several huge concatenated reads truncated and were not all fully recovered.

The 61 spec bodies alone contain 2,788,559 characters. Some specs were read fully, others by problem/solution, section structure, relevant contracts/testing and downstream ticket samples. All non-refactor feature-ticket bodies were searchable in the dump, but were not each semantically audited.

Every crate/package was inventoried and assigned; not every function, generated binding, converter, test, UI component, xtask command or CI branch was reviewed. This report must not be represented to the orchestrator as a line-exhaustive all-code/all-ADR certification.

**No LSP was available through the exposed tool inventory.**

Navigation used `rg`, file inventories and line-numbered reads. That supports the cited call chains, but not a compiler-backed proof of every caller of a function, every macro expansion or every implementation of a trait. No undefined-reference/compile conclusion is claimed.

**No builds, tests, benchmarks or browser sessions ran**, as requested.

No passing checks were reused as evidence of this commit’s behavior; no tests are reported passing or failing. Static counterexamples still need deterministic regression reproductions during implementation.

No current runtime throughput/latency/RSS, shipped ELF property, sandbox guarantee, provider behavior, OS cell or complete dependency-advisory audit was measured. Historical figures are explicitly labeled. Full comparative leadership remains unverified.

**Tracker comments and the full external dependency closure were not exhaustively fetched.**

The saved issue bodies contain incorporated decisions, but a comment-only change may not be reflected in them. The native subgraph’s no-cycle result does not certify every external blocker or all product-plan dependencies. Remote main was pinned after the required fetch and was not followed as a moving target during this run.

**Working tree:** no tracked file, branch, commit, PR, issue, label or repository setting was changed. The pre-existing untracked `m1-core.md` was preserved. All review output is under the review directory; temporary scratch/API artifacts were confined to it or `/tmp`.

### Review-criteria disposition

| Criterion | Result |
|---|---|
| Responsibility | Keep composition/driver/owner boundaries; F02/F13/F26/F28 identify concrete authority or user-flow gaps. |
| Duplication | Repeated historical learning reads and work are traced in F17/F18; no repo-wide clone-tool output was produced. |
| Generality | Optional authoring/relay/provider breadth is an order/scope decision, not a blanket finding that recorded requirements have no users. |
| Model and state | F02–F07/F16/F19/F26: attempt identity, settlement, replay identity and contradictory state contracts. |
| Dependencies and seams | Canonical protocol/real-driver seams retained; complete dynamic dependency/reference proof unverified. |
| Complexity and dead code | Broad Run authority and pending Console removal addressed; cosmetic size/naming alone produced no defect. |
| Scope/invented requirements | Recommendations reuse existing tickets; current owner-accepted tradeoffs explicitly identified before reopening. |
| Real interfaces | Cited production callers followed; independent transport halves and actual gate callers checked. No install/runtime confirmation. |
| Complete features | F13/F15 separate missing SDK behavior from existing generated catalog and planned work. |
| Security | F02/F04/F05/F10/F22 trace relevant authority/policy risks; no full sandbox/egress certification. |
| Dependencies | Pins and selected boundaries read; no full vulnerability/license freshness assessment performed. |
| Resources/performance | F10–F12/F14/F17–F25 separate structural mechanisms, historical figures and measurements still needed. |
| Tests | Existing seams/oracle constructors read; no execution or exhaustive test-quality/mutation audit. |
| Refactors/migrations | #2138/#2255/#2256 assessed as authority replacement; no claim their unbuilt migrations already work. |

All decisions, findings, evidence, package/tracker snapshots and remaining verification limits are saved.

Clearing this review chat is safe **for the review record**; it does not save or dispose of pre-existing uncommitted work in other worktrees.

The orchestrator can use `report.md` and `findings.tsv`, carrying the coverage limitation above. A literal exhaustive continuation should begin from these inventories and mark unread ADR/spec/source sections, without repeating the completed refactor ticket reads.
