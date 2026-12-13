# Goodfetch: full review of the code, the specs and the tickets

Reviewer: Fable 5.2, alone, for the owner. Written 2026-11-10.

- **Code** reviewed at `456479cff`; every `path:line` is repository-relative at that commit. `main` moved to `b4c35e5d5` during the review, documents only; the order of work and ADRs 0145 and 0146 were read at `b4c35e5d5`.
- **Tracker** as dumped on 2026-11-10 after the day's corrections ended: 1,439 open issues (61 specs, 1,378 tickets).
- **Method.** 49 readers with fresh contexts read the code, all 147 ADRs, every open spec, every ticket of the refactor campaign and the pinned clones of 19 competitors; their notes are in `notes/`, one file each. I read both hot paths' entry points and the documents that decide the plan, and checked in the code the claims this report leans on most: **[me]** marks those. Nothing was built or run.
- **Files beside this one:** `findings.tsv` (584 rows: 34 consolidated findings, F01 to F34; 12 taken from the earlier reviews after my own were drafted, E01 to E12; then every reader's finding), `findings-vs-earlier-reviews.tsv` (each row marked new, confirming or contradicting), `appendix-adr-by-adr.md`, `appendix-spec-by-spec.md`, `notes/` (49 notes, and the three readers' per-row marks against the earlier reviews), `plan.md`, `decision-log.tsv`.
- **Earlier reviews** were opened only after my findings were drafted; the Annex marks each finding against them and lists the corrections taken.
- **Terms** are `GLOSSARY.md`'s. One exception, stated once: the owner's goal says "framework", which the glossary lists under _Avoid_; this report uses the owner's word for what both Products are together (section 2.13).

## 1. Verdict, and the ten findings that matter most

**Verdict.** Thirty-three days after its first commit, Goodfetch has the correctness core of a product that could lead: an attempt that commits once or not at all under two levels of fencing, an egress gate no path escapes, Error codes by remedy, a Guard that clicks in five CDP commands where Playwright needs twelve or thirteen, and a comparison method stricter than any rival's. It is not on course to outperform anyone, for four reasons that the next months of work would compound, not cure. No lead is measured and none could be shown: every figure on record shows Foxhound behind (12 times on raw HTTP, 2.5 times on a browser crawl), Collie has never been timed, and reports are private by decision. The crawl a user gets by default is a browser crawl, by a design nobody has measured. Nobody can use either Product: no SDK object exists, the order of work reaches the SDKs after 115 refactor tickets, and a Rust program would then call its own engine through JSON. And the plan is a framework plus a self-hosted platform, with the platform built first and about 340 tickets of it still queued. I would **keep** the engine's core, the Guard, the egress model, the comparison harness and the direction of the refactor. I would **cut** the platform from V1 and the Console now. I would **build first** a measured base, a thin SDK slice, and a tracer of the memory-first Run state. I would **decide differently** what `auto` means, how a Rust program reaches the engine, what the default pace is, and whether the proof may be published.

### The ten findings

Ranked by what each costs the goal. IDs are those of `findings.tsv`.

1. **No lead is measured, none can be shown, and nothing timed guards a change (F01, F17, F20).** No figure exists at today's `main`. On record: 995 pages a second against Spider's 11,766 and 1.99 M against 0.40 M instructions a page (2026-11-06), 86.5 s against 33.8 s on a browser crawl, 98 to 116 MB of peak memory against 18 to 60 MB (the 21.6 MiB that spec #2165 quotes is a prototype's), Collie never timed. The 12 times was read at Foxhound's fastest switches; no cell measures the default crawl. The proof cell is 1,000 to 10,000 pages of a few hundred bytes at one concurrency on loopback, and defaults (2 Tokio workers, the profile, the memory bar at 100 pages) are being tuned to it. `GATING` is `Informational`, no test may assert time, and by two decisions together no report can be published.

2. **The default crawl is browser-bound, and since 2026-11-10 it carries the bar (F02).** Under `fetch.tier: auto` every HTTP hop is sent from inside Chrome, a page opened and closed per hop (**[me]** `crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs:886-896`, `crates/goodfetch-page/src/pages.rs:928-935`); each Label on each domain is first sampled three times on two to four tiers. The forced `http` tier is a bare client with no `User-Agent`, cookie or proxy. Three readers found this independently; #2252 records 11.6 pages a second on that path against Spider's 11,766 and leaves the cut "after a measurement" that cannot be run honestly today.

3. **Nobody can use either Product, and the order reaches the SDKs last (F03).** No program can hold a `Page`, a `Session`, a `Locator` or a `Crawl`; no MCP server exists. By the tracker 48 tickets stand before the first Page program and 53 to 58 before the first crawl with a handler; by the code a TypeScript `Page` slice is one unfiled ticket. Sixteen ADRs fix the SDK's shape and none was tested on a running SDK.

4. **A Rust program pays JSON to reach its own engine, and a handler pays a round trip per field (F04).** Every handler is erased to `Fn(Value, CallContext)` (**[me]** `crates/goodfetch-engine/src/composition.rs:307-345`) and the linked path is a byte pipe. Spider, chromiumoxide and crawlee-rs hand a program values in process. No batched read exists, a pushed Record is one call and one writer transaction, and `just compare` fails any trial that sends a handler request, so nothing measures the way Foxhound will be used.

5. **The plan is a framework plus a self-hosted platform, and the platform came first (F05).** About 340 of the 1,152 feature tickets build what no competing framework ships inside the framework: Daemon groups, Cloud-readiness contracts, accounts and a Client relay, WebRTC video, Recipes with CRDT working copies, a Building conversation, a Plugin distribution platform, sixty Sinks, six Integrations, a scheduler, a Host gate. Built today: a Daemon, a ledger, people, a Console and a Stub gateway, against about 3,000 hand-written lines of SDK and no line of AI.

6. **The tracker does not say what is built or buildable (F06).** 91 tickets whose work merged on 2026-11-01 are still open and 289 open tickets wait behind them, 45 behind nothing else (**[me]**, script). `ready-for-agent` is on 96 % of tickets. The Console, removed by ADR 0137, is asked for in 109 open tickets. Specs block one another in loops, 38 feature specs in one that holds 997 open tickets, so none can be finished whole (E10). Feature tickets were written thousands of commits before the code the refactor is about to rewrite under them.

7. **The refactor's architecture is right and its plan proves it last (F07, F08).** Memory-first Run state behind one actor is Spider's own shape, and the Page owner fixes a real hang. But #2138 builds seven tickets "still file-backed" and reads its first figure at the seventeenth; it freezes a run-file format of seven or more b-tree writes per URL; its own arithmetic leaves 1.76 times Spider's instructions a page. The two measured causes of the browser gap wait behind 28 tickets that do not touch them, and the page rework is timed once, after all 19 of its tickets.

8. **Eight defects lose pages or work, seven of them silently, and seven more can hang or stop the engine (F09, F10).** The Frontier takes any same-path link with a non-offset parameter for a cursor and then refuses a listing's later pages as duplicates, in a Run that stays `complete`, with learning off too (**[me]** `crates/foxhound/goodfetch-frontier/src/rules.rs:713-760`). A Run can finish over a `leased` item; a resume from a Checkpoint overwrites a newer run file; every Run reports the Verdict `verified`. A Connection stops reading at 256 calls in flight; the Resource governor halves all work on one busy sample; any failed `accept` stops the Daemon. Most have no ticket, and #2138's rewrite would copy the Frontier's.

9. **A browser page pays the engine on every request, and a Playwright user meets defects on the first day (F11, F12).** `Fetch` pauses every request of every page with no off state (**[me]** `crates/goodfetch-page/src/interception.rs:552`), where Playwright pauses none by default; the Consent runner's 583 KB bundle runs in every frame; every Session goes through a loopback relay. The Guard waits out 30 s on a target under a sticky bar or wrapped over two lines (**[me]** `guard/check.js:167-186`), and `goto` raises `logged_out` on a Session that never logged in. The built Guard is click, fill and press on a CSS selector in the main frame.

10. **The owner has not decided much of what the documents say was decided, and the process outweighs the proof (F25, F18).** 391 lines in 75 of the 147 ADRs record an agent's decision still awaiting the owner; all 38 questions put on 2026-11-10 were answered with the recommended option. About a third of the ADRs describe in the present tense what is not built. Between spec merges `main` is protected by lint and in-process tests, and in the week to 2026-11-09 the full gate stopped 21 changes for a defect that `just quick` had passed (the earlier assessment's count, E11); no test explores the concurrency a crawl runs at; tests and harness are about 1.45 times the product, and no test may assert time.

**What I would not change.** Fencing by Run epoch and Lease; one commit per attempt; the group-commit writer; the egress gate and the rule that nothing leaves the machine unless configured; contracts from Rust types; the Guard's shape and the pipe; routes that fall through; the same-work check before any figure; the oracle; settings in place of Cargo features for the executables; the no-retry rule where inputs are pinned. Section 2 says so area by area.

## 2. The code, area by area

Citations are repository-relative at `456479cff`; `b4c35e5d5` changes no code after it. **[me]** marks what I read in the code myself; everything else was read by one of my readers and is in `notes/<reader>.md` under the finding ID in brackets. Nothing was built or run, so every cost below is read from code or taken from a dated measurement.

### 2.1 The engine: Runs and their state

**Sound, keep.**

- The Runs' registry is one owner: every Lifecycle change passes one loop and one table with no wildcard arm (`crates/goodfetch-engine/src/runs/lifecycle.rs:92-151`).
- The run file's writer is a real group commit: one transaction per mailbox drain, one savepoint per job (`crates/goodfetch-engine/src/run_state.rs:1396-1489`). OpenSpider reached the same shape by measurement.
- Fencing is checked where it matters: each group reads the Run epoch inside its `BEGIN IMMEDIATE`, and an outcome commits only while its Lease epoch is the file's, in the same transaction as its Records (`run_state.rs:1406-1427`, `crates/foxhound/goodfetch-crawl/src/work_items.rs:862`). No reader found a path that commits an attempt twice.
- The Usage ledger errs one way: no sequence under-charges (`crates/goodfetch-engine/src/runs/slices.rs:116-142`).

**Not sound.**

- **The run file is the truth of a crawl, and every page waits on its one writer thread.** Keys, queue fills and Leases are closures run against the SQLite connection (**[me]** `crates/foxhound/goodfetch-crawl/src/delivery.rs:1518-1580`, `:1653-1711`; `run_state.rs:703-824`). The Durability level changes only the syncs; the transactions are the same at `off`. This is what spec #2138 replaces, and it is the right thing to replace. [comp-rust-crawlers-1]
- **A resume from a Checkpoint installs it over a newer run file with no check.** `journal_position` is written at each commit and never compared (**[me]** `crates/goodfetch-engine/src/runs.rs:5925-5938`). A script that resumes with the path of an old Checkpoint erases every Record committed since. No ticket. [code-engine-runs-6]
- **`off` gives up more than its level needs to: a whole Run after any process crash.** It is a documented opt-in, not a silent loss: `docs/throughput.md:60` says it, the default is `full` (**[me]** `crates/goodfetch-protocol/src/run.rs:1075-1083`) and the run report lists the level as weakened. But the "unclean" mark cannot tell a killed process, which damages nothing at `synchronous=OFF`, from a power cut (`run_state.rs:1156-1170`, `runs.rs:4803-4806`). An out-of-memory kill, a crawler's common crash, erases a Run whose file is intact. Storing the OS boot identity beside the mark tells the two apart. [code-engine-runs-5]
- **The WAL has no ceiling under sustained writes:** the only checkpoint is `PASSIVE`, on its own thread (`crates/goodfetch-engine/src/run_state/wal_checkpointer.rs:71`). To measure. [code-engine-runs-2]
- **Every Run reports the Verdict `verified`.** Nothing but `EndFacts::bare` sets it (**[me]** `crates/goodfetch-engine/src/runs/report.rs:100`), while the CLI's exit code and ADR 0036's Baseline rule read it. [adr-engine-runs-3]
- **A live Run costs two OS threads, three connections and about 23 descriptors,** with no cap on live Runs and no `RLIMIT_NOFILE` raise; the Run index is reopened and synced on every call (`crates/goodfetch-engine/src/tasks.rs:235-246`, `run_index.rs:95-162`). [code-engine-runs-3]
- **The registry's loop awaits disk work that #2258 does not move:** `run.set_progress_message` is a synced commit plus a Run index write per call, with every other Run's commands queued behind it (`runs.rs:5200-5236`). [code-engine-runs-4]
- **Every stop copies the whole run file** into the Run's own folder before it answers (`runs.rs:5421-5427`). On the same machine a Run resumes from its run file and needs no Checkpoint (ADR 0102). [adr-engine-runs-6]
- **`runs.rs` is seven concerns in 6,576 lines,** with the `Format` fields written four times and a priced-reservation API that only tests call. [code-engine-runs-7]

### 2.2 The engine: Connections, the Daemon, events

**Sound, keep.** `hello` first and silence for strangers, with a constant-time token (`crates/goodfetch-engine/src/rpc/connection.rs:870-886`). No producer waits for a Subscription (`events.rs:498-570`). One conversion point for the wire (`rpc.rs:129-135`). Liveness by lock, not by PID (`daemon/files.rs:126-163`). Lifecycle through tables.

**Not sound.**

- **Every handler is erased to JSON on both sides, so a Rust program that links the engine pays an encode, a parse and a decode on every call.** `Handler.call` is `Arc<dyn Fn(Value, CallContext) -> Answer>` and the result goes through `serde_json::to_value` (**[me]** `crates/goodfetch-engine/src/composition.rs:307-345`); the linked path is a byte pipe (`transport.rs:545-554`). ADR 0024 says the Rust crate "ships the same client". Spider and chromiumoxide hand over Rust values. This is the one cost no Rust competitor pays, and nothing decides otherwise. [code-protocol-sdk-1, code-engine-transport-6, adr-engine-runs-2]
- **A Connection stops reading at 256 calls in flight,** so the `$/cancel`, `$/credit` and handler replies that would free it never arrive (**[me]** `rpc/connection.rs:94`, `:662-676`). `page.on` is one long-lived call per Page and event, so 64 Pages with four listeners fill it, with no error. [code-engine-transport-1]
- **The Daemon's loop can deadlock with the start lock held:** a handover holds the state lock across a send on a one-slot channel that `daemon.stop` can fill (`daemon.rs:383-418`, `:529`). Every later Client of that major then blocks. #2290 removes the lock and names no deadlock. Read, not run. [code-engine-transport-2]
- **Any failed `accept` stops the Daemon and every Run on it,** `EMFILE` included (`daemon.rs:597-609`). The ops listener already handles this correctly. [code-engine-transport-3]
- **The carriage is unmeasured.** An Attached engine's stdio goes through Tokio's blocking pool, and no benchmark times one call end to end. [code-engine-transport-5]
- **The Audit log shows an edit only to someone who could not have made it:** the chain is unkeyed and its head is a plain file beside the store (`audit.rs:905-910`, `:732-740`). "Tamper-evident" (GLOSSARY) does not hold against anyone who can write the file. [code-engine-transport-8]
- **Before the token is checked a peer may cost 16 MiB a line,** and no deadline covers the first read (`rpc/connection.rs:700-704`). [code-engine-transport-7]

