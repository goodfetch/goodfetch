# Competitors: Stagehand (v3 and main, "v4") and browser-use 1.0.0

Read 2026-11-10 on host `ubuntu-64gb-fsn1-1`, from the clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built, installed or run. Every claim is marked **[code]** (I read the code that does it), **[docs]** (the project's own documentation says so) or **[claim]** (a figure its README asserts and I cannot check).

Short paths:

- `C3/` = `browserbase/stagehand@v3.7.7:packages/core/lib/`; `S3/` = `browserbase/stagehand@v3.7.7:packages/server-v3/`
- `M/` = `browserbase/stagehand@4b0dc71:packages/`
- `B/` = `browser-use/browser-use@1.0.0:browser_use/`; `BR/` = that repository's root
- Goodfetch side, all "reported" (the review's files, not verified by me): `trace` = `traces/collie-action.md`, `driver` = `code/page-driver.md`, `surfaces` = `code/surfaces.md`, `U` = `understanding.md`

**LSP canary.** `documentSymbol` answered on a Python file of the browser-use clone (`B/ax.py`: full symbol list). On TypeScript it answered "No LSP server available for file type: .ts" (`C3/v3/understudy/cdp.ts`). Stagehand was read with Read and `rg`; browser-use with Read, `rg` and that one LSP call.

**Two findings that change the brief's premises.**

1. **Stagehand's default branch is a different product shape from v3.** The engine moved out of the SDK into a Chrome extension's service worker; `agent()` and the local cache are gone (section A2).
2. **browser-use 1.0.0 replaced its engine.** There is no `browser_use/dom/`, no watchdog, no `controller/`, no per-provider `llm/` folder and no `rerun_history`. "The agent no longer picks one action per step from a DOM dump. It writes Python in a persistent REPL" (`BR/MIGRATING.md:3-5`) [docs]. The brief's questions about them are answered from what 1.0.0 holds (section B).

---

## A. Stagehand

### A1. Identity

| | v3 line | main ("v4") |
|---|---|---|
| Repository, ref | `browserbase/stagehand`, tag `stagehand-server-v3/v3.7.7` | `browserbase/stagehand`, default branch |
| Commit, date | `e11bbe55`, 2026-10-23 | `4b0dc711`, 2026-11-09 |
| Version in manifest | `@browserbasehq/stagehand` 3.7.3 (`packages/core/package.json`); server 3.7.6 | `@browserbasehq/stagehand` 4.4.0 (`M/sdk-ts/package.json`); Python `stagehand` 4.4.0; protocol 3.1.1; extension 1.3.0; CLI `browse` 0.11.3 |
| Licence, language | MIT; TypeScript on Node | MIT; TypeScript (extension, SDK, CLI), Python (SDK) |
| Size (`wc -l`) | `packages/core/lib`: 51,323 lines of `.ts`; `server-v3/src`: 3,043 | `extension` without tests: 24,240; `sdk-ts/src`: 6,346; `sdk-python/src`: 10,653; `cli/src`: 13,950; `protocol` hand-written: 3,775 |
| What it says it is | "The AI Browser Automation Framework" (`README.md`) | "Stagehand is the SDK for browser agents" (`README.md`) |

### A2. How it is built

**v3: a library that is the engine.** [code]

- **Process model.** One Node process holds everything: the `V3` object, its own CDP client, the handlers and the model clients (`C3/v3/v3.ts:155-162`). A local run starts Chrome with `chrome-launcher` on a TCP debugging port and connects by WebSocket (`C3/v3/launch/local.ts:77-89`); a second small process, the shutdown supervisor, kills Chrome when the parent dies (`C3/v3/shutdown/supervisor.ts:1-8`). With `env: "BROWSERBASE"` and the API not disabled, `act`, `extract`, `observe` and the agent are **not run locally**: they are HTTP calls to the Stagehand API, while the page calls still go over the local process's own CDP WebSocket to the same cloud browser (`C3/v3/v3.ts:1110-1168`, `:1403-1408`). The repository holds that server's code: `packages/server-v3`, a Fastify app that keeps one `V3` instance per session in an in-memory LRU of 100 (`S3/src/lib/InMemorySessionStore.ts:12`, `:61`; `S3/src/routes/v1/sessions/_id/act.ts:36-76`). What the hosted deployment adds is not in the repository.
- **Main types.** `V3` (2,381 lines): options, model clients, the three handlers, both caches, history, metrics, the Browserbase session, the agent factory. `V3Context` (`understudy/context.ts`, 1,556 lines): the browser, target attach, pages, cookies, init scripts, the domain policy. `Page` (`understudy/page.ts`, 2,825 lines): navigation, frames, input, screenshots, console, WebMCP. `Locator` (989 lines). `CdpConnection` (559 lines): the WebSocket, the in-flight map, session routing.
- **Concurrency.** Node's one event loop. Nothing bounds CDP commands in flight; `send` stores a promise in a `Map` and writes to the socket (`C3/v3/understudy/cdp.ts:144-179`). There is **no per-command timeout** in the connection: a command the browser never answers stays pending until the socket closes or its target detaches (`:200-243`). Events route by a `Map` key `sessionId:event` (`:504-529`), so an event reaches only its session's handlers for that method.
- **State.** In memory. Durable only: the optional cache directory (one JSON file per key, written with `fs.writeFile`, no atomic rename: `C3/v3/cache/CacheStorage.ts:91-113`), optional flow-log files, the browser profile. A crash loses history, metrics and the session object; the supervisor closes the browser.
- **Extension points.** A custom `llmClient`; `systemPrompt`; AI SDK tools and MCP clients for the agent (`C3/v3/mcp/connection.ts`); a logger. No plugin or hook system.

**main ("v4"): thin SDKs, a JSON-RPC protocol, and the engine as a browser extension.** [code]

- **Where the engine is.** In this repository, in `packages/extension`: a Manifest V3 extension named "Stagehand Runtime" with the `debugger`, `scripting`, `tabs` and `declarativeNetRequest` permissions (`M/extension/manifest.json:2-6`). Its service worker composes "the Chrome binding client, JSON-RPC client, request handler, and application runtime" (`M/extension/README.md:5`). It is TypeScript; v3's `understudy` layer, prompts and inference code moved there (`M/extension/understudy/page.ts`, 2,788 lines; `M/extension/services/{act,observe,extract}Service.ts`).
- **How a Client reaches it.** The SDK opens a CDP WebSocket to the browser, loads the extension (`Extensions.loadUnpacked`) or finds it installed, attaches to the extension's service-worker target, adds a `Runtime.addBinding`, and then sends each JSON-RPC message as a `Runtime.evaluate` of `__stagehandReceiveFromHost(...)`; answers come back as `Runtime.bindingCalled` events (`M/sdk-ts/src/cdpClient.ts:380-430`, `:545-568`, `:635-653`). So the protocol's transport is CDP itself.
- **How the engine drives pages.** The service worker opens its **own** WebSocket to the browser's CDP endpoint with the browser-native `WebSocket` (`M/extension/service-worker.ts:42-63`; `M/extension/understudy/browserWebSocketTransport.ts:4-23`). `chrome.debugger` is used only to match tab IDs to targets (`M/extension/understudy/chromeTabs.ts`). The engine therefore runs inside the browser it drives; the README gives this as the reason for speed: "Stagehand runs as an extension next to the browser, cutting round-trip latency on every action" (`README.md:320-321`) [docs].
- **`packages/protocol`.** Zod schemas as the source of truth, a registry of 80 methods (`stagehand.*`, `context.*`, `page.*`, `locator.*`, `response.*`, `llm.generate`, `browserbase.request`) and three notifications (counted with `rg`), a generated JSON Schema (`stagehand.v4.json`) from which the Python models are generated, and a protocol version checked at `init` (`M/protocol/README.md:14-19`, `:43-66`; `M/protocol/schema-registry.ts:136-573`). Requests go both ways: the engine asks the Client to run a model call (`llm.generate`) or a Browserbase HTTP request (`M/extension/service-worker.ts:101-108`), so provider keys can stay in the Client.
- **The SDKs.** Thin: `sdk-ts` is 6,346 lines of connection, `Page`, `Locator`, `BrowserContext` wrappers and browser factories; `sdk-python` mirrors it. A Go SDK is named by the README but is not in this repository (`AGENTS.md:33` points to `browserbase/stagehand-go`).
- **`packages/cli`.** `browse`, an oclif CLI for coding agents: "a lightweight per-session daemon" keeps one browser between commands (`M/cli/README.md` "How it works") [docs]. It depends on the v4 SDK. Not read beyond its README and manifest.
- **`packages/integrations`.** A three-tool facade (`run`, `snapshot`, `screenshot`) offered as a stdio MCP server (`stagehand-facade`) or as in-process tools for agent frameworks (`M/integrations/README.md:3-7`; `M/integrations/core/package.json:6-8`) [docs].
- **What runs elsewhere.** The cache (Browserbase's API; `M/extension/services/cacheService.ts:22-35`), the Model Gateway, the hosted MCP server (`AGENTS.md:13`) and Browserbase's browsers. None of their code is in the repository.
- **Removed against v3** [docs]: `agent()` ("Nothing in v4 replaces it one-for-one", `M/docs/v4/migrations/v3.mdx:5-13`); the local cache (`enableCaching`, `cacheDir`: "No equivalent; caching is server-side", `:601`). I found no path that takes a Playwright or Puppeteer page in v4.

### A3. One unit end to end: `act("click the login button")` in v3

Local browser, no cache hit. Counts are read from the code.

1. **Entry.** `V3.act` resolves the page, asks the act cache (step 9), then calls `ActHandler.act` (`C3/v3/v3.ts:1301-1407`). With the API client set it posts to `/sessions/:id/act` instead (`:1403-1405`).
2. **Settle.** `waitForDomNetworkQuiet`: reads `document.readyState`, sends `Network.enable`, `Page.enable`, `Target.setAutoAttach`, then waits until no request has been in flight for **500 ms**, with a 5 s default ceiling; a request older than 2 s is counted as done (`C3/v3/handlers/handlerUtils/actHandlerUtils.ts:548-704`, `:611`, `:655-672`). Every `act` therefore waits at least 500 ms before its snapshot.
3. **Snapshot.** `captureHybridSnapshot` (`C3/v3/understudy/a11y/snapshot/capture.ts:59-134`):
   - once per CDP session: `DOM.enable`, `DOM.getDocument {depth: -1, pierce: true}`; on Chrome's "CBOR: stack limit exceeded" it retries at depths 256 down to 1 and fills the gaps with `DOM.describeNode` (`domTree.ts:12`, `:138-171`). One walk builds, per backend node, its absolute XPath, tag and scrollable flag (`:257-349`);
   - per frame: `Accessibility.enable`, `Runtime.enable`, `DOM.enable`, `Accessibility.getFullAXTree {frameId}` (`a11yTree.ts:23-32`), and `DOM.getFrameOwner` for each child frame (`capture.ts:714-735`, `:772-781`);
   - the outline: nodes with role `generic`, `none` or `InlineTextBox` and no name or children are dropped, single-child structural nodes collapse, `StaticText` children that repeat the parent's name are removed (`a11yTree.ts:160-229`, `:262-278`). Each line is `[frameOrdinal-backendNodeId] role: name` (`treeFormatUtils.ts:8-16`); child frames are nested under their iframe's line (`capture.ts:841-854`). A second map gives each ID its XPath.
4. **Prompt.** A system message of about 100 words and one user message: the instruction wrapped in about 350 words of fixed rules, then the whole outline (`C3/prompt.ts:182-252`; `C3/inference.ts:473-476`). No size cap is applied to the outline on this path (`rg` for a truncation in `handlers/` and `a11y/` found none).
5. **The model's answer.** A structured object: `{action: {elementId, description, method, arguments} | null, twoStep}`; `elementId` must match `^\d+-\d+$`, `method` is one of the supported actions (`C3/inference.ts:425-469`). One model call.
6. **Finding the element again.** The ID is looked up in the XPath map and the action becomes `{selector: "xpath=…", method, arguments}` (`C3/v3/handlers/actHandler.ts:445-516`). The element is **not** addressed by the backend node ID the model saw: it is resolved again from the XPath.
7. **The click** (`actHandlerUtils.ts:35-120`, `:309-328`; `C3/v3/understudy/locator.ts:385-449`, `:923-942`; `selectorResolver.ts:212-237`, `:367-383`, `:415-440`):
   - `Runtime.enable`, `Runtime.evaluate` (the frame's URL);
   - `Runtime.enable`, `DOM.enable`; `Runtime.evaluate` of the XPath resolver **in the page's main world**, returning an object ID; `DOM.requestNode`;
   - `DOM.scrollIntoViewIfNeeded`; `DOM.getBoxModel` (no box model raises "not visible");
   - `Input.dispatchMouseEvent` three times (moved, pressed, released), **sent without waiting between them** and awaited together: "a pipelined burst" (`locator.ts:407-439`);
   - `Runtime.releaseObject`.

   At least ten commands in eight sequential waits for the click itself, plus two before it. **What is checked:** that the selector resolves (first match; no uniqueness check, `locator.ts:52-53`, `:932`) and that a box model exists. **Not checked:** enabled, stable, covered by another element. **After:** nothing verifies that the click reached the target; a click that raises no CDP error is reported `success: true` with the message "performed successfully on selector" (`actHandler.ts:314-326`).
8. **Self-heal.** If step 7 throws and `selfHeal` is on (the default, `v3.ts:909`), a fresh snapshot and a second model call ask for the element by the first action's description, and the method is retried on the new selector (`actHandler.ts:334-432`). A `twoStep` answer (a custom dropdown) takes a second snapshot, sends only the lines that are new since the first, and makes a second model call (`:198-252`; `treeFormatUtils.ts:81-112`).
9. **What is cached, and where.** Only when `cacheDir` is set. Key: SHA-256 of `{instruction, URL with sorted query, variable names}`; value: the actions (selector, method, arguments with `%variable%` placeholders kept), in `<key>.json` (`C3/v3/cache/ActCache.ts:148-199`). The page's content is not part of the key.
10. **What a replay does.** It waits up to 15 s for the cached selector to be attached and **proceeds anyway if it is not** (`C3/v3/cache/utils.ts:39-65`), then runs step 7 with no model call. A failure goes to step 8 (one model call), and a healed selector is written back to the file (`ActCache.ts:201-285`). Nothing checks that the selector still names the same element.

**What v4 changes of that** [code]:

- The same pipeline, prompts and click sequence, now inside the extension (`M/extension/services/actService.ts:62-247`; `M/extension/understudy/locator.ts:393-464`). The commands travel from the service worker to the browser it lives in instead of from the user's machine.
- A `Progress` object carries one deadline and cancellation through every step (`M/extension/understudy/progress.ts:12-28`).
- **The cache moved to Browserbase.** The engine ships the raw AX trees of every frame, the URL and the parameters; "the API server owns all cache-key computation (DOM shaping/hashing, URL normalization), project gating, and the Redis read/write" (`M/extension/services/cacheService.ts:22-35`, `:370-399`). It exists only on a Browserbase session (`:57-69`): "With a local browser … the `cache` option has no effect and every call runs inference" (`M/docs/v4/best-practices/caching.mdx:17`) [docs]. A hit is served only after a project threshold of identical results (`:198`) [docs].
- **Replay is stricter.** Cached actions run with self-heal off, and any failure throws so the whole inference pipeline runs again (`actService.ts:254-284`).
- The model call goes to the Client (`llm.generate`), to Browserbase's gateway, or to an AI SDK client inside the extension (`M/extension/services/llmService.ts:13-36`).

**`observe` and `extract` (v3)** [code]:

- `observe`: the same snapshot, optionally scoped by a `selector` (a subtree only) or thinned by `ignoreSelectors`; one model call returning a list of `{elementId, description, method, arguments}`; IDs mapped to XPaths (`C3/v3/handlers/observeHandler.ts:100-227`). Its results can be passed to `act` with no model call (`v3.ts:1307-1343`).
- `extract`: the snapshot, then **two** model calls: the extraction against the caller's schema, and a "metadata" call that judges `completed` and `progress` from the extracted data (`C3/inference.ts:109-124`, `:175-190`). URL fields are rewritten to numeric IDs in the schema and filled back from the AX tree's URL map, so a URL is copied from the page, not written by the model (`C3/v3/handlers/extractHandler.ts:205-253`). No other value is checked against the page. An optional viewport screenshot is added (`:169-179`).

**The agent loop (v3 only)** [code]:

- Three modes: `dom` (tools `act`, `ariaTree`, `extract`, `fillForm`, `goto`, `keys`, `navback`, `screenshot`, `scroll`, `think`, `wait`, optional `search`), `hybrid` (adds coordinate tools `click`, `type`, `dragAndDrop`, `clickAndHold`, `fillFormVision`), and `cua` (`C3/v3/agent/tools/index.ts:77-103`, `:151-196`).
- `dom` and `hybrid` run on the Vercel AI SDK's `generateText` with tools; the loop stops when the model answers without a tool call, on a `done` call, or at `maxSteps`, **default 20** (`C3/v3/handlers/v3AgentHandler.ts:167`, `:463-488`, `:818-827`). Then **one more forced model call**, with a single `done` tool, reads the history and returns a summary, a `taskComplete` verdict and, when a schema was given, the output data (`:833-851`; `agent/utils/handleDoneToolCall.ts:120-166`): the verdict is a model's reading of the transcript, not a check of the page. Each tool has a 45 s timeout (`v3.ts:104`). The `ariaTree` tool cuts its output at about 70,000 tokens (`agent/tools/ariaTree.ts:28-34`).
- `cua` drives a provider's computer-use model through four hand-written clients (Anthropic, OpenAI, Google, Microsoft; 4,212 lines), default 10 steps (`agent/AnthropicCUAClient.ts:132`), with a safety-confirmation callback (`types/public/agent.ts:183`).
- **Agent replay.** Steps are recorded and stored under a key of instruction, start URL, options and configuration (`C3/v3/cache/AgentCache.ts:526-541`). A replay re-runs `act`, `fillForm`, `goto`, `scroll`, `wait`, `navback` and `keys` steps; `extract`, `screenshot` and `ariaTree` steps are skipped, and **the result returned is the recorded one**, marked `cacheHit` (`:604-616`, `:677-681`). A replayed action that reports failure does not stop the replay (`:719-723`).

### A4. What makes it capable or fast, and where it is weak

**Structural strengths** [code unless marked]

1. **One representation shared by all three verbs.** The hybrid outline with stable `frame-backendNode` IDs and a side map to XPaths is built once per call and serves `act`, `observe`, `extract` and the agent's `ariaTree`. Pruning is structural, not heuristic scoring.
2. **`observe` returns a selector the caller can keep.** A program can call the model once, store the action and replay it with plain code; the README builds its secret handling on it ("observe() returns real selectors, so credentials never reach the model") [docs].
3. **Input sent as a burst.** The three mouse events are pipelined, one wait instead of three (`locator.ts:407-439`).
4. **Its own CDP client.** No Playwright underneath: `ws` and `devtools-protocol` are the only browser dependencies; Playwright, Patchright and Puppeteer are optional peers used only to accept their page objects (`packages/core/package.json:69-85`; `v3.ts:1844-1876`).
5. **Deep reach into pages.** iframes are stitched into one outline with XPath prefixes; out-of-process frames get their own session; closed shadow roots are reached by patching `attachShadow` from an init script (`C3/v3/dom/piercer.runtime.ts:37-103`).
6. **Variables keep values from the model.** The prompt names `%variable%` keys only; values are substituted after the model answers, and results and cache entries keep the placeholder (`C3/prompt.ts:203-215`; `actHandler.ts:298-302`, `:518-534`).
7. **v4: the engine sits beside the page**, and `experimentalBatch()` runs a caller's callback inside the extension so a run of calls makes no SDK round trip (`M/extension/callbackBatch.ts`; `M/docs/v4/migrations/playwright.mdx:567`) [docs].
8. **v4: one typed protocol** generates the Python models and gates versions (`M/protocol/README.md`).
9. **Breadth of model providers in v3:** fifteen AI SDK providers plus native clients (`C3/v3/llm/LLMProvider.ts:41-57`).

**Weak points its own code or docs show**

1. **No actionability check and no proof of effect.** Section A3 step 7. v4's own guide says "auto-waiting, `getBy*` locators, `expect()`, and route interception don't exist" (`M/docs/v4/migrations/playwright.mdx:9`) [docs].
2. **Success means "no exception".** `act` cannot tell a click that landed on an overlay from one that worked.
3. **The element is found twice by different means:** the model sees a backend node ID, the click resolves an XPath in the main world. A page that changed between snapshot and click, or that tampers with the main world, moves the target silently.
4. **Main-world footprint.** The shadow piercer replaces `Element.prototype.attachShadow` and exposes `window.__stagehandV3__` to page scripts (`piercer.runtime.ts:46-55`); XPath resolution runs in the main world.
5. **A fixed half second per `act`** before the snapshot (step 2), and `Runtime.enable`/`DOM.enable` sent again on every resolve (`locator.ts:929-930`).
6. **Central types that grew:** `Page` 2,825 lines, `V3` 2,381, `V3Context` 1,556; `V3` is constructed with nine positional arguments per handler (`v3.ts:902-977`).
7. **No command timeout** in the CDP client (A2), and a stack trace captured on every send (`cdp.ts:147`).
8. **Replay returns stale data.** The agent cache returns the recorded result, extraction included (A3). The v3 act cache key ignores page content.
9. **Local launch disables site isolation** (`--disable-features=SitePerProcess`) and allows every origin on the debugging port (`C3/v3/launch/local.ts:10-17`).
10. **A failed action logs its resolved arguments,** substituted variable values included (`actHandlerUtils.ts:103-114`).
11. **v4 narrows what runs without Browserbase:** no cache on a local browser, no agent, Chromium only, `page.on` carries `console` only, "The SDK exposes no CDP escape hatch" (`M/docs/v4/migrations/playwright.mdx:154`, `:558`) [docs].
12. **v4's service worker must be kept alive** by a heartbeat page (`M/extension/service-worker-lifecycle/heartbeat-manager.ts`); what a suspended worker loses was not read.

### A5. Its own performance claims

| Claim | Where | How measured |
|---|---|---|
| "get 2x faster execution than Playwright cloud equivalent browsers" on Browserbase | `README.md:339` (main) | not stated [claim] |
| "cutting round-trip latency on every action" by running as an extension | `README.md:320-321` (main) | no figure [claim] |
| Server-side cache: repeated calls "return instantly without consuming LLM tokens" | `packages/core/CHANGELOG.md:286` (v3) | no figure [claim] |

Both lines hold an `evals` package (task suites scored by a rubric judge). I found no stated result figure in either repository.

### A6. Feature checklist (Stagehand)

| Feature | v3 (3.7.3) | main (4.4.0) | Source |
|---|---|---|---|
| Page API: locators, strictness, auto-waiting | **partial.** `page.locator`, `deepLocator`, `frameLocator`, CSS, XPath, `text=`; first match, no strictness; no auto-wait in actions (`waitForSelector` is separate) | **partial**, the same; adds `waitForFunction`, `pdf` | `C3/v3/understudy/locator.ts:52-53`, `:923-942`; `page.ts:1622-1717`; `M/docs/v4/migrations/playwright.mdx:9` |
| Checks before and after an action | before: resolves, has a box model. after: none | the same | `locator.ts:385-449`; `M/extension/understudy/locator.ts:393-464` |
| CDP round trips for one click | at least 10 commands, 8 sequential waits (3 inputs pipelined) | the same sequence, sent from inside the browser | A3 step 7 |
| Browsers, and through what | Chromium only; own CDP client over WebSocket | Chromium 137 or later only; CDP over WebSocket from an extension | `C3/v3/understudy/cdp.ts:127`; `M/extension/manifest.json:4`; `playwright.mdx:154` |
| AI verbs | yes: `act`, `observe`, `extract` | yes, the same three | `v3.ts:1301`, `:1460`, `:1560`; `M/protocol/schema-registry.ts:146-158` |
| Agent loop | yes: default 20 steps (CUA 10); stops on a reply without a tool call, `done`, or the cap; 11 to 16 tools by mode, the caller's and MCP tools besides | **no** | `v3AgentHandler.ts:167`, `:818-827`; `agent/tools/index.ts:151-196`; `M/docs/v4/migrations/v3.mdx:5-13` |
| Replay without a model; where the cache lives | yes: JSON files in `cacheDir`; agent steps too; a server cache on Browserbase | partial: Browserbase's servers only; none on a local browser | `ActCache.ts:148-285`; `cacheService.ts:22-69`; `caching.mdx:17` |
| Self-heal | yes: one more snapshot and model call on a thrown error; healed selector written back | yes on live calls; off during replay (failure reruns inference) | `actHandler.ts:334-432`; `actService.ts:254-284`, `:403-468` |
| Verification of success | **no** check in `act`. `extract` has a model-judged `completed` and copies URLs from the page. The agent's verdict is a model call over the transcript. A rubric judge of agent trajectories is exported for evaluation, not used in the loop | no; `extract` as v3 | `actHandler.ts:314-326`; `inference.ts:175-190`; `handleDoneToolCall.ts:120-166`; `C3/v3/verifier/rubricVerifier.ts` |
| Protection against repeating a side effect | not found | not found | — |
| Sessions, saved logins, secrets | cookies get, add, clear; `userDataDir`; Browserbase contexts by parameter; `storageState` not found. `variables` hide values from the model; values appear in the log of a failed action | cookies; `userDataDir`; "the logged action keeps the placeholder" | `context.ts:1462-1520`; `v3.ts:1035-1073`; `prompt.ts:203-215`; `actHandlerUtils.ts:103-114`; `caching.mdx:428` |
| Human in the loop | partial: Browserbase's debug URL is exposed; CUA safety callback. No pause or take-over API | no API found; a cookbook named `approve-form-submission` exists (title only, not read) | `v3.ts:185-187`; `types/public/agent.ts:183`; `M/docs/v4/cookbooks/approve-form-submission.mdx` |
| Interception, downloads, uploads, dialogs | routes: no (a domain allow or block list through `Fetch`). downloads: a behaviour set at launch, no event. uploads: `setInputFiles`, also into a remote browser up to 50 MB. dialogs: not found | routes: no (domain policy through `declarativeNetRequest`). downloads, uploads as v3. dialogs: "no handler" | `context.ts:465-615`; `v3.ts:1256`; `locator.ts:81-211`; `playwright.mdx:279-306` |
| iframes, shadow DOM, service workers | iframes yes, same- and cross-process. Shadow: open and closed (by patching `attachShadow`). Service workers: not controlled | the same; README: "closed Shadow DOMs" | `capture.ts:341-414`; `piercer.runtime.ts:37-103` |
| Stealth, proxies, cloud | no stealth code; Browserbase's `verified` setting passed through; local `--proxy-server`; Browserbase sessions | Browserbase options passed through; local `proxy` | `v3.ts:214-229`; `launch/local.ts:53`; `playwright.mdx:147` |
| Attach to a foreign browser; lend the page | attach: yes (`cdpUrl`). Accepts a Playwright, Patchright or Puppeteer page; exposes `connectURL()` | attach: yes (`localBrowser.connect`), the extension is loaded into it. Foreign page objects: not found | `v3.ts:1002-1027`, `:1621`, `:1844-1876`; `M/docs/v4/configuration/browser.mdx:568` |
| Tracing, recording | flow events to stderr or `session_events.jsonl`; `logInferenceToFile`; history and token metrics. Session video is Browserbase's | OpenTelemetry traces to an endpoint the caller sets; logs as notifications | `C3/v3/flowlogger/EventStore.ts:14-15`; `M/protocol/schemas.ts:1501-1512` |
| SDKs, CLI, MCP, where the engine runs | TypeScript in process. Eight other languages generated from the server's OpenAPI in other repositories (`stainless.yml:17-67`). No CLI for users. MCP: client only | TypeScript and Python in the repository, Go elsewhere; CLI `browse`; a stdio MCP facade; engine in the extension | `C3/v3/cli.js:6-7`; `M/AGENTS.md:9-13`, `:33` |
| Telemetry by default | none found in the code read (`rg` for telemetry, PostHog, Sentry: nothing); a `User-Agent: Stagehand/<version>` header on the CDP socket | none sent unless the caller configures OTLP | `cdp.ts:123-126`; `schemas.ts:1501-1512` |
| Cost per action it states | none stated. From code: 1 model call per `act` (2 on self-heal or two-step), 2 per `extract`, at least 500 ms settle | none stated; tokens reported per call | A3 |

### A7. Against Goodfetch, structure only

**Stagehand's built features against Collie's built engine (page layer) and Collie's promised AI features.** Goodfetch's column is reported from the review's files.

| Aspect | Stagehand | Goodfetch (reported) | Which the difference favours |
|---|---|---|---|
| Where the engine runs | v3: in the caller's Node process, or a Node server. v4: a service worker inside the browser | A Rust executable the Client starts over stdio, or a Daemon (`U` §1; `trace` step 3) | v4's placement favours speed against a remote browser; Goodfetch's separate process favours safety (the page cannot reach the engine) and one engine for every language. |
| Client protocol | v3: none locally, REST to the server. v4: JSON-RPC tunnelled through `Runtime.evaluate` and a binding | Newline-delimited JSON-RPC on a pipe or socket, a catalog of 110 operations (`surfaces` §8) | Goodfetch's transport needs no browser to carry it; Stagehand v4's needs no second connection to a cloud browser. |
| What a program can hold today | `Stagehand`, `Page`, `Locator`, `BrowserContext` in two or three languages | No `Page`, `Session` or `Locator` in any SDK; TypeScript has `Collie`, `Run`, a Key-value store; the CLI is the complete Client (`surfaces` §8.1) | Stagehand, for capability today. |
| CDP transport | WebSocket; one encode and one decode per message | Pipe; two encodes and two decodes per command through `serde_json::Value` (`trace` §7) | The pipe favours Goodfetch for a local browser's latency and for not opening a port; the single encode favours Stagehand per command. |
| Command bounds | No timeout, no bound on commands in flight | A timeout per command covering the queue wait; bounded channels; typed failures (`driver` §7) | Goodfetch, for safety under a hung renderer. |
| Event routing | A map by session and method | Every event visits every subscription of the browser; no filter by method (`driver` §5) | Stagehand, for work per event. |
| Before a click | Resolve, scroll, read the box | One call in an isolated world checks unique, shown, enabled, stable and hit-tested, and arms a listener (`trace` step 17) | Goodfetch, for safety and for fewer round trips to check. |
| After a click | Nothing | A disarm call says landed or intercepted; an intercepted gesture is replayed (`trace` step 20) | Goodfetch, for safety. |
| Input | Three mouse events pipelined | Three mouse events each awaited (`trace` step 19; ADR 0019 says "one burst") | Stagehand, by two waits per click. |
| Round trips for a click | About 8 waits, with no check | 5, with the checks (`trace` §9a) | Goodfetch. |
| Worlds | XPath and the shadow piercer in the main world | The Guard in an isolated world (`trace` step 16) | Goodfetch, for safety against page scripts and detection. |
| Locator kinds | CSS, XPath, text, iframe hops, `nth` | CSS only; a click takes no option (`trace` §2) | Stagehand, for capability today. |
| Closed shadow roots | Reached by patching `attachShadow` | Promised (ADR 0121); the Guard's script walks open roots (`trace` step 17) | Stagehand, for capability today. |
| Routes, dialogs | None; a domain list only | Five `route.*` and two `dialog.*` operations with handlers in the engine (`surfaces` §8) | Goodfetch, for capability. |
| Other browsers | Chromium only, stated as such | Chromium only in code; Firefox and WebKit promised (`trace` §9d) | Neither today. |
| AI verbs | Built: three verbs on one snapshot | **Promised**, no `ai.*` operation (`surfaces` §8; `U` §3) | Stagehand, built against promised. |
| Replay | Built: cached selectors; no check that the target is the same; v4 only on Browserbase | **Promised:** Plans replayed without a model, "a replay that verifies its target", one Repair (`U` §3) | Stagehand has it; Collie's promise is stricter than what Stagehand built. |
| Success | "No exception" | **Promised:** Success checks, Grounding, a Verdict (`U` §3) | Collie's promise has no built counterpart in Stagehand's `act`. |
| Side effects on retry | Nothing | **Promised:** the Effect journal and Reconciliation; today the catalog marks the class and nothing reads it (`trace` §6) | Neither has it built. |
| Agent | v3: built, 20 steps. v4: removed on purpose | **Promised:** one bounded call (ADR 0100) | Stagehand v3 has it; Stagehand's own direction moves away from it. |
| Model calls | In the SDK process, the extension, or the Client by reverse request | **Promised:** engine-owned, priced Usage, Model allowance (`U` §3) | Not comparable until built. |
| Secrets | Variable placeholders; a failed action logs values | Secret references and a mask on every output line (`trace` step 24; `U` §3) | Goodfetch, for safety in logs. |
| Telemetry | None by default | None (ADR 0043, `U` §3) | Equal. |

---

## B. browser-use 1.0.0

### B1. Identity

- **Repository, ref:** `browser-use/browser-use`, tag `1.0.0`, commit `070be981`, 2026-11-09.
- **Version:** 1.0.0 (`BR/pyproject.toml:5`). **Licence:** MIT. **Language:** Python 3.11 or later.
- **Size:** `browser_use/`: 13,738 lines of `.py`.
- **What it says it is:** "Browser agent on Pydantic AI: one persistent Python REPL on raw CDP, cloud or local Chrome" (`BR/pyproject.toml:3`).
- **A dependency holds the browser layer:** `browser-harness==0.1.13`, "CDP daemon, browser helpers, CLI, auth" (`BR/pyproject.toml:19`, `:30`). **It is not in this repository**, so the CDP connection itself was not read.

### B2. How it is built

- **Process model: three or four processes.** [code]
  1. The caller's Python process: `Agent`, the Pydantic AI loop, model requests, telemetry.
  2. The **REPL worker**, a child process in its own process group, which runs the model's Python. It connects back to a 127.0.0.1 port and proves itself with a random token; messages are JSON lines (`B/repl/session.py:1-13`; `B/repl/worker.py:1034-1065`). A cell that passes its deadline gets the whole tree killed and a new worker: "Files and browser state survive, Python variables do not" (`BR/AGENTS.md:26-27`).
  3. The **browser-harness daemon**, which holds the WebSocket to Chrome; the worker's helpers send it one JSON line per CDP command, at most 64 KiB (`B/repl/worker.py:76-79`, `:439-447`).
  4. Chrome, local or a Browser Use Cloud browser, which is the default (`BR/README.md:132`).
- **Main types.**
  - `Agent` (`B/agent/service.py`, **859 lines**): the 0.x public API kept as a shell. It owns argument checking (every removed 0.x option raises by name), model resolution, starting the browser, building the `Repl`, the workspace, telemetry capture and shutdown. It does not hold the loop.
  - `B/agent/loop.py` (1,320 lines): `Session` (per-run budgets and state, `:117-156`), the one `python` tool, the two delivery tools, and four "capabilities" hooked into Pydantic AI: `BrowserLoop`, `Compaction`, `StreamResponses`, `Recording`.
  - `Repl` (`B/repl/session.py`): the parent side of the worker; one lock, one cell at a time (`:341`).
  - `Browser` (`B/browser/browser.py`, 1,246 lines): four modes (cloud, a fresh local Chromium, the user's open Chrome, a `cdp_url`), the daemon's lifecycle, downloads, the domain guard.
  - `AxHelpers` (`B/ax.py`, 868 lines): the accessibility-tree helpers `bu.state`, `bu.click`, `bu.type` of "ultrafast" mode.
- **Concurrency.** asyncio in the parent; the worker is synchronous Python with a few threads (an output pump, an event watcher, a small pool to fetch frames' trees in parallel, `ax.py:463-488`). Work in flight is bounded by construction: one cell at a time per agent, each CDP call synchronous with a 20 s timeout (`worker.py:63`).
- **State.** The conversation in memory; the workspace directory on disk: each cell's output file, checkpoints, `partial.json`, downloads (`loop.py:150-156`; `worker.py:671-680`). A run that times out or loses its worker returns the last `checkpoint(..., partial=True)` (`loop.py:1280-1284`). No run can be resumed; `add_new_task` continues a conversation in the same process.
- **Extension points.** Plain functions registered with `@tools.action` become model tools (`B/tools.py:155-217`); `extend_system_message`; any Pydantic AI model string. The 0.x step callbacks, pause, resume and stop are removed (`BR/MIGRATING.md:153-154`) [docs].
- **What became of the paths the brief names** [code, docs]: `browser_use/dom/` and `controller/` do not exist. `browser/` holds no watchdog; the word survives only in the table of removed imports (`B/legacy.py:103-107`). `llm/` is one file with four classes (`ChatBrowserUse`, `ChatOpenAI`, `ChatAnthropic`, `ChatGoogle`, `B/llm/__init__.py:161-360`); every other provider is a Pydantic AI model string. `tools.py` is 230 lines and holds custom tools only: there are no built-in actions.

### B3. One agent step end to end

A step is "one model request (one Python cell, or the delivery)" (`BR/MIGRATING.md:51`) [docs]. In ultrafast mode, the default on the default model:

1. **Before the request** (`BrowserLoop.before_model_request`, `B/agent/loop.py:406-427`): images are pruned so only the last two tool results that carry a screenshot keep it (`:81`, `:1006-1022`); if the step count reached `max_steps` or 90 % of the time budget has passed, the turn becomes delivery-only and the tool choice is restricted; compaction runs if the conversation passed 75 % of its character budget or 65 % of the context window (`:782-784`), or the server compacts (OpenAI Responses, default 150k tokens, `:1078`).
2. **The model call.** System prompt (about 800 words, `B/agent/prompt.py:5-41`, plus about 220 for ultrafast, `B/ax.py:93-104`), the workspace path, secret names, then the conversation. A request has 300 s (`loop.py:105`). The model answers with a `python` tool call holding a cell, for example `goto_url(url); bu.click(1400); bu.type(812, 'Zurich')`.
3. **Hand-off to the worker** (`loop.py:159-190`; `B/repl/session.py:453-549`): the cell goes over the control socket under the Repl's lock, with a deadline of 120 s or what is left before the delivery turn.
4. **In the worker** (`B/repl/worker.py:1068-1135`): stdout and stderr, subprocesses included, are redirected through a redacting pump into the cell's file; the code runs in the persistent namespace.
5. **`bu.click(1400)`** (`B/ax.py:704-811`), each call a synchronous request to the daemon:
   - a probe of the page (`Runtime.evaluate`, `:391-399`), to compare afterwards;
   - `DOM.scrollIntoViewIfNeeded {backendNodeId}`; `DOM.resolveNode`; `Runtime.callFunctionOn` with a script that raises on detached, disabled or inert, hidden, outside the viewport, and reports whether `elementFromPoint` at the centre hits another element (`:199-218`); `Runtime.releaseObject`;
   - if covered: centre the element and check again; still covered raises "Target covered by [id] role "name"; nothing was clicked" (`:711-757`);
   - `Input.dispatchMouseEvent` pressed, then released: **no `mouseMoved`**, because a background tab "answers mouseMoved only after ~5 s" (`:759-765`);
   - **settle**: poll until the document is parsed, no request younger than 1.5 s is in flight and the DOM has been quiet for 80 ms, capped at 800 ms, or 3 s during a load (`:408-450`);
   - one printed line: "navigated to <url>", "page changed" or "no change", from a mutation counter the probe keeps in the page (`:767-803`).

   The IDs are Chrome's backend node IDs, used directly in CDP: no selector and no second resolution (`ax.py:95-96`).
6. **State capture, automatically after a cell that acted** (`worker.py:1097-1102`; `ax.py:490-667`): settle, then `Accessibility.getFullAXTree` for the main frame and each same-process child frame in parallel (`:463-488`), the visible text, URL and title. **The serialization:** one list in page order; a control is `[id] role "name" = value` with states (checked, expanded, selected, disabled, focused); headings are `## name`; text runs become plain lines, kept only if visible; ignored and non-control nodes vanish; a native select lists its options on one line; `*` marks IDs new since the last look. **Size limit:** 3,000 characters by default; over it, the first 80 % and the last 20 % are kept with a line saying how many were cut (`:490`, `:658-665`).
7. **Back in the parent:** the output, cut to 12,000 characters with the rest left in a file (`session.py:42`), up to four images of at most 2,048 px a side (`worker.py:61-62`), and the error if any, all with secret values replaced by `<secret:name>` (`session.py:485`). After each cell the domain guard resets any tab on a disallowed URL (`:475-484`).
8. **Stop rules** (`loop.py:292-399`, `:1243-1303`): the model calls `finish(result, success)` or `finish_from_repl(expression)`, which evaluates an existing REPL value against the result schema so data is delivered without being rewritten by the model. One repair turn follows a placeholder answer, an empty structured result, links to files that do not exist, or a delivery sharing its response with other calls (`:207-264`). Caps: `max_steps` **default 100** and 1,700 s (`B/agent/service.py:415`); a transient provider error is retried once per run (`loop.py:429-461`).

**In default (non-ultrafast) mode** there is no serializer: the prompt tells the model to call `Accessibility.getFullAXTree` itself, "Filter it in Python before printing", click by coordinates from `DOM.getBoxModel`, and "Verify the actual outcome after every mutation" (`B/agent/prompt.py:18-22`).

**"Watchdogs."** None as a type. Their work is spread: the cell deadline and worker restart; a dialog probe that turns a frozen page into an error naming the dialog (`worker.py:508-554`); the domain guard, a browser-level `Fetch.enable` on document requests held by its own connection (`B/domains.py:282-288`, `:356`, `:412-425`); reattaching the daemon when the browser connection drops (`session.py:459-474`); a captcha notice on cloud browsers.

**Replay (`rerun_history`).** Removed: "`result.messages` holds the transcript; run the task again" (`BR/MIGRATING.md:155`) [docs]. There is no cache and no model-free replay.

**Sensitive data** [code, docs]. The model is told names only and types a value with `type_secret(name)`; a domain-scoped secret is typed only when the focused frame's URL, as the browser reports it, matches (`B/repl/worker.py:782-826`; `BR/MIGRATING.md:331-337`). Redaction replaces the value and its JSON, HTML, base64, hex, URL-encoded, reversed and case forms in the cell output, checkpoints, tool results, the task, the result and the transcript (`:339-350`). The project states the limit itself: "Not a sandbox: model-written Python can read the value, and screenshots, `js()` reads of the field and a cloud live view can reveal it" (`BR/README.md:159`), and the worker "can read the environment of other processes your user runs", provider keys included (`BR/MIGRATING.md:365-367`).

### B4. What makes it capable or fast, and where it is weak

**Structural strengths**

1. **Code as the action space.** One model turn can chain navigation, several actions, extraction with `js()`, parsing and file writes; the prompt presses for it: "Every call is a full model turn" (`B/agent/prompt.py:35`). Loops over many items cost no further model calls.
2. **Data stays out of the model.** `finish_from_repl` delivers a REPL value through the schema; large output goes to files with a pointer (`loop.py:312-332`; `session.py:42`).
3. **Stable handles from the browser.** Backend node IDs serve as the element handle from observation to action, with an explicit expiry rule ("IDs expire after navigation").
4. **A click that says what it did.** Pre-checks with a named obstruction, and a change report after (B3 step 5).
5. **A killable worker.** A hung cell ends one process tree; partial results survive (`session.py:536-547`).
6. **Small own surface.** 13.7k lines; the loop, providers and retries are Pydantic AI's, the browser connection is browser-harness's.
7. **Budget discipline in the loop:** a delivery-only turn before the budget ends, image pruning, two compaction paths.

**Weak points its own code or docs show**

1. **No isolation between the model's code and the user's machine.** Stated by the project (B3). `Browser('chromium')` listens on an unauthenticated local debugging port (`B/browser/local.py:309`; `BR/README.md:159`).
2. **Nothing replays, nothing is deterministic.** Each run is a new sequence of model-written cells; `success` is "the agent's own claim" (`BR/MIGRATING.md:64`) [docs].
3. **"A failed call may have partially executed"** (`B/agent/prompt.py:35`): protection against repeating an effect is an instruction to the model.
4. **Three processes and a synchronous hop per CDP command** (worker to daemon to Chrome), 64 KiB per request.
5. **One attached tab per daemon;** the event buffer is shared by every client of a daemon (`B/ax.py:5-7`).
6. **Mouse movement is skipped,** so `mousemove` handlers never fire on a click (`ax.py:7-9`).
7. **What 0.x had and 1.0 removed:** pause, resume, replay, the judge, video, HAR and trace recording; a proxy for a local browser is "not yet" (`BR/MIGRATING.md:100`, `:102`, `:154-156`) [docs].
8. **Telemetry is on by default** (`B/config.py:36-37`).
9. **The default path depends on paid services:** the default model and the default browser are Browser Use's cloud (`BR/README.md:132`).

### B5. Its own performance claims

| Claim | Where | How measured |
|---|---|---|
| "Browser Use Benchmark v2", mean rubric score by model against cost per task | `BR/README.md:169-173`, an image | "a 60-task subset of BU Bench V2"; figures are in the image only, method in another repository [claim] |
| "Each model call costs ~1 s" | `B/ax.py:95`, in the prompt | not stated [claim] |
| Cloud browser "$0.02 per browser-hour" | `BR/README.md:68`, `BR/CLOUD.md` | a price, not a measurement [claim] |
| Background tabs answer `mouseMoved` "only after ~5 s (measured, headless Chrome)" | `B/ax.py:760-761` | a code comment [claim] |

### B6. Feature checklist (browser-use 1.0.0)

| Feature | Answer | Source |
|---|---|---|
| Page API: locators, strictness, auto-waiting | **no** page API for programs. For the model: helper functions (`new_tab`, `js`, `cdp`, `click_at_xy`, `wait_for_element`) and `bu.*` by backend node ID. No selector strictness; `bu` actions wait for the page to settle | `B/agent/prompt.py:9-16`; `B/ax.py:93-104` |
| Checks before and after an action | `bu.click`: before: attached, not disabled or inert, visible, in the viewport, not covered (hit test, with the obstruction named). after: settle and "navigated / page changed / no change". Not checked: that the event reached the target. Raw `click_at_xy`: none | `ax.py:199-218`, `:704-803` |
| CDP round trips for one click | `bu.click`: probe, scroll, resolve, check, release, press, release, then settle probes: 7 commands and at least one probe, each a synchronous hop through the daemon | `ax.py:675-696`, `:704-790` |
| Browsers, and through what | Chrome, Chromium, Edge over CDP through the browser-harness daemon; cloud Chromium | `B/browser/local.py:48`; `BR/README.md:149-152` |
| AI verbs | **no** `act`, `observe`, `extract`; one tool, `python` | `B/agent/loop.py:1147` |
| Agent loop | yes: default 100 steps and 1,700 s; stops on `finish`, `finish_from_repl` or a plain-text answer; tools: `python` plus the caller's | `B/agent/service.py:415`; `loop.py:292-399` |
| Replay without a model; cache | **no** (removed in 1.0) | `BR/MIGRATING.md:155` |
| Self-heal | no mechanism; a failed cell's error goes back to the model, which writes another | `loop.py:178-180` |
| Verification of success | partial: the model's own `success` verdict; guards on empty or placeholder deliveries and missing files; schema validation. The judge is removed | `loop.py:233-264`, `:365-371`; `BR/MIGRATING.md:156` |
| Protection against repeating a side effect | no; a prompt rule ("never replay uncertain actions automatically") | `B/agent/prompt.py:35` |
| Sessions, saved logins, secrets | the user's Chrome or a copy of its profile; `user_data_dir`; cloud profiles. Secrets: names to the model, `type_secret`, domain scoping, redaction in listed channels; "Not a sandbox" | `BR/README.md:149-159`; `BR/MIGRATING.md:331-367` |
| Human in the loop | partial: a cloud live view; attaching to the Chrome the person has open. Pause and resume are removed | `BR/MIGRATING.md:154`; `BR/CLOUD.md` |
| Interception, downloads, uploads, dialogs | routes: no API (the model may send raw `Fetch` commands). downloads: into the workspace, listed by `downloads()`. uploads: `upload_file`, also to cloud browsers. dialogs: accepted automatically in ultrafast, reported as errors otherwise | `B/agent/prompt.py:16`, `:28`; `B/ax.py:104`; `worker.py:508-531` |
| iframes, shadow DOM, service workers | iframes: same-process frames in the state; cross-origin by attaching to the target. Shadow DOM: not handled specially in what I read. Service workers: not found | `ax.py:463-488`; `prompt.py:26` |
| Stealth, proxies, cloud | cloud browsers "with stealth settings", residential proxy, captcha solving: hosted, not in the repository. Local proxy: "not yet" | `BR/CLOUD.md`; `BR/MIGRATING.md:100` |
| Attach to a foreign browser; lend the page | attach: yes (`Browser('chrome')`, `cdp_url`). Lending to another library: not found | `BR/README.md:149-152` |
| Tracing, recording | the transcript in `result.messages`; per-cell output files; OpenTelemetry spans through Pydantic AI when the caller turns them on. Video, HAR and trace recording removed | `BR/MIGRATING.md:102`, `:288-289` |
| SDKs, CLI, MCP, where the engine runs | Python only, in process, with a worker and a daemon. CLI `browser-use` pipes Python to browser-harness. MCP server with three tools (`browser_exec`, `browser_screenshot`, `browser_login`) | `B/cli.py:1`; `B/mcp/cli_mcp.py:274-311` |
| Telemetry by default | **yes**: PostHog, on unless `ANONYMIZED_TELEMETRY=false`; "counts and names only", no task text or page content | `B/telemetry/service.py:1-5`, `:31-32`; `B/config.py:36-37` |
| Cost per action it states | "Each model call costs ~1 s" [claim]; `result.cost_usd` computed per run from token prices or the gateway's charge | `ax.py:95`; `loop.py:1177-1216` |

### B7. Against Goodfetch, structure only

**browser-use's built features against Collie's built engine and Collie's promised AI features.**

| Aspect | browser-use 1.0.0 | Goodfetch (reported) | Which the difference favours |
|---|---|---|---|
| Unit of work | A Python cell the model wrote | A catalogued operation with typed parameters (`surfaces` §8) | browser-use for capability per model turn; Goodfetch for safety and for knowing what an action was. |
| Who may reach the browser | Any code in the worker, with raw CDP | Only the engine; a Client holds no CDP (`trace` §3) | Goodfetch, for safety. |
| Isolation of model-driven work | None; the project says so | **Promised:** a Script sandbox and engine-owned model calls (`U` §3) | Goodfetch's promise; neither has it built. |
| Element handle | Backend node ID, valid until navigation | A CSS selector resolved at each use (`trace` §2) | browser-use for speed (no second resolution); Goodfetch for surviving a re-render. |
| Before a click | Disabled, hidden, viewport, covered; four commands | Unique, shown, enabled, stable, hit-tested, in one command (`trace` step 17) | Goodfetch, by round trips and by the stability check. |
| After a click | "Page changed" from a mutation counter | Landed or intercepted, from a listener on the target (`trace` step 20) | Goodfetch says whether the target received it; browser-use says whether anything happened. The two answer different questions. |
| Processes on a command's path | Parent, worker, daemon, Chrome | Client, engine, Chrome (`trace` §4) | Goodfetch, one hop fewer. |
| Concurrency | One cell at a time per agent; one attached tab per daemon | Calls on different Pages in parallel; Gestures serial per Page (`trace` §8) | Goodfetch, for many Pages in one engine. |
| A hung action | Kill the worker's process tree, restart, variables lost | A deadline per command and per action; the call fails, the engine stays (`driver` §7) | Goodfetch for precision; browser-use's is simple and total. |
| Durable state | Workspace files, a partial result | A run file per Run with Checkpoints (`U` §1, §4); a click writes nothing but a command log (`trace` §6) | Goodfetch, for resuming; browser-use's partial result has no counterpart on a Collie action today. |
| Agent | Built: the whole product | **Promised:** one bounded call (ADR 0100) | browser-use, built against promised. |
| Replay | Removed | **Promised:** Plans | Collie's promise; browser-use chose not to have it. |
| Verification | The model's verdict and delivery guards | **Promised:** Success checks, Grounding, Verdict | Collie's promise is stronger than what browser-use built. |
| Side effects | A prompt rule | **Promised:** the Effect journal (`trace` §6) | Neither has a mechanism built. |
| Secrets | Redaction in listed channels, readable by the model's code | Secret references, masks on output lines (`trace` step 24) | Goodfetch, for safety. |
| Telemetry | On by default | None (ADR 0043) | Goodfetch, for privacy by default. |
| Model providers | Pydantic AI's, by string | **Promised:** Model providers behind one driver (`U` §4) | browser-use today. |

---

## C. What each sends to a model per step, and how it keeps that small

| | Stagehand v3 and v4 | browser-use 1.0.0 |
|---|---|---|
| Fixed text | `act`: about 100 words of system prompt and 350 of rules. Agent: its own system prompt and tool schemas | About 800 words of system prompt, 220 more in ultrafast, tool schemas |
| The page | The whole hybrid outline of every frame, one line per kept node. **No size cap** in `act`, `observe`, `extract`; the agent's `ariaTree` tool cuts at about 70,000 tokens | Ultrafast: `bu.state()` text, **3,000 characters** by default, first 80 % and last 20 %. Otherwise only what the model's own code prints, at most **12,000 characters** a cell |
| Images | Optional viewport screenshot in `extract`; screenshots in hybrid and CUA agents | At most four per cell, 2,048 px a side; only the last two results with images stay in the request |
| History | `act`, `observe`, `extract`: none, each call is stateless. Agent: the AI SDK's messages, with Anthropic prompt caching on the system prompt | The whole conversation, compacted to a summary and an archive past 75 % of the budget, or by the provider |
| How it shrinks | Structural pruning of the tree; `selector` to scope to a subtree; `ignoreSelectors`; the two-step path sends only new lines; URLs replaced by IDs in `extract` | Controls and visible text only; `*` for new IDs; large values kept in the REPL and in files; `finish_from_repl` |
| Model calls for one action | 1 (`act`), 2 on self-heal or two-step; 2 per `extract`; 0 on a replay | 1 per cell, and a cell may hold many actions |

Sources: `C3/prompt.ts:182-252`; `C3/v3/understudy/a11y/snapshot/a11yTree.ts:160-229`; `C3/v3/agent/tools/ariaTree.ts:28-34`; `C3/v3/handlers/v3AgentHandler.ts:83-99`; `B/agent/prompt.py:5-41`; `B/ax.py:490`, `:658-665`; `B/repl/session.py:42`; `B/repl/worker.py:61-62`; `B/agent/loop.py:81`, `:730-792`.

---

## Not verified

- **Nothing was run.** Command counts, the 500 ms settle and every "at least" are read from code paths, not measured. Word counts of prompts are estimates from the source text.
- **browser-harness** (the daemon, the helper functions, its CDP client, its event buffer) is a pinned dependency outside the repository: how it connects, bounds or times out commands was not read. browser-use's "CDP round trips" are counted at the worker's calls only.
- **Hosted services:** the Stagehand API as deployed, Browserbase's cache (key computation, the threshold, expiry), the Model Gateway, the hosted MCP server, Browser Use Cloud's stealth, captcha solver and gateway. Not in the repositories.
- **Stagehand v3:** `understudy/context.ts` and `page.ts` were read by outline and in the parts the trace crosses, not in full; `frameLocator.ts`, `frameRegistry.ts`, `lifecycleWatcher.ts`, `networkManager.ts`, the four CUA clients, `v3CuaAgentHandler.ts`, `FlowLogger.ts`, the verifier and `packages/evals` were not read beyond headers. Whether `deepLocator` sends a command when the XPath crosses no iframe is inferred from `resolveDeepXPathTarget`. The server's `replay` route and its other libraries were not read.
- **Stagehand v4:** `runtime.ts`, `rpcRouter.ts`, the controllers, `callbackBatch.ts` beyond its head, the service-worker heartbeat, `domainPolicyDnr.ts`, the Python SDK and the CLI's source were not read. Which `selfHeal` default the SDKs send (the service's own default is off, `actService.ts:77`) was not settled. "No path takes a Playwright page" rests on `rg` over the migration guides and the SDK, not on a full read. The Go SDK is not in the clone.
- **browser-use:** `browser/browser.py`, `browser/local.py`, `domains.py`, `llm/__init__.py`, `cli.py`, `mcp/cli_mcp.py`, `telemetry/*` beyond the service's head, `repl/captcha.py`, `repl/highlight.py` and `legacy.py` were read by outline or in part. What telemetry events contain beyond the module's statement was not read. Shadow DOM handling in `bu.state()` (Chrome's AX tree is taken as given) was not settled. `tests/` and `skills/` were not read.
- **The Goodfetch column** repeats the review's own files; I opened no Goodfetch code. The brief says Collie's catalog declares 110 operations; `surfaces` §8 reports 110 for Foxhound's composition and 89 for Collie's.
- **Dates and versions** come from the manifest file and `git log -1`; I did not compare the v3 tag's core version with a published package.
