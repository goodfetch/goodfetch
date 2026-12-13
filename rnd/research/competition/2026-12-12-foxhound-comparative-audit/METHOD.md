# What ran, what counted, and what cannot be ranked

12 December 2026 · Independent installations on Linux x86-64 · [Decision report](FOXHOUND.md) · Dispatch (`protocol/dispatch.md`)

## 1. Scope and provenance

The comparison asks what a user can get, what the system must do to deliver it, and which work a user who never asks for it can avoid. It separates a source observation, a locally reproduced result, an archived measurement, a proposed design and an unknown. The source studies supply path and line references. Treat every path as relative to the snapshot in this table. The full public revisions below make those references stable across later releases.

| System | Immutable evidence and execution |
|---|---|
| Foxhound | [goodfetch/goodfetch@40b9b917b5](https://github.com/goodfetch/goodfetch/tree/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b). Clean shipped musl release, mimalloc, PGO and symbol ordering, verified with build metadata (`evidence/foxhound-build.json`). Isolated copy. The older project-root checkout was left intact. |
| Firecrawl Local 0.1.1 | [firecrawl/firecrawl@97f726cb47, apps/local](https://github.com/firecrawl/firecrawl/tree/97f726cb4723b3c6c4733a5e4d0763b5d24d7208/apps/local). Built from this revision with the shared native core. Cloud disabled and browser set to never. |
| Firecrawl self-hosted | [Same revision, apps/api](https://github.com/firecrawl/firecrawl/tree/97f726cb4723b3c6c4733a5e4d0763b5d24d7208/apps/api). Installed official OCI images. The API image's BUILD_SHA (`evidence/firecrawl-image-commit.txt`) matched the checkout. Redis, RabbitMQ, NuQ PostgreSQL and Playwright had independent image digests. The optional FoundationDB deployment was outside this run. |
| Webclaw 0.7.7 | [0xMassi/webclaw@937549386a](https://github.com/0xMassi/webclaw/tree/937549386a1c9c993ca3a57c2008450d4fbccc72). Compiled CLI, server and MCP binaries. Exercised the CLI using HTTP and standard input. Browser feature excluded from the build. |
| Spider 2.54.9 | [spider-rs/spider@26635f0d65](https://github.com/spider-rs/spider/tree/26635f0d65746744506216477e4405eb07bffcf8). Built upstream spider_cli with its default features. Chose HTTP and explicitly enabled robots handling. |
| Spider 2.53.9 | [Historical crate revision](https://github.com/spider-rs/spider/tree/e4b53c5b582357e46433fa9ba3d91f930fb67cb4/spider). Read the exact published crate and the Goodfetch comparison adapter. Retained an existing copy of the mimalloc adapter. Only the archived trials used this comparator. No fresh 2.53.9 result is claimed. |

Source lockfiles (`evidence/locks.sha256`), installed executable hashes (`evidence/binaries.sha256`), images (`evidence/container-images.json`), Webclaw builder (`evidence/webclaw-builder.json`), stack inventory (`evidence/stack-live.ndjson`), API health (`evidence/smoke/api-health.txt`) and browser activity (`evidence/smoke/playwright-activity.txt`) identify these particular runs. Binary hashes identify these artifacts. A rebuild may have a different compiler image, timestamp or package index. Upstream code remained separate from Goodfetch's dependency graph. No upstream implementation was transplanted. No external site, authenticated target or paid provider was crawled.

## 2. Lab and reproduction

The scratch root was `/mnt/HC_Volume_107255002/goodfetch-foxhound-audit-20261212`. It holds `src/{firecrawl,webclaw,spider,spider-2.53.9,foxhound}`, `work/bin`, isolated build caches and the CLI tools. Git clones used a shallow checkout without submodules. Goodfetch came from a tracked archive of the pinned tree. The project root and its slot targets received no build output. Rootless Podman 5.7.0 ran the Rust builds with the source read-only, locked dependencies and six build jobs each. They used the development profile without debug symbols for behavioral testing. The production Foxhound release, development competitor binaries and image stack have different build envelopes. Their local wall times have no comparative meaning.

The standalone executables and the API stack shared only a test network namespace with no external interface or published port. Webclaw explicitly excludes loopback even from its allowlist ([README](https://github.com/0xMassi/webclaw/blob/937549386a1c9c993ca3a57c2008450d4fbccc72/README.md#L717)). We preserved its refusal (`evidence/smoke/webclaw-opt.out`) and used an internal-only bridge, with exactly the fixture address allowed. The oracle compares URL paths and response byte digests. Different originating hosts, browser engines, parsing defaults and link formats prevent a timing comparison. The API used its self-hosted local-test settings only inside the isolated network. Local cloud fallback was disabled. The test permitted no payment or external credentials.

To reproduce the behavior, start from copies of this folder and the lab. Keep the original raw data immutable. Export absolute paths `A` for the report copy and `L` for the lab copy. Check `evidence/locks.sha256` from `$L/src`, `evidence/binaries.sha256` from `$L/work/bin` and `evidence/dispatch.sha256` from `$A` with `sha256sum -c` and absolute manifest paths. For fresh captures use an empty `$A/evidence/smoke` in the copy to prevent stale passes. Run the scripts individually using Bash. A wrapper can return zero after recording a nonzero program exit. Inspect every .status and .requests file. Check the image IDs before running the stack scripts. The short IDs are references to the local images listed in the manifest. On another host pull the matching digests first and update local IDs if needed. No live service is required to recheck the saved evidence.

1. For a rebuild use the base builder (`protocol/Containerfile`) as `localhost/gf-audit-rust:1212`, the extended Webclaw builder (`protocol/Containerfile.webclaw`) as `localhost/gf-audit-rust-make:1212`, then `protocol/build-rust.sh` with each of `local`, `webclaw` and `spider`. Install the resulting programs from each `work/<name>/out/debug` into `work/bin`. Bring the clean Foxhound binary from the same commit. The builder includes git, patch and make because the Webclaw native dependency required them. The repository code was unchanged.
2. Copy the four fixture modules (`fixture.mjs`, `robots-503.mjs`, `limited.mjs`, `limited-three.mjs`) and root HTML (`evidence/root.html`) to `$L/work/fixture`. Use `protocol/stack.sh` with `fixture`, then `services`. Check PostgreSQL and RabbitMQ readiness and Playwright health before starting `api`. Playwright's package start command is `node dist/api.js`. Calling it directly avoided a package-manager download during offline boot. Check the API root before starting requests. Service setup is local and disposable.
3. Run `protocol/smoke.sh` serially for `local`, `spider`, `foxhound`, `api`, `api-crawl`, `webclaw` and `webclaw-opt`. The two loopback Webclaw crawls should be refused. Use `protocol/webclaw-private.sh` for the positive case. The API's strict v2 schema rejected maxAge (`evidence/smoke/api-maxAge.out`) here. The initial rejection is archived only. The replay script sends the successful request without this field. No cloud API parameter was silently assumed.
4. Run `protocol/check-robots.sh`, `protocol/controls.sh`, `protocol/check-retry.sh` and `protocol/foxhound-outcome.sh`. Include the three additional [counterchecks](#d-counterchecks-for-retry-and-interpretation) before teardown. For a fresh derivation collect the independent probes in §3 E through H as well. Section H uses the running fixture. Save the row and adapter probes’ stdout as `evidence/batch.ndjson` and `evidence/adapter.ndjson`. Each capture has the program's stdout, stderr, exit code and the independent server log slice. Use a fresh stack if repeating stateful trials. Stop with `bash "$A/protocol/stack.sh" stop` and verify no audit containers or network remain. Rootless cleanup logged namespace warnings on this host. A subsequent inventory confirmed removal.
5. The offline check is `node "$A/protocol/derive.mjs"`. Run it on a copy because it writes three summary files. For an offline replay keep the full evidence directory, then compare `fixture-summary.json`, `feedback-summary.json` and `archive/medians.json` against the originals. It uses Node built-ins. Its source (`protocol/derive.mjs`) records the exact comparisons and median calculations. An observed regression should prompt inspection of the raw responses before changing an expected value.

## 3. Functional evidence

### A. Content, cycles and policy

The fixture (`protocol/fixture.mjs`) serves three authorized HTML pages and one disallowed target. Its seed contains a duplicate target with a fragment. A child points back to the seed, and the other child links to that same leaf. Each page carries a distinct marker, a document title and an identical first heading. The oracle requires exactly one request for each allowed page, a prior robots read, zero requests for the forbidden path, identical response hashes across programs, three distinct output paths and a matching marker for each. It normalizes Markdown-escaped underscores. Results with source digests (`evidence/fixture-summary.json`).

| Execution | Documents with correct marker | Unique HTML requests | Other HTTP requests | Markdown containing the title |
|---|---:|---:|---|---:|
| Foxhound (`evidence/smoke/foxhound.out`) | 3/3 | 3 | robots | 0/3 |
| Firecrawl Local (`evidence/smoke/local.out`) | 3/3 | 3 | robots and sitemap | 3/3 |
| Firecrawl API crawl (`evidence/smoke/api-crawl.out`) | 3/3 | 3 | robots and sitemap | 3/3 |
| Webclaw (`evidence/smoke/webclaw-private.out`) | 3/3 | 3 | robots | 3/3 |
| Spider (`evidence/smoke/spider.out`) | 3/3 | 3 | robots | 3/3 |

A title substring can still be malformed. For example Spider concatenated the title with the heading on this seed. This is a presence test, not a measure of Markdown quality. The API used Playwright, even on this static HTML. Its job reported all three documents while still marked scraping before entering completed. Stop the delivery clock and the terminal-status clock separately.

**Controlled check.** Foxhound returned the expected CSS field and metadata (`evidence/smoke/foxhound-heading.out`). With the same body and just a different head title (`evidence/smoke/retry-foxhound-heading.out`), Markdown retained the heading as H2. The control used a fresh origin. The [pinned main-content implementation](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/vendor/dom_smoothie/src/grab.rs#L562-L569) removes a heading scoring above 0.75 against the title. This is intentional deduplication. A consumer requesting stand-alone Markdown loses that context unless the presentation layer supplies the title. Test exactly-once title retention separately from main-body extraction.

**Discovery check.** With no sitemap, Local map (`evidence/smoke/local-map.out`) listed four URLs, including the disallowed candidate, and self-hosted map (`evidence/smoke/api-map.out`) returned a successful empty list. The API trace (`evidence/smoke/api-map.requests`) included a HEAD on the seed before the robots check and two sitemap probes, with no GET of the seed. The Local trace (`evidence/smoke/local-map.requests`) shows no fetch of the disallowed page. Distinguish discovery, admissibility and actual retrieval in any parity contract.

### B. Cold robots failure

The second origin (`protocol/robots-503.mjs`) had no cached rules. Its robots file always answered 503. A fetch of the seed violates this oracle. The independent standard is [RFC 9309 §2.3.1.4](https://www.rfc-editor.org/rfc/rfc9309.html#section-2.3.1.4) together with [the caching rules](https://www.rfc-editor.org/rfc/rfc9309.html#section-2.4).

| Raw server trace | robots attempts | Seed fetched | Readout |
|---|---:|---|---|
| Foxhound (`evidence/smoke/deny-foxhound.requests`) | 3 | No | No Records. The policy read was retried. |
| Webclaw (`evidence/smoke/deny-webclaw-private.requests`) | 1 | No | Refusal (`evidence/smoke/deny-webclaw-private.err`). A transport error follows a different branch in source. |
| Firecrawl Local (`evidence/smoke/deny-local.requests`) | 1 | Yes | Also requested sitemap. |
| Firecrawl API crawl (`evidence/smoke/deny-api-crawl.requests`) | 1 | Yes | Also requested sitemap. |
| Spider scrape (`evidence/smoke/deny-spider.requests`) and crawl (`evidence/smoke/deny-spider-crawl.requests`) | 1 each | Yes, both | Both with robots explicitly enabled. |

The result describes these versions and entry points. It does not characterize all failures, prior-copy handling, cloud services or other SDK configurations. A crawler that serves a page here performed different work from a crawler that respected the refusal. Score the policy result first.

### C. Transient 429 and what counts as success

A fresh origin per client (`protocol/limited.mjs`) answered the first document request with 429 and Retry-After of one second. A request before the server reopened still got 429. After reopening it returned 200 with a unique recovery marker. The server recorded the Boolean early condition, never a throughput score. This is a local recovery oracle. HTTP defines [the response](https://www.rfc-editor.org/rfc/rfc6585.html#section-4) and [the delay field](https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.3). A client may stop and surface a rate limit. Retry is a product choice.

| Execution | Observed requests to the seed | Output |
|---|---|---|
| Foxhound forced HTTP (`evidence/smoke/foxhound-429-detail.out`) | 429 | Blocked once with cause rate_limit. Zero Records, zero successes. Even with require-verified the exit status was 0. |
| Webclaw (`evidence/smoke/retry-webclaw-private.requests`) | 429 → 200 | Recovery marker delivered (`evidence/smoke/retry-webclaw-private.out`). No early request. |
| Local (`evidence/smoke/retry-local.out`) | 429 | One completed entry with explicit status 429 and error-page text. |
| Full API (`evidence/smoke/retry-api-crawl.requests`) | Six 429 responses | Five additional requests before reopening. Final status metadata (`evidence/smoke/retry-api-crawl.out`) exposed the error. The trace alone cannot assign each request to an internal component. |
| Spider scrape (`evidence/smoke/retry-spider.out`) | 429 | Returned the error text with status 429. |

Normalized feedback (`evidence/feedback-summary.json`). The non-AI Foxhound Run had no successful request and no asserted minimum yield. [ADR 0029](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/docs/adr/0029-runs-reported-on-three-axes-and-uncertain-effects-reconciled-by-a-person.md#L13-L31) separates verification of committed results from an independent oracle. The request counts (`evidence/smoke/foxhound-429-detail.out`) told the truth. A downstream program looking only at verified and complete would miss the failure to obtain a document. Keep those axes, surface the yield and offer explicit minimum-coverage assertions. One controlled run per condition supports a reproducible counterexample, not a population rate.

### D. Counterchecks for retry and interpretation

The first one-second fixture also matched Webclaw's ordinary pause. A second three-second condition (`protocol/limited-three.mjs`) confirmed one extra request after reopening (`evidence/smoke/retry-three-webclaw-private.requests`) and usable output (`evidence/smoke/retry-three-webclaw-private.out`). This supports delay-aware behavior for these delta-seconds examples together with the source. It does not test a date value, exhausted budget or clock skew.

Foxhound already supports explicit readmission. The first follow-up (`evidence/smoke/foxhound-429-readmit.out`) re-admitted one request via `run retry-failed --blocked`. The attached client then closed. The next report returned a stopped Run with one pending item and a client abort, and the command sequence exited 20 (`evidence/smoke/foxhound-429-readmit.status`). Readmission and completion are separate events. In a separate controlled trial, resuming the same Run ID immediately after readmission produced one Record and one successful request (`evidence/smoke/foxhound-429-resumed.out`). The server saw 429 followed by 200 with no early request (`evidence/smoke/foxhound-429-resumed.requests`). Automatic retry is still a different feature. The [ordinary blocked branch](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/foxhound/goodfetch-crawl/src/delivery.rs#L4389-L4412) precedes generic retries. The [exit routine](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-collie/src/executable/exit_codes.rs#L59-L70) checks errors, lifecycle and the requested Verdict. Minimum yield is a distinct condition.

For these follow-ups, run the three-second Webclaw control (`protocol/webclaw-three.sh`) with its module copied to the lab fixture folder. With just the fixture namespace running, run the readmission sequence (`protocol/foxhound-readmit.sh`) and the explicit resume sequence (`protocol/foxhound-resumed.sh`) separately. Each starts a new rate-limited origin. Stop the fixture after both. Machine checks for these observations are in `protocol/derive.mjs`.

### E. Partition forwarding under a zero credit grant

**Scope.** This is an isolated Rust component experiment, independent of the five HTTP installations. The replay script (`protocol/check-credit-window.sh`) verifies both source files by SHA-256, compiles the original constants and complete [CreditWindow implementation](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/foxhound/goodfetch-partitioned-crawl/src/forwarding.rs#L124-L258) directly and runs three checks (`protocol/credit-window.rs`). The fixture uses an integer link ID in place of each payload. The [coordinator](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/foxhound/goodfetch-partitioned-crawl/src/coordinator.rs#L1394-L1435) selects the actions on two transient failures and a third missing-Run response. The test replays those calls manually. Run `bash "$A/protocol/check-credit-window.sh"` with the lab copy configured as in §2 and a Rust 2024 compiler. The lab must contain the pinned Foxhound source and a writable work directory.

| Inputs and last action | Observed sender state |
|---|---|
| 65 keys, fail twice, acknowledge with 64 credits | Key 65 can be sent. A final grant leaves all 65 counted and nothing pending. |
| 65 keys, fail twice, acknowledge with zero credits | 64 counted, one pending, no credit, no next batch. No receiver receipt was provided. |
| 4,161 keys across queue and overflow, same zero grant | 64 counted, 4,096 pending, the last key cannot enter and no batch can leave. |

All three observations reproduced (`evidence/credit-window.txt`). The positive control isolates the grant. These tests describe the existing semantics and would need to change after a correction. They do not execute the distributed control loop, simulate a real peer crash, measure a busy loop, or demonstrate production data loss. For a live test use the receiver-ledger protocol and cancellation checks (`review/disproof.md`). Require an explicit final disposition for each key independently of sender credits.

### F. Does the row byte threshold make a Record visible?

**Observed with the shipped executable.** The three-run probe (`protocol/batch.mjs`) used fresh homes, two pages and the same CLI and isolated loopback origin. The seed contains the only link to the leaf. The server opened a separate read-only SQLite connection to the live Run file on receipt of the leaf request, before replying. This avoids a product read API that could force a writer barrier. It read the committed Records again after clean exit. The timer was disabled in all three trials. The other thresholds were supplied explicitly via settings. Run `bash "$A/protocol/check-batch.sh"` in the same lab as §2. It needs the Node image, the pinned executable and a fresh container, with no sidecars. Raw observations (`evidence/batch.ndjson`).

| Only enabled batch threshold | Visible at leaf request | Visible after clean exit | First Record's data bytes at exit |
|---|---:|---:|---:|
| One completed attempt | 1 | 2 | 19,654 |
| 1,024 bytes | 0 | 2 | 19,654 |
| None | 0 | 2 | 19,654 |

**Interpretation.** The [public setting](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-protocol/src/run/durability.rs#L253-L264) describes a row byte limit. In the [ordinary attempt path](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/foxhound/goodfetch-crawl/src/run_state/stored.rs#L103-L110), both completed and staged attempts carry zero bytes. The [grouped unsent path](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/foxhound/goodfetch-crawl/src/run_state/stored.rs#L1086-L1089) does too. The [writer](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/run_state/open_batch.rs#L161-L177) adds the supplied count and [compares it](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/crates/goodfetch-engine/src/run_state/open_batch.rs#L252-L265) with the threshold. This explains why the byte-only arm matched the negative control on this path.

**Limits.** One observation per condition tests visibility at a causal boundary. The measured length is the UTF-8 data column, a lower bound on row payload. It excludes SQLite overhead. We did not observe the internal seal reason, test the default 8 MiB threshold with the default timer, measure a speed effect, or induce a crash. Retain the page and interval triggers. Test row accounting across staging, rollbacks, multiple Records, spill and restart. Expose which condition sealed each batch and avoid serializing output twice to count its bytes.

### G. What survives a warm request?

**Observed with the shipped executable and the local release adapter.** One persistent `__competitor-foxhound --warm` process received four sequential NDJSON requests. A private HTTP server served an index and zero or more unique linked articles. During the first fetch of each trial it identified the direct `attached-engine` child of the adapter through the container process namespace. At each reply the child had exited. The final quit returned zero. The probe (`protocol/adapter.mjs`) checks the returned URLs and their corresponding text markers. Only counts and process identifiers are retained in the four observations (`evidence/adapter.ndjson`).

| Request | Adapter PID | Engine PID | Distinct pages served and reported | Distinct articles returned | Matching article markers | Adapter ok |
|---|---:|---:|---:|---:|---:|---|
| Raw A | 14 | 47 | 1 | 0 | 0 | true |
| Raw B | 14 | 98 | 1 | 0 | 0 | true |
| Extraction control | 14 | 149 | 1,000 | 1,000 | 1,000 | true |
| Extraction over the limit | 14 | 205 | 1,001 | 1,000 | 1,000 | true |

**Mechanism.** Raw intentionally returns a count. In extraction, the [single dataset request](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/goodfetch-bench/src/first_party.rs#L1133-L1157) stops at 1,000. The [adapter success condition](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/goodfetch-bench/src/first_party.rs#L622-L638) uses the larger of succeeded requests and returned items. This reproduced a missing article in the adapter response. The separate [full comparison oracle](https://github.com/goodfetch/goodfetch/blob/40b9b917b5e43d368183b4b99b4a7d9e36dfda0b/goodfetch-bench/src/compare.rs#L1934-L2004) can fail on a missing reference item. This control bypassed that oracle and did not query the underlying database. It establishes neither a final false pass nor product data loss.

**Replay.** Run `bash "$A/protocol/check-adapter.sh"` in the same Linux x86-64 lab. The wrapper (`protocol/check-adapter.sh`) starts an unprivileged container with only loopback, the host loader and four host libraries mounted read-only for the GNU adapter, and the static Foxhound binary. Keep the module readable by the container user. Use the recorded hashes (`evidence/binaries.sha256`) for both binaries. The release adapter was copied from the pinned checkout's build directory. Its identity rests on that hash and the matching code path. Only the shipped child has independently verified build metadata. Process IDs vary. Compare the number of distinct IDs and the returned counts. This control deliberately omits performance readings, a full benchmark campaign and browser work. The 90 archived cold trials remain a separate sample.

### H. Does a successful command deliver what was requested?

Three follow-up controls tested the rivals' output contracts. Each used the same pinned binary as the original capture. Start the isolated fixture from §2 and run `bash "$A/protocol/cli-outputs.sh"` and `bash "$A/protocol/local-options.sh"` with an empty output directory in a copy. The wrappers use the fixture and CLI images already in the installation inventory. No database or browser service is needed. Stop the fixture after both controls. These cases are separate from the five-configuration article test.

| Path | Independent result | Boundary |
|---|---|---|
| Firecrawl Local HTTP server | The four request bodies (`protocol/local-options.sh`) asked for plain extraction, clicking a link to the leaf, headings only and an invalid value for a known field. The first two data objects (`evidence/smoke/local-options.out`) were equal and both successful. A heading filter changed the Markdown. The invalid type returned HTTP 400. Only three root requests (`evidence/smoke/local-options.requests`) reached the site. | The browser was explicitly off and cloud use disabled. No leaf fetch or reported action error occurred. This tests local option handling. It says nothing about a hosted browser or custom engine. |
| Webclaw CLI reading stdin | For five short articles (`evidence/sections.html`), HTML output (`evidence/smoke/webclaw-html.out`) was byte-identical to Markdown (`evidence/smoke/webclaw-md.out`), including all five Markdown headings. Scoping to the body (`evidence/smoke/webclaw-body.out`) restored HTML. Raw output (`evidence/smoke/webclaw-raw.out`) preserved the input with a trailing line break. | The explicit region changes the fallback path. This installation lacked browser support. No claim about rendered HTML follows. |
| Spider 2.54.9 CLI | A zero exit (`evidence/smoke/spider-quiet.status`) from plain `crawl` coincided with zero fixture requests (`evidence/smoke/spider-quiet.requests`). Adding only `--output-links` produced three URLs (`evidence/smoke/spider-links.out`) and four requests (`evidence/smoke/spider-links.requests`), including robots. | The empty file is the observed request log. One example suffices to refute guaranteed completion on exit. Scheduling can vary. The earlier success used `scrape --output-links`. The library and historical benchmark adapter have different lifetimes. |

The offline assertions (`protocol/derive.mjs`) verify the preset results from the saved evidence. Treat a future behavioral difference as a new observation. In particular, a different scheduling outcome for the quiet Spider path merits checking whether the caller awaited completion.