### 2.3 The engine: egress, secrets, the Resource governor

**Sound, keep.** One egress gate with a typed order, and the checked address is the connected address on every path the engine controls (`crates/goodfetch-engine/src/egress/gate.rs:159-238`). No path disables TLS verification. The Mask is one automaton per Scope at few seams. Response limits count every decoded byte. These are ahead of every competitor read.

**Not sound.**

- **The Resource governor halves every kind of work on one busy one-second sample,** whatever the source (**[me]** `governor/controller.rs:107-141`). A CPU-bound crawl falls from 200 to 1 in seven samples and needs twenty to recover; a fast HTTP crawl's goal state is a busy CPU. It reads the engine's own CPU only, never Chrome's, and cannot use more than half of physical memory. ADR 0040 names Crawlee's "concurrency collapsing to 1" as the pitfall to avoid. [code-engine-egress-1, adr-engine-runs-4]
- **The default crawl runs 16 at once per Connection,** since `crawl.handler.concurrency` binds for a code-free crawl too (**[me]** `crates/goodfetch-protocol/src/foxhound/crawl.rs:749-753`, `delivery.rs:1015-1020`). The governor's ceiling of 200 is never reached; it can only throttle. [adr-engine-runs-1]
- **Three name-resolution paths, one cached, none shared.** The fetch tier resolves each new host twice; the egress relay and a Borrowed browser ask the system resolver uncached for every connection or request (`crates/foxhound/goodfetch-fetch-tier/src/transports.rs:288-305`, `crates/goodfetch-engine/src/http_client.rs:809`). [code-engine-egress-2, code-fetch-tier-4]
- **The engine's own HTTP client opens a connection and a full TLS handshake per request, HTTP/1.1 only, with no deadline** (`http_client.rs:646-703`), and model calls, Notifications and solver APIs are planned through it. [code-engine-egress-5]
- **robots.txt:** a Crawl-delay line ends a run of User-agent lines, against RFC 9309 (`robots_txt.rs:241-254`). [code-engine-egress-7]
- **The per-user Politeness file is never pruned** (rows per domain, robots.txt bodies up to 500 KiB an origin). [code-engine-egress-3, code-frontier-8]

### 2.4 The protocol, the catalog and the SDKs

**Sound, keep.** Contracts from Rust types with one committed bundle. Error codes grouped by remedy with a retryable flag: better than Playwright's message-matched errors. Credits and resync on every stream. One message per Locator action with the Guard in the engine. The TypeScript runtime (about 1,770 hand-written lines) is small and careful.

**Not sound.**

