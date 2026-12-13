# Competitors: Playwright and Puppeteer (Part 3)

Read 2026-11-10 from the two clones under `/mnt/HC_Volume_107255002/review-clones/`. Nothing was built, run or measured: every count below is read from code.

- **LSP:** `documentSymbol` on Playwright's `frames.ts` answered "No LSP server available for file type: .ts". Everything was read with Read and `rg`.
- **Marks:** **[code]** I read the code that does it; **[docs]** the project's own documentation says so; **[claim]** a figure or quality its README asserts.
- **Short paths:** `PW/` = `microsoft/playwright@v1.65.0:packages/playwright-core/src/`; `PWI/` = `…@v1.65.0:packages/injected/src/`; `PWR/` = `…@v1.65.0:` (repository root); `PP/` = `puppeteer/puppeteer@a207faf52:packages/puppeteer-core/src/`; `PPR/` = `…@a207faf52:` (root).
- **Goodfetch side:** quoted from the review's own files as "reported": `traces/collie-action.md` (trace), `code/page-driver.md` (driver), `code/page-interception.md` (interception), `code/page-sessions.md` (sessions). `code/engine-rpc.md` does not exist. No Goodfetch SDK has a `Page`, `Session` or `Locator` today (the reviewer verified it; trace §2): where a row compares Playwright's client side, the Goodfetch cell says whether it is **built** (the engine, reached by the CLI's catalog commands or raw JSON-RPC) or **promised** (an ADR).

---

# Part A. Playwright

## A1. Identity

| | |
|---|---|
| Repository, tag, commit | `microsoft/playwright`, `v1.65.0`, `a1f35e1955976e84411f9c10358228a80b763ebe`, committed 2026-11-05T17:41:52Z |
| Version in its manifest | `1.65.0` (`PWR/package.json`) |
| Licence, language | Apache-2.0; TypeScript on Node ≥ 20 |
| Size (`wc -l`) | `packages/playwright-core/src`: 77,777 lines of `.ts` without the generated `protocol.d.ts` and `channels.d.ts` files (server 48,704; client 9,695 hand-written plus a generated 5,371-line `channels.d.ts`). `packages/{injected/src, isomorphic, protocol/src, utils}`: 34,359 more, of which `validator.ts` (3,242) is generated |
| What it says it is | "a framework for web automation and testing. It drives Chromium, Firefox, and WebKit with a single API — in your tests, in your scripts, and as a tool for AI agents" (`PWR/README.md`) [docs] |

## A2. How it is built

**Process model.** Two halves that speak only through a protocol of its own [code]:

- **Client** (`PW/client/`): the public API objects (`Page`, `Frame`, `Locator`, `Route`…). A `Locator` is a client-side value holding a frame and a selector string; it sends nothing until an action (`PW/client/locator.ts:122-123`).
- **Server** (`PW/server/`): the browser logic. Each server object a client may address is wrapped by one **dispatcher** (`PW/server/dispatchers/`, 24 files, 4,325 lines).
- **In Node the two run in one process.** `createInProcessPlaywright` wires the client `Connection` to the `DispatcherConnection` by handing each message object over with `setImmediate`, with no JSON encoding (`PW/inprocess.ts:31`, `:49-50`). The package's entry exports that (`PWR/packages/playwright-core/index.js`).
- **For every other language, a driver process.** `cli.js run-driver` builds the same server over stdio (`PW/cli/driver.ts:30-58`); messages are JSON, each prefixed by a 4-byte little-endian length (`PWR/packages/utils/pipeTransport.ts:57-66`). The Node client can use it too (`PW/outofprocess.ts:42`, `:56-58`). A WebSocket server exists for remote clients (`PW/remote/`).
- **The protocol's messages:** a call is `{id, guid, method, params, metadata}` and its answer `{id, result}` or `{id, error, log}`; an event is `{guid, method, params}` (`PW/client/connection.ts:197-208`, `:240-290`; `PW/server/dispatchers/dispatcher.ts:369-399`). The `guid` names the object the call is made on.
- The browser is a third process, reached over CDP by pipe or WebSocket (`PW/server/pipeTransport.ts:55-59`, `PW/server/transport.ts:187-189`).

**Main types and what each owns** [code]:

| Type | Owns |
|---|---|
| `ChannelOwner` (`PW/client/channelOwner.ts:34-66`) | one client object: its `guid`, its children, a `Proxy` channel that validates params and sends (`:157-187`) |
| `Connection` (`PW/client/connection.ts:75-91`) | the client's objects by guid, the callbacks of calls in flight, the factories that build a client object when the server announces one (`:99-137`, `:267-287`) |
| `DispatcherConnection` (`PW/server/dispatchers/dispatcher.ts:183-190`) | dispatchers by guid and by object, a `ProgressController` per call, garbage collection of dispatchers past 10,000 per type (100,000 for handles) (`:43-48`, `:281-295`) |
| `Page` (`PW/server/page.ts`, 1,188 lines) | one page above every browser: frames, input devices, routes, locator handlers. It talks to the browser only through `PageDelegate`, about 33 methods (`:59-110`), with five adapters: `CRPage`, `FFPage`, `WKPage`, `BidiPage`, `WVPage` |
| `FrameManager`, `Frame` (`PW/server/frames.ts`, 1,936 lines) | the frame tree, navigation state (`_pendingDocument`, `_currentDocument`), the two execution contexts per frame (`main`, `utility`) as promises (`:524`, `:546-549`), every selector action with its retries |
| `FrameSelectors` (`PW/server/frameSelectors.ts`, 313) | resolving a selector across frames and calling a function on its matches in the page |
| `ElementHandle` (`PW/server/dom.ts`, 1,071) | one pointer action on one node: states, scroll, point, hit target, input (`:400-521`) |
| `InjectedScript` (`PWI/injectedScript.ts`, 1,937) | everything done inside the page: selector engines, element states, the hit-target interceptor |
| `CRConnection`, `CRSession` (`PW/server/chromium/crConnection.ts`, 256) | the CDP transport; one `CRSession` object per CDP session with its own callback map (`:113`) |
| `FrameSession` (`PW/server/chromium/crPage.ts:400-420`) | one CDP session of a page or out-of-process frame: listeners, context IDs, init scripts |

**Concurrency.** One Node event loop; no threads, no locks, no bounded queues [code].

- Each incoming message runs `DispatcherConnection.dispatch` as its own async call (`dispatcher.ts:297`); nothing orders two calls on one page. Two concurrent clicks interleave their CDP commands; the injected script keeps one interceptor slot and the second click replaces the first's listener (`PWI/injectedScript.ts:1212-1214`).
- **One deadline per API call:** a `ProgressController` holds the timeout and an abort promise; every wait on the path is `progress.race(…)` (`PW/server/progress.ts:82-162`). A CDP command has no timeout of its own: its callback stays in `CRSession._callbacks` until the browser answers or the session is disposed (`crConnection.ts:146-156`, `:205-213`).
- CDP events are routed by a `Map` from session ID to `CRSession` (`:82-84`), then emitted by method name to the listeners of that method, in a microtask (`:178-182`).

**State and crashes.** All state is in the server's memory. A server crash loses every browser, context and page; nothing is journaled. Durable output exists only when asked for: trace files, HAR, video, downloads, a `storageState` JSON (`PW/server/browserContext.ts:603`) [code].

**Extension points** [code]: custom selector engines (`PW/server/selectors.ts:58-67`), init scripts, bindings, routes, the instrumentation listeners that tracing, the debugger, the recorder and the screencast plug into (`PW/server/instrumentation.ts:136-171`), and the tools layer (MCP server, CLI, dashboard) under `PW/tools/`.

**Architecture rules** [code]:

- **Imports.** 51 `DEPS.list` files name what each folder or file may import; `utils/check_deps.js` (309 lines) parses every source file with the TypeScript compiler and fails on any other import (`PWR/utils/check_deps.js:44-52`, `:211-244`). `client/DEPS.list` allows `@isomorphic/**`, `@protocol/**` and five `@utils` files, and no server path; `server/DEPS.list` allows no client path. A `"strict"` file may import only what is listed. **Type-only imports are not checked** (`:140-144`), so the rule binds runtime imports. `AGENTS.md` states it: "Client code NEVER imports server code. Server code NEVER imports client code."
- **One dispatcher per object:** a dispatcher registers itself by its object's guid and by the object (`dispatcher.ts:62-83`, `:265-279`); creation, re-parenting and disposal cross the wire as `__create__`, `__adopt__`, `__dispose__` (`:213-225`).
- **Generated contract.** `packages/protocol/spec/*.yml` (19 files, 5,327 lines) is the source. `utils/generate_channels.js` writes the client's and the server's `channels.d.ts`, `protocol/src/validator.ts`, `structs.d.ts` and `isomorphic/protocolMetainfo.ts` (`PWR/utils/generate_channels.js:483-487`). Params are validated on the client before sending and again on the server; results on the server before sending and again on the client (`channelOwner.ts:166`; `dispatcher.ts:323-326`, `:376-377`; `connection.ts:259-260`).
- **Central files:** `frames.ts` 1,936; `injectedScript.ts` 1,937; `crPage.ts` 1,313; server `page.ts` 1,188; `dom.ts` 1,071; client `page.ts` 1,006; `crNetworkManager.ts` 957.

**One driver for every language** [code, docs]:

- The client's first call is `Root.initialize({sdkLanguage, supportsLoneSurrogates})` (`connection.ts:62-66`); the driver builds its Playwright for that language (`driver.ts:35-39`). The server renders logs and error text in the caller's language (`asLocator(sdkLanguage, selector)`, `frames.ts:1872-1874`).
- Auto-waiting, retries, actionability, selector engines, assertions (`Frame.expect`, `frames.ts:1473`) and tracing all sit in the server, so a port does not write them.
- **What a port writes by hand is the client layer:** in TypeScript, 9,695 lines (`PW/client/`): the object classes, the `Connection`, the `Waiter` for client-side event waits, the route handler loop (`client/network.ts:843-937`), the HAR router. The repository generates part of a port's work: `utils/generate_dotnet_channels.js` (261 lines) and `utils/doclint/generateDotnetApi.js`, and `docs/src/api/` is the one API description with per-language tags.
- The ports themselves (Python, Java, .NET) live in other repositories (`PWR/docs/src/languages.md`): what each holds is **not in the repository**.

## A3. One `locator.click()` end to end (Chromium, main frame, in process)

**Client**

1. `Locator.click(options)` calls `frame.click(selector, {strict: true, …options})` (`PW/client/locator.ts:122-123`), which calls `this._channel.click({selector, …}, timeout)` (`client/frame.ts:321-322`).
2. The channel proxy captures the caller's stack (`channelOwner.ts:195`), validates the params against the generated scheme (`:166`) and calls `Connection.sendMessageToServer` (`:173`), which builds `{id, guid, method: "click", params, metadata}` and stores a callback (`connection.ts:197-221`). **Hand-off:** `setImmediate` in process (`inprocess.ts:50`), or the pipe to the driver.

**Server, before the browser**

3. `DispatcherConnection.dispatch` finds the dispatcher by guid, validates params and metadata, builds the call's metadata and a `ProgressController`, and awaits `instrumentation.onBeforeCall` under a 3 s cap (`dispatcher.ts:297-367`).
4. `FrameDispatcher.click` calls `Frame.click(progress, params, params)` (`dispatchers/frameDispatcher.ts:146-148`), which runs `_retryWithProgressIfNotConnected` (`frames.ts:1254-1256`, `:1195-1245`): a loop with waits of 0, 20, 50, 100, 100, 500 ms between attempts (`:1141-1177`).
5. Each attempt first runs `page.performActionPreChecks`: wait while the main frame has a pending document, then run registered locator handlers (`page.ts:547-604`). No command is sent when neither applies.

**Server and browser: the round trips.** Every `evaluate` is one `Runtime.callFunctionOn` on the context's `UtilityScript` object, carrying the function's source text as an argument (`PW/server/javascript.ts:289-293`; `chromium/crExecutionContext.ts:59-75`).

| # | Step | CDP command | Awaited on the path | Source |
|---|---|---|---|---|
| 1 | Resolve the selector in the frame's utility world, mark the targets, enforce strictness | `Runtime.callFunctionOn` (returns a handle) | yes | `frameSelectors.ts:250-265`; `frames.ts:1207-1216` |
| 2 | Read `{log, success, box}` from that handle | `Runtime.callFunctionOn` | yes | `frames.ts:1220` |
| 3 | Take the element as a handle | `Runtime.callFunctionOn` | yes | `frames.ts:1232` |
| 3a | The new `ElementHandle` asks for its preview | `Runtime.callFunctionOn` | no | `dom.ts:143-149` |
| 3b | Release the result handle | `Runtime.releaseObject` | no | `frames.ts:1233`; `javascript.ts:215-224` |
| 4 | States: visible, enabled, stable, non-inert. In the page: two animation frames, comparing the bounding box | `Runtime.callFunctionOn` | yes | `dom.ts:432-441`; `PWI/injectedScript.ts:693-760`; `crPage.ts:335-337` |
| 5 | Scroll into view | `DOM.scrollIntoViewIfNeeded` | yes | `dom.ts:447`; `crPage.ts:1197-1208` |
| 6 | Click point: content quads, and the viewport size from the main frame's utility world | `DOM.getContentQuads` and `Runtime.callFunctionOn`, sent together | one wait | `dom.ts:276-279` |
| 7 | Hit-target check at the point, then install the interceptor | `Runtime.callFunctionOn` (returns a handle) | yes | `dom.ts:465-480`; `PWI/injectedScript.ts:1148-1216` |
| 8 | Input: `mouseMoved`, `mousePressed`, `mouseReleased` | 3 × `Input.dispatchMouseEvent`, sent back to back, awaited together | one wait | `PW/server/input.ts:275-287`; `chromium/crInput.ts:105-155` |
| 9 | Stop the interceptor and read whether the first event hit the target | `Runtime.callFunctionOn` | yes | `dom.ts:492-505` |
| 9a | Release the interceptor handle | `Runtime.releaseObject` | no | `dom.ts:495-497` |
| 10 | Epilogue: a no-op command, so navigation events already queued by the browser arrive before the wait is judged | `Page.enable` | yes | `frames.ts:199`; `crPage.ts:358-360` |
| 10a | Release the element handle | `Runtime.releaseObject` | no | `frames.ts:1242` |

**Count: 17 CDP commands, 13 of them on the awaited path, in 10 sequential waits** [code, not run].

- **Skipped when the element is ready at once:** none of the 17. Readiness removes only the retries and their waits (`dom.ts:331`, `frames.ts:1142`).
- **Added on the first use of a context:** two `Runtime.evaluate`, one carrying the `UtilityScript` source and one the whole `InjectedScript` bundle (`javascript.ts:105-122`; `dom.ts:95-129`).
- **Added in a child frame:** a best-effort scroll first (`dom.ts:422-427`), and per ancestor frame the frame element, its box, its style and one hit-target check in the parent (`dom.ts:949-990`).
- **Removed by options:** `force` skips rows 4, 7 and 9 (`dom.ts:432`, `:459-461`); `noWaitAfter` skips row 10 and does not await row 9 (`frames.ts:193-194`; `dom.ts:498`).

**What the checks are** [code]:

- **Attached and unique:** the in-page query throws a strict-mode violation on more than one match (`frameSelectors.ts:259-260`); a detached node answers `error:notconnected` and the outer loop resolves the selector again (`frames.ts:1236-1239`).
- **Stable:** the same bounding box on two consecutive animation frames; one frame pair on Chromium (`PWI/injectedScript.ts:712-760`).
- **Receives events, twice.** Before the input, `expectHitTarget` walks `elementsFromPoint` through each shadow root to the target, closed roots included (`:1032-1116`). During the input, a capturing listener on `window` re-checks the hit target at the first trusted event and, on a miss, calls `preventDefault`, `stopPropagation` and `stopImmediatePropagation` on every event of the gesture (`:1175-1199`). A blocked click is retried with the next scroll alignment (`dom.ts:383-398`).
- **Navigations the click starts:** a `SignalBarrier` registered before the input counts each main-frame navigation requested while the action ran and waits for its commit or abort (`frames.ts:192-207`, `:1877-1922`).

**Back.** The dispatcher validates the result, awaits `onAfterCall`, and sends `{id, result}` (`dispatcher.ts:374-399`); the client validates and resolves the callback (`connection.ts:244-260`). **Durable writes on the path: none** unless tracing is on (A4).

**The utility world and the injected script per frame** [code]:

- **The world is made by the browser, not per action.** At page set-up the server sends `Runtime.enable` and `Page.addScriptToEvaluateOnNewDocument {source: "", worldName}` once per CDP session, plus `Page.createIsolatedWorld` once for each frame that already exists (`crPage.ts:513-517`, `:536-540`). Every later document's world arrives as a `Runtime.executionContextCreated` event and is stored as the frame's `utility` context (`:732-746`; `frames.ts:1794-1804`). (That the browser creates the world for each new document is CDP's behaviour, not read here.)
- **Staleness is an event:** `executionContextDestroyed` or `executionContextsCleared` resets the frame's context promise (`crPage.ts:748-759`; `frames.ts:1806-1816`), so a call made during a navigation waits for the next context instead of failing a round trip (`frames.ts:788-796`).
- **The injected script is created once per execution context, lazily,** and kept as a remote object handle (`dom.ts:95-129`); a new document means a new context object and one new injection at first use.

## A4. What makes it capable or fast, and its weak points

**Structural choices** [code]:

1. **Waiting logic lives in one place for every language and every browser.** The retry loops, the states and the hit-target interceptor are server and injected code above `PageDelegate`; a browser adapter supplies primitives such as `getContentQuads` and `scrollRectIntoViewIfNeeded` (`page.ts:59-110`).
2. **The world and the injected script are standing state.** No action creates a world; a call ships only its own small function text.
3. **Input is pipelined.** The three mouse events are written before any answer is read (`input.ts:275-287`; `crInput.ts:117-121` says click "relies on move-down-up protocol commands being sent synchronously").
4. **A page's set-up commands are sent together:** a dozen or more under one `Promise.all` (`crPage.ts:498-587`).
5. **Events are filtered at the connection:** by session, then by method name (`crConnection.ts:82-84`, `:178-182`). One `JSON.stringify` per command and one `JSON.parse` per message; nothing is decoded into types at run time.
6. **Interception is off until asked for.** `Fetch.enable` is sent only while a route, HTTP credentials or proxy credentials exist (`crNetworkManager.ts:159-180`).
7. **The contract is generated and checked on both sides,** and import rules are enforced by a script (A2).

**Weak points its own code shows** [code]:

- **A ready click is 17 commands in 10 waits.** One selector is resolved in three calls (rows 1 to 3), and three more commands only release handles.
- **`Runtime.enable` is always on** for every page session (`crPage.ts:536`); the design depends on its events.
- **No ordering of actions on a page** and one interceptor slot per injected script (A2, Concurrency).
- **Nothing is bounded:** no per-command timeout, no cap on callbacks in flight or on events waiting in the loop; dispatchers are capped only by count-based disposal (`dispatcher.ts:281-295`).
- **Enabling one route disables the HTTP cache** for the session (`Network.setCacheDisabled {cacheDisabled: true}`, `crNetworkManager.ts:171`) and pauses every request with pattern `*` (`:175`).
- **Closed shadow roots are not supported by locators** (`PWR/docs/src/locators.md:704`) [docs].
- **Large central files:** `frames.ts` holds the frame tree, navigation, network-idle, every selector action and `expect` in 1,936 lines.

**Tracing and what it costs** [code]. Tracing is an instrumentation listener (`PW/server/trace/recorder/tracing.ts:230`). `Frame.click` is flagged `snapshot`, `input`, `isAutoWaiting` (`PWR/packages/isomorphic/protocolMetainfo.ts:136`), so with snapshots on a click takes **three DOM snapshots** (before, at the input, after: `tracing.ts:544-556`, `:577-625`). Each snapshot is one `Runtime.evaluate` per frame of the page, in the main world, answered by an injected streamer that keeps a `MutationObserver` and returns the HTML with references to earlier snapshots (`trace/recorder/snapshotter.ts:106-123`; `snapshotterInjected.ts:88-129`, `:367`). Options add a PNG screenshot and an ARIA snapshot per phase (`tracing.ts:526-529`). Trace events, network entries and screencast frames are appended to files through a serialized file queue (`:89`, `:794-797`). With tracing off, the dispatcher still awaits the instrumentation hooks, which return at once (`dispatcher.ts:367`, `:391`).

**Routes and what one intercepted request costs** [code]:

- The client sends its routes' URL patterns to the server (`client/network.ts:865-879`); the page dispatcher matches each paused request against them first (`dispatchers/pageDispatcher.ts:102-109`, `:209-221`).
- **No pattern matches:** `Fetch.requestPaused` (event), then `Fetch.continueRequest`: one browser round trip, no client hop (`crNetworkManager.ts:249-293`, `:366`; `PW/server/network.ts:490-515`).
- **A pattern matches:** the server creates `Request` and `Route` dispatchers and sends a `route` event; the client runs its handlers in registration order, latest first (`client/page.ts:212-235`); `route.continue()`, `fulfill()` or `abort()` is one client-to-server call, then one `Fetch.continueRequest`, `Fetch.fulfillRequest` or `Fetch.failRequest` (`crNetworkManager.ts:702-735`). One browser pause plus one client round trip.

## A5. Its own performance claims

- "Each test gets a fresh browser context — full isolation with near-zero overhead" (`PWR/README.md`) [claim]: no measurement given.
- The Playwright CLI is "more token-efficient than MCP" (`PWR/README.md`) [claim]: no figure given.
- No benchmark folder exists in the repository (`find -iname '*bench*'` returns nothing); `tests/stress/` holds two spec files.

## A6. Feature checklist

| Feature | Answer | Source |
|---|---|---|
| Page API: locators, strictness, auto-waiting | **yes** | `client/locator.ts:122-123` (strict by default); `frames.ts:1195-1245`; `PWR/docs/src/actionability.md:8-17` |
| What an action checks before and after | before: unique, visible, enabled, stable, non-inert, hit target; during: hit target at the first trusted event, events blocked on a miss; after: navigations it started | A3; `actionability.md:21-42` |
| CDP commands for one click | **17 commands, 10 sequential waits**, ready target, main frame; +2 on a context's first use | A3 |
| Browsers, and through what | Chromium over CDP; Firefox and WebKit as patched builds with their own protocols; WebDriver BiDi; Android; Electron | `PW/server/{chromium,firefox,webkit,bidi,android,electron}/`; `PWR/browser_patches/`; `packages/playwright-core/browsers.json` |
| AI verbs (act, observe, extract) | **no** in the library; the MCP and CLI tools give a model snapshot, click-by-ref and verify tools (83 `browser_*` tools) | `PW/tools/backend/*.ts`; `aria-ref` engine `PW/server/selectors.ts:48` |
| Agent loop: step cap, stop rules, tools | **no** loop of its own; "Test Agents" are definitions for the user's AI tool; no model call in core | `PWR/docs/src/test-agents-js.md`; `PWR/packages/playwright/src/agents/` |
| Replay of a recorded action without a model | **partial:** tool responses carry generated Playwright code; codegen records actions as code; no plan cache | `PW/tools/backend/response.ts:284`; `PW/server/recorder.ts` |
| Self-heal when a target moved | **partial:** a "healer" agent definition; nothing in the library | `test-agents-js.md` |
| Verification of success | **yes** for assertions (`expect`, retried in the server); **no** grounding of extracted values | `frames.ts:1473`; `actionability.md:50-78` |
| Protection against repeating a side effect | **partial:** an action is retried only when it did not land (events blocked, node detached before input); no journal | `dom.ts:368-370`, `:1194-1198` of `PWI/injectedScript.ts` |
| Sessions, saved logins, secrets | storage state (cookies, localStorage; IndexedDB, OPFS and credentials on request), persistent contexts; MCP `--secrets` file, values replaced in output by `<secret>name</secret>` | `PW/server/browserContext.ts:603`; `PW/tools/backend/context.ts:514-533`; `PW/tools/mcp/program.ts:79` |
| Human in the loop | `page.pause()` with the inspector; CLI dashboard with live screencast and "remote control" | `PW/client/page.ts:906`; `PW/server/debugger.ts`; `PWR/README.md` [docs] |
| Interception, downloads, uploads, dialogs | **yes** | `crNetworkManager.ts`; `PW/server/{download,fileChooser,dialog}.ts` |
| iframes, shadow DOM, service workers | iframes **yes** (`frameSelectors.ts:123-155`); open shadow roots pierced, closed **not supported** for locators (`locators.md:704`); service workers **yes** on Chromium (`chromium/crServiceWorker.ts`) | as cited |
| Stealth, proxies, remote browsers | stealth **not found**; proxies **yes** (`browserContext.ts:465-478`); remote: its own server (`PW/remote/`), `connectOverCDP`, Selenium Grid (`docs/src/selenium-grid.md`) | as cited |
| Attaching to a browser it did not launch; lending its page | attach **yes** (`client/browserType.ts:135-160`; MCP extension relay `PW/tools/mcp/cdpRelay.ts`); lending **partial:** a raw `CDPSession` per page | `crConnection.ts:216-256` |
| Tracing, recording, replay for debugging | **yes:** trace with DOM snapshots, screencast, HAR, video; trace viewer | A4; `PWR/packages/trace-viewer/` |
| SDK languages; CLI; MCP; where the engine runs | TypeScript in process; Python, Java, .NET through the driver process; CLI; MCP server; a WebSocket server | A2; `languages.md` |
| Telemetry sent by default | **not found** in its own code (`rg -i telemetry` matches only Firefox preferences and the CDP typings) | — |
| Cost per action its code or docs state | **none stated**; the count in A3 is this review's reading | — |

## A7. Against Goodfetch, structure only

| Aspect | Playwright | Goodfetch (reported) | The difference favours |
|---|---|---|---|
| Client and engine | an object protocol: guid-addressed dispatchers, generated validators on both sides, in process for Node, a driver process elsewhere (A2) | **built:** a flat catalog call, `locator.click {page_id, selector}`, over newline JSON-RPC to a Rust engine process; **no `Page` or `Locator` in any SDK**; **promised:** Playwright's names in each SDK (ADR 0085) (trace §2) | capability today: Playwright; a contract with no object lifecycle on the wire is the smaller one |
| Commands per ready click | 17, in 10 waits (A3) | **built:** 5: one check-and-arm, three inputs, one disarm (trace §9a) | speed: Goodfetch |
| The three mouse events | written back to back, awaited together (`input.ts:275-287`) | **built:** each awaited before the next; ADR 0019 says "one burst" (trace step 19) | speed: Playwright on this step |
| World per document | made by the browser from one standing registration; needs `Runtime.enable` (`crPage.ts:536-540`) | **built:** `Runtime` not enabled by the driver; the world is made by command, its ID kept inside the Gesture turn; every read makes a world again (driver §7 W4, Q4) | fewer commands per read: Playwright; fewer events and no `Runtime` domain on the page: Goodfetch |
| Finding a stale world | an event resets the context; callers wait (`frames.ts:1806-1816`) | **built:** a refused round trip, then a new world (7 commands after a navigation; trace §9a) | speed after navigations: Playwright |
| In-page script | one bundle injected once per context, kept as a handle; each call sends a short function | **built:** `check.js` (9,631 bytes) sent whole on every check and copied three times (trace §7) | bytes and compiles per action: Playwright; no standing object in the page: Goodfetch |
| Checks before input | 8 commands in 7 waits (rows 1 to 7) | **built:** one round trip checks and arms (driver §7 S6) | speed: Goodfetch |
| Stability test | two animation frames always (`injectedScript.ts:712-760`) | **built:** compared only while an animation runs (trace step 17) | speed on a still page: Goodfetch; uniformity: Playwright |
| Did it land | listener blocks a missed gesture, read by one call (row 9) | **built:** the same idea, armed in the check's call (`check.js`, `disarm.js`; trace steps 17, 20) | equal in safety; Goodfetch in commands |
| Order of actions on a page | none; concurrent actions interleave (A2) | **built:** one Gesture at a time by the page's `turn`, and the page's transition table (sessions Q7) | safety: Goodfetch |
| Locator language | engines for CSS, XPath, text, role, test ID, `has`, `nth`, frames, ARIA refs (`selectors.ts:32-48`) | **built:** a CSS selector only; a click takes no option (trace §2) | capability: Playwright |
| Click options | position, button, count, modifiers, delay, `force`, `trial`, `noWaitAfter` (`PWR/packages/protocol/spec/frame.yml:158-188`) | **built:** none | capability: Playwright |
| Frames | selector chains across frames; hit target checked in each ancestor (`dom.ts:949-990`) | not reported for the Guard | capability: Playwright, on what is reported |
| Deadlines and bounds | one deadline per API call; no per-command timeout; no bounded queue | **built:** a timeout per command, every channel bounded, a slow subscriber ended with a reason (driver §7 S1) | safety under a hung renderer or a flood of events: Goodfetch |
| CDP encode and decode | one `JSON.stringify`, one `JSON.parse`, untyped | **built:** two encodes and two decodes per command through `serde_json::Value` (trace §9b) | work per command: Playwright; typed failures: Goodfetch |
| Event routing | session map, then listeners by method | **built:** every event visits every subscription of the browser; delivery by session only, each reader decodes again (driver §5) | speed at many pages: Playwright |
| Page set-up | a dozen or more commands sent together (`crPage.ts:498-587`) | **built:** 10 to 13 round trips, each awaited before the next (sessions §5) | speed: Playwright |
| Interception | enabled only while a route or credentials exist; a route disables the cache | **built:** `Fetch.enable` pattern `*` on every page, a task per paused request, Filter lists and egress policy on that path (interception Q2) | speed with no rule: Playwright; safety and Clean-up by default: Goodfetch |
| A seam above the browser protocol | `PageDelegate`, five adapters (`page.ts:59-110`) | **built:** none above CDP; `PageDriver` hands CDP out at about 46 call sites; **promised:** Firefox and WebKit through Playwright's driver (ADR 0019) (driver §7 W1, Q7) | capability across browsers: Playwright |
| Import rules | `DEPS.list` + a checking script, runtime imports only | **built:** `modules.toml` per crate + an `xtask` check (understanding §4) | neither: the same kind of rule |
| Largest files on the path | `frames.ts` 1,936; `injectedScript.ts` 1,937; `crPage.ts` 1,313 | `driver.rs` 2,113; `pipeline.rs` 1,846; `sessions.rs` 1,830; `page_events.rs` 1,693 (driver §2; interception §2; sessions §2) | neither |
| Record of what was done | off by default; rich when on (snapshots, HAR, screencast) | **built:** a CDP command log line per command, always, through an awaited send to an actor; no DOM snapshot (trace §6) | debugging depth: Playwright; an always-on record: Goodfetch |
| Parallelism | one event loop for every page of the server | **built:** one task per call on a multi-thread runtime; six engine-wide locks touched per call (trace §8) | cores used: Goodfetch |

---

# Part B. Puppeteer

## B1. Identity

| | |
|---|---|
| Repository, ref, commit | `puppeteer/puppeteer`, tag `browsers-v3.2.6`, `a207faf527ce4305b33a6c0f9706b090c21c115e`, committed 2026-10-22T11:49:08Z |
| Version in its manifest | `puppeteer` and `puppeteer-core` 25.16.0 |
| Licence, language | Apache-2.0; TypeScript on Node ≥ 22.12 |
| Size (`wc -l`) | `packages/puppeteer-core/src`: 47,827 lines of non-test `.ts` (7,056 more of tests), of which `api/` 12,320, `cdp/` 13,728, `bidi/` 9,385 |
| What it says it is | "a JavaScript library which provides a high-level API to control Chrome or Firefox over the DevTools Protocol or WebDriver BiDi" (`PPR/README.md`) [docs] |

## B2. How it is built

**Process model.** A library inside the user's Node process, or inside a browser page or extension (`PP/cdp/ExtensionTransport.ts:35`; `PPR/docs/guides/running-puppeteer-in-the-browser.md`). **No server half and no protocol of its own:** the API objects send CDP or BiDi directly [code].

**Main types** [code]:

- **`api/`:** abstract classes that both protocols implement: `Page` (3,609 lines), `ElementHandle` (1,722), `Frame` (1,239), `Realm`, `HTTPRequest`. Shared behaviour is written here once against abstract methods; locators live here in one file (`PP/api/locators/locators.ts`, 1,267 lines).
- **`cdp/`:** `Connection` owns the transport, a `CallbackRegistry` and a map of sessions (`PP/cdp/Connection.ts:41`, `:119-121`); `CdpPage` (1,478), `FrameManager` (679), `NetworkManager` (973); `IsolatedWorld` (308) is one realm of a frame and holds its current `ExecutionContext` (567).
- **`bidi/`:** the same API over WebDriver BiDi, with a `core/` layer modelling BiDi's own objects.
- **`injected/`:** `PuppeteerUtil`, the in-page helpers (pollers, query selectors), evaluated once per execution context on first use; with it two `Runtime.addBinding` commands for ARIA queries (`PP/cdp/ExecutionContext.ts:130-150`, `:225-250`).

**Concurrency** [code]. One event loop. Locators are RxJS pipelines (`locators.ts:399-429`). Each CDP command has a timeout, `protocolTimeout`, 180 s by default, after which its callback is removed (`Connection.ts:69`, `:179-188`; `PP/common/CallbackRegistry.ts`). Nothing orders two actions on a page.

**State.** In memory only; a crash of the user's process loses it. The browser's profile folder persists when the user names a `userDataDir` (`PP/node/LaunchOptions.ts:148`).

**Extension** [code]: custom query handlers (`PP/common/CustomQueryHandler.ts`), the `::-p-` selector syntax, exposed functions, a pluggable `ConnectionTransport`.

**Isolated world handling** [code]:

- The same standing registration as Playwright: after `Runtime.enable`, `Page.addScriptToEvaluateOnNewDocument {worldName}` once per session and `Page.createIsolatedWorld` for each existing frame (`PP/cdp/FrameManager.ts:245-246`, `:521-553`).
- Each frame has a main realm and a Puppeteer realm (`PP/cdp/Frame.ts:286-292`). A new context is set on its `IsolatedWorld`, which **reruns every wait task of that realm** (`PP/cdp/IsolatedWorld.ts:102-110`); a call made with no context waits for the next one (`:149-165`, `:181-185`).
- **Handles cross worlds by two commands:** `DOM.describeNode`, then `DOM.resolveNode` in the other context (`:226-256`). `@bindIsolatedHandle` moves an element method into the Puppeteer realm and caches the adopted handle (`PP/api/ElementHandle.ts:132-150`).

## B3. One `page.locator('button').click()` end to end (CDP, main frame)

1. `Frame.locator` builds a `NodeLocator` with the page's default timeout (`PP/api/Frame.ts:549-557`; `locators.ts:1111-1120`). `click()` subscribes to the `#click` pipeline (`:399-429`).
2. **Find the element:** `waitForSelector(selector, {visible: false})` (`:1180-1190`) runs a `WaitTask` in the Puppeteer realm (`PP/common/QueryHandler.ts:171-196`): create a poller in the page, start it, await its result, stop it, release it (`PP/common/WaitTask.ts:101-165`, `:184-208`): 4 `Runtime.callFunctionOn` and 1 `Runtime.releaseObject`. The handle is then moved to the main realm: `DOM.describeNode`, `DOM.resolveNode`, `Runtime.releaseObject` (`QueryHandler.ts:205`).
3. **Three conditions, run together** (`locators.ts:406-413`):
   - in the viewport: connected, SVG test, an `IntersectionObserver` read: 3 `Runtime.callFunctionOn` (`ElementHandle.ts:1529-1552`), after adopting the handle into the Puppeteer realm once (2 commands);
   - stable: one call that reads the bounding box on two consecutive animation frames (`locators.ts:327-373`);
   - enabled: a second `WaitTask`, in the main realm (`:291-321`; `Frame.ts:805-818`): 4 calls and a release.
4. **Click** (`ElementHandle.ts:769-777`): the viewport test again with threshold 1 (3 calls; `DOM.scrollIntoViewIfNeeded` if not fully visible, `PP/cdp/ElementHandle.ts:89-103`); the click point from `getClientRects` and the document size (2 calls, `:1177-1251`); then `mouseMoved`, `mousePressed`, `mouseReleased` as three `Input.dispatchMouseEvent` sent together (`PP/cdp/Input.ts:435-463`).
5. The promise resolves. **Nothing is checked after the input.**

**Count: about 27 CDP commands** for a target that is ready and fully in view, once both realms hold `PuppeteerUtil` [code, not run]. No durable write. On any error the whole pipeline starts again after 100 ms until the timeout (`locators.ts:179-192`, `:1267`).

**What it does not check** [code]:

- **Hit target:** `elementFromPoint` appears nowhere in `puppeteer-core/src`; a click on a covered element goes to whatever is on top.
- **Uniqueness:** the first match is taken.
- **Visibility by default:** a locator's `visibility` is `null` unless `setVisibility` is called (`locators.ts:154`, `:1153-1156`); its guide lists visibility among the automatic checks (`PPR/docs/guides/page-interactions.md:41-48`) [docs].
- **Navigations the click starts:** not awaited.
- **A second click on retry:** an error thrown by `handle.click` after the press was sent reruns the pipeline, click included (read from the structure of `:417-427`).

## B4. What makes it capable or fast, and its weak points

**Choices** [code]:

1. **No hop between the API and the browser:** the user's code and the CDP connection share a process, so a route handler or an evaluate costs no client round trip.
2. **One API over two protocols:** `api/` holds shared logic; Chrome defaults to CDP, Firefox runs only over BiDi (`PP/node/BrowserLauncher.ts:166-168`). Over BiDi a click's three inputs are **one command**, `input.performActions` (`PP/bidi/Input.ts:531-570`).
3. **Wait tasks are in-page pollers** (animation frame, mutation or interval): a wait costs a fixed number of commands however long it lasts, and survives a navigation by rerunning.
4. **A timeout on every protocol command.**
5. **It runs in a browser page or an extension,** through a transport of its own.

**Weak points** [code, docs]:

- **A click is about 27 commands** and repeats work: the viewport test runs twice, each wait task is four calls, a handle crosses worlds by two commands and back.
- **No hit-target check, no strictness, no post-check** (B3).
- **`api/Page.ts` is 3,609 lines.**
- **Features missing over BiDi,** by its own list: tracing, coverage, accessibility, CDP sessions, several emulations, response bodies, drag and drop (`PPR/docs/webdriver-bidi.md`) [docs].
- **Interception is all or nothing:** `Fetch.enable` with pattern `*` (`PP/cdp/NetworkManager.ts:366-381`).

**Tracing** [code]: `page.tracing` starts and ends Chrome's own performance trace (`Tracing.start`, `Tracing.end`, read back by `IO.read`: `PP/cdp/Tracing.ts:135`, `:172`; `PP/common/util.ts:244`): a browser trace, not a record of actions. `page.screencast` records video through ffmpeg (`PP/node/ScreenRecorder.ts:84`). An action log, DOM snapshots or a trace viewer: **not found**. It adds no command per action.

**One intercepted request** [code]: `Fetch.requestPaused` (event), the page's `request` listeners run in process, then one `Fetch.continueRequest`, `Fetch.fulfillRequest` or `Fetch.failRequest` (`PP/cdp/HTTPRequest.ts:277`, `:331`, `:355`): one browser round trip. Handlers may enqueue actions with priorities that are resolved once (`PP/api/HTTPRequest.ts:306-352`). The cache follows the user's own setting (`NetworkManager.ts:396-403`).

## B5. Its own performance claims

- WebDriver BiDi "enables bi-directional communication, making it fast by default" (`PPR/docs/webdriver-bidi.md`) [claim]: no measurement.
- No benchmark folder in the repository.

## B6. Feature checklist

| Feature | Answer | Source |
|---|---|---|
| Page API: locators, strictness, auto-waiting | locators and auto-waiting **yes**; strictness **no** | `locators.ts:399-429`, `:1180-1201` |
| What an action checks | before: present, in viewport, stable over two frames, enabled; visible only if set; **no** hit-target check; after: nothing | B3 |
| CDP commands for one click | **about 27** (ready, in view, helpers injected) | B3 |
| Browsers, and through what | Chrome over CDP (default) or BiDi; Firefox over BiDi only | `BrowserLauncher.ts:166-168`; `webdriver-bidi.md` |
| AI verbs | **no**; the README points to `chrome-devtools-mcp`, another repository | `PPR/README.md` [docs] |
| Agent loop | **no** | not found |
| Replay without a model | **not found** | — |
| Self-heal | **partial:** `Locator.race` takes the first of several locators to resolve | `locators.ts:1221-1256` |
| Verification of success | **no** assertion library | not found |
| Protection against repeating a side effect | **no** (B3) | `locators.ts:179-192` |
| Sessions, saved logins, secrets | cookies read and set per browser or context; `userDataDir`; a storage-state file **not found**; secret handling **not found** | `PP/api/Browser.ts:733-745`; `LaunchOptions.ts:148` |
| Human in the loop | **not found** beyond a headful browser | — |
| Interception, downloads, uploads, dialogs | **yes** | `NetworkManager.ts`; `PP/cdp/BrowserContext.ts:181`; `PP/cdp/ElementHandle.ts:158`; `PP/cdp/Dialog.ts:34` |
| iframes, shadow DOM, service workers | iframes **yes**, out-of-process frames included; open shadow roots through `>>>` and `>>>>` (`page-interactions.md:359-377`); closed roots **not found**; service worker targets **yes** (`PP/api/Target.ts:21`) | as cited |
| Stealth, proxies, remote browsers | stealth **not found**; proxy per context (`Browser.ts:47`) and `page.authenticate` (`Page.ts:1788`); remote by `connect` | `PP/common/Puppeteer.ts:123` |
| Attaching to a browser it did not launch; lending | attach **yes** (`browserWSEndpoint`, `browserURL`, a transport: `PP/common/ConnectOptions.ts:198-199`); lending **partial:** `page.createCDPSession` | as cited |
| Tracing, recording, replay | Chrome performance trace; screencast video; no action replay | B4 |
| SDK languages; CLI; MCP; where it runs | TypeScript and JavaScript only; in the user's process; a CLI for browser downloads (`PPR/packages/browsers`); MCP in another repository | `README.md` |
| Telemetry sent by default | **not found** (`rg -i 'telemetry\|analytics'` over the README, `docs/` and `src` matches nothing) | — |
| Cost per action stated | **none stated** | — |

## B7. Against Goodfetch, structure only

| Aspect | Puppeteer | Goodfetch (reported) | The difference favours |
|---|---|---|---|
| Where the engine runs | inside the user's process; no protocol of its own | **built:** a separate Rust engine process behind JSON-RPC (trace §3) | no hop per call: Puppeteer; one engine for every language, CLI and MCP surface: Goodfetch |
| Commands per ready click | about 27 | **built:** 5 (trace §9a) | speed: Goodfetch |
| Did the click land | not checked | **built:** hit test, armed listener, disarm, replay of a gesture that landed elsewhere (driver Q3) | safety: Goodfetch |
| Uniqueness | first match | **built:** the check requires a unique target (trace step 17) | safety: Goodfetch |
| Retry after an error | the whole pipeline, click included | **built:** the Guard replays only a gesture reported as intercepted (trace step 20) | safety: Goodfetch |
| Waits in the page | a poller object per wait, rerun on a new context | **built:** the check loops in the page for a slice of at most 1 s per call; a locator wait rechecks every 20 ms and makes a world each time (driver §4, §5) | commands per long wait: Puppeteer; no standing object in the page: Goodfetch |
| Isolated world | standing registration, context by event, `Runtime.enable` | **built:** made by command, kept only inside a Gesture turn (driver §7 W4) | commands per read: Puppeteer; no `Runtime` domain: Goodfetch |
| Protocols | CDP and BiDi behind one abstract API (`api/`) | **built:** CDP only, no seam above it (driver Q7) | capability across browsers: Puppeteer |
| Input | three events pipelined over CDP; one command over BiDi | **built:** three awaited round trips (trace step 19) | speed on this step: Puppeteer |
| Per-command timeout | yes, 180 s default | **built:** yes, counted from the call and covering the queue wait (driver Q8) | equal in kind; Goodfetch's is tied to the action's deadline |
| Interception | all requests or none; handlers in process | **built:** every request paused always; route handlers answer over the protocol (interception Q2) | speed with no rule: Puppeteer; policy on every request: Goodfetch |
| Record of actions | none | **built:** the CDP command log per Run (trace §6) | Goodfetch |

---

# The brief's five questions, where answered

1. **Playwright's click, round trips, world and script per frame:** A3.
2. **Playwright's architecture rules and central file sizes:** A2.
3. **One driver for every language:** A2 (last list). The ports' own code is not in the repository.
4. **Puppeteer's click, isolated world, CDP against BiDi:** B2, B3, B4.
5. **Tracing and routes in both:** A4 and B4.

# Not verified

- **Nothing was run.** The command counts (17 and about 27) are read from code paths. Puppeteer's is the less certain: I counted each decorated call by reading, and did not trace whether a second adoption or an extra release happens in the merged conditions.
- **That Chromium creates the named world for each new document** from `Page.addScriptToEvaluateOnNewDocument {worldName}` is CDP behaviour, not in either repository.
- **The size of Playwright's injected bundle** as sent: it is generated at build time (`PW/generated/`, absent from the clone); only its sources were counted.
- **The language ports** (Python, Java, .NET): other repositories. What each writes by hand is inferred from the TypeScript client's size.
- **Firefox and WebKit click paths** in Playwright: I read the `PageDelegate` seam and the adapters' names, not their bodies.
- **Playwright's MCP server, CLI daemon and dashboard:** read at the level of file lists, the tool names and the secrets functions; "remote control" in the dashboard is the README's sentence.
- **Playwright Test** (the runner) and the trace viewer: not read.
- **Puppeteer over BiDi:** only the click's input command and the documentation's unsupported list were read; `bidi/core/` was not.
- **Puppeteer's import rules:** `eslint.config.mjs` holds `no-restricted-imports` blocks (lines 337 and 369); I did not read what they forbid.
- **Whether either project's hosted or commercial offerings** add stealth, AI verbs or telemetry: not in the repositories.
- **The Goodfetch cells** are the review's own reports, not re-read here, except `guard/check.js:185-214` and `disarm.js`, which I opened to confirm that the armed listener cancels a missed gesture as Playwright's does.
