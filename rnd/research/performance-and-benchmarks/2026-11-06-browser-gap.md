# Research: why Foxhound's browser cell is 2.4× slower than Scrapy's (2026-11-06)

Agent `gap-browser`, 2026-11-06 15:35–18:00 UTC, on the Hetzner server (16 threads). Question: in `just compare`'s browser cell, Foxhound takes 86.5 s for 1,000 pages against 33.8 s for scrapy-playwright and 35.0 s for Spider (`t1931-compare.log`, #1931's branch on `spec/1577` cc72b0f93). Is the gap product work, or implementation and architecture?

Code read and built: `origin/spec/1577` cc72b0f93 (isolated worktree, release profile: `xtask test-tools --cargo-profile release`). No product code changed. Session instruments lived in `<work-dir>/gap-browser/tools/`, and raw outputs in `<work-dir>/gap-browser/runs/<run>/`: `summary.json`, `samples.json`, `engine.stderr`, `observations.json`, `cdp/tap-*.tsv`, `analysis.json`, and the Run trace in `home/`. The browser data folders were deleted after the runs.

## Answer in one paragraph

The pages-in-flight figure holds: 14–16 at a concurrency of 16 and about 30 at 32. Navigation is not serial, and the wait condition is the same `load` event Scrapy and Spider wait for. Foxhound is slower because it spends **4.8× the CPU per page** (795 CPU-s against Scrapy's 164 for 1,000 pages), and that saturates the machine: 12.4 cores were busy. Doubling the concurrency therefore gains nothing: 82.8 s against 82.6 s. The CPU goes to four places:

1. **Browser contexts (the Session pool's default).** 100 Sessions mean 100 browser contexts, which need 13 browsers, and Chrome then starts 2.6 renderers per page.
2. **Memory recycling.** ADR 0040's "twice the warm-up" cap fires as soon as a browser fills up, so a 1,000-page crawl launches 43 browsers instead of 13. This alone costs 18 s, 22% of the wall time.
3. **CDP commands.** Foxhound sends 57–60 CDP commands per page, against about 20–25 for the others. One of them is Page.addScriptToEvaluateOnNewDocument with the 583 KB Consent runner bundle, on every page.
4. **The engine's own CPU.** The engine uses 87–89 CPU-s, against 13 for Scrapy's Python.

Most of this is implementation or default-setting choices, not required by any promise. Spec #1838's open tickets cover the CDP round trips (an estimated 57 → ~35 commands per page) and part of the engine's CPU. They do not cover the contexts, the recycling rule, the per-launch costs or the Consent bundle's size.

## 1. Same work? The harness, per tool

| | Foxhound | scrapy-playwright 0.0.48 | Spider 2.53.9 (`chrome`) |
|---|---|---|---|
| Concurrency | `crawl.handler.concurrency` 16, Politeness 16 per domain (`xtask/src/compare/foxhound.rs:279-283`); measured in flight 14–16 (tap, `targets_alive_100ms` mean 13.9–16.4) | `CONCURRENT_REQUESTS(_PER_DOMAIN)` 16 (`xtask/compare-scrapy/crawl.py:123-124`); per-context semaphore 16 (`scrapy_playwright/handler.py:149-150,306`) | `with_concurrency_limit(16)` (`xtask/compare-spider/src/main.rs:108`); semaphore (`spider-2.53.9/src/website.rs:6967-6979`) |
| Browsers | 13 launched at once, **43 per crawl** (recycled for memory), each with its own GPU process | 1 (`scrapy_playwright/handler.py:244-254`) | 1 (`spider-2.53.9/src/website.rs:9196`) |
| Contexts | 1 per Session: **100** (`session.pool.max_size` 100, "a request goes to a new Session while the pool has room", `crates/goodfetch-protocol/src/foxhound/session_pool.rs:105-107`), 8 per browser (`crates/goodfetch-page/src/pool/rules.rs:41`) | 1, `"default"` (`handler.py:79,312-323`) | 1 (`spider-2.53.9/src/features/chrome.rs:1095`) |
| Pages | new target per page, closed after | new page per request, closed after | new tab per page, closed after |
| "Loaded" | `load` event (tap: `Page.loadEventFired`, then the reads) | `goto` `waitUntil: load` (Playwright default) | `load` lifecycle event, `wait_for: None` |
| Extracted | links, read in the live page (ADR 0138's 2026-11-01 note); no format, no Record (`dataset.records: false`) | links by `response.follow_all(css="a")` in Python | links by lol_html from the streamed HTML |
| Blocked | no resource blocked; Filter lists (ads, trackers, annoyances) on by default, so live hiding runs; `fetch.block_classification`, `frontier.learning`, `provenance.log` off | nothing blocked; every request intercepted through Python (`handler.py:472,781-837`) | nothing blocked; Fetch off; Chrome's `Page.setAdBlockingEnabled` |

The work is the same: the Proving ground's observations show the 1,001 distinct pages for every tool. One difference from the others: Foxhound also asks for `/favicon.ico` 82–341 times a crawl, once per new renderer or context (`observations.json`, `t-base1000-1`: 341; `t-nomem1000-1`: 82). That is no page, and it costs little.

## 2. Where Foxhound's time goes

### Instruments

- **`drive.py`** runs one browser cell the way `xtask compare trial` does (same settings as `foxhound.rs`, same Proving ground seed 1574, same Browser cache layout). On top, it applies settings overrides (`--set`), keeps the data folder, saves the observations, and samples the tree's RSS and CPU.
- **`cdptap.so`** is an `LD_PRELOAD` tap that is active only in Chrome's browser process. It logs every CDP message on `--remote-debugging-pipe` (fd 3 and fd 4) with its monotonic time, id, method, sessionId and size, and changes no byte. An executable wrapper was not possible: the engine hashes the Browser cache's files before every launch, and it deleted the altered build and downloaded it again.
- **`analyze.py`** gives per-method counts per page, Chrome's answer time per command, the engine's turnaround (an answer to the next command on the same target), per-page phases and targets alive.
- **`roles.py`** gives CPU by process role, by sampling `/proc`. `/usr/bin/time` undercounts the browsers, because their killed children are never reaped by the engine: it says 362 CPU-s where the sampler sees 795.

Commands, all run through `~/.local/bin/load-guard`:

```
python3 <work-dir>/gap-browser/tools/drive.py --name <run> --pages 1000 --concurrency 16 [--tap] [--set '<json>']
python3 <work-dir>/gap-browser/tools/scrapy_run.py <run> 1000 16
python3 <work-dir>/gap-browser/tools/analyze.py <work-dir>/gap-browser/runs/<run>
python3 <work-dir>/gap-browser/tools/roles.py <engine pid>   # beside a drive.py run
<work-dir>/gap-browser/tools/batch{1,2,3}.sh                 # logs: <work-dir>/gap-browser/batch{1,2,3}.log
```

### Timed runs (batch 2 and 3, machine otherwise quiet)

Each 1-minute load is the value at the run's start; a browser run raises it by itself, to 20–50.

| Run | Wall (s) | Load at start | Note |
|---|---|---|---|
| Foxhound, as in the matrix, c16 | 82.7, 79.6, 85.5 (median **82.7**) | 3.8, 46.9, 49.8 | the matrix's 86.5 s reproduced; 13 browsers at once, 43 per crawl |
| scrapy-playwright, c16 | 34.4, 34.4, 34.4 (**34.4**) | 37.0, 45.5, 46.4 | |
| Foxhound, recycling off (`governor.browser.memory_cap` 64 GiB) | 64.3, 64.3, 64.5 (**64.3**) | 22.1, 29.1, 29.4 | **−18.4 s (−22%)**: 13 browsers per crawl |
| … and Filter lists off | 63.3 | 21.1 | −1 s; 48 commands per page instead of 57 |
| … and `consent.handling` off | 65.3 | 44.9 | no change: the runner still starts (ADR 0048) |
| Foxhound c32 | 82.8 | 48.2 | no gain |
| Foxhound c32, recycling off | 61.3 | 55.1 | about 30 in flight, each page twice as long |
| scrapy-playwright c32 | 33.5 | 82.6 | no gain either |
| Foxhound, 100 pages, c16 / c32 | 12.6 / 9.9 | 50.4 / 48.0 | 13 browsers for 100 pages (100 Sessions) |
| scrapy-playwright, 100 pages, c16 / c32 | 5.5 / 5.4 | 42.9 / 36.9 | |
| Foxhound, one browser (recycling off, 1,000 contexts per process) | 197.3 (batch 1, load 76) | | one browser process cannot carry Foxhound's CDP volume |
| Foxhound, one Session (`session.pool.max_size` 1, `max_uses` 10⁶), recycling off | 72.4 | 15.8 | one browser: 1.05 renderers per page |

Under load the timings held steady to within ±4%. Batch 1 ran at loads of 14–76 and gave the same orderings, so it was used only for structure.

### CPU by process role, 1,000 pages, c16 (`roles.txt`, `roles-scrapy.txt`, `roles-pool1.txt`)

| Role | Foxhound, recycling off | Foxhound, one Session | scrapy-playwright |
|---|---|---|---|
| Renderers | 375.5 s, **2,644 processes** (2.6 a page) | 136.9 s, 1,052 | 78.6 s, 1,003 |
| Browser processes | 267.7 s | 97.9 s | 66.4 s (Chrome and Playwright's driver) |
| Engine (Python for Scrapy) | 88.6 s | 86.9 s | 13.2 s |
| GPU processes | 25.4 s (13) | 10.9 s | 6.3 s (1) |
| Zygotes, utilities | 17.1 s | 9.9 s | 9.7 s |
| **Total** | **795 s over 64 s: 12.4 cores** | 342 s over 72 s | **164 s over 34 s** |

The baseline, with recycling on, adds a further 100 CPU-s on top of the recycling-off figure (`time`'s figure, 462 against 362 CPU-s, itself undercounted).

The perf sampling (`perf1000/perfagg.txt`, `sudo perf record -a -F 199`, filtered by the run's PIDs) agrees. Chrome's threads take 85% of the samples, the engine's tokio workers about 10%: 7.9% of all samples are kernel time and 1.0% is `sha2::sha256::x86::digest_blocks`. The engine's CPU is spread over its tokio workers, the busiest at 10.4 s of 87.8 (`threads.txt`), so no single engine thread serializes the crawl.

### CDP commands per page (tap; `t-nomem-tap`, `base1000tap`, Run trace `cdp-commands.jsonl`; the two counts agree)

**57 commands and 38 events per page** with recycling off, 60 and 43 with recycling on: the carry pages and the identity probe add the rest. Scrapy sends about 20 per page and Spider about 25 (source reading, below).

- **Before the navigation, 11 commands:**
  - `Target.createTarget` and `Target.attachToTarget`;
  - `Emulation.setFocusEmulationEnabled` and `Emulation.setUserAgentOverride`;
  - `Page.enable`, `Page.setLifecycleEventsEnabled` and `Network.enable`;
  - two `Page.addScriptToEvaluateOnNewDocument`: the guard marker, then the **Consent runner bundle, 583,407 bytes, on every page** (`crates/goodfetch-page/src/consent.rs:240-249`);
  - `Fetch.enable`, `DOM.enable` and `CSS.enable`, which are live hiding's (`hiding.rs:191-193`);
  - `Target.setAutoAttach`, then `Runtime.runIfWaitingForDebugger`.
- **The navigation:** `Page.navigate`, then two `Fetch.requestPaused`. The document's response body is taken (`Fetch.getResponseBody`) and continued (`interception/pipeline.rs:1624`).
- **After `load`, 34 commands (median):**
  - 8 `Page.createIsolatedWorld`, 12 `Runtime.callFunctionOn` (one of them 32,907 bytes of function source) and 4 `Runtime.evaluate`;
  - 3 `DOM.describeNode`, 3 `DOM.resolveNode` and 5.5 `Runtime.releaseObject`, all from the Consent runner's reports (`consent.rs:775,788`);
  - `Runtime.addBinding` (`consent.rs:394`);
  - `Target.closeTarget`, then `Target.detachFromTarget`, which Chrome refuses about once every 2.5 pages ("No session with given id", a warning in the log).

**Per-page phases** (median, recycling off, c16):

| Phase | Time |
|---|---|
| attach → navigate | 312 ms |
| navigate → `load` | 144 ms |
| `load` → last message | 235 ms |
| whole target | 721 ms |

At c32 every phase doubles, and the whole target takes 1,339 ms. Chrome's answer time sums to 1.42 s per page across the page's commands; the engine's turnaround sums to 371 ms per page (median 1.4 ms, p90 21 ms).

With one browser for everything, Chrome's browser process answers each command in a median of 40–290 ms, and a page takes 2.7 s: Foxhound's CDP volume saturates one browser process. That is why the pool spreads pages over 13.

### Browser and context lifetime

| Run | Browsers per crawl | Median browser lifetime |
|---|---|---|
| Baseline | 40–43 (recycled for `Memory` 49 times) | 6.5 s |
| Recycling off | 13 | about 64 s |
| Scrapy, Spider | 1 | the whole crawl |

The browser contexts: Foxhound makes 100, one per Session; Scrapy and Spider make 1.

The per-launch cost comes from four places:

- **Browser cache hash:** a SHA-256 of the whole Chrome for Testing folder (403 MB, 301 files), on every launch (`crates/goodfetch-page/src/launch.rs:129` → `crates/goodfetch-engine/src/browser_cache.rs:394-414`). The engine read 17.8–33.3 GB from disk in a 1,000-page crawl (`rchar`) and 5.6 GB with recycling off; it costs 0.3 s of CPU per launch.
- **Identity probe:** a `chrome://version` page per browser, which reads the client hints (`driver/identity.rs:31,161`).
- **Session carry:** a Session's move after a recycle carries its cookies and `localStorage` through extra pages (`driver/carry.rs`). These add about 250 navigations per crawl: 1,249 against 1,001 pages.
- **GPU process:** one per browser.

The recycling rule: the warm-up is the footprint read when the browser opens its second page (`crates/goodfetch-page/src/pool.rs:599`), and the cap is twice that (`pool/rules.rs:99`). A browser filling up to 8 contexts and its pages passes twice its one-page footprint within about 20 pages, and is then recycled (`engine.stderr`: `why=Memory footprint=…` at 350–800 MB).

A Resource governor page admission is measured on every page opening: a PSS walk of the browser's processes (`pool.rs:566-588`, `footprint_of`).

## 3. Classification

| Cost | Measured | Required by a promise? | Kind |
|---|---|---|---|
| 43 browser launches instead of 13: the memory cap's warm-up is read at the second page, while the browser is still filling up | −18.4 s (22%) and about 100 CPU-s once off | ADR 0040 promises recycling on memory growth, "twice its size measured after warm-up". Reading the warm-up at the second page, with 8 contexts still to come, is the amendment's choice (ADR 0040, 2026-10 note "When"), and it fires on growth that is normal, not a leak | **Architectural (a decision's rule)**: needs new thought, not a ticket |
| 100 browser contexts in 13 browsers, 2.6 renderers per page, a GPU process per browser | renderers 375 against 137 CPU-s with one Session; browsers 268 against 98 | Session rotation is a product feature (Crawlee's model, the `session.pool.*` defaults). "A request goes to a new Session while the pool has room" opens 100 identities for 100 pages, which no promise requires | **Architectural default**: the pool's growth rule and contexts per process |
| A SHA-256 of 403 MB per browser launch | 0.3 s CPU and 0.4 GB read per launch; 1% of samples | The Browser cache's integrity check (ADR on the cache) needs the digest once per held build, not once per launch | **Implementation** |
| Identity probe and Session carry pages after each recycle | about 250 extra navigations per 1,000 pages | ADR 0040 (a Session is not its browser) and ADR 0021 (identity) need them on a recycle; their number follows the recycling rule above | Promise, but multiplied by the rule above |
| 57 CDP commands per page (Scrapy about 20, Spider about 25) | Chrome answers in 1.42 s summed per page; one browser saturates | Guard, Block markers, Page check, Consent (ADRs 0019, 0048, 0138) are promises. The round trips are not: 8 isolated worlds, function sources resent, describe, resolve and release per report | **Implementation** (#1892–#1894, #2071) |
| The 583 KB Consent runner bundle sent and compiled in every document; `Runtime.addBinding` per document | part of the renderer CPU (0.14 against 0.08 CPU-s per renderer process for Scrapy); not split further | ADR 0048: Consent prompts refused by default, and the wall test runs even with `consent.handling` off | Promise for the runner; **implementation** for sending 583 KB per page rather than once per browser or context, and for the bundle's size |
| Live hiding (`DOM.enable`, `CSS.enable`, sheet refreshes) with Filter lists on | 9 commands per page, −1 s when off | The Filter lists' defaults are a product choice; live hiding is how hiding works | Promise (a setting with an off state) |
| The engine's CPU: 87–89 CPU-s per 1,000 pages, against 13 for Scrapy's Python | 11% of the CPU; kernel time dominates its samples | none | **Implementation** (#2071, #1898, #1890, the per-page PSS walk) |
| The wait condition, pages in flight, navigation order | equal to the others | | **Not a cause** |

## 4. Mapping to tickets

- **#1892, a world registry.** Removes most of the 8 `Page.createIsolatedWorld` per page and the function sources sent again (C2-1: a 32,907-byte `callFunctionOn` per read). An estimated −8 to −10 commands per page.
- **#1893, `check.js` once.** Covers the guard checks; this crawl clicks nothing, so the saving here is small.
- **#1894, two detection reads per navigation.** Composes the Block markers, the Page check and the Consent reads, and moves C4-3 (the binding added per document) and C4-4 (live hiding refreshes). An estimated −8 to −12 commands per page.
- **#2071, encode and decode once, and #1898, messages.** Lower the engine's CPU per command. Not measured separately; they touch part of the 88 CPU-s.
- **#1891, the CDP command log off.** Its writer thread used 1.1 CPU-s per crawl: negligible here.
- **#1895, Fetch paused only with a rule.** With Filter lists on, `Fetch` stays on, so this crawl keeps its pauses: 2 `requestPaused`, `getResponseBody` and `continueResponse` per page.
- **#1889, a governor sample reads each thing once.** Covers the governor's sampler, not the pool's per-page `footprint_of` walk. That walk is ADR 0040's "Memory … is read when a page opens", which a ticket could cache per sample.
- **#1885–#1888, #1890, #1896, #1897, #1899.** Touch the HTTP and engine paths. Their per-page share here is small: Politeness is per Run and Records are off.
- **Spec #1577's work** (historical spec #1577 reports) is the Page analysis and the compile cache. It removed the page path's Exceptions, and the browser tier reads links in the live page (ADR 0138's note). Nothing in #1577 touches the browser pool, the Session pool or the Consent bundle.

**What remains after #1838** (estimate: 57 → about 35 commands per page, and part of the engine's 88 CPU-s):

1. the memory-recycling rule (18 s);
2. 100 contexts and 13 browsers for a crawl of 16 pages at a time;
3. the Browser cache hash per launch;
4. the 583 KB Consent bundle per document;
5. the per-page PSS walk.

Items 1, 2 and 4 decide most of the CPU. None is in a ticket.

## 5. Per page, Spider and scrapy-playwright against Foxhound

Sources: Spider 2.53.9 with `chromey` 2.58.2 under `~/.cargo/registry/src/index.crates.io-*/`, as the harness builds it; scrapy-playwright 0.0.48 and Playwright 1.64.1 in `xtask/compare-scrapy/.venv`. A subagent read them, and the citations are its; nothing was run on that side.

| Per page | Spider | scrapy-playwright | Foxhound | Kind of difference | Adoptable without breaking a promise? |
|---|---|---|---|---|---|
| Browser | one per crawl, never recycled (`spider/src/website.rs:9196`) | one (`scrapy_playwright/handler.py:244-254`) | 13 at once, 43 per crawl (`goodfetch-page/src/pool/rules.rs:85-103`, `pool.rs:566-620`) | architecture (ADR 0040) | **Yes**: read the warm-up once the browser holds its share of pages, or recycle on growth per page rather than per browser. Needs an ADR 0040 amendment |
| Context | one per crawl (`spider/src/features/chrome.rs:1095`) | one, `default` (`handler.py:79,312`) | one per Session, 100 (`session_pool.rs:105-107`, `pool/rules.rs:41`) | product default | **Yes**: grow the pool to the concurrency first, not to `max_size`, or raise `contexts_per_process`. The identity rotation stays |
| Tab | new, closed after (`website.rs:9613,9804`) | new, closed after (`handler.py:451-454,551`) | new, closed after (`goodfetch-page/src/driver.rs:870,910`) | same | n/a |
| Commands before the navigation | about 12, with stealth, user agent, hardware and viewport overrides (`spider/src/features/chrome.rs:1588-1680`, `chromey/src/handler/frame.rs:283-306`) | about 13 (Playwright frame-session setup), `Runtime.enable` included | 11, with a 583 KB init script (`driver.rs:947-975`, `consent.rs:240-249`, `hiding.rs:191-193`) | implementation | **Yes**: send the bundle once per browser or context rather than per target, or keep it in V8's code cache |
| Interception | none (`Fetch` off, `chromey/src/handler/network.rs:780-788`) | every request through Python (`handler.py:781-837`) | every document paused twice, body taken (`interception/pipeline.rs:1624`) | promise (egress, ADR 0043) with Filter lists on | Partly: #1895 for Sessions without rules |
| Wait | `load` (`chromey/src/handler/frame.rs:464`) | `load` (Playwright `goto`) | `load` | same | n/a |
| Content read | one `Runtime.evaluate` of `outerHTML`, streamed; links by lol_html in Rust (`spider/src/utils/mod.rs:4898`, `page.rs:5804`) | `page.content()` (`scrapy_playwright/_utils.py:73`); links in Python | links read in the live page: 8 worlds, 12 `callFunctionOn`, 4 `evaluate` | promise in part (ADR 0138: links read as a person sees them) | **Yes**: one composed read per document (#1894's direction) |
| Detectors after `load` | none | none | Block markers, Page check, Consent reports (`DOM.describeNode`, `resolveNode`, `releaseObject`) | promise (ADRs 0048, 0138) | Their round trips: #1892 and #1894 |
| Total | about 25 commands, plus mouse events | about 20, plus 2 per subresource | **57** (60 with recycling on) | | |

## Recommendation

1. **Amend ADR 0040's memory cap (owner decision).** "Twice the warm-up read at the second page" recycles healthy browsers. Read the warm-up once the browser holds its full share of contexts and pages, or judge growth per open page. This is the one change that measured −22% by itself.
2. **Make the Session pool grow with the crawl's concurrency.** Opening 100 identities for 100 pages costs 2.6 renderers per page and 13 browsers. With one Session, renderers fall to 1.05 per page and the browsers' CPU from 268 to 98 CPU-s. This needs a decision on the pool's growth rule (a product default, settable); a ticket under #1838's area or a new spec.
3. **Add three implementation tickets:**
   - hash the Browser cache build once per engine or per Run, not per launch;
   - register the Consent runner bundle once per browser context and cut its size;
   - read the pool's footprint per governor sample, not per page.
4. **Land #1892, #1894 and #2071 as planned.** They take the CDP volume down by about 40% and lift the single-browser ceiling, but by themselves they will not close a gap whose largest parts are items 1 and 2.

Expected after items 1 to 3, extrapolating from the one-Session and recycling-off runs: about 340 CPU-s per 1,000 pages instead of 795, and a wall time near the machine-unbound figure. The 721 ms per page, 16 at a time, gives about 45 s, against Scrapy's 34 s. The rest is the 57 commands, which #1892 and #1894 cut. This is a projection, not a measurement.

## Not measured, or left open

- Chrome's CPU per function. Chrome for Testing ships without symbols, so the perf samples land in `[unknown]`.
- The Consent bundle's compile cost apart from the rest of the renderer time.
- Spider's mouse-event count per page.
- Whether Spider's browser in the matrix crawled the same site. Its `Host` removal does not matter here: the browser scenario is reached by name (`rendered.localhost`), with no `--host`.
- The matrix's reported peak memory for Foxhound (339 MB). It follows the sampler's process tree, but browsers recycled and killed leave it while they live: the sampler saw 3.9–21 GB summed RSS (shared pages counted again), so the 339 MB figure is likely the engine and a part of the browsers. This needs a separate check of `sampler.rs`.