- **No program can hold a `Page`, a `Session`, a `Locator` or a `Crawl`.** TypeScript offers `connect`, a Run and the Key-value store on an Attached engine; Python has generated models and no transport; Rust has `composition()` only (**[me]** `crates/goodfetch-collie/src/lib.rs`, `sdks/`). No MCP server exists. [code-protocol-sdk-2, code-collie-exe]
- **The catalog cannot drive the generator ADR 0099 requires:** an entry declares no receiver, returned value or member name, and the TypeScript SDK is already the hand-written layer over a raw generated one that ADR 0099 rejected (`xtask/src/codegen/layer.rs:61-73`). [code-protocol-sdk-3]
- **Types stop at the wire:** 80 error-details structs and 208 Settings reach no SDK as types; 7 of 180 public enums are `#[non_exhaustive]`, so a newer Daemon's new value fails a Rust Client's whole result. [code-protocol-sdk-5, -6]
- **Python results are untyped below the first level:** `model_construct` builds no nested model (`xtask/src/codegen/python.rs:335`). [code-protocol-sdk-7]
- **Reads are one round trip each by spec (#607),** which is the dominant cost of a crawl handler on a document tier; no batched read is planned. [code-protocol-sdk-4, comp-crawl-frameworks-2]

### 2.5 The page crate: the driver, the Guard, CDP

**Sound, keep.** The Guard's shape: one call checks and arms in an isolated world, the Locator is resolved again at each check, and a capture listener plus a disarm make the click transactional. A Collie click is five awaited CDP commands against Playwright's twelve or thirteen (two readers' counts) and chromiumoxide's nine. `Runtime` is never enabled by default. The pipe transport. Typed CDP failures in one table. The CDP connection never waits on a reader.

**Not sound.**

- **Every Session and Page of the engine sits behind one Tokio lock, and each call clones the whole `OpenPage` under it** (`crates/goodfetch-page/src/sessions.rs:126-154`, `:949-958`). Six to eight subscriptions read one page's events. ADR 0146's direction (one owner and one reader per Page) is right, and today's code makes it necessary. [code-page-driver]
- **The Guard waits out its 30 s deadline on four ordinary layouts:** it clicks the bounding box's centre and scrolls only when that centre is outside the window (**[me]** `crates/goodfetch-page/src/guard/check.js:167-186`), so a target clipped by a scrolling container, under a sticky bar, or wrapped over two lines is never clicked. Playwright uses the first content quad and cycles alignments. No ticket covers scrolling. [code-page-driver-1, comp-browser-automation-4]
- **`goto` raises `logged_out` on a Session that never logged in:** the built-in detector fires on any redirect to a login path (**[me]** `recovery.rs:228-251`). The first script a Playwright user writes (open the app, get redirected to `/login`, fill the form) throws. [adr-page-collie-2]
- **The built Guard does click, fill and press on a CSS selector in the main frame.** Fifteen of eighteen actions, `getBy*`, frames, reads and screenshots are not built (`pages.rs:734-772`, `guard/check.js:62-75`). ADR 0019's speed figures are a prototype's; the built engine has never been timed. [adr-page-collie-5]
- **Every CDP event is parsed to a `Value`, then decoded again by each reader, with no method filter** (`crates/goodfetch-cdp/src/connection.rs:484`, `:89-101`); #2071 leaves events unchanged, and the rework's answer to a flood is to close the page. [code-page-driver-2]
- **After `load`, `goto` makes five to nine sequential round trips;** Playwright sends one command. A push over the binding the Consent runner already uses would leave one. [code-page-driver-3]
- **Two defects:** "Not attached to an active page" is typed `page_crashed` with a 5 s wait on a live page (`crates/goodfetch-cdp/src/failure.rs:109`); a key press cut mid-gesture leaves its modifiers down (`guard.rs:265-273`). [code-page-driver-6, -7]
- **The launch switches were never reconciled with Playwright's automation list.** [code-page-driver-5]

### 2.6 The page crate: Interception, the egress relay, clean-up, the Extractor

**Sound, keep.** The Interception's semantics: one written order, and unanswered Routes fall through where Playwright stalls. The relay does not terminate TLS by default and is the real rebinding guard. Proxy failures typed on `Proxy-Status`. One tree per page and a demand plan in the Extractor.

**Not sound.**

- **Every request of every page is paused, with no off state.** `pause_requests` is unconditional, on `*` at the request stage (**[me]** `crates/goodfetch-page/src/interception.rs:552`, `:1083-1096`). A page with 150 subresources costs about 456 `Fetch` messages, 152 spawned tasks and up to 604 adblock checks, and a slow engine stalls the page. Playwright enables `Fetch` only when a Route or credentials exist. The register admits it (`C5.fetch_messages_no_rule`: contract 0, today 3.167). [code-page-network-1, adr-page-collie-1]
- **#1895's way to a free off state may contradict Chromium,** which refuses `handleAuth` with empty patterns, while the relay's credentials arrive only through `Fetch.authRequired`. Read from Chromium's source, not tested on the pinned build. [code-page-network-2]
- **Three default-on features have no cheap state:** the Consent prompt runner registers its 583 KB bundle for every frame of every document even with `consent.handling` off (`consent.rs:239-247`); live hiding's `auto` enables `DOM` and `CSS` and rewrites a sheet three times per document; block detection runs `outerHTML.toLowerCase()` on every navigation with no setting. [code-page-network-3, -4, code-collie-exe-4]
- **The Markdown writer recurses without a depth cap on served HTML** (`crates/goodfetch-extractor/src/markdown.rs:66`); a deeply nested page may overflow the stack and abort the engine. The overflow is inferred, not run. [code-page-network-5]
- **The main-content path copies the tree three times and discards most of what Readability computes;** with learning on, its default, a second run happens per page for the Page signature. Spec #2164 covers neither. [code-page-network-6]
- **The streaming pass refuses common HTML** (`<noscript>`, an implied `<tbody>`), so its hit rate on real pages is unknown. [code-page-network-7]
- **The relay's cost per connection is unmeasured, and a relayed Session never speaks HTTP/3.** [adr-page-collie-12]

### 2.7 The crawl: the delivery loop, Datasets, the Session pool

**Sound, keep.** One commit per attempt, fenced twice: Records, links, Key-value writes and the outcome in one savepoint. Staging is memory only. The Session pool is a pure state machine on injected `Entropy`. The SQL tab's sandbox. Memory per URL is none today.

**Not sound.**

- **Under `auto`, a code-free crawl's default, every HTTP hop is a page opened and closed in Chrome.** A choice that is not forced sends "its HTTP from inside its browser" (**[me]** `crates/foxhound/goodfetch-crawl/src/delivery/attempt.rs:886-896`; **[me]** `crates/goodfetch-page/src/pages.rs:928-935` opens an engine page and closes it per fetch). Each Label on each domain also runs its first three requests on `http` and then in the browser (`tier_choice.rs:77-85`). Three readers found this independently. Spider, Scrapy and Colly fetch a default crawl with an HTTP client. [code-crawl-1, code-fetch-tier-1, adr-crawl-1]
- **A Run can finish with a Work item still `leased` and no outcome:** a failed outcome commit is logged and returns, and the finish asks only whether anything is pending (**[me]** `delivery.rs:1935-1946`, `intake.rs:36-42`). #2285 covers the panic, not this. [code-crawl-3]
- **A program handler's page can take another attempt's Lease** (#2103, closed today as a duplicate of #2288's work; confirmed at `crates/foxhound/goodfetch-fetch-tier/src/tiers.rs:1860-1871`). With 16 attempts in flight it is the normal case on the program path, so #2288 must come before any SDK `Crawl` work. [code-crawl-4]
- **After ADR 0142, each discovered URL still costs the run file seven or more b-tree writes and three copies of its text,** and spec #2138 freezes that format (`work_items.rs:56-77`). [code-crawl-2]
- **Identifiers are heap strings from the run file to the Session pool;** the tier choice writes a row per attempt; the in-flight progress is encoded to JSON whole on every change (**[me]** `progress.rs:264-267`; #2134 names it). [code-crawl-6, -7]
- **Parameters are packed in tuples to pass the `too_many_arguments` lint:** about 110 tuple-packed parameters in the product crates, most in the page, crawl and fetch-tier crates, against five `#[expect(clippy::too_many_arguments)]` in the whole workspace (**[me]**, `delivery.rs:382`, `:1255-1257`, `:1889-1890`; the five are at `engine_context.rs:62`, `page_events.rs:550`, `interception/pipeline.rs:182`, `redundant.rs:337` and `xtask/src/compare/trial.rs:834`). `STYLE.md` asks for the `#[expect]`; a tuple hides the same seven values under two names. [adr-testing-b]

### 2.8 The fetch tiers

**Sound, keep.** The failure enum and the one-resend rule; the address check in the connector; cut bodies never reach a handler; redirects, refresh, sniffing and the charset order as pure functions ported from the standards.

**Not sound.**

- **The forced `http` tier is a bare client:** no `User-Agent` or other request header (**[me]** `tiers.rs:2444-2455`), robots.txt included; `proxy: None` hard-coded (**[me]** `tiers.rs:912`; #1640), so ADR 0017's note of 2026-11-07, "the upstream proxy path the Products run is Foxhound's HTTP tier", is false today, and #2232 would wire proxy Error codes on a path no Product reaches; no cookies (#1605); the impersonating client has no caller outside tests (#772). No ticket covers the headers. [code-fetch-tier-2]
- **Sample comparison costs more than browser-only on a crawl of many domains,** and a match needs exact Record equality, so a dynamic page stays on the browser. The choice is relearned in every Run. [code-fetch-tier-3, comp-crawl-frameworks-3]
- **The connection pool has no bound and no setting, and every pool Session of a Run shares one pool,** so a Session replaced after a block looks the same to the site. [code-fetch-tier-5]
- **The body is not `Bytes` end to end, and its whole decompression runs on an async worker** (`driver.rs:679`, `:764-771`); `STYLE.md` forbids both. #2187 plans part. [code-fetch-tier-6]
- **Redirect following is written three times,** against ADR 0129. [code-fetch-tier-7]
- **`light_browser` is one `lightpanda fetch` process per request,** off by default; `discovered_api` replays GET only. Present them as experimental. [code-fetch-tier-8]

### 2.9 The Frontier

**Sound, keep the rules.** The URL key, Scope, the caps, the Politeness rule, the robots.txt and sitemap parsers, the per-domain fairness and the model tests.

**Not sound: rebuild the state under them.**

- **The cursor rule takes any same-path link with another parameter for a cursor, then refuses a listing's later offset pages as duplicates, in a Run that stays `complete`.** `frontier.learning: false` does not switch it off (`crates/foxhound/goodfetch-frontier/src/rules.rs:713-760`, `admit.rs:233`). A silently dropped page is the worst failure a crawler has. [code-frontier-1]
- **A Learned rule needs three pages, holds host-wide, blocks the fetches that could contradict it, and never gives its merged URLs back.** A differing pair does stop a rule and gives the visited identities their keys again (**[me]** `rules.rs:1018-1030`, `learn.rs:147`, `identity.rs:275`). But once the rule holds, the URLs that could form such a pair are refused unfetched, so only a request already in flight can contradict it, and the URLs it refused or ended are not admitted again. Spec #1836's "undone by the first contradicting pair" holds for that one case. [code-frontier-2]
- **Nested sitemap fetches bypass Scope, the bounds and `crawl.max_requests`,** and 50,000 entries are admitted in one writer job. [code-frontier-5]
- **Picking the next Work item walks every domain three times** (`queues.rs:409-426`, `:494-520`). [code-frontier-4]
- **#2169 keeps each identity as text with string IDs, about 95 bytes a URL;** an interned host prefix, an arena and integer IDs stay exact at about half. [code-frontier-3]
- **Every rule module is written against `&rusqlite::Connection`,** so ADR 0142 is a rewrite of the crate's storage, not a move. [code-frontier-9]

### 2.10 The executables and the build

**Sound, keep.** The composition roots are explicit lists; the crate-level boundary is enforced by `deny.toml` (no crate outside Foxhound depends on a Foxhound crate); one entry serves both Products; logging and OTLP have real off states. The name-level rule is not kept: the engine imports the protocol's `foxhound` module (**[me]** `crates/goodfetch-engine/src/runs.rs:65`), the check ADR 0099 promises does not exist (#2231), and the CLI holds Foxhound's contracts as strings. [code-collie-exe-5]

**Not sound.**

- **The executable's own resident pages already exceed the memory targets:** 57 to 67 MiB of an RSS near 208 MiB in ADR 0138's measurement (`docs/adr/0138-…md:23`), and 42 MB of 115 to 118 MB on 2026-11-06 at `cc72b0f93` (`rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md:117`), against targets of 8, 16 and 32 MiB (`TESTING.md:1241`). Spider's are 6.7 MB. The executable itself was 158 MB on that day against Spider's 15.8 MB (`:186`), 2 MB under its raw ceiling of 160 MB (**[me]** `xtask/src/size/budget.rs:28`), which no gate reads and which V8's 43 to 60 MB will pass. [adr-ops-release-6, restated] The ceilings file does not exist, the release profile has no profile-guided optimization, and V8 is not linked yet. [code-collie-exe-1]
- **Every command, and every Attached engine an SDK starts, rewrites the installed-executables list with two syncs before its work** (`crates/goodfetch-collie/src/executable.rs:650-652`). [code-collie-exe-2]
- **The startup gate measures `--version` only;** a real command runs about a hundred `schemars` generations first. [code-collie-exe-3]
- **The engine is one 64,000-line crate at the root of a linear chain** (protocol → engine → page → frontier → fetch tier → crawl → Foxhound); the Frontier depends on the page and CDP crates. [code-collie-exe-7]

### 2.11 Tests, harnesses and gates

**Sound, keep.** The comparison's method (fresh processes, interleaved trials, a same-work check before any figure) is stricter than any rival's. The no-retry rule has found real product races. Counted work as a tripwire. The in-process engine seam, the crash VFS and the independent oracle.

**Not sound.**

- **No figure against a competitor exists at `main`, none gates a change, and every figure on record shows Goodfetch behind** (section 5). The reports folder holds a README; the outputs of 2026-11-06 were lost with a temporary folder. `GATING` is `Informational` (**[me]** `xtask/src/perf/budget.rs:40`), and "no test asserts elapsed time". [code-xtask-ci-1, adr-perf-refactor-1, code-tests-1]
- **Counted work held the wrong quantity:** instructions showed a gap of 4.3 times (Callgrind, user space) to 5 times (`perf`, with the kernel) where throughput showed 12, because no counter sees a hop, a wait or a core left idle. 54 of 85 enforced rows sit above their Cost contract under 33 Exceptions that all expire on 2027-01-30. [code-xtask-ci-3, adr-perf-refactor-4]
- **During the refactor a merge proves lint and in-process tests:** about 4,000 of 10,337 test cases, every Chromium test and `just counts` wait for the spec's pull request; the backstop is off; the Release suite has never been green. [code-xtask-ci-2]
- **Concurrent attempts, Leases and pages have no test that explores interleavings:** the delivery model runs at a handler concurrency of 1, and the Simulation of ADR 0060 does not exist (#359). #2103 was found by reading. [code-tests-2]
- **The oracle judges Foxhound on catalog, Markdown and encoding tasks only.** No trap, limit, sitemap or login task is ever submitted. [code-tests-3]
- **Tests and harness are 1.45 times the product,** and the same behaviour is proved at two or three seams; `xtask` is 58,000 lines of source, a fifth of it for workflows that are switched off; `TESTING.md` is 603 KB and contradicts itself. [code-tests-4, code-xtask-ci-7, -8]
- **The gate is judged by the pull request's own scripts.** [code-xtask-ci-4]

### 2.12 The Console, the Kennel and the repository

- **The Console's removal (#1749) is in no step of the order of work,** though its start condition has merged: 26,000 lines in `console/`, 3,900 engine lines, about 20,000 lines of tests, half the npm lockfile, a default listener on every Daemon, and a Node build before either Rust executable compiles. Ten refactor specs would carry and gate code that ADR 0137 has already removed. [code-console-docs-1, code-engine-transport-9]
- **The Kennel is 17,800 lines whose screen has never been run,** built on a private Rust Client because no Rust SDK exists. [code-console-docs-3]
- **A first user can learn nothing from the front door:** `README.md` does not say what the Products do or how to build them. [code-console-docs-2]
- **Nine folders are one-line READMEs;** `rnd/` is 46 % of the tracked bytes. [code-console-docs-10, -11]

### 2.13 The decisions and documents

All 147 ADRs were read in full, in ten groups by theme; `appendix-adr-by-adr.md` gives each ADR's decision, what of it is built (with a citation a reader checked) and a verdict. What follows is what the corpus shows as a whole.

**Sound, keep.** The decisions that set Goodfetch apart are right and mostly built: two-level fencing by Run epoch and Lease (0003), portable run state (0002), one egress policy (0017), nothing leaves the machine unless configured (0043), contracts from Rust types with Error codes by remedy (0038, 0079), the direct CDP driver with the Guard (0019), Playwright's names with routes that fall through (0085), outputs staged with their attempt (0103), URL identity learned on evidence with Completeness as a reported axis (0005, 0120), browser parity of redirects and decoding (0118, 0119), settings never Cargo features for the executables (0038), a login through one Session source (0056), Secret placeholders bound to domains (0092), Value transforms (0123), the Plan as a local file with a Target fingerprint (0009, 0091). The SDK guarantees of ADR 0077 and the nesting timeouts of ADR 0080 are a better design than Playwright's on its users' top complaints.

**What the corpus costs.**

- **391 lines in 75 of the 147 ADRs record an agent's decision still awaiting the owner's reading** (**[me]**, `grep -c -i "pending owner review\|awaiting the owner"`). Some set defaults and guarantees: the egress relay for every Session, the sampling counts of the tier choice, HTTP/1.1 on certificate-exception hosts, the Crawl-delay timing rules. The owner has not decided what the documents say was decided. [adr-crawl-7, adr-security-stealth-11, adr-engine-runs-12]
- **An ADR says "is" for code that does not exist.** By the readers' checks, the central decision of about a third of the ADRs is not built: Sinks (0008, 0026), Hooks (0104), the Response cache (0046), the Partitioned crawl (0054), the Continuous crawl (0139), Daemon groups (0055), the Script sandbox (0051), every stealth method (0035), every AI verb and Plan (0009 to 0013, 0091, 0100), the Browser host (0022), the Lent page (0089), the Rust crawl API (0111, 0112), the Simulation (0060), the public benchmark (0025), the memory-first Run state and the page owners (0142, 0143, 0145, 0146). Nothing in an ADR's header tells an implementer which is which.
- **The rule is hard to find under its amendments.** ADR 0135 holds 21 amendment paragraphs that make 8,081 of its 12,070 words, out of date order; ADR 0093 holds 62 notes and reverses a Rust handler's bounds three lines after stating them; ADR 0142 changes what nine older ADRs promise, and six of them carry no note. [adr-testing-b-7, adr-crawl-7, adr-engine-runs-5]
- **ADRs decided the SDK's shape in detail before any SDK ran.** Sixteen ADRs fix it; the sketch behind them is signatures only and was never run. [adr-sdk-api-1]
- **`TESTING.md` is 603 KB in one file** with 40 lines over 2,000 characters, and it contradicts itself and ADR 0064 on retries and stress counts. `STYLE.md` holds where a tool checks it and drifts where none does: `mpsc::unbounded_channel` is used at `crates/goodfetch-engine/src/daemon.rs:537` against its own rule, and a second lock is held across an `.await` at `crates/goodfetch-page/src/driver.rs:833`. [code-xtask-ci-8, code-console-docs-8, code-page-driver-8]
- **`GLOSSARY.md` lists `framework` under _Avoid_** while the owner's goal is "the most efficient, performant and complete open source framework". The extractor has a type named `Product` and the workspace has four types named `Plan`. [adr-ai-products-10]

**Decisions I would reverse or reopen** (each is in section 6 with its options): the default HTTP leg under `auto` (0020); the fixed one request and one second per domain as the default (0086); the Rust SDK as a JSON-RPC client of its own linked engine (0024, 0081); Firefox and WebKit through Playwright's driver (0019); stealth led by a Goodfetch-built Chromium on six targets every two weeks (0035, 0074); V8 embedded in both executables (0051); Daemon groups (0055); sixty first-party Sinks (0026); two executables (0084); a published benchmark only from a host the Money rule declines (0025, 0076); the Agent as one action per step (0100); libvpx in the engine's process (0130); the per-install layout (0002).

## 3. The specs and tickets

The tracker was dumped three times on 2026-11-10; all figures are from the last dump, taken after the chief of staff said the corrections had ended: 1,439 open issues, of which 61 specs and 1,378 tickets. Every open spec was read whole. Every open ticket of the ten refactor specs was read whole and checked against the code. For the other specs, readers read between 40 % and all of each spec's tickets whole (the counts are in each reader's notes) and every ticket's header and dependency edges. `appendix-spec-by-spec.md` holds each reader's full verdict, with a line per ticket that needs something.

### 3.1 What is wrong with the tracker as a whole

These seven facts matter more than any one spec's verdict.

1. **91 tickets whose work merged on 2026-11-01 are still open, and 289 open tickets wait behind them.** Pull request #1583 named 99 tickets "Part of"; 91 are still open, in 21 specs (#213: 20, #577: 13, #581: 10, #564: 9, #579: 6). 289 open tickets have at least one of them as an open blocker, and 45 are blocked by nothing else (**[me]**, script over the dump and the pull request's body). The Rust client crate (#1221) and the MCP tracer (#1359) wait on #214 alone, which is built. What each still lacks is in an untracked `partial.txt`. Some cannot close at all: #702's Firefox criterion needs #739, which it transitively blocks. The tracker's frontier is therefore wrong. [spec-engine-runtime-1, spec-client-collie-a-3, spec-site-access-collie-2]
2. **`ready-for-agent` is on 1,328 of 1,378 tickets and says nothing.** 185 of them have no open blocker. Outside the refactor specs, 97 of 1,263 tickets cite a code path and 18 hold an `Existing code` list. In a sample of 20 feature tickets, 7 of the 16 that state something about existing code were false, stale or presumed code that is not built. ADR 0144's sweep is not built (#2242). [adr-testing-b-3]
3. **Most feature tickets were written before the code they will build on is rewritten.** The specs for the SDKs were written at `28c56ec` (2026-10-16), 5,333 commits ago. Tickets describe per-page SQLite work that spec #2138 removes, a `PageDriver` and `Turn` that spec #2256 replaces, and a `Run` handle that spec #2255 removes; where an amendment exists it sits in a comment, not in the body. #2304 re-reads eight `Existing code` lists after the page rework; none of them is in area 5, whose 56 tickets edit the page crate. Only #723 waits for the rework; #721 is takeable today on files the rework rewrites. [spec-site-access-collie-1, spec-engine-runtime-2, spec-collection-4]
4. **The Console is still asked for in 109 open tickets and 43 of the 61 open specs,** eight of them `ready-for-agent` under closed specs (#830, #859, #862, #896, #918, #1202, #1232, #1235). [spec-scheduling-hostgate-3, code-console-docs-5]
5. **Every SDK ticket delivers three languages at once, and the Rust crawl is ordered behind Python's, which is behind TypeScript's** (#1469 waits on #1468, which waits on #1467). So no language holds a `Page` or a `Crawl` before the slowest. By the tracker, the first program that navigates, clicks and reads has 48 open tickets before it; the first crawl with a handler has 53 in TypeScript and 58 in Rust. By the code, a TypeScript `Page` is one unfiled ticket away: `connect()` and `start()` exist and the generated layer already wraps `run.new_page`, `page.goto` and `locator.click`. [spec-client-collie-a-1, -2, spec-client-collie-b-4, spec-client-foxhound-3]
6. **Edges that are missing, and edges that are not real.** Missing: #1237 → #722 and #1296 → #724 (the SDK's actions and reads need the engine tickets that build them); #2279 → #721 (the rework before the page tickets); #2172 → #239, #1541, #240; #2258 → #1544; #2167 → #1546, #254, #248; #1265 → #667. Not real: #2170 behind #2167; #2176 behind #2173; #1012 and #1028 behind #977 (a headful browser and a version check do not need the Goodfetch Chromium); #732 behind Foxhound's #1137; #2179 and #2180 behind #2279 (see section 4); #346's outgoing edges. The graph itself is clean: 3,175 open edges, no cycle (**[me]**), with one exception of meaning: #214 and the SDK tracers wait on each other through "Part of" remainders.
7. **Specs block one another in loops, so no spec can be finished whole.** Computed from the open blocked-by edges of the third dump: 38 feature specs sit in one loop of blockers that holds 997 open tickets, and the refactor's specs block one another in both directions (tickets of #1838 block five of #2138's and tickets of #2138 block six of #1838's; #2212 and #2139; #2256 and #2139). The assessment of 2026-11-09 counted 30 specs and 822 tickets at its date. Since 2026-11-10 the full gate runs once per finished spec, on the `spec/<n>` branch, so a run has to follow a step of the order, not a spec, or the specs have to be re-cut until each runs alone. [E10]

### 3.2 The refactor campaign, spec by spec

Every ticket of these specs was read whole; `notes/ref-*.md` gives a row per ticket. Of about 90 citations opened in the tickets of #2255, #2256 and #2139, none was false; the corrections of 2026-11-10 hold.

| Spec | Open tickets | Verdict | What I would change |
|---|---|---|---|
| **#2212** `just compare` measures Spider honestly | 13 | **Change** | Split #2213: the row that carries the bar (no subscriber on the raw cell, both sides built for one target) blocks; the sensitivity rows do not. Split #2281: Foxhound's own profile of the raw cell and of a default crawl at today's `main` needs no Spider and comes first, before the HTTP tickets it should justify. Add: a timed cell of 100,000 pages or more, realistic page sizes, a sweep at 16, 64 and 256 in flight, a bar on #2284's cell. Make the bar the best of a competitor's rows, its recommended allocator included (Foxhound links mimalloc, Spider's side sets none). |
| **#1838** Shared paths at their Cost contracts | 25 | **Split and merge** | Not a campaign of its own. Fold #1892 into #2271, #1893 into #2270, #1894 into #2272, #1895 into #2268 and #2269, #2071 and #1891 into #2264, and the admission tickets into #2138, each with the criterion "its rows at their Contract". The engine's services (E1 to E4, F4, the lints, #2106, #2132) depend on no rewrite: run them now, and merge `spec/1838`'s 12 commits, which sit 687 commits behind `main`. About 30 of 80 line citations opened in eight of its tickets still point at the work named: repair #1886 before step 2 and rewrite the others from a fresh profile. |
| **#1577** the optimization pass | 3 | **Change** | Split the closing: a ratchet on Foxhound's own instructions and bytes per page now, with the reference build pinned at today's `main`; the owner's ceilings last. Give each of the 33 Exceptions the date of the step that removes it: all expire on 2027-01-30, and the register check then fails every merge. |
| **#2138** memory-first Run state | 17 | **Keep the architecture, change the plan** | One owner of the Frontier reached once a page is Spider's own design, so the actor is no new hop. (1) Build a tracer second, right after #2166: on the raw cell's settings only, memory holds the visited set, the pending items and the Leases and hands the writer sealed batches. Today seven tickets are built "still file-backed", memory becomes the truth at the eighth and the first `batch` figure is read at the seventeenth. (2) Re-cut #2168 and #2169: #2168's own row (`F2.page_waits` 0 at `batch`) needs the Frontier in memory, which #2169 builds after it. (3) Let the run file's tables change: the Product is pre-release, and the frozen format costs seven or more b-tree writes and three copies of its text per URL. State that a batch holds each dirty row's final state. (4) Add the crash cases: at `batch` a page that kills the engine is retried without bound; a `run.add_seeds` answered from memory is lost by a crash. (5) Carry the Frontier's correctness defects (section 2.9) into the rewrite as tickets, or the rewrite preserves them: #2287 requires identical decisions. (6) Fix `push` (one call and one writer transaction per Record) while the actor is designed. Split #2168 in three and #2172 in two; start #2170 with #2243; put #2174's model before the batch code. |
| **#2255** a live Run is an identity and one value per power | 9 | **Change** | Keep the identity, the rule and #2258. 80 to 90 % of calls on a `Run` read only the identity, and the spec moves no page per second. Replace "one value per power at each call site" by the identity plus one named record per domain, or the rule will be met with tuple-packed parameters. Answer #2299 "as recommended": it is `needs-info` and transitively blocks every later step up to #2183. Widen #2258 to "the registry's loop awaits no file". Do not make the page crate's tracer (#2263) wait for it. |
| **#2256** a Session, a Page and a browser each have an owner | 19 | **Keep the design, change the plan** | The design is right and fixes a real hang. Run #2263 on today's `Run`, carry a click and one read, and time it against #2300 before 18 tickets follow. Add the two things no ticket holds: the connection parses an envelope only and each reader decodes once, typed, the methods it registered (every CDP event is parsed to a JSON tree today, whoever wants it); and a send that does not await, without which an owner that "never awaits the browser" has no primitive. Make the 4,096 bound a setting. Name all seven standing readers of a Page in #2265 (it names three) and the Session-keyed tables in #2273. Decide push or pull for worlds and navigation reads before #1892 is built on the owner. List the kept behaviours (the Run's span on every task, the proxy's sticky lifetime at a stop) with a test each. |
| **#2139** the browser pool grows with concurrency | 8 | **Split and reorder** | Part A (#2177, #2178, #2180, #2179) right after #2138, with a browser reading: these fix the two measured causes of the browser gap (Sessions opened eagerly, healthy browsers recycled; recycling off took the crawl from 82.7 s to 64.3 s) and none touches a file the page rework owns. Part B (#2181 merged into #2182, #2294, #2183) after the rework. This reopens the owner's answer of 2026-11-10 (#2254 Q5), on that evidence. |
| **#2164** the extraction path | 10 | **Change** | Keep the rule index and the per-host cache (#2185, #2186 split). Re-scope the streaming half: at the defaults the streaming pass never runs, because learning is on and the Page signature needs a tree (**[me]** `untouched.rs:165-168`), and the pass refuses common HTML; measure its hit rate on real pages before #2187 to #2189. Add one ticket for the main-content step's own waste (three tree copies, a second run per page) and one quality cell on a public corpus beside #2136. Move #2288 to #2138 or #2194. |
| **#2194** analysis backpressure and host fairness | 3 | **Change** | Keep both ideas. Fold #2197 into #2138's admission group, where the queues will live. Say that `waiting` is a throttle and `all_bodies` the bound. Split #2195. |
| **#2165** Foxhound's peak memory | 8 | **Split and reorder** | Run the build tickets (#2199, #2201, #2202, #2203, #2204, #2208) right after step 2, so every acceptance is read on the executable that ships. Do not adopt 2 Tokio workers and 4 blocking threads as defaults on a measurement at 16 in flight on loopback: they have Machine authority, so a Run cannot raise them. Train the profile on a mix of scenarios, not scenario 1 alone. Replace the bar at 100 and 1,000 pages, which measures start-up, by peak and plateau at 10,000 and 100,000 pages at 16 and 256 in flight on pages of realistic size. |

### 3.3 The feature specs

| Spec | Open | Verdict | What I would do |
|---|---|---|---|
| **#130** Repository, CI and release | 31 | **Split** | Close what is built. Create a **first preview** spec of about eight tickets (#138, #139's branch cut, #140 reduced to crates.io, npm, PyPI and the GitHub Release, #141 after #1936, one image from #202, a README): today `0.1.0` is the last checkbox of #144, behind the nightly channel, five OCI tags, charts and skew jobs. Split #144 in four. Park the cadence machinery and the hosted CI, which is switched off (10 of 11 workflows). |
| **#152** Proving ground and conformance | 27 | **Change** | The Proving ground and the harness are built and sound. Rewrite the `bench/` half (17 tickets) around the harness that exists (`xtask compare`), with a host class that can be published and families an outsider credits. Unblock #237 (the governor's default ceilings) from #178's TypeScript port. |
| **#213** Engine runtime | 48 | **Split** | Close the 21 built tickets on what merged and file each remainder where it can be done. Keep #1544, #1546, #1550, #254 and the hardening tickets as its live scope, plus six new tickets for the defects of section 2 (the governor's halving, the Connection's read gate, `accept`, the resume that overwrites, the WAL, the governor's reservation). Move the platform tickets (#229, #233, #240 to #249, #258, #1617) to a spec of their own, last. |
| **#325, #326, #327** Test infrastructure | 72 | **Dissolve as specs** | 53 of the 72 tickets build harnesses for things that do not exist yet (SDKs, MCP, AI, upgrades between releases, the Goodfetch Chromium). Move each under the feature spec whose tracer needs it. Run first: the five gate-host defects (#2306, #1797, #1631, #1733, #1661). Create: a seeded-interleaving run of the delivery model before #2138's rewrite; a fuzz target for CDP framing and event decoding under #2256. |
| **#563, #564, #565** Security and egress | 75 | **Change, then split** | Sound and mostly built. Rewrite the 17 merged tickets to their remainder. A first release needs the Secret placeholder chain (#654 to #657) and the egress remainders; the Exposed Daemon, Daemon groups and webhooks wait. Rewrite #1895: its free state cannot be reached as worded. Create tickets for the Markdown recursion and for Collie's robots.txt fetch on every origin. Defer the Script sandbox and the Wall allowance; cut the paying part of Paid fetch. |
| **#576, #577, #578, #594** Site access, Collie | 56 | **Change, after the rework** | Close 14 tickets on what merged. Rewrite #577 as one spec read at the commit the page rework ends on, with `Existing code` lists, and make #2279 block every ticket that edits the page crate. Create tickets for the three defects of section 2.5 (the Guard's scroll and click point, `logged_out` on a fresh Session, `page_crashed` on a live page), for the launch switches, and for Locator composition (`filter`, `and`, `or`), which ADR 0085 decides and no ticket builds. Split #739 (section 6). |
| **#579** Site access, Foxhound | 36 | **Change** | Six open tickets are built. The tier it calls cheapest is not the default path and is incomplete where forced: create the ticket for a Session's HTTP headers (no ticket covers the `User-Agent`), and order #1640 (proxy) and #1605 (cookies) before any success-rate or default-crawl reading, and #2232 (proxy Error codes) after #1640, since no Product sends HTTP-tier traffic through a proxy today. Defer Paid fetch (#779 to #782). |
| **#598, #599, #600** Stealth and Challenge solving | 61 | **Split** | Nothing of the catalog exists beyond block detection and proxies. Half of it needs no Goodfetch Chromium and waits behind it through wrong edges: free #1012 (headful) and #1028 from #977. Relabel #445 `ready-for-human`: it is the owner's decision (section 6). Add competitor arms to #189, or no lead can be shown on the Access family. |
| **#580** Collection, Collie | 24 | **Split** | `page.formats`, Downloads and the Key-value store are core; the Response cache, Response recordings and WARC are later. |
| **#581, #582** Collection, Foxhound | 67 | **Split and update** | 15 open tickets are built; at least 14 bodies describe per-page SQLite work that #2138 removes. Create tickets for the three Frontier defects (the false cursor, the Learned rule that only a request in flight can stop and that never gives its refused URLs back, nested sitemaps) and the trap rule that a dated calendar never closes. Sinks: 17 tickets first (files, object stores, PostgreSQL, SQLite, a signed webhook, the SDK-handler Sink), 6 later, 7 cut (#1167, #1181, #1184, #1187, #1190, #1196, #1200). |
| **#1836** Continuous crawl | 21 | **Keep, reduce to a first build** | 13 tickets: the `revisits` table, the Revisit policies, Syndication feeds as seeds. No Rust crawler, Scrapy or Crawlee has it. Correct "a wrong merge is undone by the first contradicting pair": it holds only for a request in flight when the rule was learned, and the refused URLs stay refused. |
| **#583, #584** Self-hosted deployment | 34 | **Split** | A first release needs a container that can be reached: #1260, #202's image, #1262, #667's upstream-TLS half, #1265, #1271. `daemon run` refuses any non-loopback address today. The service install and the ops endpoint are built. The rest follows the decision on Daemon groups. |
| **#586, #587** Cloud-readiness contracts | 35 | **Defer** | 19 tickets build Goodfetch Cloud's half of contracts whose only consumer is the Stub gateway. Keep the routing rule and the `caller:` Secret references, which are built and cheap to hold. |
| **#588, #589, #590** Scheduling | 33 | **Split in three, defer two** | Keep what an outside cron needs (Run tags, an idempotent start) and change tracking, which five tickets across four specs duplicate; move #1033, #1040, #1045, #1049 to #581, unchained from the scheduler. Its Baseline rule reads a Verdict that is always `verified`. |
| **#595, #596, #597** Plugin protocol | 71 | **Split in three and reorder** | Nothing is built. (a) A program's own Plugins: kind contracts, the registry, SDK handlers and Hooks in code, run with the SDK specs. Today a program's own Sink (#1169) waits for `plugin add` over OCI (#889) and the signed index (#911): split each kind ticket into a contract-and-handler half and a process half, and cut #1129←#1124 and #1485←#1144. Create the ticket that gives Hooks in code their stage names, wire contexts and Error codes: the four `hook_*` codes are absent from the catalog. (b) First-party process Plugins, later. (c) 45 tickets of OCI distribution, signed Plugin index and conformance per community Plugin: a platform, deferred. Linux confinement (#813, #816) is needed earlier by the Script sandbox than its place behind the Plugin handshake allows. |
| **#601, #602, #603** AI and agent | 61 | **Split and reorder** | Nothing is built, and #601 and #602 cannot run as specs: 31 edges cross them. Re-cut into specs that each run alone, in this order: (1) the `ai` snapshot with Element references, `getByRef` and `expect`, with the MCP tracer and the CLI: no model, no ledger; (2) the model layer alone, on the Scripted model; (3) the verbs, Grounding and safety; (4) Plans. Add the missing edge from #829 and #834 to #1550: `act`'s "never sent twice" stands on an Effect journal that does not exist. Cut the edge that makes the first model call wait for the crawl's Run-state refactor (#829 → #232 → … → #2167). Create a ticket that teaches the Fake model the answer forms the verbs ask for. Write down the rule that makes an AI action an Effect before #834. Decide the Agent's loop (section 6). #603 last; merge #1127 into #1969. |
| **#604, #605, #606** Client surfaces, Collie, 1 to 3 | 52 | **Keep the decisions, change the cut and the order** | File the TypeScript `Page` slice and run it beside the refactor. One language leads each concern; the others follow as their own tickets against a declared conformance case. Split #1233 (three generators in one ticket). Split stories 241 to 274 (Integrations, the HTTP listener, Notification providers) into a deferred spec. |
| **#607, #608, #609** Client surfaces, Collie, 4 to 6 | 119 | **Keep the content, split #608** | Split #1364 in three so the snapshot with Element references joins the MCP server without waiting for the Agent, research and Code mode; create the page-crate ticket for the snapshot's default mode. Add a hand-written agent command group to the CLI. Defer #1400, #1401, #1403, #1405, #1406, #1408, #1409, #1411, #1387, #1388, #1389, #1398, #1380, #1381, #1382, #1367, #1425. Rewrite #1188, #1199, #1203, #1206 to what is left. |
| **#610, #611** Client surfaces, Foxhound | 72 | **Split and reorder** | (a) The crawl in code; (b) the surfaces around it, deferred (#1484, #1485, #1490, #1491, #1497, #1514, #1515, #1518 to #1530, #1532, #1533). In (a): the three languages are siblings and Rust is built first; add `page.read(fields)` before #1473 and a Rust in-process read; add one ticket that measures a handled crawl. |
| **#1749** take the Console out | 8 | **Keep, move to the front, amend** | Section 4. Amend: remove `Surface::Console` and `--console-address`; correct #1752, which orders the removal of "the browser cache's file format", the Browser cache of Pinned artifacts; say which surface the six person-only operations keep. |
| **#1937, #1943, #1957** a person acts through a Client | 80 | **Split in four** | Keep 27 tickets: a person answers in the CLI (#1938, #1939, #1940, #967's and #1096's CLI halves, #1064, #1068, #1112, #1120, #1094, #1101, #1075, #1079, #1143) and the Run trace with its Timeline (#1026, #1032, #1038, #1044, #1048, #1059, #1110, #1238). Free them from the Live view: today `human_pause.answer` and a Reconciliation wait for the Live view tracer (#959) through #967, #1096 and #1064. Defer the JPEG Live view and Attended Sessions. Cut from the framework accounts and roles, the Client relay, WebRTC and libvpx (#999, #1004, #1177, #1941, #1125, #1942, #1131, #1135, #1138, #1147, #1185, and #1943 whole): none of their dependencies is in `Cargo.lock`. |
| **#1969** a crawl drafted from a prompt | 9 | **Keep** | Merge #1127 into #1717; run #1972 early. |
| **#1978** Evaluations for the building conversation | 17 | **Change** | Make its frame (#1712, #1980 to #1983, #1993) the frame of every AI Evaluation; keep the verb jobs; defer the conversation's with #2006. |
| **#1995** Working copies merged by a CRDT | 12 | **Split and defer** | A single-writer Working copy is all the conversation needs. The CRDT, co-editing, the relay case and presence are a multi-user editor, not a framework. |
| **#2006** a Building conversation on the engine | 18 | **Defer whole** | Move its loop mechanics (#2008, #2009, #2010) into #601's loop first. |
| **#2023** a Host gate | 13 | **Keep the design, build two tickets** | #2024 and #2025 (the ADR and the seam) with the refactor; the rest when a host exists. |

**Tickets with no spec (96) and under closed specs (15).** Twelve parentless "needs" tickets (#1663, #1667, #1685, #1698, #1710, #1716 and six more) block 18 spec tickets directly and 48 transitively; they are not slices, belong to no spec, and no step of the order names them. Six Console tickets left open under closed specs (#859, #862, #896, #1202, #1232, #1235) sit in the blocker chain of 93 open issues, all of #2006 included, and no run will ever take them: close them, keeping #859's built engine half. The Recipe, step-list and relay tickets are deferred with #1995 and #2006. The crawl-as-data tickets (#1805 to #1810, #1812, #1817, #1972) are unlabelled and parentless, and deserve the first place among Features: they extend the code-free crawl that works today, which gives one Record per page under one Label, into a real alternative to Firecrawl's `/crawl`. 32 open issues carry no label and are invisible to every frontier. The owner tests #289 to #291 are written for milestones that no longer order work.

## 4. The plan: the order I would build in

`docs/agents/rollout-order.md` was read at `b4c35e5d5`. Its order: (1) the optimization pass, merged; (2) the Spider arm, the base run and five HTTP tickets of #1838; (3) #2138; (4) #2255; (5) Collie's first reading and #2177; (6) #2256; (7) #1838's CDP tickets; (8) #2139; (9) #2164; (10) #2194; (11) #2165; (12) the rest of #1838; (13) the figures, ceilings and `GATING`; (14) "Features", unordered.

The direction of the refactor is right: memory-first Run state, a Page with one owner, a pool that grows on demand, and a measured bar against the fastest competitor that did the work. I would keep those four. What I would change is what is proved when, what a user can hold when, and what "Features" means.

### What is wrong with the order

- **It measures after it builds.** The base run (#2281) is ordered after the tickets it should justify, nothing in step 2 or 3 waits for it, and the first figure of the new Run state is read by its seventeenth ticket. The page rework's one timed reading follows all 19 of its tickets.
- **It keeps both Products unusable until the end.** Every refactor acceptance is read through the CLI's code-free crawl or a Rust harness. No program holds a `Page` or a `Crawl` before step 14, so sixteen ADRs on the SDK's shape stay untested while the refactor reshapes the `Run`, Session and Page internals that the SDK is the first real user of.
- **It carries dead weight through every step.** The Console's removal is in no step.
- **It holds measured wins behind unrelated work:** the pool's part A behind the page rework, #2165's build cuts behind three acceptances that are then read on an executable that changes, the engine's services of #1838 at step 12.
- **Step 14 is 1,152 tickets with no order,** about 340 of them platform work, with a tracker that cannot say which are built.

### The order I would build in

Each step names what it proves. A step that names a decision waits for the owner (section 6).

**0. Put the tracker and the decisions in order (no code).** Close the 91 merged tickets on what merged and file their remainders; close the Console tickets under closed specs; attach or close the parentless tickets; answer #2299; take the platform specs out of `ready-for-agent`; relabel #445 `ready-for-human`; correct the edges of section 3.1. Since specs block one another in loops (section 3.1, item 7), run each step below as one branch with one full gate, whatever specs its tickets come from. Decide what `auto` is, what V1 is, and whether the comparison may be published. *Why first: every later step reads the tracker to know what is ready, and it is wrong today.*

**1. Take the Console out (#1749, amended).** *Why: its start condition merged on 2026-11-01; every gate until it lands builds, embeds and tests a Console; step 4 of today's order would rewrite 3,900 engine lines that are decided dead; either Rust executable then builds without Node.*

**2. Measure where both Products stand, and guard it.**
- Foxhound's own profile at `main`, by module, of the raw cell and of a default crawl (half of #2281; needs no Spider).
- #2213's bar row; then the base run of the matrix, filed.
- New cells in #2212: pages of realistic size, a timed site of 100,000 pages or more, 16, 64 and 256 in flight.
- A ratchet from that commit: instructions and bytes allocated per page of the in-memory crawl must not grow, with the reference build pinned. It is no ceiling and needs no tuned figure.
- A seeded-interleaving run of the delivery model at a concurrency of 2 to 4, and the oracle's table of tasks per Product.

*Why: a refactor whose purpose is speed needs a figure before its first ticket and a tripwire while it runs; a rewrite of the delivery loop needs a test that explores what it rewrites.*

**3. Give each Product one program a person can run (beside steps 4 to 7, on its own branch).**
- A TypeScript `Page` slice: connect, a Run, a Page, `goto`, click, read. One new ticket; the engine already serves it.
- Collie's reading against Playwright (#2282, #2300) through that program and through raw JSON-RPC, so the SDK's own cost is read apart.

*Why: Collie has never been timed, and ADR 0019 is to be judged on a reading; it should be a reading of what a user writes.*

**4. Fix what loses pages or work, before the rewrite copies it.** The Frontier's false cursor, the URLs a Learned rule refused, which a stopped rule never gives back, learning's evidence without a bound (#2287), nested sitemaps, the Run that finishes over a `leased` item, the resume that overwrites, `off` after a process crash, the Verdict; #2288 and #2290 with their tests; the Connection's read gate; `accept`. *Why: #2138 rewrites the Frontier under a rule of identical decisions (#2287), so a defect that is not a ticket becomes the specification.*

**5. Make the default crawl measurable.** Give the forced `http` tier its headers, cookies and proxy (#1640, #1605 and a new ticket); wire or re-decide the defaults (#1499, #1602); build the decided `auto`. *Why: since 2026-11-10 the default row carries the bar, and today that row is a browser crawl.*

**6. The build cuts of #2165** (#2199, #2201, #2202, #2203, #2204, #2208), with the thread defaults left at `per_core`. *Why: every acceptance after this is then read on the executable that ships.*

**7. The HTTP page path:** #1838's HTTP tickets (#2133, #2134, #1896, #1886, #1888) and its engine services, with `spec/1838` merged; then **#2138, tracer first**: a raw-cell-only slice with memory as the truth and sealed batches, read on the new cells, then the breadth, with #2197 and staged pushes folded in and the run file's tables free to change. *Why: this is the largest measured gap, and the tracer says within one ticket whether one actor and one writer can carry it.*

**8. The browser pool's part A** (#2177, #2178, #2180, #2179), then a browser reading. *Why: these are the two measured causes of the browser gap, and none touches what the page rework owns.*

**9. The typed seam under the catalog, with #2255 reduced to it.** Operations typed, a typed door beside the byte door, the `Run` identity plus one record per domain, the registry's loop awaiting no file. Then the Rust client crate on the typed door and a Rust `Page` slice. *Why: it is the one cost no Rust competitor pays, #1898 needs the same typed entry, and SDK code should not be written against a handler shape that is about to change.*

**10. A crawl with a handler, in Rust and TypeScript,** with `page.read(fields)`, staged pushes and #2288; then a handled-crawl cell in the matrix with a bar. *Why: it is how Foxhound will be used and nothing measures it.*

**11. #2256, tracer first:** a click and a read on a Page owner, on today's `Run`, timed against step 3's reading; then the rework with the envelope-only event parse, the post that never awaits and #1838's CDP tickets folded in; then the pool's part B (#2182, #2294, #2183); then area 5 rewritten at the commit the rework ends on, the Guard's defects and the page API a Playwright user expects (locators #721, actions #722, reads #724, frames #726).

**12. The extraction path** (#2164 with the main-content ticket and a quality cell on a public corpus; #2194).

**13. The figures, the ceilings and `GATING`** (#1931 to #1933), each Exception dated by the step that removed it.

**14. A first preview,** defined by capability: the executables, a program holding a `Page` and a `Crawl` in two languages, the CLI, an MCP server with the snapshot and Element references, one container image, a README that is true, the comparison harness with its reports.

**15. Then, in this order, each a spec that runs alone:**
1. The SDK surface per language, and the rest of the page API.
2. The crawl in code: Hooks in code, the SDK-handler Sink and a core of Sinks, the crawl as data (#1805 to #1810, #1812, #1817, #1972).
3. The agent surface with no model: snapshot, `getByRef`, `expect`, the CLI's agent commands.
4. The model layer, the AI verbs, Plans; the Agent's loop after an Evaluation of both forms.
5. Stealth without a fork: an installed Chrome, headful, the matched HTTP profile; the Session pool's escalation.
6. The security remainders a release needs (Secret placeholders, the unbuilt controls).
7. The Continuous crawl's first build; the Response cache.

**16. A later map,** not a queue: Daemon groups, Cloud-readiness contracts, accounts and relays, video, Recipes and the Building conversation, Plugin distribution, the scheduler, the Host gate, Integrations.

### Where this reopens a decision of 2026-11-10

Steps 8 and 11 put the pool's part A before the page rework (#2254 Q5 put the rework first: the evidence is that #2178 to #2180 write no Page state). Step 14 publishes the harness (#2252 Q13 keeps reports private). Step 5 decides `auto` before a measurement (#2252 Q2 and #2254 Q9 wait for one: the evidence is that the plain-HTTP arm that measurement needs is not a working client today). Step 6 leaves the thread defaults out (the owner accepted 2 workers on 2026-11-07, on a measurement at 16 in flight). Each is in section 6.

## 5. Features and performance against each competitor

Competitors were read from source at the pinned clones (`/mnt/HC_Volume_107255002/review-clones/_manifest.tsv`). The full feature tables, with a citation per cell, are in `notes/comp-rust-crawlers.md`, `notes/comp-crawl-frameworks.md` and `notes/comp-browser-automation.md`; this section keeps what decides the plan.

### 5.1 What has been measured, and what has not

Every figure of Goodfetch against a competitor that exists anywhere in the repository, all on the rented server, on the Proving ground's 1,000-page site at 16 requests in flight:

| Date, commit | Cell | Foxhound | Competitor | Source |
|---|---|---|---|---|
| 2026-10-30, `0fd15a3a7` | raw HTTP, pages a second | about 80; 337 like for like | Spider 11,145; 12,983 | ADR 0140, line 7 |
| 2026-10-30, same | instructions a page; system calls a page | 32 times Spider's; 329 | 1; 12 | ADR 0138, line 14 |
| 2026-11-02, `f7aaaf802` | instruction ratio (the register's value) | 22.799 | 1 | `TESTING.md:1477` |
| 2026-11-06, `cc72b0f93` | raw HTTP, pages a second, at `run_state.durability: off`, robots.txt, learning and the Provenance log off, 16 in flight | 995 | Spider 11,766 | #1931's matrix, a run the owner stopped (`docs/adr/0142-…md:9` and its note of 2026-11-10); the 995 is also in `rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md` |
| 2026-11-06, same | instructions a page; system calls; cores used | 1.99 M; 61; 1.1 to 1.7 | 0.40 M; 12; 2.3 to 3.7 | same |
| 2026-11-06, same | headless browser crawl, seconds | 86.5 | scrapy-playwright 33.8; Spider 35.0 | ADR 0143, line 5 |
| 2026-11-06, `cc72b0f93` | peak memory at 100, 1,000, 10,000 pages, MB, **the product** | 98, 116, 114 | Spider 18, 24, 60 | `rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md:121-122` |
| 2026-11-07 | the same, MiB, on **a prototype build** carrying the cuts of spec #2165, of whose 8 tickets none is built | 21.1, 21.6, 21.7 | Spider 18.4, 22.6, 53.7 | #2198, quoted in spec #2165 |
| none | Collie against Playwright | never timed ("The built engine has never been timed", #2282) | | |

What follows from the table:

- **No figure exists at today's `main`** (#2281 says so), the folder for reports holds a README, and the 2026-11-06 outputs were lost. The register's ratio is 1,030 commits old.
- **Every figure on record of the product shows Foxhound behind.** The one figure ahead, #2198's memory at 1,000 and 10,000 pages, is a prototype's: the cuts it carries are spec #2165's tickets, none of them built.
- **The default crawl has never been measured** (`docs/adr/0142-…md:184`, a note of 2026-11-10). The 12 times was read at Foxhound's fastest switches. The default crawl respects robots.txt, learns, logs Provenance and commits at `full`, and it already paces: with no `politeness.domain.*` set it still waits out a Crawl-delay and takes its Permits on the per-user Politeness file (**[me]** `crates/foxhound/goodfetch-frontier/src/politeness/pace.rs:56-61`), at 6.924 transactions an attempt against a limit of 2 (`TESTING.md:1434`).
- **Every figure above is a whole-trial rate on a 0.1-second crawl.** The rate is the site's pages over the tool's whole process lifetime, spawn to exit (**[me]** `xtask/src/compare/report.rs:177-179`, `trial.rs:752-759`), on 1,000 pages with a median of 294 bytes; Spider's trial lasts under 0.1 s. The owner corrected two parts of this on 2026-11-10 (#2252 Q2, Q8, Q9): the timed target is now read on the steady rate of 10,000-page trials, on the **default row** at the scenario's pace, against the fastest competitor that did the work. Neither is built yet.
- **What that correction leaves:** pages of a few hundred bytes, so parsing weighs nothing; one concurrency, 16; 10,000 pages, under one second of Spider's time, and below the 15,000 links at which Spider changes regime (one SQL statement per URL: `spider@v2.53.9 spider/src/website.rs:1023-1030`). crawlee-rs measures on 58 KB pages, pagesift on 200 sites of 100 pages, OpenSpider on a million URLs.
- **The default row carries the bar, and the default path cannot meet it as designed.** Under `auto` every HTTP hop is sent from inside Chrome (section 2.7), and each Label on each domain is first sampled on two tiers. #2252 says so itself: "with `auto` in the cell a pass is far: on 2026-11-06 the browser cell read 11.6 pages a second against Spider's raw 11,766". The cut waits for a measurement, and the plain-HTTP arm that measurement needs sends no `User-Agent`, no cookie and no proxy today (section 2.8). The decided pacing, one request in flight and one second per domain (ADR 0086), is not wired: both settings are `null` (`crates/goodfetch-protocol/src/foxhound/settings.rs:219-240`).
- **No cell runs a program's handler through an SDK,** since none exists: `just compare` fails a trial in which the engine sends a handler request (`xtask/src/compare/foxhound.rs:94-96`). That is the one cost the engine's process boundary adds and no competitor pays.

### 5.2 Foxhound

**Against Spider (v2.53.9), the bar the plan names.** Spider's page is a hash probe, a GET and one lol_html streaming pass, with nothing written. Foxhound uses the same reqwest and the same streaming pass, so it can match Spider on CPU once Run state is memory-first. What Foxhound has and Spider lacks, verified in Spider's source: resume after a crash (Spider's disk file is a spill, nothing reloads a crawl), robots.txt per origin (Spider reads the start host's only), Politeness per domain (Spider's delay paces the whole crawl), a Lease and one outcome per Work item (Spider's broadcast drops pages for a slow reader), URL identity (Spider compares case-insensitively in one set and not in the other), a retried item that returns to its queue (Spider sleeps holding a slot), exports. What Spider has and Foxhound lacks today: a Rust API a program can call, bindings, MCP, a response cache, stealth scripts, AI extraction, cron, about 130 compile-time features so an unused capability costs nothing. Spider's code is not a model: one 18,453-line file whose fetch call is pasted eight times.

**Against the other Rust crawlers.**

- **pagesift (v1.2.4, AGPL) is the feature peer, not Spider.** It ships Leases with fencing across servers, learned traps, an adaptive browser pool over three engines, MCP, 13 bindings and a Firecrawl-compatible API, and publishes a "wild" crawl (40 sites with traps, duplicates and 429s) where it doubles Spider's coverage (0.747 against 0.358). The refactor specs name only Spider as the reference.
- **OpenSpider (v1.0.0-beta.3) is the one rival that is both durable and fast:** one SQLite file per crawl, a writer thread behind a bounded channel, group commits of 200 to 4,000 pages that grow under backlog, a seen set of about 20 bytes a URL; a million URLs in about 4.5 minutes. Its measured write path answers spec #2138's open questions.
- **crawlee-rs** is early and HTTP only; it names CPU per page as the comparable metric (1.32 ms on 58 KB pages with 60 selector reads). **crw** is a scrape API whose crawl loop fetches one page at a time. **crawlberg** has no persistence by default.

**Against Scrapy 2.20, Crawlee 3.18 and Colly 2.2.** Their defaults ignore robots.txt and set no per-domain delay (Scrapy: 8 per host, no delay; its 1 s and robots.txt live in the project template). Foxhound's decided default, once wired, is the slowest of any framework it will be compared with: ADR 0086 itself puts a 1,100-page site at 18 minutes. What a Scrapy or Crawlee developer finds better in Foxhound's design: an attempt's outputs commit once or not at all, Politeness shared across Runs with 429 halving and `Retry-After`, twelve export formats, Completeness as a reported axis. What they miss: the SDK itself; middlewares and item pipelines (Hooks, ADR 0104, are not built); `scrapy shell`; a batched read (a handler pays one protocol round trip per field, 54 µs in Node and 120 µs in Python by ADR 0024's own measurement); `AutoscaledPool`'s default of scaling to 200 (Foxhound's default is a fixed 16).

**Against Firecrawl 2.11,** the market's reference for "URL to Markdown". Foxhound parses once where Firecrawl parses in Rust, serializes and parses again in Go, and a code-free crawl is Firecrawl's `/crawl` on one's own machine today. Missing: one call that answers "this URL as Markdown" (today a Run, a Dataset and two commands); a URL inventory (`/map`); PDF, DOCX and XLSX as Markdown; change tracking; declarative actions before a read. Quality is unmeasured: Foxhound's default favours precision (Readability) where Firecrawl favours recall (42 selectors removed, the rest kept), and Markdown links are relative in `full` and absolute in `main` (`crates/goodfetch-extractor/src/markdown.rs:44`). The V1 scope matrix never read Scrapy, Firecrawl or Colly (ADR 0037's sources are Crawlee, Spider and Stagehand), so their distinctive capabilities have no row.

**Where Foxhound's design should win, once measured:** crawls that must not lose or repeat work (kills, resumes), adversarial sites (traps, duplicates, 429s: the cell where learning and Politeness earn their cost), many hosts under real pacing, and memory at scale (Spider reaches 5.5 GB on pagesift's many-host run, a figure to re-measure honestly). None of these has a timed cell with a bar today.

### 5.3 Collie

**Against Playwright 1.65.** Counted from source, for a ready target: a Collie click is 5 awaited CDP commands, Playwright's is 12 or 13 (two readers' counts differ by the epilogue's `Page.enable`), chromiumoxide's 9 with no check. The Guard's one-call check-and-arm is leaner than Playwright's separate scroll, quads and hit-target calls, and unanswered Routes fall through where Playwright stalls. But Playwright for Node runs in process: Collie's JSON-RPC hop equals Playwright's Python, Java and .NET clients and is one hop more than Playwright for Node, Puppeteer and chromiumoxide. After `load`, Collie's `goto` makes 5 to 9 sequential round trips to Playwright's one. And Playwright pauses no request by default, where Collie pauses every one. Missing against Playwright: 15 of 18 actions, `getBy*` locators, frames, reads, screenshots, uploads, emulation, tracing with a viewer, codegen, a test runner, Firefox and WebKit.

**Firefox and WebKit.** ADR 0019 plans them through Playwright's driver (#739), and #739's own note says the Guard cannot run there as designed. Puppeteer defaults Firefox to WebDriver BiDi and Playwright ships a BiDi backend; no BiDi ticket exists. On those browsers Collie would be Playwright plus a hop.

**Against the Rust CDP libraries (chromiumoxide 0.9.1, chromey, rust-headless-chrome).** They are WebSocket only, enable `Runtime`, wait for nothing and click the first match. Collie's pipe transport, Guard and navigation settling are a real lead in reliability. They are libraries a Rust program calls directly; Collie has no Rust API.

**Against agent-browser 0.42 (Rust).** 140,581 lines of Rust that ship today what Collie plans: a CDP daemon, a CLI, an MCP server, snapshots with element refs, routing, HAR, trace. It checks actionability once and fails. It is the closest rival of the same shape and language, and no arm of `just compare` measures it.

**Against Stagehand v3 and browser-use 1.0 (AI).** Collie's design (a Plan as a versioned file, a Target fingerprint checked before any Effect, one bounded Repair, a Verdict the engine evaluates, Grounding, Value transforms) is stronger than what ships: Stagehand replays a stored XPath with no check that the element is the same and verifies with a model-graded rubric. None of Collie's is built. The field moved while it was specified: browser-use 1.0 (2026-11-09) dropped its step loop and its replay for a code-writing agent over one persistent REPL; Stagehand v3 replays from a local folder with no ceremony, where ADR 0091's promotion needs a named Plan, an `expect` after the last `act`, a `finish()` and, with an Effect, a person's review.

### 5.4 What would prove a lead

A lead is proved when a stranger can run the harness and get the figure. Today every report is `local-controlled` and never published (ADR 0134; confirmed by the owner on 2026-11-10, #2252 Q13), ADR 0025 publishes only runs on a reference host that the Money rule declines, and its benchmark is unbuilt (`bench/` is a README). Section 6 puts that back to the owner.

**Foxhound,** each against the best competitor row that passed the same-work check (its recommended allocator and configuration included):

1. Pages per CPU-second and steady pages a second on raw HTTP, on pages of realistic size (tens of kilobytes), at 16, 64 and 256 in flight, over at least 100,000 pages.
2. The same on **the default crawl**, the one a user gets, beside each competitor's default.
3. Many hosts without a delay (200 × 100 and 1,000 × 50) and under real pacing.
4. Peak memory of the process tree at 1,000, 100,000 and 1,000,000 URLs.
5. The browser crawl: pages a second and tree memory, same pinned Chrome.
6. Durability: pages lost and repeated after ten kills, against Crawlee's `persistStorage` and OpenSpider.
7. An adversarial site scored by the Proving ground: coverage, waste, robots.txt violations, 429s caused.
8. Extraction: speed and quality (recall, precision, tokens a page) on a fixed public corpus, with Firecrawl's open pipeline as an arm.
9. A handled crawl through each SDK (a callback with twenty field reads a page), against Scrapy, Crawlee, crawlee-rs and Spider.

**Collie:**

1. Wall time and CDP commands per click, fill, navigation and read, against Playwright (one named client), Puppeteer, chromiumoxide and agent-browser, on the same pinned Chrome.
2. Launch to first action, and the memory the engine adds per Page.
3. Action reliability on the Proving ground's actionability pages (the cell where the Guard should win).
4. A page load of 150 subresources with Interception at its default, against Playwright's default.
5. Agent tasks graded by the oracle: success, tokens per task, share replayed with no model, against Stagehand and browser-use on the same tasks.

**What the plan measures of this:** items 1 and 2 for Foxhound on pages of a few hundred bytes at one concurrency, 10,000 pages (#2175, #2176, as corrected on 2026-11-10); item 4 at up to 100,000 pages, memory only; item 5 (#2183); one kill of item 6; item 1 for Collie against Playwright alone (#2282, #2300, #2303). Planned: five Rust arms (#2212), 1,000 polite domains (#2283), a TLS scenario with latency and no bar (#2284), a like-for-like extraction cell (#2136). **Missing, with no ticket:** realistic page sizes; a timed site of 100,000 pages or more; a concurrency sweep; the adversarial cell; extraction quality on a public corpus; any handled crawl; a Rust or AI rival for Collie as a required arm; the Interception cell; and a harness anyone can run.

## 6. Decisions for the owner

Two groups. **A** holds decisions that nobody has put to the owner. **B** holds decisions the owner took between 2026-11-06 and 2026-11-10 that this review's evidence would reopen; each says what is new. On 2026-11-10 the owner was put 38 questions in three sessions (#2252, #2253, #2254) and answered every one with the option marked "Recommended" (**[me]**, grep of the three issues). Most were about how to build. The ones below are about what to build, in which order, and what to show.

### A. Decisions nobody has put

**A1. What V1 is: a framework, or a framework and its self-hosted platform.**
- *The concept.* The goal names a framework for scraping and browser automation. The plan also holds Daemon groups with a Lead Daemon, Cloud-readiness contracts, accounts with passkeys and roles, a Client relay, WebRTC video, Recipes with CRDT working copies, a Building conversation, a Plugin distribution platform with a signed index, about sixty Sinks, six workflow-tool Integrations, a scheduler inside the Daemon and a Host gate: about 340 of the 1,152 feature tickets.
- *What competitors do.* None ships these inside the framework. Scrapy leaves scheduling and deployment to scrapyd or cron; Crawlee, Firecrawl, Stagehand and browser-use keep accounts, live views and scheduling in their hosted products; Spider is one crate with Cargo features; pagesift alone ships a multi-server ledger.
- *Options.* (a) As planned: completeness in the widest sense, with the core finished last among 1,152 tickets. (b) V1 is the framework (engine, page API, crawl, AI verbs, SDKs, CLI, MCP, a container); the platform becomes a later map, every design kept, nothing built removed. (c) (b), plus the two platform pieces a single user feels: a Daemon as a service and a webhook Notification.
- *Recommendation: (c).* "Complete" is judged against what Scrapy, Crawlee, Playwright and Stagehand users can do, and none of that is in the 340. Sources: section 3; `notes/adr-ai-products.md`, `notes/spec-selfhost-cloud.md`, `notes/spec-person-client.md`, `notes/spec-plugins.md`.

**A2. When a program can first hold a `Page` and a `Crawl`, and in which language.**
- *The concept.* Today no SDK object exists and the order reaches the SDKs last. Every SDK ticket delivers TypeScript, Python and Rust at once.
- *What competitors do.* Spider is three lines of Rust; Playwright's client is hand-written per language over generated channels; agent-browser, in Rust, ships a CLI and an MCP server today.
- *Options.* (a) Keep the order: all three languages after every refactor step. (b) A TypeScript `Page` slice now (one ticket, no engine change), a Rust client and `Page` slice once the typed seam exists, a crawl with a handler in both after #2138's admission group; Python follows each concern. (c) Rust first for everything.
- *Recommendation: (b).* It lets both Products be measured through programs while the refactor runs, and tests sixteen SDK ADRs that no running SDK has tested. Sources: `notes/spec-client-collie-a.md`, `notes/spec-client-foxhound.md`, `notes/adr-sdk-api.md`.

**A3. How a Rust program reaches the engine, and how a handler reads a page.**
- *The concept.* ADR 0024 gives the Rust crate "the same client": JSON-RPC over an in-memory pipe to an engine linked in the same process. Every handler is erased to JSON (`composition.rs:307-345`). A handler's read is one call and one thread-pool hand-off per field.
- *What competitors do.* Spider, chromiumoxide and crawlee-rs hand a Rust program values and the parsed document in process. Playwright for Node runs in process; its Python, Java and .NET clients pay the hop Collie pays. Scrapy and Crawlee read fields in process (`response.css`, Cheerio).
- *Options.* (a) As decided. (b) A typed in-process door under the same catalog, JSON only between processes; `page.read(fields)` in every SDK; a Rust in-process read of the kept document. (c) (b) without the Rust in-process read.
- *Recommendation: (b).* It is the one place where Goodfetch pays what no Rust competitor pays, and the JSON path needs the same typed entry for its single decode (#1898). Measure one handler round trip both ways first. Sources: `notes/code-protocol-sdk.md`, `notes/code-engine-transport.md`, `notes/spec-client-foxhound.md`.

**A4. The pacing and concurrency a default crawl gets.**
- *The concept.* ADR 0086 decides one request in flight and one second between starts per registrable domain; it is not wired yet. `crawl.handler.concurrency` is a fixed 16 that also binds a code-free crawl, so the Resource governor can only throttle.
- *What competitors do.* Scrapy's library default is 8 per host and no delay (its 1 s lives in the project template); Crawlee scales to 200 from load; Spider and Colly set no delay and ignore robots.txt.
- *Options.* (a) As decided: the slowest default of any framework compared (ADR 0086's own example: 1,100 pages in 18 minutes), with benchmarks at a "scenario pace". (b) Adaptive pacing from one in flight with no fixed floor, the delay following the site's latency, concurrency growing while answers stay healthy; robots.txt still obeyed and pressing harder still recorded; unset concurrency follows the governor. (c) Scrapy's library parity.
- *Recommendation: (b).* It keeps what ADR 0086 protects (a site is never pressed blindly) and stops conceding every default comparison. The governor must first stop halving on one busy sample. Sources: `notes/adr-crawl.md` findings 2 and 3, `notes/adr-engine-runs.md` findings 1 and 4.

**A5. The first preview, and what it needs signed.**
- *The concept.* No first release is planned: `0.1.0` is the last checkbox of the cadence ticket (#144). ADR 0039 requires Platform signatures on every public release, previews included, and #142 says their fees are declined under the Money rule.
- *What competitors do.* All publish unsigned or Sigstore-signed previews to crates.io, npm and PyPI.
- *Options.* (a) As decided: no public release before the entity and both signing accounts exist. (b) Previews signed with Sigstore only, the limit on macOS and Windows stated; Platform signatures from 1.0. (c) Approve the entity and accounts now; their lead time is weeks.
- *Recommendation: decide now between (b) and (c)*; I make no recommendation on spending. Define the preview by capability (section 4, step 14). Sources: `notes/spec-repo-proving.md`, `notes/adr-security-stealth.md` finding 9, `notes/adr-ops-release.md` finding 1.

**A6. What leads stealth, and whether a lead there can be claimed.**
- *The concept.* ADR 0035 leads with a Goodfetch-built Chromium on six targets at every Chrome Stable, now every two weeks. Nothing of stealth is reachable by a Product: the impersonating HTTP transport exists (`crates/foxhound/goodfetch-fetch-tier/src/transports/impersonated.rs`) and only tests construct it (**[me]** `Wreq::new` is called under `tests/it/` alone), `chromium/` is a README and every Session is `standard`. Under ADR 0076 no proxy, CAPTCHA service or protected real site can be paid for, so no lead can be measured. #445, the decision on the build, is labelled for an agent.
- *What competitors do.* Spider injects a fingerprint script; Crawlee ships a fingerprint suite and Camoufox; patchright and nodriver patch or avoid the automation protocol; none builds Chromium on six targets.
- *Options.* (a) As decided. (b) Lead with what the driver already has (no `Runtime.enable`, a pipe, no `HeadlessChrome` token): an installed, self-updating Chrome, headful, with the matched HTTP profile and human-like input; the fork for Linux x64 only, later. (c) No browser-level stealth in the first release.
- *Recommendation: (b),* and say in ADR 0076 what stays unmeasured. Whether to fund one bounded measurement per release candidate is the owner's call. Sources: `notes/adr-security-stealth.md` finding 1, `notes/adr-testing-b.md` findings 1 and 6, `notes/spec-access-stealth.md`.

**A7. The Agent's loop, and where AI sits.**
- *The concept.* ADR 0100's Agent takes one model decision and its actions per step. Nothing of AI is built, and it sits in the unordered tail.
- *What competitors do.* browser-use 1.0 (2026-11-09) dropped that loop for a model that writes code in a persistent REPL, many actions per turn. Stagehand v3 replays `act` from a local folder with no ceremony. agent-browser gives agents a snapshot with element refs over a CLI and MCP, with no model in the tool.
- *Options.* (a) As decided. (b) The snapshot with Element references, `expect` and MCP first (no model needed); then the model layer and verbs; the Agent's loop chosen by an Evaluation of both forms, a Code mode program per turn against single actions. (c) Code mode only.
- *Recommendation: (b).* Collie already owns the stronger form of the new design: a typed page API, an Effect journal by design, a Plan as a file. Sources: `notes/spec-ai.md`, `notes/adr-page-collie.md` finding 9, `notes/adr-ai-products.md` finding 5.

**A8. One executable or two; what a Rust program must link.**
- *The concept.* ADR 0084 split Collie and Foxhound into two executables to save bytes (DuckDB, 33 MB); ADR 0088 then kept V8 (43 to 60 MB) in Collie. The split touches 222 Rust files, two SDK families, two docs sections and a marked catalog. The embeddable Rust crate links DuckDB and BoringSSL with no way out.
- *What competitors do.* Spider is one crate with features; Crawlee and Playwright one package family.
- *Options.* (a) As decided. (b) One executable built from Foxhound's composition; Collie and Foxhound stay as names, SDK entry points and sides of the crate graph; default-on Cargo features on the two embeddable crates, which ADR 0038 already allows. (c) Two executables, one image and one docs tree.
- *Recommendation: (b).* Sources: `notes/adr-ai-products.md` finding 2, `notes/adr-ops-release.md` finding 4.

**A9. The Script sandbox's engine.** ADR 0051 embeds jitless V8 in both executables, rebuilt at every Chrome Stable; nothing is built, and two alternatives were never weighed: a dedicated renderer of the Chromium already shipped, or QuickJS in WebAssembly. *Recommendation:* prototype the renderer before any V8 ticket starts. Source: `notes/adr-security-stealth.md` finding 2.

**A10. Daemon groups (ADR 0055).** Nothing is built; 48 tickets across the tracker reach one; the ADR rejects consensus and then specifies majority epoch confirmation by hand. *Options:* keep; islands now and an external shared store when asked; reverse. *Recommendation:* reverse for V1 and carry one crawl on several machines over the caller transport of #587. Sources: `notes/adr-ops-release.md` finding 3, `notes/spec-selfhost-cloud.md` finding 2.

**A11. What `ready-for-agent` means.** Today it is on 96 % of open tickets. *Recommendation:* it belongs to the tickets of the spec that runs next and to relay tickets; a feature ticket takes it when its spec comes up and its statements are read against the code of that day. Source: `notes/adr-testing-b.md` finding 3.

**A12. The agent decisions awaiting the owner in the ADRs.** 391 lines in 75 ADRs. Those that set a default or a guarantee, to read one by one: the relay for every Session and its `Connection: close`; HTTP/1.1 on certificate-exception hosts; the sampling counts and the exact-equality rule of the tier choice; browser-fetch for every hop (ADR 0020's #769 note); the Crawl-delay timing notes; the Gesture lock held across awaits; the 4,096 and 1,024 event bounds; `egress.recipe_private_ranges`; the embedded-only Clean-up rules; the 32 notes of ADR 0140 that are the Cost contracts' working rules. The rest can be accepted in bulk.

**A13. Capabilities with no row.** One call that answers "this URL as Markdown"; a URL inventory; PDF and DOCX as Markdown; an interactive shell; a trace viewer and recorder; a Firecrawl-compatible HTTP route; a test-runner fixture for Collie; a rule for a fourth SDK language. *Recommendation:* extend the parity research to Scrapy, Colly, Firecrawl, Playwright, Puppeteer and browser-use, and give each row a status, `excluded` included. The one-call read should be a catalog operation.

### B. Decisions of 2026-11-06 to 2026-11-10 that this review's evidence would reopen

**B1. Reports are private and never published (#2252 Q13; ADR 0025 as amended by ADR 0076).** *What is new:* by these two decisions together no figure of Goodfetch against a competitor can be shown to anyone, and the goal is a public claim. fastCRW publishes its harness and Firecrawl's 1,000-URL set; pagesift and crawlee-rs publish theirs. *Options:* keep; publish the harness, its pins and each report with the machine named and one command that reruns it. *Recommendation:* publish. What makes a comparison credible is that a stranger can rerun it, not the class of host.

**B2. Under `auto`, the Session keeps a browser page for its HTTP hops, decided "after a measurement" (#2254 Q9, #2252 Q2).** *What is new:* three readers found independently that the default path has no plain-HTTP leg at all; #2252 itself notes 11.6 pages a second on that path against Spider's 11,766; and the plain-HTTP arm the measurement needs sends no `User-Agent`, cookie or proxy today. ADR 0021 already rules that a change of identity opens a new Session. *Options:* (a) browser-fetch always, with the kept page; (b) the Session's own HTTP transport first (the native client for `standard` and `identified`, the impersonating client for `stealth`), a new Session when a Label moves to the browser; (c) (b) by default and (a) for Labels that hold a login. *Recommendation:* (c), and complete the HTTP tier before measuring.

**B3. The page rework before the browser steps (#2254 Q5).** *What is new:* #2178, #2179 and #2180 write no Page state (the Session pool crate, the pool's rules, `browser_cache.rs:390-424`), and they are the two measured causes of the browser gap. *Recommendation:* run them, with #2177, right after #2138 and take a browser reading; the rest of #2139 stays after the rework.

**B4. The Consent prompt runner starts with `consent.handling` off (#2254 Q8).** *What is new:* a narrower rule that keeps "a wall is never evaded" and still makes off free. The wall test exists so that nothing hides or removes a wall; when a Session hides and removes nothing, there is nothing to test. And a two-stage injection (a detector of a few kilobytes, the 583 KB bundle only where a marker shows) changes no rule at all. *Recommendation:* the two-stage injection now; the narrower rule put to the owner with the measured cost per frame.

**B5. Two Tokio workers and a blocking pool of four as defaults (owner, 2026-11-07, on #2198).** *What is new:* the evidence was 1,000 pages of a few hundred bytes at 16 in flight on loopback; the settings have Machine authority, so a Run cannot raise them; #2187 and #2188 then move decoding and tokenizing onto those workers. *Recommendation:* keep the settings, keep `per_core` as the default until a run at 16, 64, 256 and 1,000 in flight over TLS with pages of realistic size exists.

**B6. Firefox and WebKit: the seam now, the trait with Playwright's driver (#2254 Q2).** *What is new:* WebDriver BiDi was not among the options. #739's own note says the Guard cannot run through Playwright's driver as designed; Puppeteer defaults Firefox to BiDi and Playwright ships a BiDi backend. *Recommendation:* Chromium only for the first release, said plainly; list the CDP module's primitives against both Playwright's driver and BiDi before #2263 fixes them.

**B7. Collie is read against Playwright; the other arms come later (#2252 Q12).** *What is new:* agent-browser is a Rust tool of the same shape that ships today, and chromiumoxide is what a Rust user would otherwise pick. *Recommendation:* both as required arms once a Rust `Page` slice exists; and a third reading after the known waste is cut (#1892 to #1895, #2071), before ADR 0019 is judged.

**B8. A pull request merges on the quick gate, the full gate runs once per spec, and the backstop is off (2026-11-10).** *What is new:* relay steps (2, 5, 7 and 13 of the order) are not spec branches, so the measurement and Shared-path tickets merge on lint and in-process tests alone; nothing runs the full gate on `main`. *Recommendation:* keep the quick gate per pull request; a relay batch takes the full gate by branch name; one full run on `main` a week with an alarm.

**B9. The instruction ratio's Contract of 1.00 (#2252 Q3).** *What is new:* it asks the default, which does more work than Spider, to do it in fewer instructions; #2176's own arithmetic leaves 1.76 after spec #2138, and no spec owns the rest. *Recommendation:* two claims: parity like for like (ratio at most 1.00 with every feature off, counted on the pages a longer site adds), and a stated, bounded price for the defaults.

## 7. What I could not check

**Nothing was built, run or measured.** The brief forbids it, so every cost in this report is read from code or taken from a measurement made by others on a named date. The measurements that would settle the largest findings, none of which exists:

| To settle | The measurement |
|---|---|
| F01, F02 | Pages a second and CPU seconds per 1,000 pages on one static site: forced `http`; `auto` once learned; Spider, Scrapy and Colly at their defaults and at matched concurrency; at today's `main`. |
| F04 | One small call end to end over stdio, a socket and in memory; a crawl handler with 20 reads against one batched read; the linked path with and without JSON on `page.formats` of a 1 MB page. |
| F07 | The batch writer alone: rows and bytes a second at 50 new links and one 20 KB Record a page; the actor's busy share of one core at Spider's rate. |
| F08, F12 | Wall time and CDP commands per click, fill, navigation and read against Playwright on the same Chrome (#2300), through a program. |
| F11 | A 150-subresource page with `Fetch` off, on with no list, on with lists; the relay on and off; the Consent bundle's CPU and heap per frame. |
| F10 | Admissions a second of the governor against a plain semaphore; a CPU-bound crawl under the governor against a fixed cap; WAL size over a saturated ten-minute crawl. |
| F20 | Pages a second at 16, 64, 256 and 1,000 in flight over TLS with pages of realistic size, for 1, 2 and 4 workers and one per core. |
| F23 | The streaming pass's refusal rate, and main-content precision and recall, on a public labelled corpus. |
| F27 | Start-up of a generated command against a running Daemon; descriptors and threads of a Daemon with 50 live Runs; executable size and resident pages at idle. |

**Read, not run.** These rest on reading the code or a third party's source, and each needs the test named in its finding before it is treated as proved: the Daemon's deadlock on a handover (`daemon.rs:383-418`); the governor's reservation that is never withdrawn; Chromium's refusal of `handleAuth` with empty patterns, read from a search excerpt and from crw's source, not tried on the pinned build; the stack overflow of the Markdown writer on a deeply nested page; the effect of the missing `AvoidCorsURLLoaderRestartOnRedirect` switch on Chromium 156; whether the Guard clicks a script-moved target (`actionability/5`, the case its suite skips); the claim that a relayed Session never speaks HTTP/3; that Python's `model_construct` leaves `navigated.response` a `dict`; the lock held across awaits at `driver.rs:833`.

**Read in part.**
- **Feature tickets.** Of the 1,152 tickets outside the refactor campaign, readers read between 40 % and all of each spec's tickets whole (each reader's notes give its count) and every ticket's header and edges. A ticket-level defect in a ticket nobody opened is possible.
- **Tests.** About forty tests were read for quality across crates; the suites were otherwise counted, not read.
- **`vendor/` forks, the Console and the Kennel** were surveyed for what they are and what they cost, not reviewed line by line. Generated code was not reviewed.
- **The lab reports behind several ADRs' figures** live under `rnd/`, which my readers did not open. I read one, `rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md`, because spec #2138 cites it as its evidence.
- **macOS and Windows.** Everything was read on the Linux server. By the earlier untangle pass, `main` did not compile for Windows until #2234 fixed `cargo check` for `x86_64-pc-windows-gnu`; MSVC, linking and every test on Windows stay unverified (#1936 is open), and no browser can be launched off Unix (`crates/goodfetch-page/src/launch.rs:417-423`; #2293). I checked none of this.

**Competitors.** Their code was read at the pinned clones; their published figures are their own claims and were not reproduced. Whether Spider's memory in pagesift's table is the subscription artefact that spec #2212 names is unknown.

**How the review ran.** 49 readers, each with a fresh context: 13 on code, 3 on competitors, 10 on ADRs, 4 on the refactor campaign's tickets, 16 on the feature specs and 3 on the earlier reviews. Navigation: readers used the language server where it answered (references and call hierarchies in the engine, the executables, the fetch tier and the protocol) and `rg` with direct reads elsewhere; each notes file says which. An account limit cut off 20 readers mid-way; they were resumed from their transcripts and none of their work was lost, but a resumed reader may have read less than it planned. One reader made one web read through the Firecrawl connector, which reported 5 credits used; no other web call was made. One claim of mine was wrong and a reader corrected it (the workspace holds five `too_many_arguments` waivers, not zero); the earlier reviews corrected seven more statements and two reader findings, listed in Annex.3 and Annex.5. The tracker's figures are those of the third dump of 2026-11-10; `main` was at `b4c35e5d5`, which changes only documents after `456479cff`.

**The comparison with the earlier reviews.** The 34 consolidated findings were compared one by one. Of the 538 reader findings, the 247 that a consolidated finding cites carry its mark in `findings-vs-earlier-reviews.tsv` and were not compared on their own; the other 291 were marked one by one by a search of the earlier material for each row's paths, numbers and terms, which can miss a statement made in other words. The earlier material's own measurements (Annex.4) were read there and not reproduced.

## Annex. Against the earlier reviews

The earlier reviews were opened only after my findings were drafted (`decision-log.tsv`, 18:45 UTC; the draft is kept unchanged in `consolidated-findings.md`). Three readers with fresh contexts then compared the 34 consolidated findings with them, one body of material each, and re-read every contested point in the code at `456479cff`. Their notes are `notes/earlier-untangle.md`, `notes/earlier-architecture-review.md` and `notes/earlier-assessment-wiki.md`. `findings-vs-earlier-reviews.tsv` holds the mark of every row of `findings.tsv`.

### Annex.1 What the earlier material was

- **The untangle pass** (2026-11-07 to 2026-11-09, merged as #2221 to #2223, #2234 and #2235): a code-health pass on structure. It judged no speed, direction, plan or tracker, so sixteen findings are outside its scope. By its own records, 255 of the files it changed rest on prose claims that nobody re-read, its last fixes were never reviewed again, and about 1,234 source writes went through the shell around the session's isolation.
- **The architecture review** (2026-11-10): the review that led to ADRs 0145 and 0146, specs #2255 and #2256, the three grillings and the order of work as merged in #2307.
- **The assessment of 2026-11-09 and the wiki:** eight assessment files and twelve wiki pages. Most of the project's measurements are here.

### Annex.2 Each finding, marked

"Confirming" means an earlier review held the same fact or recommendation; "new" that none did; "contradicting" that one said the opposite. Where the marks differ by source, the source is named: U the untangle pass, A the architecture review, W the assessment and wiki.

| ID | Mark | Reason |
|---|---|---|
| F01 | Confirming | A and W hold the same figures, no figure at `main` and `GATING` at `Informational`. New: the empty reports folder. |
| F02 | Confirming in part | A holds the HTTP hop sent from inside the browser, a page per hop. New: the forced `http` tier's missing `User-Agent`, cookie and proxy, and the cost of sampling. W adds that the default crawl paces anyway. |
| F03 | Fact confirming, order contradicting | A states that no program can use either Product, then puts Features at its last step. Its own Decision 4, SDKs first, was not taken up. |
| F04 | New; contradicting A | A calls dispatch sound and covered by #1898. #1898 removes the `Value`, not the bytes, and no ticket holds the per-field round trip. The code supports this review (**[me]** `composition.rs:307-345`). |
| F05 | New | A says the feature specs were not judged. |
| F06 | Confirming in part | A and W hold that ticket state is unreliable; W counted 111 tickets flagged done and 109 still open. The 289 waiting tickets are new. |
| F07 | Confirming in part | A and W hold the 1.76 times and that #2167 is no prefactor. The critique of the sequence is new, and A says the opposite ("the order already runs that test first"). |
| F08 | Confirming the causes; contradicting A's publication review | W measured the two causes. A's report says #2177 to #2180 do not depend on the page rework; its publication review then placed them behind it. The code supports the report and this review: same files, other functions. |
| F09 | Mostly new; two wordings corrected | Held before: the cursor rule with learning off (A), the handler's Lease (#2288), the panicked attempt (#2285). W corrected "never undone" and "`off` as a defect" (Annex.3). |
| F10 | Part confirming; contradicting A on two | A and U flagged the Daemon's loop, W the `PASSIVE` checkpoint. A called the governor and the Connection's loop sound; the code supports this review (**[me]** `rpc/connection.rs:662-676`, `governor/controller.rs:107-141`). |
| F11 | Confirming in part | A and W hold that `Fetch` stays on and that turning Consent off removes no work. New: the relay and HTTP/3, robots.txt per origin in Collie, `goto`'s round trips. |
| F12 | New; contradicting A | A calls the Guard sound and "level with Playwright". The defects of section 2.5 are in the code. |
| F13 | New | A holds only that no seam exists above CDP. No ticket for WebDriver BiDi is new. |
| F14 | New; one wording corrected | "Nothing of stealth exists" now reads "nothing reachable": the impersonating transport exists and only tests construct it. |
| F15 | New in the main | A and W confirm that no AI operation and no Effect journal exist. |
| F16 | Confirming | U and W hold the Console's size and that #1749 sits in no step. The Kennel's count and the default listener are new. |
| F17 | Confirming in part | All hold "nothing is published". W adds that only Linux x64 has ever been green in the Release suite. #144, ADR 0039 and the README are new. |
| F18 | Confirming | W holds 53 gate attempts for 22 merges and that a head plans its own gate. New: the interleavings, the oracle, the Journeys. W also gives the size of the risk (Annex.4). |
| F19 | Confirming | A, W and U hold rows above their Cost contract under Exceptions, and #1838's work rewritten by #2138. |
| F20 | Confirming | A and W hold the 462-byte pages, the loopback and Spider's allocator. The thread defaults and the order file are new. |
| F21 | Confirming U; contradicting A in two parts | U holds two resolvers, two decoders and redirect rules in six places. A calls redirects "written once" and the resolver sound; the code and U support this review. |
| F22 | Confirming | A and W: admission is SQL on a connection, nothing held in memory between calls. |
| F23 | Confirming in part | U holds the main-content sequence written three times; W measured Clean-up at 58 % of the extraction cell's instructions. The copies and the unmeasured quality are new. |
| F24 | Confirming | U holds that no details type is emitted and that nothing reads the SDK manifest. |
| F25 | Confirming in part | All three record agent notes awaiting the owner and answers taken as recommended. The counts are new. |
| F26 | New in the main | U holds only BoringSSL entering through the relay in the page crate. |
| F27 | Confirming in part; one figure corrected | U holds the schema generator per call and the installed-list write. The executable's pages: 8.3. |
| F28 | New; U confirming in part | U holds `check_path` with no caller and two security settings read by nothing. A called masks and Secrets sound without re-reading them. |
| F29 | New | |
| F30 | Confirming in part | A and W hold the Politeness defaults, learning on every page and the Filter lists. The fixed 16 is new. |
| F31 | Confirming | A, W and U hold the tuple-packed parameters and `runs.rs` as a service locator. The counts are new. |
| F32 | Contradicting A on the recommendation | Spec #2255 is A's first recommendation. Nothing in the code forces it before the rest; A itself asks only that its counted rows "must not rise". |
| F33 | New | |
| F34 | New | |

### Annex.3 Contradictions, and which side the code supports

**The code supports this review:**

1. **Dispatch (F04), the Guard (F12), the governor and the Connection's loop (F10), redirects and the resolver (F21).** The architecture review called each sound. Its verdicts judged ownership and cost, mostly from a reader's map; the defects are at the lines sections 2.2, 2.3, 2.5 and 2.8 cite.
2. **A proxy on the HTTP tier.** The untangle pass wrote into ADR 0017 that the Products' upstream proxy path is Foxhound's HTTP tier. The only product construction of the transport's configuration sets `proxy: None` (**[me]** `crates/foxhound/goodfetch-fetch-tier/src/tiers.rs:912`), so that note is false today and #2232 would wire Error codes on a path no Product reaches before #1640.
3. **A browser's TLS fingerprint.** The wiki says Foxhound sends one through `wreq`. `Wreq::new` is called under `tests/it/` alone (**[me]**).
4. **The browser tickets and the page rework (F08).** See the table.

**The code supports the earlier review, and this report is corrected:**

5. **The dependency boundary.** I had listed it as sound. It holds between crates; the engine names Foxhound through the protocol crate (**[me]** `crates/goodfetch-engine/src/runs.rs:65`), against `TESTING.md:62`, and #2231 is open. Section 2.10 now says so.
6. **A Learned rule is undone.** A differing pair stops a rule and re-keys the visited identities (**[me]** `rules.rs:1018-1030`, `learn.rs:147`, `identity.rs:275`). What stands of F09: once learned, the rule refuses the fetches that could contradict it, and the URLs it refused are not admitted again.
7. **`off` is an opt-in,** documented and listed as weakened in the run report. What stands: it discards a Run whose file a process crash left intact.
8. **Memory.** The 21.1, 21.6 and 21.7 MiB that spec #2165 quotes are #2198's reading of a prototype build. The product's last reading is 98, 116 and 114 MB against Spider's 18, 24 and 60 MB (`rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md:121-122`). Section 5.1 now carries both, labelled.
9. **The executable's own pages (F27):** 57 to 67 MiB in ADR 0138, 42 MB in the later reading. Both exceed the targets; both are now given.
10. **Playwright's click** is twelve or thirteen commands by two readers' counts, not twelve. The count is a reading of one click; the only CDP count measured on the built product is 57 commands a crawled page against about 20 for Playwright, another operation.
11. **The counted gap** is 4.3 times by Callgrind in user space and 5 by `perf` with the kernel; both hold.

**A matter of judgment, which the code does not settle:**

12. **What comes first.** The architecture review and the published order put structure first and Features last. This review puts a first program, the base figure and the measured browser causes first (section 4). The code forces neither.
13. **The relay** is counted as a lead by the architecture review and as a cost without a free off state here (F11). Both read the same code.
14. **Unwired code** (`check_path`, `http_client::connect`, Effect staging): the untangle pass kept it under ADR 0067; this review would wire it or cut it (F28).
15. **"A comparison method stricter than any rival's"** holds for the raw cell's same-work check. The wiki adds that the extraction cell compares unlike work (Spider's arm writes raw HTML, `xtask/compare-spider/src/main.rs:48`; #2136 is open) and that its own timed runs were "indicative only" at a load of 17 to 70.

### Annex.4 What the earlier material found that this review lacked

**Confirmed in the code or the tracker, and added to `findings.tsv` as E01 to E12:** learning's evidence grows without bound (E01, #2287); the built-in Clean-up rules are stale in every build (E02, no ticket); two redirect-chain trackers (E03); extension points wired by hand in four places (E04); Foxhound's test files as libraries for each other (E05); test hooks in product code (E06); a forwarded abort that waits the catalog's default (E07); a discarded stop request (E08); the module check's blind spot (E09, #2291); specs that block one another in loops (E10); what the quick gate lets through (E11); `just quick` after a push without the hook (E12, read, not run).

Two of these change a recommendation's weight:

- **E10.** By my own computation on the third dump, 38 feature specs sit in one loop of blockers that holds 997 open tickets, and the refactor's specs block one another in both directions (#1838 and #2138, #2212 and #2139, #2256 and #2139). No spec can be finished whole before another starts, while the rule of 2026-11-10 runs the full gate once per finished spec. A run has to follow a step of the order, not a spec.
- **E11.** In the week to 2026-11-09 the full gate stopped 21 changes for a defect that `just quick` had passed (the assessment's gate-health file; not reproduced). That is the measured size of F18.

**Measured in the earlier material and worth having beside section 5** (2026-11-06, `cc72b0f93`; read there, not reproduced):

| Figure | Goodfetch | Other |
|---|---|---|
| In flight, of a cap of 16; cores used | 9 to 14; 1.1 to 1.7 | Spider 16 to 17; 2.3 to 3.7 |
| System calls, futex calls and context switches a page | 61; 33; 13.7 | Spider 12; 5.5; 1.3 |
| Fixed work per Run; time to the first request | 0.25 to 0.5 G instructions; 70 to 160 ms | Spider 0.085 G; 15 to 28 ms |
| CPU-seconds for 1,000 browser pages | 795 | scrapy-playwright 164 |
| Browsers, contexts and renderers a page in one browser crawl | 43; 100; 2.6 | 1; 1; 1.0 |
| CDP commands a crawled page | 57 | Playwright about 20, Spider about 25 (by source reading) |

The first two rows say why five times the work becomes twelve times the wall: Foxhound keeps fewer requests in flight and uses half the cores.

**Read in the earlier material and not confirmed by reading code:** only Linux x64 has ever been green in the Release suite (four runs, the MSVC build failed twice, the macOS cells never ran); the mutants job has tested no mutant; latent races make a clean full gate uncertain at its own load (#2224 to #2226 were real); the browser crawl's summed memory read 3.9 to 21 GB on a sampler where the matrix reported 339 MB (#2101 was closed in favour of #2139, whose acceptance reports peak memory; I found no ticket for the instrument's reading).

### Annex.5 The reader findings, row by row

`findings.tsv` holds 538 reader findings under the consolidated ones. The 247 that a consolidated finding cites carry its mark. The three readers then marked the other 291 one by one, by searching their material for each row's paths, issue and ADR numbers and terms:

| Earlier material | Confirming | Contradicting | New | Outside its scope |
|---|---|---|---|---|
| The untangle pass | 34 | 3 | 65 | 189 |
| The architecture review | 59 | 5 | 124 | 103 |
| The assessment and wiki | 51 | 4 | 114 | 122 |

Taken together, 99 of the 291 are confirmed by at least one earlier review, 180 are new and 12 are contradicted by one. The twelve contradictions:

- **The code supports this review (5).** An attempt is spawned on a `JoinSet` outside every task owner, where the architecture review found "no bare spawn" (`adr-perf-refactor-9`; `crates/foxhound/goodfetch-crawl/src/delivery.rs:391`, `:1078`). Two TLA+ protocol models exist and trace validation is not built, where it wrote "a TLA+ model with trace validation" (`code-tests-8`). Two of the "five locks on the page path" of ADR 0142's note are taken by the loop alone (`ref-2138-14`). The analysis pool is one permit per core, not a single-threaded hop (`ref-2138-5`). The impersonating transport is called from tests alone (`spec-access-stealth-7`).
- **The code supports the earlier material, and two rows are restated (2).** `spec-engine-runtime-13` proposed moving robots.txt and `Retry-After` parsing under `crates/foxhound/`; Collie's page crate and the engine's secret providers use both (**[me]** `crates/goodfetch-page/src/sessions/robots_txt.rs:27`, `pages/blocked.rs:20`, `crates/goodfetch-engine/src/secret_endpoint.rs:21`), so only the spec's line is to correct. `adr-ops-release-6` said the size ceilings bind nothing; the one size on record puts Foxhound's executable 2 MB under its ceiling (section 2.10).
- **The code does not settle it (5).** Whether the executable stays inside the Collie crate: the untangle pass folded `goodfetch-cli` into it on purpose (61 of 89 commits changed both), and two readers here would give the executable or the client a crate of its own, because the CLI's internals are then public API of the crate published as the Rust SDK (`adr-ai-products-11`, `code-collie-exe-6`). Whether #2288 belongs under spec #2164 and the admission's give-back in #2195, where the architecture review put them (`ref-2164-2194-2165-11`, `-13`). Whether a Page whose reader is 4,096 events behind is closed, as ADR 0146 decides (`ref-2255-2256-2139-6`).

### Annex.6 What the comparison does not change

No recommendation of the earlier material opposes one of this review's on what to fix; the one opposition is the order (item 12). Both put the measured quick wins and the two browser causes ahead of new structure in their own evidence, and both say that no spec, as written, proves a lead.
