[← Wiki Index](README.md) | [← Domain 03](03-browser-fingerprinting-consistency.md) | [Domain 05 →](05-behavioral-biometrics-deception.md)

# Domain 04: Automation Protocols, Driver Surfaces & Browser Isolation

**Verification Date Anchor:** 2026-12-08  
**Browser Baselines (Live-Verified 2026-12-08):**
- **Google Chrome (Desktop):** Regular Desktop Stable **`158.0.8127.107/.108/.109`** (Windows/macOS/Linux; V8 `87d7094b57`), Early Stable **`159.0.8154.58/.59`** (Windows/macOS cohort released 2026-12-02; V8 `f2f87d7723`; wider Milestone 159 scheduled 2026-12-08), and **Chrome for Testing Stable `158.0.8127.107`** (Beta `160.0.8195.7`, Dev `161.0.8198.0`, Canary `161.0.8208.0` as of 2026-12-08 12:18 UTC) per [Chromium Dash (2026-12-08)](https://chromiumdash.appspot.com/fetch_releases?channel=Stable&platform=Windows&num=3), [Chrome Releases (2026-12-01 / 12-02)](https://chromereleases.googleblog.com/2026/12/early-stable-update-for-desktop.html), and [Chrome for Testing LKGV (2026-12-08)](https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json).
- **Mozilla Firefox:** Stable **`162.0`** (released 2026-12-08; ESR `153.9.0esr`, DevEdition `163.0b1`, Nightly `164.0a1`) per [Mozilla Product Details (2026-12-08)](https://product-details.mozilla.org/1.0/firefox_versions.json).

---

## Executive Summary & Core Mental Model

Every browser automation framework crosses an architectural fault line: to inspect DOM state, evaluate scripts, intercept network requests, and synthesize user interaction, an external controller must cross into the browser's browser-process and renderer-process internals. Each crossing exposes distinct, independently observable surfaces across four boundaries:

1. **Process, Binary & Launch Boundary:** Which executable is launched (`chrome` unified headless vs. standalone `chrome-headless-shell` vs. Chrome for Testing vs. branded Chrome), command-line switches (`--enable-automation`, `--headless`, `--remote-debugging-pipe`, `--disable-field-trial-config`, `--disable-popup-blocking`, `--disable-ipc-flooding-protection`), background service suppression (`X-Client-Data`, Gaia `/ListAccounts`, component updates), and OS profile/keychain isolation.
2. **Debugging Protocol Boundary (CDP / WebDriver BiDi / Juggler / WebKit Inspector):** Subscribing to engine instrumentation domains—specifically Chromium's `Runtime.enable`—activates V8's internal object serialization and preview pipelines (`ValueMirror`, `DebugPropertyIterator`), creating synchronous side effects inside the VM that untrusted page JavaScript can observe regardless of whether transport runs over a WebSocket or an anonymous pipe.
3. **Execution-World & DOM Boundary:** Preload scripts, utility worlds (`__playwright_utility_world_<guid>`), `sourceURL` diagnostic labels (`pptr:`), `Runtime.addBinding` globals, ChromeDriver `window.cdc_*` / Selenium `$wdc_` intrinsics, and monkey-patched `attachShadow` or `navigator.serviceWorker.register` methods perturb the page's JavaScript heap, prototype invariants, stack traces, and WebIDL property ordering.
4. **Input, Compositor & Isolation Boundary:** Protocol-synthesized pointer, touch, wheel, and keyboard actions (`Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`, `Input.insertText`) set `Event.isTrusted === true` while still exposing coordinate-space, activation, hover-chain, IME lifecycle, and keyboard-layout discrepancies—and cross-target isolation (OOPIFs, closed author shadow roots, Service Workers, multi-client CDP) separates what a controller observes from what actually reaches the network or page.

**Epistemological Core Mental Model:** A browser exposes multiple distinct technical facts that are routinely conflated. `navigator.webdriver` reports a W3C-defined automation state; a V8 inspector side effect proves only that an inspection path executed (including interactive DevTools); a driver-created global identifies code in one realm; `Event.isTrusted` describes DOM dispatch provenance; a TLS extension reflects a build's handshake configuration. Each signal has a separate observer, scope, and lifetime—and none by itself establishes operator intent or authorization. Modern anti-bot systems correlate **cross-layer consistency** across all four boundaries, driving automation engineering away from brittle main-world JavaScript shims toward **Runtime-free direct protocol drivers**, **isolated-world and protocol-native DOM access**, **minimal consumer-aligned launch hygiene**, and **same-revision C++ engine controls**.

---

## Key Paradigm Shifts & Late-2025 to December 2026 Headlines

- **Nine V8 Inspector Side-Effect Patches in 2026 — Including the July 10 Patch to Sveba's March Proxy-Prototype Path, While One November Fix Still Misses Chrome 159:** Direct verification against V8's repository and Chromium's `DEPS` manifests resolves the central 2026 CDP question: **V8 commit `ede68f0c6b` (2026-07-10, Chromium bug `532914769`) patched `DebugPropertyIterator::AdvanceToPrototype()` to skip prototype-chain `JSProxy` objects**, closing the shared iterator path behind Sveba's March 29, 2026 console-preview disclosure across Chrome 156, 158, 159, and 160 Beta. Between March and November 2026, V8 landed **eight additional** inspector hardening commits covering JS reentry (`34b199cc32`), bound-function getters (`395be5c2f1`), custom previews when `generatePreview: false` (`7bfc169774`), callable Proxy getters (`fd75eb5d67`), exception side-effect scopes (`3526c24f38` / `6102200aa7`), a positive builtin/API getter allowlist blocking ShadowRealm and WebAssembly getters (`e270fd52ba`, Chrome 159+), and `arguments` accessor `length` descriptor prototype walks (`0e847ab374`, 2026-11-16 — **still absent in Chrome 156, 158, and 159**, landing only in Chrome 160 Beta / V8 `main`). Crucially, `getErrorProperty()` in Chrome 159 and V8 `main` still falls through directly to `object->Get()` for inherited (non-own) properties, proving that **avoiding `Runtime.enable` altogether remains the only durable architectural boundary**.
- **The Frequently Repeated "`screenX === clientX` in CDP" Claim Is Stale for Standard Mouse and Touch Dispatch:** Contrary to outdated articles—and despite placeholder initializer lines still visible in `CreateWebMouseEvent` and `CreateWebTouchEvents`—Chromium landed **`4a0b96d3` on 2025-09-15** (`Bug: 40280325`, explicitly titled *"Fix screen coordinates to avoid automation detection"*). In Chrome 156, 158, 159, and `main`, `OnWidgetForDispatchMouseEvent`, `OnWidgetForDispatchWebTouchEvent`, and `EmulateTouchFromMouseEvent` overwrite `PositionInScreen` via `ConvertWidgetPointToScreenPoint()` using `RenderWidgetHostViewBase::GetViewBounds()`. Residual fidelity gaps now center on drag dispatch, fractional zoom / multi-display / OOPIF transforms, zero-origin headless windows, hover kinematics, and `Input.insertText` / keyboard-layout consistency rather than the old unconditional `screenX === clientX` bug.
- **WebDriver BiDi Reaches 96.7% on Chromium and 87.8% on Firefox, While Safari Records 0.0% on `wpt.fyi` Despite Active Preview Work:** Firefox deleted CDP completely in **Firefox 141** and runs native WebDriver BiDi (passing **5,834 / 6,643 — 87.8%** on `wpt.fyi` on 2026-12-08, with Firefox 161–162 landing BiDi request-body `Content-Length`, `userActivation`, and `session.new` fixes). Chrome and Edge pass **96.7%** (`6,445 / 6,667` and `6,450 / 6,667`), but Chromium's `chromium-bidi` mapper **still unconditionally issues `Runtime.enable` on every target** (`CdpTarget.ts:316`), so switching Chromium to BiDi does not eliminate V8 inspector leaks. Apple's Safari Technology Preview 254–257 added early BiDi command fixes and open WebKit PRs `#83638`/`#83639` (2026-12-07) propose BiDi network events, yet **Safari 257 Preview still scores `0 / 4,486` (0.0%)** on `wpt.fyi` (417 harness-OK files with zero subtest passes and 26 timeouts).
- **Launch-Switch Hygiene Shifted to Page-Observable APIs and TLS Extension `0x12e0`:** Playwright dropped `--enable-automation` in v1.64 and added `--enable-features=SkipListAccountsWithoutGaiaCookies` in v1.65.2 to silence startup Google calls. Meanwhile, `rebrowser-patches` revived in October–November 2026 (`v1.1.0`–`v1.1.3`), switching default main-world lookup to zero-mutation `DOM.resolveNode` and dropping `--disable-popup-blocking`, `--disable-ipc-flooding-protection`, and `ThirdPartyStoragePartitioning` because page scripts can detect them directly. At the transport layer, `--disable-field-trial-config` strips BoringSSL's experimental TLS extension **`0x12e0` (`TLSEXT_TYPE_server_padding = 4832`)**, shifting Chrome for Testing 156's non-resumed JA4 from 18 to 17 extensions.
- **Chrome's Bi-Weekly Cadence Widens the Stealth-Build Lag While Profile Portability Breaks:** Open-source Chromium stealth builds trail Chrome 158/159 by 7–9 majors (`fingerprint-chromium` 150, `Clearcote` open build `v0.1.0-pre.26` at Chromium 151), while closed binaries track closer (`BotBrowser` 159, `CloakBrowser` Pro 158) and `Camoufox` (`v159.0-beta.44`) sits 3 majors behind Firefox 162.0. Simultaneously, Chrome 136's default-profile remote-debugging ban, Windows App-Bound Encryption, and **Device Bound Session Credentials (DBSC)** (GA on Chrome for Windows since 2026-05-28) broke external cookie portability, pushing live-session automation toward **Chrome 144's consented remote debugging** (`chrome://inspect/#remote-debugging` + `DevToolsActivePort`).

---

## 1. Taxonomy, Architecture & Standards

### 1.1 Entities, Lifetimes & Protocol Trust Boundaries

Precise engineering requires separating six browser concepts that have independent lifetimes: a **driver** (the program accepting automation commands), a **protocol** (wire framing and semantics), a **browser context** (partitioned storage/profile scope), a **browsing context** (a tab or frame document container), a **realm / execution context** (a JavaScript global environment within a document or worker), and a **target** (a debuggable process/entity addressed by CDP). One tab frequently spans multiple targets, documents, and realms across a single navigation or cross-origin iframe load.

```mermaid
flowchart TB
    subgraph Client["Automation Controller (SDK / Engine / Agent)"]
        A1["Direct CDP Driver (Collie, Patchright, Rebrowser, Zendriver, Pydoll)"]
        A2["W3C WebDriver BiDi Client (Puppeteer FF, Selenium 4, WebdriverIO)"]
        A3["Playwright Driver (Node IPC Server)"]
        A4["WebDriver Classic (Selenium / ChromeDriver / GeckoDriver / safaridriver)"]
    end

    subgraph Transport["Wire Transport & Authority"]
        T1["--remote-debugging-pipe (Inherited FDs 3/4, Zero TCP)"]
        T2["Loopback / TLS WebSocket (ws://127.0.0.1:port/devtools/browser/...)"]
        T3["Chrome 144 Consented WS (DevToolsActivePort + User Prompt)"]
        T4["HTTP/1.1 REST JSON (WebDriver Classic)"]
    end

    subgraph Browser["Browser Engine Internals"]
        subgraph Chromium["Chromium (Blink + V8)"]
            C1["DevToolsAgentHost (IsTrusted=true for Pipe and WS)"]
            C2["chromium-bidi Mapper (BiDi to CDP + Runtime.enable)"]
            C3["V8 Inspector (value-mirror.cc / debug-property-iterator.cc)"]
            C4["Blink InputHandler (input_handler.cc + GetViewBounds)"]
            C5["Browser / Target / Fetch / DOM (OOPIFs, SWs, Isolated Worlds)"]
        end
        subgraph Firefox["Firefox (Gecko + SpiderMonkey)"]
            F1["RemoteAgent (Native WebDriver BiDi, 1 Active Session Limit)"]
            F2["Marionette (Classic WebDriver)"]
            F3["Juggler XPCOM (Playwright / Camoufox Patch Set)"]
        end
        subgraph WebKit["WebKit (WebCore + JSC)"]
            W1["WebKit Inspector Protocol (Playwright Custom Build)"]
            W2["WebAutomationSession (safaridriver Classic + Experimental STP BiDi)"]
        end
    end

    A1 --> T1
    A1 --> T2
    A1 --> T3
    A2 --> T2
    A3 --> T1
    A4 --> T4
    T1 --> C1
    T2 --> C1
    T3 --> C1
    C1 --> C2
    C2 --> C3
    C1 --> C3
    C1 --> C4
    C1 --> C5
    T2 --> F1
    T4 --> F2
    T4 --> W2
    A3 --> F3
    A3 --> W1
```

### 1.2 Automation Protocol Taxonomy

| Protocol Family | Standardization & Wire Model | Primary Browser Engines | Session & Isolation Model | Default Stealth Posture |
| :--- | :--- | :--- | :--- | :--- |
| **W3C WebDriver Classic** | W3C Recommendation ([2018-06-05](https://www.w3.org/TR/2018/REC-webdriver1-20180605/)) & Working Draft ([2026-11-26](https://www.w3.org/TR/2026/WD-webdriver2-20261126/)); synchronous HTTP/1.1 REST + JSON | Chrome (ChromeDriver), Firefox (GeckoDriver/Marionette), Safari (`safaridriver`), Edge | Single session per driver; synchronous request/response; element refs stale on navigation | **Low** — sets `navigator.webdriver = true`; ChromeDriver injects 8 `window.cdc_*` globals and enables `Runtime` internally |
| **Chrome DevTools Protocol (CDP)** | Proprietary Chromium schema ([`devtools-protocol`](https://github.com/ChromeDevTools/devtools-protocol)); async JSON-RPC over WebSocket or `--remote-debugging-pipe` | Chromium, Chrome, Edge, Brave, Lightpanda, Obscura (Firefox removed in v141) | Multi-client since Chrome 63; flattened target sessions (`sessionId`); **all pipe/WS clients run `IsTrusted = true`** | **Variable (High when disciplined)** — stealth depends on avoiding `Runtime.enable`, using isolated worlds, and launch-switch hygiene |
| **W3C WebDriver BiDi** | W3C Working Draft ([2026-11-26](https://www.w3.org/TR/2026/WD-webdriver-bidi-20261126/)); bidirectional JSON over WebSocket (`webSocketUrl: true` or BiDi-only) | Firefox (native `RemoteAgent`), Chrome/Edge (via `chromium-bidi` mapper), Ladybird; Safari 0% WPT | Spec allows multiple WS clients per session; Firefox enforces **1 active session** (`Bug 1720707`); explicit `sandbox` realms | **Split** — Firefox native BiDi avoids CDP leaks and offers `sandbox` realms (still sets `navigator.webdriver = true`); Chrome BiDi calls `Runtime.enable` via `chromium-bidi` |
| **Firefox Juggler** | Proprietary Playwright XPCOM protocol ([`Protocol.js` v1.65.2](https://github.com/microsoft/playwright/blob/v1.65.2/browser_patches/firefox/juggler/protocol/Protocol.js)); JSON-RPC over pipe/WS | Playwright-patched Firefox & **Camoufox** fork | Single driver pipe; Camoufox adds isolated-world page agent and SpiderMonkey `Debugger` frame hiding | **High (Camoufox) / Medium (stock PW)** — strong JS isolation in Camoufox, but lacks Service Worker network interception in Playwright's driver |
| **WebKit Inspector Protocol (WIP)** | Internal WebKit/JSC debugging protocol extended by Playwright; JSON-RPC over pipe/socket | Playwright custom Linux/macOS/Windows WebKit builds (Linux uses MiniBrowser) | Single driver pipe; lacks browser-level SW toggle and isolated-world async eval for external clients | **Low** — Linux WebKit diverges fundamentally from Apple Safari across networking, graphics, fonts, codecs, and SW stubbing |

### 1.3 Six Orthogonal Detection Surface Classes

1. **Declarative Automation State (`navigator.webdriver`, `AutomationControlled`):** Standards-mandated or switch-triggered indicators exposed on `window.navigator`.
2. **Driver Artifacts & Heap Pollution (`cdc_*`, `$wdc_`, bindings, `sourceURL`, utility worlds):** Globals, diagnostic script URLs, or stack frames injected into or leaked into page JavaScript.
3. **Engine Inspector Side Effects (`Runtime.enable`, `Debugger`, console buffering):** Behavioral changes inside V8/SpiderMonkey during object mirroring, preview serialization, or debugging pauses.
4. **Launch-Switch Behavioral & Network Divergences:** Deviations from retail browser behavior detectable via JS APIs (popup blocking, IPC history throttling, third-party storage partitioning, `color-gamut`), TLS ClientHello extensions (`0x12e0`), or missing background headers (`X-Client-Data`).
5. **Input, Coordinate & Event-Kinematics Anomalies:** Synthetic pointer, touch, wheel, and keyboard sequences diverging in coordinate spaces, hover chains, activation tracking, `movementX/Y`, `Input.insertText` vs. keystrokes, or physical-to-logical keyboard layout consistency.
6. **Multi-Target & Persistence Asymmetries:** Unintercepted or stubbed Service Workers, monkey-patched `attachShadow`, OOPIF target/coordinate drift, OS cookie encryption mismatches, and multi-client CDP interference.

---

## 2. Deep Technical Mechanics

### 2.1 WebDriver State & Legacy Driver Artifacts

#### `navigator.webdriver` Engine Triggers (Verified in Upstream Source, Dec 2026)

The [W3C WebDriver specification](https://www.w3.org/TR/2018/REC-webdriver1-20180605/#interface) defines a `webdriver-active` flag exposed on `window.navigator` (not on worker `WorkerNavigator`). Its computation differs across all three major engines:

- **Chromium ([`content/child/runtime_features.cc:338-392`](https://raw.githubusercontent.com/chromium/chromium/main/content/child/runtime_features.cc)):** Blink exposes `navigator.webdriver` via `WebRuntimeFeatures::EnableAutomationControlled(true)`, triggered by **four distinct command-line conditions**:
  1. `--enable-automation` (`switches::kEnableAutomation`, line 338),
  2. `--headless` (`switches::kHeadless`, line 339),
  3. `--remote-debugging-pipe` (`switches::kRemoteDebuggingPipe`, line 340), and
  4. `--remote-debugging-port=0` specifically (ephemeral port assignment, ChromeDriver's default; lines 377–392 explicitly leave `AutomationControlled` unset for any *non-zero* port number, assuming interactive developer debugging).
  
  Passing `--disable-blink-features=AutomationControlled` overrides all four triggers natively at the Blink feature layer so `navigator.webdriver` evaluates to `false` on `Navigator.prototype` without any JavaScript property patch. Crucially, while **Playwright v1.64+ stopped passing `--enable-automation`** (confirmed in [`playwright/v1.65.2/chromiumSwitches.ts`](https://github.com/microsoft/playwright/blob/v1.65.2/packages/playwright-core/src/server/chromium/chromiumSwitches.ts)), stock Playwright still triggers `navigator.webdriver === true` because it launches with `--remote-debugging-pipe` (and `--headless` in headless mode).
- **Firefox ([`dom/base/Navigator.cpp:2361-2382`](https://raw.githubusercontent.com/mozilla-firefox/firefox/main/dom/base/Navigator.cpp)):** `Navigator::Webdriver()` returns `true` whenever **either** `nsIMarionette::GetIsBrowserAutomationRunning()` (GeckoDriver / Classic) **or** `nsIRemoteAgent::GetIsBrowserAutomationRunning()` (WebDriver BiDi) reports an active automation session. Stock Firefox driven over WebDriver BiDi therefore always reports `navigator.webdriver === true` unless patched in C++ (as Camoufox does).
- **WebKit ([`Source/WebCore/Modules/webdriver/NavigatorWebDriver.cpp`](https://raw.githubusercontent.com/WebKit/WebKit/main/Source/WebCore/Modules/webdriver/NavigatorWebDriver.cpp)):** Applies WebCore's navigator WebDriver active policy and delegates to `frame->page()->isControlledByAutomation()`, controlled by `WebAutomationSession` (`safaridriver` / Playwright WebKit automation).

#### Distinct Driver Globals: `window.cdc_*`, Historical `$cdc_*`, and Selenium `$wdc_`

Conflating all driver variables into a single "Selenium `document.$cdc_` marker" misidentifies current drivers across three distinct code paths:

1. **ChromeDriver 158+ `window.cdc_*` Intrinsic Snapshots:** [`chrome/test/chromedriver/chrome/devtools_client_impl.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/chrome/test/chromedriver/chrome/devtools_client_impl.cc#L535) still issues `Page.addScriptToEvaluateOnNewDocument` on every non-service-worker target to cache eight built-in constructors directly on **`window`** (`cdc_adoQpoasnfa76pfcZLmcfl_Array`, `_Object`, `_Promise`, `_Proxy`, `_ShadowRoot`, `_Symbol`, `_JSON`, `_Window`), consumed by [`call_function.js`](https://raw.githubusercontent.com/chromium/chromium/main/chrome/test/chromedriver/js/call_function.js) so ChromeDriver survives pages that overwrite globals.
2. **Historical Document Cache (`$cdc_*`):** Earlier ChromeDriver releases stored element-reference caches on `document.$cdc_asdjflasutopfhvcZLmcfl_` ([historical Chromium commit `a555a91bd5`](https://chromium.googlesource.com/chromium/src/+/a555a91bd54306a6de7affb2a61fc5a5e1796de3%5E!/)). Legacy binary patchers (`undetected-chromedriver`, unmaintained since February 2024) overwrote literal `cdc_` strings inside the executable; modern direct-CDP drivers avoid ChromeDriver entirely.
3. **Selenium Script Atoms (`$wdc_` / `:wdc:`):** Selenium's own injectable atoms (ported from Closure to TypeScript in [`SeleniumHQ/selenium@5a09db185ec6`, 2026-10-21](https://github.com/SeleniumHQ/selenium/commit/5a09db185ec6e1ae5e9cf56b12b3c0aa6471cf8a)) separately maintain a `$wdc_` cache key and `:wdc:` reference prefix across WebDriver bindings.

#### `window.chrome` vs. `chrome.runtime` in Unified Headless vs. Headless Shell

Detectors and legacy stealth plugins frequently conflate two unrelated Chromium surfaces:

- **`window.chrome` (`csi`, `loadTimes`, `app`):** Populated by [`chrome/renderer/loadtimes_bindings.cc`](https://raw.githubusercontent.com/chromium/chromium/main/chrome/renderer/loadtimes_bindings.cc) inside the full Chrome browser renderer. The standalone **`chrome-headless-shell`** binary (the old headless engine removed from the main `chrome` binary in Chrome 132 per [Chrome for Developers (2024-10-23)](https://developer.chrome.com/blog/removing-headless-old-from-chrome), yet still Playwright 1.65.2's default headless Chromium binary when no `channel` is set) builds on `headless/lib/renderer/headless_content_renderer_client.cc`, omitting `chrome/renderer/` bindings and leaving `window.chrome` absent. By contrast, unified **New Headless** (`chrome --headless`) shares the full browser renderer and exposes `window.chrome` natively.
- **`chrome.runtime`:** Per [`extensions/common/api/_api_features.json`](https://raw.githubusercontent.com/chromium/chromium/main/extensions/common/api/_api_features.json) and [Chrome's `externally_connectable` contract](https://developer.chrome.com/docs/extensions/reference/manifest/externally-connectable), full `chrome.runtime` APIs are restricted to privileged extension contexts. On an ordinary `https://` page, a limited messaging stub (`connect`/`sendMessage`) appears **only** when an installed extension matches the page's origin in `externally_connectable` (such as Chrome's component Cast extension on eligible media origins). On an arbitrary HTTPS origin in a clean desktop Chrome profile with no matching extensions, `window.chrome` exists while `window.chrome.runtime` is `undefined`. Unconditionally fabricating `window.chrome.runtime` in JS shims therefore introduces an artificial anomaly rather than fixing one.

---

### 2.2 Chrome DevTools Protocol (CDP) & V8 Inspector Side Effects (Through Dec 2026)

#### How `Runtime.enable` Differs From `Console.enable` Inside V8

When untrusted page JavaScript executes `console.*(arg)`, V8's `V8ConsoleMessage::createForConsoleAPI()` (`v8/src/inspector/v8-console-message.cc:470-505`) buffers up to 1,000 messages in `V8ConsoleMessageStorage` and builds a plain text summary (`V8ValueStringBuilder::toString`). Crucially, **the side-effect-heavy object-preview pipeline runs inside the V8 C++ inspector during serialization — completely independent of whether CDP runs over a pipe or a WebSocket — and behaves differently across `Runtime.enable` vs. `Console.enable`:**

- **`Runtime.enable` ([`v8-console-message.cc:332+`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/v8-console-message.cc)):** Invokes `V8ConsoleMessage::reportToFrontend(protocol::Runtime::Frontend*, session, generatePreview)`, which calls `wrapArguments()` / `wrapException()` with `generatePreview = true`, driving `ValueMirror::buildObjectPreview()` and `descriptionForError()` over live JS objects (both on live console calls **and** synchronously on buffered messages replayed when `Runtime.enable` is called late).
- **`Console.enable` (deprecated, [`v8-console-message.cc:239-264`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/v8-console-message.cc)):** Uses the separate `reportToFrontend(protocol::Console::Frontend*)` overload, which emits only `m_message`, `m_lineNumber`, `m_columnNumber`, and `m_url` via `Console.messageAdded` without calling `wrapArguments()` or generating `ValueMirror` previews. Both domains replay buffered history upon late enable, so stealth drivers should enable neither, but the preview-getter and prototype-iterator leaks specifically belong to the **`Runtime`** agent path.

```mermaid
sequenceDiagram
    participant Page as Untrusted Page JS
    participant Console as V8ConsoleMessage
    participant Mirror as ValueMirror (value-mirror.cc)
    participant Iter as DebugPropertyIterator
    participant JS as Page Getter or Proxy Trap

    Note over Page,JS: Path 1 — Runtime.enable NOT called (Stock Chrome / Runtime-free Driver)
    Page->>Console: console.debug(probe) / console.groupEnd(obj)
    Console-->>Page: Buffered in storage (no ValueMirror preview built)

    Note over Page,JS: Path 2 — Runtime.enable ACTIVE (Playwright / Puppeteer / chromium-bidi / DevTools)
    Page->>Console: console.*(craftedObject)
    Console->>Mirror: wrapArguments() -> wrapObject(generatePreview=true)
    alt Pre-May 2025: Own Error.stack getter
        Mirror->>JS: descriptionForError() -> object->Get("stack") [Patched May 2025]
    else Mar-Jul 2026: Sveba Proxy-prototype (Object.create(proxy))
        Mirror->>Iter: DebugPropertyIterator::Create(obj) -> AdvanceToPrototype()
        Iter->>JS: KeyAccumulator::GetKeys(proxy) -> ownKeys trap [Patched Jul 10, 2026: ede68f0c6b]
    else Jun-Nov 2026: Bound, Proxy, ShadowRealm, Wasm getters and arguments.length
        Mirror->>JS: isBuiltinGetter() or isArrayLike() descriptor walk [Patched Jun-Nov 2026]
    else Residual Dec 2026 (Chrome 159 and V8 main)
        Mirror->>Mirror: getErrorProperty() L343: !descriptor->IsObject() -> object->Get()
        Note right of Mirror: Inherited (non-own) Error property still calls Get() without SideEffectCheckScope on console previews
    end
```

#### Authoritative Chronology & Per-Milestone Inclusion Matrix (2024 – December 2026)

Every V8 patch below was verified directly against upstream commits and checked for exact presence in the V8 revisions pinned by **Chrome 156** (`b976f35da8`, Goodfetch's pin), **Chrome 158** (`87d7094b57`, Regular Stable / CfT), **Chrome 159** (`f2f87d7723`, Early Stable), **Chrome 160 Beta** (`fcc085b0cc`), and **V8 `main`** on 2026-12-08:

| Date | Event / V8 Commit | Chromium Bug | Technical Mechanism | C156 | C158 | C159 | C160+ | Primary Source |
| :--- | :--- | :--- | :--- | :---: | :---: | :---: | :---: | :--- |
| **2024-06-13** | Vastel / DataDome disclosure | — | Logging an `Error` with an own `stack` getter triggered `descriptionForError()` → `object->Get()` under `Runtime.enable`; author explicitly noted interactive DevTools as a false-positive source. | — | — | — | — | [DataDome (2024-06-13)](https://datadome.co/threat-research/how-new-headless-chrome-the-cdp-signal-are-impacting-bot-detection/) |
| **2025-05-07 / 05-09** | V8 `61a907540d` & `e08e973474` | `415094795` | Introduced `getErrorProperty()` checking `ScriptId() != kNoScriptId` on own `Error` getters (`name`/`stack`/`message`) and hardened object previews; broke classic `Error.stack` probes in Chrome 138+ ([Castle retrospective, 2025-08-28](https://blog.castle.io/why-a-classic-cdp-bot-detection-signal-suddenly-stopped-working-and-nobody-noticed)). | Yes | Yes | Yes | Yes | [`61a907540d`](https://chromium.googlesource.com/v8/v8/+/61a907540d4c1dda4733476e54c977910f31041d) · [`e08e973474`](https://chromium.googlesource.com/v8/v8/+/e08e97347454255a337dcea361808fb25ca09077) |
| **2026-03-02** | V8 `34b199cc32` | `48890217` | Replaced `v8::Object` bag with `v8::Array` and guarded native getter/setter callback reads in `value-mirror.cc` with `DisallowJavascriptExecutionScope`. | Yes | Yes | Yes | Yes | [V8 `34b199cc32`](https://github.com/v8/v8/commit/34b199cc32) |
| **2026-03-29** | **Sveba Disclosure** | — | Documented in local `content_shell` that an ordinary object with a `Proxy` prototype (`Object.create(proxy)`) bypassed surface `IsProxy()` checks in `buildObjectPreviewInternal` / `DebugPropertyIterator::Create`, triggering `ownKeys` via `AdvanceToPrototype()`; also documented `getErrorProperty()` Path B fallthrough. | — | — | — | — | [Sveba (2026-03-29)](https://svebaa.github.io/personal/blog/cdp-fingerprinting/) |
| **2026-06-22** | V8 `395be5c2f1` | `513567806` | `Function.prototype.call.bind(fn)` unwrapped to native `kNoScriptId` under `deepBoundFunction()`; replaced with `isBuiltinGetter()` rejecting `JSBoundFunction`. | Yes | Yes | Yes | Yes | [V8 `395be5c2f1`](https://github.com/v8/v8/commit/395be5c2f1) |
| **2026-07-10** | **V8 `ede68f0c6b`** | **`532914769`** | **Patches Sveba's March prototype-iterator path at source level:** updated `DebugPropertyIterator::AdvanceToPrototype()` to skip all prototype-chain `JSProxy` objects (`AdvanceIgnoringProxies()`) and limited Map/Set nested entry previews to own properties. *(Named regression test covers Map/Set entries; ordinary-object fix follows from the shared iterator.)* | **Yes** | **Yes** | **Yes** | **Yes** | [V8 `ede68f0c6b`](https://chromium.googlesource.com/v8/v8/+/ede68f0c6b6400c94e84f98d38e77a5226fcd181) |
| **2026-07-23** | V8 `7bfc169774` | `537145191` | `InjectedScript::wrapObjectMirror()` now skips user-JS custom formatters (`generateCustomPreview`) unless `wrapOptions.mode == WrapMode::kPreview` (honoring `generatePreview: false`). | Yes | Yes | Yes | Yes | [V8 `7bfc169774`](https://chromium.googlesource.com/v8/v8/+/7bfc169774b77130c2ea366f03a3f640f571686d) |
| **2026-08-17** | V8 `fd75eb5d67` | `533053738` | Callable `Proxy` installed as an accessor getter returned `kNoScriptId`; updated `isBuiltinGetter()` to reject `function->IsProxy()`. | Yes | Yes | Yes | Yes | [V8 `fd75eb5d67`](https://github.com/v8/v8/commit/fd75eb5d67) |
| **2026-10-27** | V8 `3526c24f38` | `576665616` / `576658851` | Added execution-termination guards (`wrapTable`, `getPrivateProperties`) and wrapped `InjectedScript` exception preview generation in `v8::debug::SideEffectCheckScope`. | **No** | Yes | Yes | Yes | [V8 `3526c24f38`](https://chromium.googlesource.com/v8/v8/+/3526c24f389c05d4f5291756b33d81514a3dda89) |
| **2026-10-29** | V8 `6102200aa7` | `576658851` | Follow-up in `ProtocolPromiseHandler::catchCallback`: returns structured `EvalError` when an awaited/REPL promise rejection's exception preview trips `SideEffectCheckScope`. | **No** | **No** | Yes | Yes | [V8 `6102200aa7`](https://chromium.googlesource.com/v8/v8/+/6102200aa727cec81b0df44f770d9066c390736f) |
| **2026-10-30** | **V8 `e270fd52ba`** | **`576541920`** | ShadowRealm `JSWrappedFunction` and WebAssembly exported functions returned `kNoScriptId` and bypassed the deny-list; replaced with positive allowlist `v8::debug::IsBuiltinOrApiFunction`. | **No** | **No** | Yes | Yes | [V8 `e270fd52ba`](https://github.com/v8/v8/commit/e270fd52ba) |
| **2026-11-16** | **V8 `0e847ab374`** | **`581326569`** | `isArrayLike()` checked `length` descriptor `"value"` without `HasOwnProperty`, walking `Object.prototype` on accessor-`length` `arguments` objects during console mirroring and replay-on-enable (`testReplayOnEnable`). | **No** | **No** | **No** | **Yes** | [V8 `0e847ab374`](https://github.com/v8/v8/commit/0e847ab374) |
| **Open Residual (2026-12-08)** | Chrome 159 (`f2f87d77`) & V8 `main` | None linked | `getErrorProperty()` ([`value-mirror.cc:343`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/value-mirror.cc)) still executes `if (!descriptor->IsObject()) return object->Get(context, name);` whenever `name`/`stack`/`message` is inherited rather than own, and `wrapArguments()` does not wrap console previews in `SideEffectCheckScope`. | Open | Open | Open | Open | [V8 `value-mirror.cc:332-369`](https://raw.githubusercontent.com/v8/v8/main/src/inspector/value-mirror.cc) |

**Architectural Takeaway:** Nine separate inspector side-effect fixes landed between March and November 2026—roughly one per month—and as of December 8, 2026, Chrome 158 Stable lacks three of them (`6102200aa7`, `e270fd52ba`, `0e847ab374`) while Chrome 159 Early Stable still lacks `0e847ab374` alongside the structural `getErrorProperty()` non-own fallthrough. Even as individual detection probes go stale (May 2025 for own `Error.stack`; July 2026 for prototype Proxies), **`Runtime.enable` remains an unbounded side-channel surface** whose replay buffer and preview machinery cannot be assumed silent across bi-weekly releases.

---

### 2.3 Execution Worlds, Preload Scripts, Bindings & Debugger State

Standard Playwright (`crPage.ts:536`), Puppeteer, and `chromium-bidi` (`CdpTarget.ts:316`) call `Runtime.enable` primarily to receive `Runtime.executionContextCreated` events carrying each frame's main-world `executionContextId`. Four Runtime-free or Runtime-minimized architectures address this problem with different isolation trade-offs:

1. **Pure Isolated Worlds (`Page.createIsolatedWorld` + `Runtime.callFunctionOn`):**
   - `Page.createIsolatedWorld({ frameId, worldName, grantUniveralAccess })` returns `{ executionContextId }` directly without enabling `Runtime`. Subsequent `Runtime.callFunctionOn` / `Runtime.evaluate` calls target that `executionContextId` (or `uniqueContextId` to avoid cross-process numeric ID reuse) without subscribing to Runtime events.
   - Helper globals and prototypes stay invisible to page scripts, though **worlds share the underlying DOM**: DOM mutations, focus changes, layout shifts, network fetches, and timing side effects remain page-observable, and isolated worlds cannot read main-world JS variables (`window.__INITIAL_STATE__`) or run inside Web Workers.
   - Used by **Goodfetch Collie** (ADR 0019), **Patchright** (isolated default), and **Rebrowser-Patches** (`alwaysIsolated` mode).
2. **DevTools-Side Main-World Resolution (`Page.createIsolatedWorld` → `DOM.describeNode` → `DOM.resolveNode`):**
   - Evaluates `document` in an isolated world, resolves its `backendNodeId` via `DOM.describeNode`, then calls `DOM.resolveNode({ backendNodeId })` without an `executionContextId`, returning a main-world `RemoteObject` usable directly with `Runtime.callFunctionOn`—zero `Runtime.enable`, zero `window` property mutations.
   - Used natively by **Goodfetch** (`CdpPage::true_in_main_world` in [`crates/goodfetch-page/src/cdp.rs:59`](../../../../crates/goodfetch-page/src/cdp.rs#L59)) and adopted in October 2026 as the **default primary mechanism in `rebrowser-patches` v1.1.x** ([Rebrowser README](https://raw.githubusercontent.com/rebrowser/rebrowser-patches/main/README.md)), demoting `Runtime.addBinding` to a fallback.
3. **`Runtime.addBinding` Fallback:**
   - Installs a named callable on target contexts (every context unless scoped) that emits `Runtime.bindingCalled` carrying the caller's `executionContextId`.
   - *Residual hazards:* Briefly exposes a page-visible global on `window` (and crosses a trust boundary if page JS invokes it), and `Runtime.bindingCalled` broadcasts to **all** attached CDP clients, creating multi-client conflicts ([`microsoft/playwright#32821`](https://github.com/microsoft/playwright/issues/32821)).
4. **Brief `Runtime.enable` / `Runtime.disable` Toggle:**
   - Unsuitable for stealth because V8 replays up to 1,000 buffered console messages synchronously on `Runtime.enable` (explicitly tested by `testReplayOnEnable` in V8 commit `0e847ab374`).

#### Preload Scripts, Diagnostic Labels & `Debugger` State

| Surface | Mechanics & Observability | Engineering Consequence |
| :--- | :--- | :--- |
| **`Page.addScriptToEvaluateOnNewDocument`** | Runs before page scripts in every new frame document (optionally inside a named `worldName` isolated world); requires only `Page.enable`, not `Runtime.enable`. BiDi equivalent: `script.addPreloadScript` with `sandbox`. | Cleanest preload mechanism when scoped to an isolated world and kept free of DOM mutations or lazy WebIDL property creation. |
| **Route-Based HTML Injection** | Intercepts HTML via `Fetch` and prepends `<script>` tags before delivering bytes to the parser. | Alters response bytes, streaming/TTFB timing, caching, Service Worker responses, and CSP nonces; [Patchright's README](https://github.com/Kaliiiiiiiiii-Vinyzu/patchright#init-script-shenanigans) flags its route-based `addInitScript` as timing-observable *(self-reported)*. |
| **`sourceURL` & Utility-World Labels** | Puppeteer **26.0.0** tags injected code with the **`pptr:`** scheme (including `pptr:internal`, [`util.ts:51-88`](https://github.com/puppeteer/puppeteer/blob/puppeteer-v26.0.0/packages/puppeteer-core/src/common/util.ts) — broader than `pptr://`). Playwright **1.65.2** names its Chromium isolated world `__playwright_utility_world_${guid}` ([`crPage.ts:108`](https://github.com/microsoft/playwright/blob/v1.65.2/packages/playwright-core/src/server/chromium/crPage.ts)) and executes via `UtilityScript` (historical 2020 traces also carried `__playwright_evaluation_script__`). | Only page-observable if driver code triggers a page-defined trap getter that captures `new Error().stack` or via multi-client CDP inspection; `rebrowser-patches` v1.1.2 strips Puppeteer `sourceURL` (preferring full `https://` URLs if overridden) and randomizes Playwright's helper class and line offsets. |
| **`Debugger` Domain** | Enabling `Debugger`, setting breakpoints, and pausing execution are distinct states. Active instrumentation/pauses alter scheduling and deoptimization; timing alone cannot unambiguously distinguish a debugger pause from OS scheduling jitter, though empirical anti-debugging research documents measurable bias ([Musch et al., USENIX Security 2021](https://www.usenix.org/conference/usenixsecurity21/presentation/musch)). | Never enable `Debugger` on target pages during automated browsing. |

---

### 2.4 CDP Input Fidelity, Coordinate Spaces & Text Entry

Protocol-synthesized events (`Input.dispatchMouseEvent`, `Input.dispatchTouchEvent`, `Input.dispatchKeyEvent`, `Input.insertText`) enter Chromium in the browser process (`content/browser/devtools/protocol/input_handler.cc`), generating genuine Blink `WebInputEvent` objects with **`Event.isTrusted === true`**. Per the [DOM Standard](https://dom.spec.whatwg.org/#dom-event-istrusted) and [HTML User Activation model](https://html.spec.whatwg.org/multipage/interaction.html#tracking-user-activation), **event provenance (`isTrusted`), user activation (transient/sticky), and application outcome are three separate properties** that must be audited independently.

#### Resolution of the `screenX === clientX` Myth (`Chromium Issue 40280325`)

A widely repeated claim in anti-bot literature asserts that Chromium CDP always sets `screenX === clientX` and `screenY === clientY`. **Direct verification of Chromium `158.0.8127.107`, `159.0.8154.58`, and `main` proves this claim is outdated for standard mouse, wheel, and touch dispatch:**

- While the helper constructors `CreateWebMouseEvent` (`input_handler.cc:554-555` on `main`) and `CreateWebTouchEvents` (`input_handler.cc:637` on `main`) still contain placeholder initializer lines (`SetPositionInScreen(PositionInWidget())` and a self-assignment on touch points), those initial values are **overwritten before dispatch**.
- On **2025-09-15**, Chromium landed commit **[`4a0b96d3ea3bc54c93e585d9b9c88330b24e32a9`](https://github.com/chromium/chromium/commit/4a0b96d3ea3bc54c93e585d9b9c88330b24e32a9)** (`Bug: 40280325`, `Cr-Commit-Position: refs/heads/main@{#1515705}`, titled *"Fix screen coordinates to avoid automation detection"*), adding `ConvertWidgetPointToScreenPoint(RenderWidgetHostViewBase& view, point)` (`point + view.GetViewBounds().OffsetFromOrigin()`) to all three primary dispatch paths—with dedicated protocol browser tests:
  - `InputHandler::OnWidgetForDispatchMouseEvent` (mouse and wheel events),
  - `InputHandler::OnWidgetForDispatchWebTouchEvent` (touch events), and
  - `InputHandler::EmulateTouchFromMouseEvent` (emulated touch).

#### Remaining Real Input Fidelity Gaps (Dec 2026)

1. **Window Geometry, OOPIFs, Zoom & Drag Edges:** `ConvertWidgetPointToScreenPoint` still yields `screenX === clientX` whenever a headless window's content viewport starts at screen `(0, 0)` with zero browser chrome! Drag dispatch (`DragTargetDrop` / `DragSourceEndedAt`, `input_handler.cc:1532-1536` on Chrome 158) still passes identical widget points for both client and screen parameters. Cross-origin **OOPIFs**, multi-display offsets, and fractional DPR/page zoom require exact parent-frame coordinate transforms (`DOM.getFrameOwner` + `DOM.getBoxModel`) and dedicated conformance testing.
2. **Coordinate Rounding, Hover Chains & `movementX/Y`:** Per [Pointer Events Level 3 (W3C Recommendation, 2026-06-30)](https://www.w3.org/TR/2026/REC-pointerevents3-20260630/) and [CSSOM View (2025-09-16)](https://www.w3.org/TR/2025/WD-cssom-view-1-20250916/), an integral click after fractional pointer moves can be spec-conforming, and `movementX/Y` units vary across OS/browsers. What exposes naive drivers is teleporting directly to geometric element centers without realistic hover chains (`mouseover`/`mouseenter`/`pointermove` transitions) or emitting physically inconsistent velocity/timing sequences.
3. **`Input.insertText` vs. Keystrokes & IME Composition:** `Input.insertText` invokes `ImeCommitText` directly (`input_handler.cc:1410-1433`), firing `beforeinput` and `input` with **zero `keydown`/`keypress`/`keyup` events** and **zero `compositionstart`/`compositionupdate`/`compositionend` sequence**—a sharp divergence from hardware typing or IME composition (`Input.imeSetComposition`) on monitored form fields.
4. **Physical `code` vs. Logical `key` Layout Mismatches & macOS `os_event` Gaps:** Per [UI Events `code`](https://www.w3.org/TR/2025/REC-uievents-code-20250422/) and [`key`](https://www.w3.org/TR/2025/REC-uievents-key-20250422/) Recommendations, physical `KeyQ` emits `'q'` on US QWERTY and `'a'` on French AZERTY. `Input.dispatchKeyEvent` (`input_handler.cc:1362-1405`) trusts caller-supplied `code`, `key`, `windowsVirtualKeyCode`, and `nativeVirtualKeyCode` verbatim without validating layout consistency; omitting `nativeVirtualKeyCode` also skips native `os_event` synthesis (`skip_if_unhandled = true`), breaking macOS shortcut handling.

---

### 2.5 Control Transport, Profile Authority & Consented Debugging (Chrome 136 – 144+)

- **`--remote-debugging-pipe` vs. `--remote-debugging-port`:**
  - `--remote-debugging-port=<port>` opens a loopback HTTP + WebSocket server. Loopback binding does not authenticate local processes, and combining a port with `--remote-allow-origins=*` (as some agentic launchers do) opens any tab to **DNS-rebinding SSRF** against full `IsTrusted` CDP ([ChromeDriver Security Considerations](https://developer.chrome.com/docs/chromedriver/security-considerations)). Passing `--remote-debugging-port=0` also triggers Blink's `AutomationControlled`.
  - `--remote-debugging-pipe` binds inherited anonymous FDs (3 and 4 on POSIX, [`devtools_pipe_handler.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/content/browser/devtools/devtools_pipe_handler.cc)), eliminating TCP listeners, port scanning, and DNS rebinding entirely—while requiring `--disable-blink-features=AutomationControlled` to keep `navigator.webdriver === false`.
- **Chrome 136 Default-Profile Ban (2025-03-17):** To disrupt infostealers bypassing Windows App-Bound Encryption via remote debugging, Chrome 136 stopped honoring `--remote-debugging-port` and `--remote-debugging-pipe` against the OS default `--user-data-dir` ([Chrome for Developers (2025-03-17)](https://developer.chrome.com/blog/remote-debugging-port)). Automated launches require an explicit non-default `--user-data-dir` (Chrome for Testing retains legacy behavior). Attaching to an already-running Chrome also omits capabilities requiring startup-loaded extensions ([ChromeDriver attachment limitations](https://developer.chrome.com/docs/chromedriver/help/operation-not-supported-when-using-remote-debugging)).
- **Chrome 144 Consented Remote Debugging (2026):** Enables local tools and agents (`chrome-devtools-mcp --autoConnect`, Puppeteer/Playwright channel connect, Goodfetch `running_browser`) to attach safely to a user's live authenticated browser ([Chrome for Developers (2026)](https://developer.chrome.com/blog/chrome-devtools-mcp-debug-your-browser-session)):
  - User opts in at `chrome://inspect/#remote-debugging` (or `edge://inspect/#remote-debugging`), governed by enterprise policies `RemoteDebuggingAllowed` and `DeveloperToolsAvailability`.
  - Every new WebSocket attach triggers an interactive **"Allow remote debugging?"** consent dialog.
  - Discovery reads the two-line **`DevToolsActivePort`** file (`<port>\n/devtools/browser/<id>`) inside the profile directory; `/json/version` deliberately returns **HTTP 404** to block passive HTTP probing. Shipped in **Chrome 144+**, **Edge 144+**, and upstream **Chromium 144+**; absent from Brave, Firefox, and Safari (verified in Goodfetch ADR 0056 `#742`).
- **Why Copying Profiles & Exporting Cookies Fails in 2026:**
  - **macOS:** Chrome encrypts cookies under Keychain `"Chrome Safe Storage"` vs. Chromium's `"Chromium Safe Storage"`.
  - **Windows App-Bound Encryption (2024+):** Ties Chrome's cookie encryption key to the Chrome executable path via a privileged Windows elevation service ([Google Security Blog (2024-07-30)](https://security.googleblog.com/2024/07/improving-security-of-chrome-cookies-on.html)).
  - **DBSC (GA 2026-05-28):** **Device Bound Session Credentials** on Chrome for Windows continuously rotates short-lived session cookies bound to a TPM hardware key ([Google Workspace Updates (2026-05-28)](https://workspaceupdates.googleblog.com/2026/05/prevent-account-takeovers-with-DBSC-now-generally-available-in-the-Chrome-browser-for-Windows.html)), quickly expiring exported `storageState` files.
  - **In-Place Launch Hygiene:** Launching an installed browser on a non-default profile in place requires **omitting** `--use-mock-keychain` and `--password-store=basic` (else encrypted cookies fail to decrypt) and honoring singleton locks (`SingletonLock`/`lockfile` on Chromium; `parent.lock`/`.parentlock` and `compatibility.ini` downgrade guards on Firefox).

---

### 2.6 Alternative Browser Protocols (WebDriver BiDi, Juggler & WebKit)

#### W3C WebDriver BiDi (Live Conformance as of 2026-12-08)

The [W3C WebDriver BiDi specification](https://www.w3.org/TR/2026/WD-webdriver-bidi-20261126/) remains a **Working Draft** (latest snapshot 2026-11-26). Live Web Platform Tests (`wpt.fyi/api/search` aligned experimental runs, queried **2026-12-08** across **443 test files** under `/webdriver/tests/bidi`):

| Browser Engine (`wpt.fyi`, 2026-12-08) | Subtests Passed / Total | Pass Rate | Implementation Architecture & Dec 2026 Nuance |
| :--- | :---: | :---: | :--- |
| **Chrome** `161.0.8207.0` | **6,445 / 6,667** | **96.7%** | `chromium-bidi` JS mapper translating BiDi → CDP inside ChromeDriver / Puppeteer |
| **Edge** `160.0.4435.0` | **6,450 / 6,667** | **96.7%** | `chromium-bidi` over Chromium CDP |
| **Firefox** `164.0a1` | **5,834 / 6,643** | **87.8%** | Native Gecko `RemoteAgent` ([`WebDriverBiDi.sys.mjs`](https://raw.githubusercontent.com/mozilla-firefox/firefox/main/remote/webdriver-bidi/WebDriverBiDi.sys.mjs)) |
| **Safari** `257 preview` | **0 / 4,486** | **0.0%** | 417 harness-OK files (0 passes) + 26 timeouts; early STP command work + open Dec 7 network PRs (`#83638`, `#83639`) not yet runnable in WPT |

**Critical Cross-Browser BiDi Findings:**
1. **Firefox CDP Retirement Completed in v141:** Mozilla removed experimental CDP and `remote.active-protocols` in **Firefox 141** ([Mozilla fxdx.dev (2025-06-02)](https://fxdx.dev/cdp-retirement-in-firefox/)). Stock Firefox automation now runs on native BiDi/Marionette, with steady conformance fixes through **Firefox 146** (reused network event IDs), **Firefox 161** (request-body replacement `Content-Length` and preserving pre-existing user activation when `userActivation: false`, [MDN FF 161](https://developer.mozilla.org/en-US/docs/Mozilla/Firefox/Releases/161)), and **Firefox 162** (`browserName`/`browserVersion`/`platformName` matching in `session.new`, [MDN FF 162](https://developer.mozilla.org/en-US/docs/Mozilla/Firefox/Releases/162)).
2. **Chromium BiDi Still Calls `Runtime.enable`:** Direct inspection of [`GoogleChromeLabs/chromium-bidi/.../CdpTarget.ts:316`](https://raw.githubusercontent.com/GoogleChromeLabs/chromium-bidi/main/src/bidiMapper/modules/cdp/CdpTarget.ts) confirms `this.#cdpClient.sendCommand('Runtime.enable')` runs unconditionally on every attached target. Switching Chromium from raw CDP to ChromeDriver BiDi therefore **preserves** V8's `Runtime.enable` side-channel surface.
3. **Native Firefox BiDi Isolation vs. Structural Limits:** Firefox's native BiDi offers `script.addPreloadScript` with named `sandbox` + `channel`, `script.callFunction` with `awaitPromise`, and `includeShadowTree: "all"` without CDP inspector leaks—yet still suffers three architectural limits in December 2026: (a) `Navigator::Webdriver()` returns `true`; (b) `WebDriverBiDi.sys.mjs:227` enforces **one active session** per browser instance (`Bug 1720707`); and (c) the BiDi `network` module still lacks Service Worker request interception and pre-start target pausing (`waitForDebuggerOnStart` equivalent).
4. **Safari / WebKit Trajectory:** Safari Technology Preview **254** (2026-10-08) added initial viewport-PNG `browsingContext.captureScreenshot`, **STP 257** (2026-11-18) fixed `session.subscribe` `userContexts` validation and `browsingContext.traverseHistory` ([WebKit STP 257](https://webkit.org/blog/18652/release-notes-for-safari-technology-preview-257/)), Selenium marks Safari BiDi experimental requiring STP, and open **WebKit PRs `#83638` & `#83639`** (2026-12-07) propose `network.beforeRequestSent` / `responseStarted` / `responseCompleted` / `fetchError`. Despite active engineering, 0.0% WPT pass rates prove Safari BiDi is not yet viable in production.

#### Firefox Juggler (Playwright & Camoufox)

Playwright drives Firefox through **Juggler**, a custom XPCOM protocol patched into Playwright's Firefox builds and forked/hardened by **Camoufox** (`v159.0-beta.44`, 2026-12-04).

- **Camoufox Hardening (*self-reported* in [Camoufox README](https://github.com/daijro/camoufox)):** Runs Playwright evaluations, selectors, and init scripts in an isolated Juggler world; strips Juggler/isolated-world/`mw:` frames from page-captured `Error.stack` and `Function.prototype.caller` (`debugger-invisible-to-content`); prevents lazy WebIDL interface creation from altering `Object.getOwnPropertyNames(window)` (`isolated-world-global-order`); adds ~125 Hz input coalescing and native wheel ticks; and removes C++ fingerprint setters before page scripts execute (`window-setter-seal`).
- **Structural Trade-offs:**
  1. **Service Worker Interception Gap (Goodfetch ADR 0121):** Playwright explicitly documents its Service Worker interception APIs as **Chromium-only** ([Playwright Service Workers](https://playwright.dev/docs/service-workers)). Enforcing fail-closed egress on Firefox/Camoufox requires setting `dom.serviceWorkers.enabled = false`—eliminating detectable JS stubs at the cost of making `navigator.serviceWorker` absent.
  2. **Population Share & SpiderMonkey Coupling:** Firefox holds a small global share (~2.8% vs. ~78% Chromium, *StatCounter cited in ADR 0035*), and SpiderMonkey semantics cannot impersonate Chromium, making high-volume Firefox fleets conspicuous on consumer sites.
  3. **Version Lag:** Camoufox (`v159.0-beta.44`) trails Firefox `162.0` Stable by 3 major versions.

#### WebKit Inspector Protocol (WIP) & Linux WebKit vs. Apple Safari

Playwright's WebKit backend runs custom open-source WebKit trunk builds (Linux launches a Linux MiniBrowser, [`pw_run.sh`](https://github.com/microsoft/playwright/blob/v1.65.2/browser_patches/webkit/pw_run.sh)) and explicitly cannot drive branded macOS/iOS Safari. Linux WebKit differs from Apple Safari across networking (libsoup/GLib/OpenSSL-family vs. Apple `Network.framework` TLS/HTTP/2), rendering (Cairo/Skia/Mesa/WPE vs. Core Animation/Metal), system fonts, OS media codecs, and protocol surfaces: `Page.overrideSetting` exposes no `ServiceWorkersEnabled` switch, forcing Playwright's `serviceWorkers: 'block'` to inject a **page-visible main-world stub** on `navigator.serviceWorker.register`, and WIP provides no external async isolated-world evaluation (ADR 0019).

---

### 2.7 Launch Hygiene, Background Traffic & Browser/DOM Isolation

#### Launch-Switch Observability & the `--disable-field-trial-config` (`0x12e0`) TLS Shift

Automation launchers pass 25–40 Chromium switches by default. Every switch requires auditing on **both** the TLS/network layer and the page-JS layer:

1. **TLS Extension `0x12e0` (`TLSEXT_TYPE_server_padding`) & `0xca34` (`trust_anchors`):**
   - Chromium compiles in `testing/variations/fieldtrial_testing_config.json` for developer and Chrome for Testing builds ([Chromium Variations README](https://chromium.googlesource.com/chromium/src/+/master/testing/variations/README.md)). That testing config enables BoringSSL's experimental TLS extension **`0x12e0` (decimal `4832`, `TLSEXT_TYPE_server_padding`**, verified in [BoringSSL `tls1.h`](https://boringssl.googlesource.com/boringssl.git/+/b7698d190a815bfe1b7af5cbea46606b2968a574/include/openssl/tls1.h)), distinct from **`0xca34` (decimal `51764`, `TLSEXT_TYPE_trust_anchors`**, [IETF `draft-ietf-tls-trust-anchor-ids-08`, 2026-12-02](https://datatracker.ietf.org/doc/html/draft-ietf-tls-trust-anchor-ids-08)).
   - Passing `--disable-field-trial-config` suppresses `fieldtrial_testing_config.json`, **removing `0x12e0` from the ClientHello**. As measured on Goodfetch's Proving Ground ([`proving-ground/src/crawl/rungs.rs:72-83`](../../../../proving-ground/src/crawl/rungs.rs#L72-L83)), this shifts Chrome for Testing `156.0.8078.4`'s non-resumed `ja4_base` from `t13d1518h2_8daaf6152771_4980c97edce0` (**18 extensions**) to `t13d1517h2_8daaf6152771_cb7bf5808d99` (**17 extensions**). Branded retail Chrome receives live Finch seeds rather than the compiled testing config, creating a three-way comparison between retail Chrome + Finch, CfT default, and CfT + `--disable-field-trial-config`.
2. **Page-Observable Launch Switches (`rebrowser-patches` v1.1.2, Oct 2026):**
   In [PR #135 (2026-10-19)](https://github.com/rebrowser/rebrowser-patches/pull/135), `rebrowser-patches` dropped three Playwright/Puppeteer defaults because untrusted JS can probe each directly:
   - **`--disable-popup-blocking`:** Allows `window.open()` on page load without user activation (blocked by retail Chrome).
   - **`--disable-ipc-flooding-protection`:** Removes Chromium's ~200-calls-per-10s throttle on `history.replaceState()` / navigation IPCs.
   - **`--disable-features=ThirdPartyStoragePartitioning`:** Disables Chromium's default third-party storage partitioning (kept by Playwright for `storageState`, `microsoft/playwright#32230`; refused by Goodfetch `arguments.rs`).
   - Additional observable switches: **`--force-color-profile=srgb`** shifts `color-gamut` media queries and canvas pixels away from Display-P3 hosts (refused by Goodfetch); **`--enable-unsafe-swiftshader`** / missing GPU exposes `Google SwiftShader` in `WEBGL_debug_renderer_info`. By contrast, **`--disable-back-forward-cache`** is masked behind `notRestoredReasons: "masked"` (ADR 0121), and disabling `Prerender2,Prerender2FallbackPrefetchSpecRules` blocks speculative bypass of navigation gates cleanly.
   - **Flag Precedence Trap:** Chromium honors only the **last** `--disable-features=...` argument; appending a second flag silently wipes all earlier disabled features.

#### Quiet Browser vs. Unsolicited Background Traffic & `X-Client-Data`

Suppressing unsolicited browser-process traffic requires observing the host network outside page routes (e.g., Chromium NetLog + proxy audit). Even with classic switches (`--disable-background-networking`, `--disable-component-update`, `--disable-sync`, `--disable-breakpad`, `--metrics-recording-only`), Chrome for Testing 156 still emitted startup requests to `accounts.google.com/ListAccounts` (now silenced cleanly by `--enable-features=SkipListAccountsWithoutGaiaCookies`, added in Playwright `v1.65.2`, `crbug.com/565837024`), `www.google.com` (`AimEnabled`, `PreconnectToSearch`), `clients2.google.com` (`NetworkTimeServiceQuerying`), and `update.googleapis.com` (on-demand components unless redirected via `--component-updater=url-source=https://components.invalid`).

**The `X-Client-Data` Tension:** Per [`components/variations/net/variations_http_headers.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/components/variations/net/variations_http_headers.cc), Chromium sends `X-Client-Data` strictly over HTTPS in non-Incognito contexts to eligible Google-associated destinations (`*.google.<TLD>`, `*.youtube.<TLD>`, `*.doubleclick.net`, `*.googlesyndication.com`, `www.googleadservices.com`). Unbranded Chrome for Testing never fetches or sends `X-Client-Data`, while blocking Google endpoints prevents live seed retrieval. Goodfetch's ADR 0035 / ADR 0043 design resolves this by capturing a signed variations seed **at browser build time** and loading it offline via `--variations-test-seed-path` + `--disable-variations-seed-fetch` (pending redistribution legal review before public preview).

#### Closed Shadow Roots, Cross-Origin OOPIFs & Service Workers

- **Closed Author Shadow Roots:** Anti-bot widgets (e.g., Cloudflare Turnstile) and encapsulated forms mount inside imperative (`attachShadow({ mode: "closed" })`) or declarative (`<template shadowrootmode="closed">`) shadow roots—the latter created by the HTML parser without calling page JS at all ([HTML Standard](https://html.spec.whatwg.org/multipage/scripting.html#attr-template-shadowrootmode)). Monkey-patching `Element.prototype.attachShadow` is detectable via `Function.prototype.toString`, misses declarative roots, and breaks page logic expecting `host.shadowRoot === null`. Stock Playwright still documents closed-root locator blind spots (`microsoft/playwright#23047`). Protocol-native engines pierce closed **author** roots (excluding UA internals and keeping XPath shadow-bounded) without touching the main world: via CDP **`DOM.getDocument({ depth: -1, pierce: true })` + `DOM.resolveNode`** (Goodfetch ADR 0121, Patchright) or W3C BiDi **`includeShadowTree: "all"`**.
- **Cross-Origin OOPIFs:** Site Isolation places cross-origin frames in separate renderer processes and CDP targets. Drivers must enable flattened auto-attach (`Target.setAutoAttach({ autoAttach: true, waitForDebuggerOnStart: true, flatten: true })`) recursively across pages, OOPIFs, and dedicated workers (preventing worker deadlocks under `waitForDebuggerOnStart`, Goodfetch `#632`), tracking frame identity across navigations.
- **Service Worker Interception Without Page-Visible Stubs (W3C Service Workers CRD, [2026-12-08](https://www.w3.org/TR/2026/CRD-service-workers-20261208/)):** Because a Service Worker runs outside any page's `Fetch` session, it can serve cached responses or initiate outbound requests invisible to page routes:
  - **Chromium Allow + Intercept:** Browser-level `Target.setAutoAttach` on `service_worker` / `shared_worker` with `waitForDebuggerOnStart: true` pauses new workers before first execution so `Fetch.enable` attaches prior to `Runtime.runIfWaitingForDebugger` (ADR 0121).
  - **Chromium Zero-Injection Block:** Browser-level `Fetch` fails requests carrying `Service-Worker: script` with `net::ERR_FAILED`, rejecting `navigator.serviceWorker.register()` with a native `TypeError` while keeping the function `[native code]` (ADR 0121 `#707`).
  - **Firefox / Camoufox Zero-Injection Block:** `dom.serviceWorkers.enabled = false` disables workers natively (at the cost of absent `navigator.serviceWorker`).
  - **WebKit Fallback:** Forces a page-visible JS stub that cannot revoke pre-existing registrations in an in-place profile directory.

---

## 3. State of the Art & Latest Developments (Late 2025 – December 2026)

1. **V8 Inspector Hardening Sprint (Mar – Nov 2026):** Nine distinct V8 inspector side-effect commits landed in 2026 (`34b199cc32`, `395be5c2f1`, `ede68f0c6b`, `7bfc169774`, `fd75eb5d67`, `3526c24f38`, `6102200aa7`, `e270fd52ba`, `0e847ab374`), culminating in replacing `kNoScriptId` heuristics with the positive allowlist `v8::debug::IsBuiltinOrApiFunction`. Yet Chrome 159 still lacks `0e847ab374`, and `getErrorProperty()`'s non-own fallthrough remains open in V8 `main`.
2. **Revival of `rebrowser-patches` (`v1.1.0`–`v1.1.3`, Oct – Nov 2026):** After 17 months dormant (`1.0.19`, May 2025), `rebrowser-patches` resumed with automated upstream patching, migrating its default main-world lookup from `Runtime.addBinding` to `DOM.resolveNode` and pruning page-observable launch switches (`--disable-popup-blocking`, `--disable-ipc-flooding-protection`, `ThirdPartyStoragePartitioning`).
3. **Ecosystem Migration to Raw Async CDP Drivers:** Python and agentic stacks increasingly bypass Playwright's Node driver and ChromeDriver in favor of direct Runtime-free CDP: **`browser-use`** (`cdp-use`), **`SeleniumBase` `v4.60.1`** (2026-12-07, Pure CDP Mode `sb_cdp`), **`Zendriver` `v0.20.0`** (2026-12-08, active AGPL-3.0 `nodriver` fork), and **`Pydoll` `3.0.1`** (MIT raw async CDP).
4. **Playwright `v1.64` – `v1.65.2` (Nov – Dec 2026):** Removed `--enable-automation` (v1.64), added `connectOverCDP` `noDefaults: true` (v1.60) and local `ConnectionTransport` (v1.61 — removing Node's requirement for a WebSocket port on local attach, though Python still requires a URL), silenced startup Google calls (`SkipListAccountsWithoutGaiaCookies`, `PreconnectToSearch`), and disabled `AvoidCorsURLLoaderRestartOnRedirect` to work around Chromium 155+ Fetch-interception aborts—while still sending `Runtime.enable` and keeping page-observable switches enabled.
5. **Open vs. Closed Stealth-Chromium Maintenance Cliff:** Chrome's bi-weekly Stable cadence widened the version gap for custom C++ builds as of **2026-12-08**:
   - **Closed / Commercial-Binary Builds:** `BotBrowser` tracks **Chrome 159** (`159.0.8154.58`, 2026-12-06); `CloakBrowser` Pro tracks **Chrome 158** (`158.0.8127.36.1`, 2026-11-21; wrapper `v0.8.0`, 2026-12-03; non-redistributable binary license).
   - **Open-Source Chromium Builds:** `fingerprint-chromium` remains at **Chromium 150** (`150.0.7871.186`, 2026-09-28, **8–9 majors behind**); `Clearcote` open build reached **Chromium 151** (`v0.1.0-pre.26`, `151.0.7922.108`, 2026-12-03, **7–8 majors behind**, though reproducibly buildable from published patches).
   - **Open-Source Firefox Build:** `Camoufox` tracks **Firefox 159** (`v159.0-beta.44`, 2026-12-04, **3 majors behind** Firefox 162.0).
6. **Alternative Headless Engines:** `Lightpanda` (Zig + V8 + CDP, AGPL-3.0), `Obscura` (Rust + V8 + CDP, Apache-2.0), and `Ladybird` (C++ LibWeb/LibJS + BiDi alpha, BSD-2-Clause) matured for lightweight automation, though none replicates retail Chrome/Firefox fingerprints against commercial anti-bot surfaces.

---

## 4. Comparative Reference Matrices

### 4.1 Automation Protocol & Driver Surface Matrix (Verified 2026-12-08)

| Driver / Tool (Verified Version) | Protocol & Transport | Sends `Runtime.enable`? | `navigator.webdriver` Default | World / `sourceURL` Hygiene | Closed Shadow DOM | Service Worker Control | Observable Switches Kept? | License |
| :--- | :--- | :---: | :---: | :--- | :---: | :--- | :--- | :--- |
| **Goodfetch Collie** (`main`, CfT 156 pin) | Direct Rust CDP over `--remote-debugging-pipe` | **No** (opt-in for `console`/`pageerror`, gated in `stealth`) | `false` (`AutomationControlled` off, no `--enable-automation`) | Isolated worlds (`Page.createIsolatedWorld`), zero `pptr:` | **Yes** (`DOM.getDocument(pierce)` + `DOM.resolveNode`) | Browser-level auto-attach + `Fetch` (no JS stub on Chromium/FF) | Refuses `ThirdPartyStoragePartitioning` & `srgb`; **keeps** popup & IPC switches | Goodfetch (public framework) |
| **Playwright** (`v1.65.2`) | CDP pipe (Chromium), Juggler (FF), WIP (WebKit) | **Yes** (every page) | `true` (pipe/headless triggers `AutomationControlled`; dropped `--enable-automation` in v1.64) | `__playwright_utility_world_<guid>`, `UtilityScript` | **No** (`#23047`) | Chromium `allow`/`block` (stub); FF/WK no SW interception | Keeps popup, IPC, `ThirdPartyStoragePartitioning`, `srgb` | Apache-2.0 |
| **Puppeteer** (`v26.0.0`, 2026-12-02) | CDP WS/pipe (Chrome), Native BiDi (Firefox) | **Yes** (CDP & `chromium-bidi`) | `true` (`--enable-automation` on Chrome; `RemoteAgent` on FF) | `__puppeteer_utility_world__<ver>`, `//# sourceURL=pptr:...` | Limited (`pierce/` handler; incomplete closed parity) | `setBypassServiceWorker` (CDP) | Keeps `--enable-automation`, popup, IPC | Apache-2.0 |
| **Patchright** (`v1.64.1`) | Patched Playwright CDP (Chromium only) | **No** (isolated worlds; Console API disabled) | `false` (`AutomationControlled` off, strips `--enable-automation`) | Patched; route-based `addInitScript` (**timing-attack caveat**) | **Yes** (incl. XPath in closed roots) | Inherits Playwright Chromium | Drops `--disable-popup-blocking`, component/extensions switches | Apache-2.0 |
| **Rebrowser-Patches** (`v1.1.3`) | Patched Puppeteer & Playwright CDP | **No** (`DOM.resolveNode` default; `alwaysIsolated`; `addBinding` fallback) | `false` (`AutomationControlled` off, strips `--enable-automation`) | Strips `pptr:`; randomizes PW helper + line offsets; world renamed `util` | Inherits PW/Pptr | Inherits PW/Pptr | **Drops** popup, IPC, `ThirdPartyStoragePartitioning` (v1.1.2) | MIT (patches) / Apache-2.0 |
| **Zendriver** (`v0.20.0`, 2026-12-08) / **Nodriver** | Direct Python async CDP over WS | Avoids default `Runtime.enable` | `false` (explicit port, no `--enable-automation`) | Minimal direct CDP evaluation | Via raw CDP `DOM` | Via raw CDP | Minimal consumer-like switches | AGPL-3.0 |
| **Pydoll** (`3.0.1`) | Direct Python async CDP over WS | Avoids default `Runtime.enable` | `false` | Direct CDP | Via raw CDP `DOM` | Via raw CDP | Minimal launch args | MIT |
| **SeleniumBase Pure CDP** (`v4.60.1`, 2026-12-07) | Direct Python CDP (`sb_cdp`, zero WebDriver) | Avoids WebDriver & `Runtime.enable` | `false` | Direct CDP / UC mode | Via CDP | Via CDP | Tuned minimal switches | MIT |
| **Camoufox** (`v159.0-beta.44`, 2026-12-04) | Hardened Firefox Juggler (C++ fork) | N/A (Gecko; `debugger-invisible-to-content`) | `false` (C++ patch) | Isolated Juggler world + stripped stack frames + WebIDL order patch | **No** (Playwright locator limit) | No Juggler SW interception; `dom.serviceWorkers.enabled=false` for fail-closed | Firefox prefs + C++ `MaskConfig` | MPL-2.0 (engine) / MIT |
| **Selenium 4 + ChromeDriver 158** | HTTP Classic + `chromium-bidi` WS | **Yes** (`chromium-bidi` sends `Runtime.enable`) | `true` (`--enable-automation`, `--remote-debugging-port=0`) | 8 `window.cdc_adoQpoasnfa76pfcZLmcfl_*` globals + Selenium `$wdc_` atoms | Classic shadow root & BiDi `includeShadowTree:"all"` | Classic none; BiDi lacks SW `network` hooks | Passes `--enable-automation` and WebDriver defaults | Apache-2.0 |

### 4.2 Chromium Launch-Switch Observability & Reconciliation Matrix (Dec 2026)

| Switch / Feature | Playwright `v1.65.2` | Goodfetch `arguments.rs` | Rebrowser `v1.1.2` / Patchright | Page / Network Observability | Engineering Trade-off |
| :--- | :---: | :---: | :---: | :--- | :--- |
| `--enable-automation` | **Removed (v1.64)** | **Refused** | **Removed** | **High** (`navigator.webdriver=true`, infobar) | Replace auto-reload suppression with explicit `--disable-auto-reload`. |
| `--disable-blink-features=AutomationControlled` | Absent | **Taken** | **Added** | **Neutralizes flag** (`navigator.webdriver=false`) | Required whenever launching with `--remote-debugging-pipe`, `--headless`, or `--remote-debugging-port=0`. |
| `--disable-field-trial-config` | **Taken** | **Taken** | Inherited | **TLS JA4 shift** (drops BoringSSL ext `0x12e0` `server_padding`: 18 → 17 exts) | Stabilizes CfT behavior and blocks trial drift, but changes JA4 relative to default testing config. |
| `--disable-popup-blocking` | **Taken** | **Taken** | **Dropped** | **Page-observable** (`window.open()` succeeds without activation) | Needed for script-opened `page.on("popup")` conformance; candidate to strip in `stealth`. |
| `--disable-ipc-flooding-protection` | **Taken** | **Taken** | **Dropped** | **Page-observable** (>200 `history.replaceState`/10s unthrottled) | Needed for rapid history tests; candidate to strip in `stealth`. |
| `--disable-features=ThirdPartyStoragePartitioning` | **Taken** | **Refused** | **Dropped** | **Page-observable** (unpartitioned cross-site iframe storage) | Keeping stock partitioning matches retail Chrome (ADR 0021). |
| `--force-color-profile=srgb` | **Taken** | **Refused** | Inherited | **Page-observable** (alters `color-gamut` and canvas color output) | Refusing preserves host display gamut fidelity. |
| `--disable-back-forward-cache` | **Taken** | **Taken** | Inherited | **Masked** (`notRestoredReasons` reports `"masked"`) | Ensures `goBack`/`goForward` pass interception and navigation gates (ADR 0121). |
| `--disable-features=Prerender2,Prerender2FallbackPrefetchSpecRules` | Absent | **Taken** (`#730`) | Absent | Low (suppresses speculative prerender) | Prevents Speculation Rules from bypassing navigation gates. |
| `--enable-features=SkipListAccountsWithoutGaiaCookies` | **Taken (v1.65.2)** | Absent (uses `--gaia-url=https://gaia.invalid`) | Inherited | **Silences `/ListAccounts`** cleanly | Cleaner than Gaia URL redirection for installed Chrome profiles (ADR 0043/0056). |
| `--disable-component-update` / `--disable-extensions` / `--disable-default-apps` | **Taken** | **Taken** | **Dropped by Patchright** | Low on generic origins; affects component/extension presence | Required for quiet-browser guarantees (ADR 0043) and eliminating extension egress bypass. |

### 4.3 Isolation Boundaries, Multi-Client CDP Hazards & Observation Epistemology

#### Multi-Client CDP & Session Sharing Hazards (Chromium `IsTrusted = true`, Goodfetch ADR 0089)

Because `DevToolsAgentHostClient` treats every pipe and WebSocket client as `IsTrusted = true`, sharing a browser directly with an external driver (Playwright, Puppeteer, Stagehand v4, Browser Use) breaks isolation unless mediated by a **command-scoping CDP relay** (ADR 0089):

| Shared Chromium State | Engine Scope | Conflict & Escape Semantics | Mitigation (Goodfetch ADR 0089) |
| :--- | :--- | :--- | :--- |
| `Browser.close` | Browser process | Puppeteer, Stagehand v4, and `chromiumoxide` `close()` kill the owner's process (only Playwright disconnects safely). | Intercept at relay: return OK and close **client socket only**. |
| `Target.createBrowserContext` | Browser process | `proxyServer: "direct://"` bypasses launch `--proxy-server` (verified on Chrome 155 headless in `driver-interop`). | **Refuse** (`cdp_command_refused`); pin client to the lent Session's context; hide unrelated pages. |
| `Extensions.loadUnpacked` | Browser process | Installed extension (e.g., Stagehand v4) gains `chrome.debugger` and drives all tabs invisibly outside any WS relay. | **Refuse** `Extensions.*` domain at relay; revoke per-attach tokens on detach. |
| `Browser.setDownloadBehavior` | One slot per context | Last writer wins; detaching resets context slot to `default`, clobbering the owner's download path. | Return **no-op** at relay; keep Run's download manager authoritative. |
| `Emulation.*` (viewport, focus) | Per `WebContents` | Puppeteer's `800×600` default and Playwright focus emulation clobber owner state; detach calls `ClearDeviceEmulationSize` for **all** clients. | Recommend `noDefaults: true` / `defaultViewport: null` + **re-apply** Session state on detach. |
| `Fetch.enable` & `waitForDebuggerOnStart` | Daisy-chained per session | Stalled client blocks all requests/OOPIFs/workers until disconnect; earlier session observes rewritten URLs. | Bind attach to work-item lease; cutting attach unblocks paused targets/requests. |
| `Runtime.enable` & `Runtime.addBinding` | Per target / page | Contaminates a Runtime-free page with V8 preview side effects; `bindingCalled` broadcasts to all clients. | Refuse lending on `stealth` Sessions unless explicit `stealth.allow_runtime` opt-in; record in Provenance. |

*(Note: An external SDK's own out-of-band HTTP client still executes in the SDK process outside the browser's egress relay; lending governs browser authority, not external host processes.)*

#### Observation vs. Strength of Inference

| Recorded Technical Fact | What It Actually Establishes | Material Alternative Explanations |
| :--- | :--- | :--- |
| `navigator.webdriver === true` | Browser exposed its automation-active state. | Authorized test runner or documented launch switch (`--headless`, pipe). |
| V8 inspector triggers getter/preview side effect | That specific inspection path executed under measured conditions. | Human user with Chrome DevTools open or local diagnostic profiler. |
| Helper name appears in `Error.stack` | Captured error included that frame label. | Historical build artifact or application-defined wrapper label. |
| Sparse or integral pointer coordinates before click | Page received that event stream on that device/target. | Keyboard activation, touch input, event coalescing, or Pointer Events compatibility rounding. |
| No outbound request seen at page route | Page route did not observe a matching request. | Service Worker cache hit, worker-owned fetch, HTTP cache, or separate target. |
| TLS JA4 differs after a launch change | Measured ClientHello structure or hash changed. | Field-trial config (`0x12e0`), TLS session resumption (`pre_shared_key`), terminating relay (ADR 0124), or JA4 normalization bug. |

---

## 5. Defense vs. Automation Engineering Trade-offs & Goodfetch Alignment

1. **Zero-Leak Observability vs. Event Subscriptions (ADR 0019 & ADR 0021):** Keeping `Runtime.enable` off eliminates the entire V8 inspector side-channel class at the cost of passive `console`/`pageerror` streams. Goodfetch's amended ADR 0019 (`page_events.rs`, `fingerprint_method.rs`) cleanly separates ordinary guard work (Runtime-free isolated worlds) from opt-in `console`/`pageerror` listeners (which arm the page and OOPIFs) and `page.lend()` (which fails closed on `stealth` Sessions unless `stealth.allow_runtime` is set). Any audit must verify those three paths separately.
2. **Functional Conformance Switches vs. Stealth Purity:** Keeping `--disable-popup-blocking` and `--disable-ipc-flooding-protection` satisfies Playwright conformance (`proving-ground/src/launch_switches.rs`), while `rebrowser-patches` v1.1.2 confirmed pages can probe both directly. **Recommended split:** Keep both switches in `standard` mode (matching Playwright parity) and strip page-observable switches in `stealth` mode—mirroring Goodfetch's existing `standard` vs. `stealth` separation on `Runtime` and headful display.
3. **Quiet-Browser Privacy (ADR 0043) vs. Retail Chrome Fidelity & Terminating Relay Layers (ADR 0124):** Blocking unsolicited Google traffic upholds strict egress guarantees, while build-captured offline signed seeds (`--variations-test-seed-path` + `--disable-variations-seed-fetch`) address `X-Client-Data` cleanly once redistribution licensing clears. Separately, ADR 0124's terminating BoringSSL relay preserves browser HTTP/2 frames while originating its own upstream TLS ClientHello (currently omitting ML-DSA signature algorithms and `0x12e0`, tracked in `#1624` and verified in [`crates/goodfetch-collie/tests/it/relay_fingerprint.rs`](../../../../crates/goodfetch-collie/tests/it/relay_fingerprint.rs))—so TLS parity and HTTP/2 parity must be measured at their respective protocol layers.
4. **Fail-Closed Service Worker Policy Over Uniform Browser Parity (ADR 0121):** Goodfetch rightly prioritizes egress containment over cross-engine uniformity: browser-level `Fetch` interception/blocking on Chromium (zero JS injection), native pref disable (`dom.serviceWorkers.enabled = false`) on Firefox/Camoufox (refusing explicit allow requests rather than failing open), and Provenance-flagged JS stubbing only on WebKit where WIP exposes no browser switch.
5. **No Custom C++ `InputHandler` Patch Needed for Basic `screenX`/`screenY`:** Because Chromium `4a0b96d3` (2025-09-15) already calculates `PositionInScreen` via `GetViewBounds()` for mouse, wheel, touch, and emulated-touch events in Chrome 156+, Goodfetch Chromium (ADR 0035) does **not** need a custom C++ patch for basic mouse/touch screen coordinates. Input fidelity work should instead focus on headful window placement (non-zero screen origin), OOPIF coordinate transforms, realistic pointer kinematics, keystroke/IME sequences, and locale-consistent keyboard `code`/`key` mapping.
6. **Measurement Methodology & Governance Separation (ADR 0074, ADR 0018, ADR 0052, ADR 0150):** Controlled measurement on owned origins should record binary digest, driver version, channel, headless executable (`chrome` vs. `chrome-headless-shell`), display geometry, keyboard layout, profile origin, effective launch flags, and attached observers—comparing modified builds against a same-revision control build (ADR 0074; [OmniCrawl, PoPETs 2022](https://petsymposium.org/2022/files/papers/issue1/popets-2022-0012.pdf)). Engineering capabilities (fresh profiles, protocol isolation) remain strictly distinct from human-approved access allowances (ADR 0052) and private-component boundaries (ADR 0018, ADR 0150).

---

## 6. Reassessment of Prior Repository Research (Delta Since Oct–Nov 2026)

Auditing Goodfetch's codebase (revision `8422b1fd6a69`, 2026-12-05), Proving Ground fixtures, ADRs, and October research branches against live December 8, 2026 primary sources surfaces **eight concrete deltas and two actionable defects**:

| Repository Artifact | Prior Baseline (Oct–Nov 2026) | Verified Status on 2026-12-08 | Verdict & Action |
| :--- | :--- | :--- | :--- |
| **[`proving-ground/pages/access/cdp-probe.js`](../../../../proving-ground/pages/access/cdp-probe.js#L32-L43)** | Tests `Runtime.enable` solely via an own-property `Error.stack` getter (`Object.defineProperty(probe, "stack", { get })` + `console.debug(probe)`). | **CONFIRMED DEFECT (FALSE NEGATIVES):** V8 patched own `Error.stack` getters in May 2025 (`61a907540d`/`e08e973474`). On Goodfetch's pinned Chrome 156 (`156.0.8078.4`, V8 `b976f35da8`), `cdp-probe.js` silently reports no `runtime_enable` signal even when `Runtime.enable` IS active! | **Fix Proving Ground:** Add a positive-control verification test (running `cdp-probe.js` with `Runtime.enable` intentionally on) and combine protocol-level assertions with current V8 inspector probes so regressions cannot slip past silently. |
| **`origin/research/stealth-state-of-the-art`** (`cf209a4d`, 2026-10-10) | Cited "Chrome Stable 156" on Oct 10; treated Sveba's March 2026 Proxy-prototype leak as unpatched; called `rebrowser-patches` stale since May 2025 (`1.0.19`); listed `fingerprint-chromium` & `Clearcote` at 150; DataDome 2024 URL returned 403. | **SUPERSEDED / CORRECTED:** Google's Oct 6 regular desktop Stable was **Chrome 155** (`155.0.8059.39/.40`), not 156; Dec 8 regular Stable is **158** / Early Stable **159**, Firefox is **162.0**. V8 had already patched Sveba's iterator path on **2026-07-10 (`ede68f0c6b`)**, plus 8 other 2026 inspector commits. `rebrowser-patches` revived (`v1.1.0`–`v1.1.3`). `fingerprint-chromium` stalled at 150 (8–9 behind); `Clearcote` reached 151 (`v0.1.0-pre.26`, 2026-12-03); `Camoufox` is at FF 159 (`beta.44`); `BotBrowser` 159; `CloakBrowser` Pro 158. DataDome 2024 source is now readable. | Update ecosystem baselines; `fingerprint-chromium`'s stagnation at 150 reinforces ADR 0035's decision to build Goodfetch Chromium from reproducible patches on current Stable rather than shipping stale third-party binaries. |
| **`origin/research/driver-interop`** (2026-10-14, §3.3) | Reported that its Chrome 155 Proxy-prototype probe never fired with Playwright/Puppeteer attached, leaving the cause **`Unverified`**. | **RESOLVED:** V8 `ede68f0c6b` landed 2026-07-10, before Chrome 155 branched, fixing `DebugPropertyIterator::AdvanceToPrototype()`. Playwright (`1.65.2`), Puppeteer (`26.0.0`), and `chromium-bidi` (`CdpTarget.ts:316`) all still send `Runtime.enable`. | Close the §3.3 `Unverified` gap. Note also Playwright v1.61+ Node `ConnectionTransport` removes the local WebSocket-port requirement assumed in earlier ADR 0019 notes (Python still requires a URL). |
| **`origin/research/common-pitfalls`** (`9a2eebef`, 2026-10-16) | Stated no leader reaches closed shadow roots; flagged Service Worker blind spots. | **RETAINED WITH NARROWER SCOPE:** Service Worker interception gaps remain true on Firefox/WebKit; closed-root blind spots remain true for Playwright's public locators (`#23047`), while W3C WebDriver Classic (Nov 2026 draft), W3C BiDi (`includeShadowTree`), Patchright, and Goodfetch CDP (ADR 0121) natively pierce closed author roots. | Scope the closed-root limitation specifically to Playwright's stock locator APIs. |
| **[`crates/goodfetch-page/src/cdp/launch/arguments.rs`](../../../../crates/goodfetch-page/src/cdp/launch/arguments.rs#L250-L320)** & **`proving-ground/src/launch_switches.rs`** | Reconciled against Playwright `1.64.1`; takes `--disable-popup-blocking` and `--disable-ipc-flooding-protection` unconditionally; uses `--gaia-url=https://gaia.invalid`. | **TWO DELTAS:** (1) `rebrowser-patches` v1.1.2 dropped both popup and IPC switches as page-observable leaks; (2) Playwright `v1.65.2` added `SkipListAccountsWithoutGaiaCookies`, `PreconnectToSearch`, `HttpsFirstBalancedModeAutoEnable`, `AvoidCorsURLLoaderRestartOnRedirect`, and `TcpPortRandomizationWin`. | Reconcile `PLAYWRIGHT_SWITCHES` to Playwright `v1.65.2`; evaluate `SkipListAccountsWithoutGaiaCookies` for installed Chrome (ADR 0043/0056); consider stripping popup/IPC switches in `stealth` mode. |
| **[`crates/goodfetch-collie/src/pins.json`](../../../../crates/goodfetch-collie/src/pins.json)** & **[`proving-ground/src/crawl/rungs.rs`](../../../../proving-ground/src/crawl/rungs.rs#L72-L83)** | Pinned to Chrome for Testing **`156.0.8078.4`**; notes unnamed field-trial extension `0x12e0`. | **IDENTIFIED & AGING:** `0x12e0` (`4832`) is BoringSSL `TLSEXT_TYPE_server_padding`. Pin `156.0.8078.4` trails Regular Stable **158** by 2 majors (and Early Stable **159** by 3 majors, approaching/crossing ADR 0035's `notice` threshold) and lacks V8's Oct–Nov inspector hardening (`3526c24f38` through `0e847ab374`). | Document `TLSEXT_TYPE_server_padding` in `rungs.rs` and `relay_fingerprint.rs`; schedule routine pin bump from Chrome 156 to 158/159. |
| **`rnd/lab/reports/tls-fingerprint-2026-10-08.md`** & **`identity-2026-10-08.md`** | Local October JA4 and identity measurements (after fixing GREASE and `pre_shared_key` resumption bugs). | **HISTORICAL BASELINE ONLY:** Valid as local Chrome 156 fixture records; exclude OOPIF/worker traffic and cannot estimate December retail Chrome population behavior. | Re-run on owned Proving Ground when bumping the Chrome pin. |
| **Core ADRs (`0019`, `0021`, `0035`, `0043`, `0056`, `0074`, `0089`, `0121`, `0124`)** | Runtime-free direct CDP, `stealth.allow_runtime`, native FF BiDi vs. Camoufox Juggler, Chrome 144 `DevToolsActivePort`, scoped lending relay, browser-level SW & closed shadow roots, same-revision control builds, TLS relay layer split. | **VALIDATED BY DEC 2026 REALITY:** Every major architectural choice aligns with live Dec 2026 browser/WPT/V8 facts. Read ADR 0019 alongside its Nov 2026 `console`/`pageerror` opt-in amendment. *(And no custom `InputHandler` patch is needed for basic mouse/touch `PositionInScreen` thanks to Chromium `4a0b96d3`.)* | Maintain existing ADR architecture; verify Google-host `X-Client-Data` against a shipped seed-bearing binary once ADR 0043's legal review clears. |

---

## Dual-Model Cross-Audit & Reconciliation Log

This canonical chapter synthesizes two independent blind research investigations (**Arm A** and **Arm B**) cross-audited on **2026-12-08** against live primary sources (Chromium, V8, BoringSSL, Firefox, WebKit, `wpt.fyi`, Chrome Releases, Chromium Dash, GitHub release feeds, and local Goodfetch repository files).

### (a) High-Confidence Consensus Areas
Both blind arms independently converged on:
- **Sveba's March 2026 Proxy-prototype path was patched in V8 on 2026-07-10 (`ede68f0c6b`, Chromium bug `532914769`)**, modifying `DebugPropertyIterator::AdvanceToPrototype()`, and that fix is present in Chrome 158 and 159 (with the exact ordinary-object binary check remaining unexecuted in a live browser during this audit).
- **Firefox removed CDP completely in Firefox 141** and now uses native WebDriver BiDi (and Marionette); **Playwright's Firefox/Juggler and WebKit drivers cannot intercept Service Worker traffic**, justifying Goodfetch ADR 0121's backend-specific worker policy.
- **Playwright `v1.65.2` removed `--enable-automation`** (earlier in v1.64), keeps `--disable-field-trial-config`, `--disable-popup-blocking`, `--disable-ipc-flooding-protection`, and `SkipListAccountsWithoutGaiaCookies`, and defaults to `chrome-headless-shell` when no `channel` is specified.
- **Extension `0x12e0` (`4832`) is BoringSSL `TLSEXT_TYPE_server_padding`**, distinct from `0xca34` (`51764`, `TLSEXT_TYPE_trust_anchors`), and toggling `--disable-field-trial-config` mutates Chrome for Testing 156's JA4 between 18 and 17 extensions.
- **Chrome 136's default-profile remote-debugging ban** broke direct debugging of the OS default profile, while `window.chrome` vs. `chrome.runtime` and `window.cdc_*` vs. `$cdc_*` are frequently mischaracterized by legacy stealth tooling.
- **Goodfetch's core ADR architecture (`0019`, `0021`, `0035`, `0043`, `0074`, `0089`, `0121`, `0124`)** holds strongly against December 2026 browser realities, including ADR 0019's amendment for opt-in `console`/`pageerror` Runtime activation and ADR 0089's command-scoping Lent-page relay.

### (b) Discrepancies Resolved via Live Primary-Source Verification (8 Conflicts)

| # | Topic | Arm A Position | Arm B Position | Live-Verified Resolution (2026-12-08) |
| :-: | :--- | :--- | :--- | :--- |
| **1** | **Chromium CDP `screenX === clientX` (`Bug 40280325` / `input_handler.cc`)** | Claimed **STILL UNPATCHED** in Chromium `main` (citing initializer lines `554–555` and `637`); recommended a C++ patch in ADR 0035. | Claimed the assertion is **STALE**, citing Chromium commit `4a0b96d3` (2025-09-15) and Chrome 158 dispatch conversion. | **Arm B confirmed.** Verified `4a0b96d3` (`refs/heads/main@{#1515705}`) and Chromium `main` directly: `OnWidgetForDispatchMouseEvent`, `OnWidgetForDispatchWebTouchEvent`, and `EmulateTouchFromMouseEvent` overwrite the helper initializers via `ConvertWidgetPointToScreenPoint(view, point)` (`view.GetViewBounds()`). Drag dispatch still passes identical points, and `(0,0)` headless origins / OOPIFs / zoom remain distinct edges. |
| **2** | **V8 2026 Inspector Patch Set & Chrome 159 Inclusion of `0e847ab374`** | Found 7 patches (`34b199cc32` through `0e847ab374`) + `getErrorProperty()` L343 residual; claimed **`0e847ab374` (Nov 16) was live in Chrome 159**. | Found `ede68f0c6b`, `7bfc169774` (Jul 23), `3526c24f38` (Oct 27), and `6102200aa7` (Oct 29); missed 5 other 2026 fixes. | **Merged all 9 2026 commits and checked each pin (`DEPS` → V8 source).** **`0e847ab374` is ABSENT from Chrome 156, 158, and 159** (present only in Chrome 160 Beta / V8 `main`). `e270fd52ba` & `6102200aa7` entered in Chrome 159; `3526c24f38` entered in Chrome 158; `ede68f0c6b` & `7bfc169774` are in all four. |
| **3** | **Chrome Stable Baseline on 2026-12-08** | Presented `159.0.8154.59` as general Stable on Dec 8 on Windows (Linux 158 transitioning). | Separated Dec 1 Regular Stable (`158.0.8127.107/.108`), Dec 2 Early Stable (`159.0.8154.58/.59`), Dec 8 schedule, and CfT Stable (`158.0.8127.107`). | **Arm B's channel granularity confirmed.** Chromium Dash timestamps show `159.0.8154.58/.59` carried the 2026-12-02 20:41 UTC Early Stable timestamp alongside `158.0.8127.109`; Linux Stable and CfT LKGV (12:18 UTC Dec 8) both remained `158.0.8127.107`. |
| **4** | **`Runtime.enable` vs. `Console.enable` Side Effects** | Treated both domains together as triggering V8 preview side effects. | Distinguished Runtime argument previews from deprecated Console text messages. | **Arm B confirmed in `v8-console-message.cc`.** `Console::Frontend` overload (L239–264) only sends `m_message` and source metadata without invoking `wrapArguments()` / `ValueMirror` previews; preview traps belong specifically to `Runtime::Frontend` (L332+). Both replay buffered history. |
| **5** | **Safari WebDriver BiDi Status** | Cited live `wpt.fyi` `0 / 4,486` (0.0%) and concluded no runnable BiDi shipped. | Could not query `wpt.fyi` JS shell, but documented STP 254/257 BiDi command fixes and open WebKit network PRs `#83638`/`#83639`. | **Both verified and reconciled.** Live `wpt.fyi` API confirms `0 / 4,486` (417 harness-OK files with 0 passes, 26 timeouts) on Safari 257 Preview, while STP 254/257 notes and open Dec 7 WebKit PRs prove active pre-production command work. |
| **6** | **Chromium `AutomationControlled` Triggers** | Listed all 4 CLI triggers in `runtime_features.cc:338-392`. | Omitted `--remote-debugging-pipe` from prose list. | **Arm A confirmed in Chromium `main` `runtime_features.cc:338-392`.** All four triggers (`kEnableAutomation`, `kHeadless`, `kRemoteDebuggingPipe`, `kRemoteDebuggingPort == 0`) are active. |
| **7** | **Puppeteer `sourceURL` (`pptr://` vs. `pptr:`) & Playwright Trace Strings** | Used `pptr://` in places and cited `__playwright_evaluation_script__` alongside `UtilityScript`. | Verified `pptr:` scheme (`pptr:internal`) in Puppeteer 26.0.0 and historical 2020 origin of `__playwright_evaluation_script__`. | **Arm B confirmed** in `puppeteer-v26.0.0/.../util.ts:51-88` and `playwright/v1.65.2/.../crPage.ts:108`. |
| **8** | **Stealth-Build Releases (Clearcote & Camoufox)** | Cited Clearcote `v0.1.0-pre.25` (Oct 28) and Camoufox `v159.0-beta.43` (Nov 22). | Did not tabulate full stealth-fork release matrix. | **Updated via live GitHub Atom feeds (2026-12-08):** Clearcote open build is **`v0.1.0-pre.26`** (Chromium `151.0.7922.108`, 2026-12-03); Camoufox is **`v159.0-beta.44`** (2026-12-04); CloakBrowser wrapper `v0.8.0` (Pro binary 158); BotBrowser `159.0.8154.58`; `fingerprint-chromium` `150.0.7871.186`. |

### (c) Verified Single-Arm Unique Findings Integrated
- **From Arm A (verified live):** Actionable false-negative defect in [`proving-ground/pages/access/cdp-probe.js:32-43`](../../../../proving-ground/pages/access/cdp-probe.js#L32-L43); `chromium-bidi` `CdpTarget.ts:316` unconditional `Runtime.enable`; five additional 2026 V8 inspector patches (`34b199cc32`, `395be5c2f1`, `fd75eb5d67`, `e270fd52ba`, `0e847ab374`) + `getErrorProperty()` L343 non-own fallthrough; `rebrowser-patches` v1.1.0–v1.1.3 revival (`DOM.resolveNode` + PR `#135` switch drops); Chrome 144 consented remote debugging (`DevToolsActivePort`, `/json/version` 404) & Windows DBSC GA (2026-05-28); Firefox single-session BiDi limit (`Bug 1720707`); resolution of `driver-interop` §3.3's Chrome 155 `Unverified` Proxy probe; full driver & stealth-build release tables.
- **From Arm B (verified live):** Chromium `4a0b96d3` screen-coordinate fix; two additional 2026 V8 inspector commits (`7bfc169774`, `6102200aa7`); Selenium `$wdc_` / `:wdc:` TypeScript atom commit (`5a09db185ec6`, 2026-10-21); Firefox 146/161/162 BiDi conformance fixes; W3C Service Workers 2026-12-08 CRD & IETF `draft-ietf-tls-trust-anchor-ids-08` (2026-12-02); Oct 10 stealth survey's Chrome 156 vs. 155 discrepancy; observation-vs.-inference epistemology; ADR 0124 relay layer separation, ADR 0074 control-build measurement methodology, and ADR 0018/0052/0150 governance boundaries.

### (d) Remaining Open & Unverified Items
1. **Live Binary Verification of Sveba's Exact Ordinary-Object Probe & Commercial WAF Telemetry:** Source-level remediation of `DebugPropertyIterator::AdvanceToPrototype()` (`ede68f0c6b`) is verified in Chrome 156–160, and `getErrorProperty()` L343's non-own fallthrough is verified in Chrome 159 / V8 `main`. Neither Sveba's exact ordinary-object script nor commercial WAF deployments (Cloudflare, DataDome, Akamai, HUMAN, Kasada) were executed against live third-party endpoints during this source audit; real-world WAF adoption and false-positive rates remain **Unverified**.
2. **Self-Reported Stealth Claims:** Claims of passing commercial anti-bot suites in `Patchright`, `Rebrowser-Patches`, `Camoufox`, and `CloakBrowser` documentation remain *self-reported* without independent December 2026 matched-control benchmarks.
3. **Retail Chrome 159 `0x12e0` (`server_padding`) Finch Prevalence:** `0x12e0` is confirmed in BoringSSL and in Goodfetch's Chrome for Testing 156 captures, but its exact rollout fraction across retail consumer Chrome 158/159 globally—and whether JA4 classifiers weight its presence—is **Unverified**.
4. **Safari / WebKit BiDi Shipping Roadmap & Multi-Port Parity:** Open WebKit PRs `#83638`/`#83639` are proposals, not shipped releases; Apple has announced no shipping version for full Safari/iOS WebDriver BiDi or a native `ServiceWorkersEnabled` WIP switch.
5. **Input Conformance Edges Beyond `4a0b96d3`:** Drag events, multi-display setups, fractional DPR/zoom, cross-origin OOPIF coordinate transforms, and platform-specific `movementX/Y` distributions require matched experimental harnesses on owned origins rather than source reading alone.
6. **Goodfetch Build-Captured Variations Seed (`X-Client-Data`) & Camoufox Service-Worker Absence Cost:** Redistribution licensing for Google's signed variations seed (ADR 0043) and empirical impact of `dom.serviceWorkers.enabled = false` on Camoufox (ADR 0121) remain **Open Questions** pending legal review and Area 8 measurements.
7. **Future W3C WebDriver BiDi Worker & Pre-Start Pause Standardization:** Whether 2027 W3C BiDi drafts will standardize Service Worker network interception and pre-execution target pausing remains an **Open Question**.

---

## Verified Primary Sources & Bibliography

### Browser Releases, Standards & Conformance
1. [Chromium Dash Stable Releases API (Windows/macOS/Linux, queried 2026-12-08)](https://chromiumdash.appspot.com/fetch_releases?channel=Stable&platform=Windows&num=3) · [Chrome Stable (2026-12-01)](https://chromereleases.googleblog.com/2026/12/stable-channel-update-for-desktop.html) · [Chrome Early Stable (2026-12-02)](https://chromereleases.googleblog.com/2026/12/early-stable-update-for-desktop.html) · [Chrome Oct 6 Stable (155)](https://chromereleases.googleblog.com/2026/10/stable-channel-update-for-desktop_086471744.html) · [Chrome for Testing LKGV (2026-12-08)](https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json).
2. [Mozilla Product Details `firefox_versions.json` (queried 2026-12-08)](https://product-details.mozilla.org/1.0/firefox_versions.json) · [Firefox 162.0 Release Notes (2026-12-08)](https://www.firefox.com/en-US/firefox/162.0/releasenotes/) · [MDN Firefox 146](https://developer.mozilla.org/en-US/docs/Mozilla/Firefox/Releases/146) · [MDN Firefox 161](https://developer.mozilla.org/en-US/docs/Mozilla/Firefox/Releases/161) · [MDN Firefox 162](https://developer.mozilla.org/en-US/docs/Mozilla/Firefox/Releases/162).
3. [W3C WebDriver Recommendation (2018-06-05)](https://www.w3.org/TR/2018/REC-webdriver1-20180605/) · [W3C WebDriver Working Draft (2026-11-26)](https://www.w3.org/TR/2026/WD-webdriver2-20261126/) · [W3C WebDriver BiDi Working Draft (2026-11-26)](https://www.w3.org/TR/2026/WD-webdriver-bidi-20261126/).
4. [WPT `wpt.fyi` `/webdriver/tests/bidi` Aligned Experimental Runs (API queried 2026-12-08)](https://wpt.fyi/results/webdriver/tests/bidi).
5. [WHATWG DOM Standard (`Event.isTrusted`, shadowRoot)](https://dom.spec.whatwg.org/#dom-event-istrusted) · [WHATWG HTML Standard (User Activation & Declarative Shadow DOM)](https://html.spec.whatwg.org/multipage/interaction.html#tracking-user-activation) · [W3C Pointer Events Level 3 Rec (2026-06-30)](https://www.w3.org/TR/2026/REC-pointerevents3-20260630/) · [W3C UI Events `code` / `key` Recs (2025-04-22)](https://www.w3.org/TR/2025/REC-uievents-code-20250422/) · [W3C Service Workers CRD (2026-12-08)](https://www.w3.org/TR/2026/CRD-service-workers-20261208/).
6. [IETF `draft-ietf-tls-trust-anchor-ids-08` (2026-12-02)](https://datatracker.ietf.org/doc/html/draft-ietf-tls-trust-anchor-ids-08) · [BoringSSL `include/openssl/tls1.h`](https://boringssl.googlesource.com/boringssl.git/+/b7698d190a815bfe1b7af5cbea46606b2968a574/include/openssl/tls1.h).

### Engine Source Code & Verified Commits (V8, Chromium, Firefox, WebKit)
7. V8 Inspector Patches (2025–2026): [`61a907540d`](https://chromium.googlesource.com/v8/v8/+/61a907540d4c1dda4733476e54c977910f31041d), [`e08e973474`](https://chromium.googlesource.com/v8/v8/+/e08e97347454255a337dcea361808fb25ca09077), [`34b199cc32`](https://github.com/v8/v8/commit/34b199cc32), [`395be5c2f1`](https://github.com/v8/v8/commit/395be5c2f1), [`ede68f0c6b`](https://chromium.googlesource.com/v8/v8/+/ede68f0c6b6400c94e84f98d38e77a5226fcd181), [`7bfc169774`](https://chromium.googlesource.com/v8/v8/+/7bfc169774b77130c2ea366f03a3f640f571686d), [`fd75eb5d67`](https://github.com/v8/v8/commit/fd75eb5d67), [`3526c24f38`](https://chromium.googlesource.com/v8/v8/+/3526c24f389c05d4f5291756b33d81514a3dda89), [`6102200aa7`](https://chromium.googlesource.com/v8/v8/+/6102200aa727cec81b0df44f770d9066c390736f), [`e270fd52ba`](https://github.com/v8/v8/commit/e270fd52ba), [`0e847ab374`](https://github.com/v8/v8/commit/0e847ab374).
8. V8 Inspector Source (Chrome 156 / 158 / 159 / `main`): [`value-mirror.cc`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/value-mirror.cc) · [`v8-console-message.cc`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/v8-console-message.cc) · [`debug-property-iterator.cc`](https://github.com/v8/v8/blob/f2f87d7723b08e31fde6cca9148937ce907309cf/src/debug/debug-property-iterator.cc) · [`injected-script.cc`](https://raw.githubusercontent.com/v8/v8/f2f87d7723b08e31fde6cca9148937ce907309cf/src/inspector/injected-script.cc).
9. Chromium Source & Commits: [`4a0b96d3ea3b` (2025-09-15, Bug `40280325`)](https://github.com/chromium/chromium/commit/4a0b96d3ea3bc54c93e585d9b9c88330b24e32a9) · [`input_handler.cc`](https://raw.githubusercontent.com/chromium/chromium/main/content/browser/devtools/protocol/input_handler.cc) · [`runtime_features.cc`](https://raw.githubusercontent.com/chromium/chromium/main/content/child/runtime_features.cc) · [`devtools_client_impl.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/chrome/test/chromedriver/chrome/devtools_client_impl.cc#L535) · [`devtools_pipe_handler.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/content/browser/devtools/devtools_pipe_handler.cc) · [`variations_http_headers.cc`](https://github.com/chromium/chromium/blob/158.0.8127.107/components/variations/net/variations_http_headers.cc) · [`loadtimes_bindings.cc`](https://raw.githubusercontent.com/chromium/chromium/main/chrome/renderer/loadtimes_bindings.cc) · [`_api_features.json`](https://raw.githubusercontent.com/chromium/chromium/main/extensions/common/api/_api_features.json) · [Chrome 158 / 159 `DEPS`](https://github.com/chromium/chromium/blob/159.0.8154.58/DEPS).
10. Firefox & WebKit Source: [Firefox `Navigator.cpp`](https://raw.githubusercontent.com/mozilla-firefox/firefox/main/dom/base/Navigator.cpp) · [Firefox `WebDriverBiDi.sys.mjs`](https://raw.githubusercontent.com/mozilla-firefox/firefox/main/remote/webdriver-bidi/WebDriverBiDi.sys.mjs) · [Mozilla CDP Retirement (2025-06-02)](https://fxdx.dev/cdp-retirement-in-firefox/) · [WebKit `NavigatorWebDriver.cpp`](https://raw.githubusercontent.com/WebKit/WebKit/main/Source/WebCore/Modules/webdriver/NavigatorWebDriver.cpp) · [Safari Technology Preview 254](https://webkit.org/blog/18420/) & [257 (2026-11-18)](https://webkit.org/blog/18652/release-notes-for-safari-technology-preview-257/) · [WebKit PR #83638](https://github.com/WebKit/WebKit/pull/83638) & [PR #83639 (2026-12-07)](https://github.com/WebKit/WebKit/pull/83639).

### Security Research, Vendor Docs & Automation Ecosystems
11. [Sveba: "How V8 Leaks Your Headless Browser's Identity" (2026-03-29)](https://svebaa.github.io/personal/blog/cdp-fingerprinting/) · [DataDome / Antoine Vastel (2024-06-13)](https://datadome.co/threat-research/how-new-headless-chrome-the-cdp-signal-are-impacting-bot-detection/) · [Castle Retrospective (2025-08-28)](https://blog.castle.io/why-a-classic-cdp-bot-detection-signal-suddenly-stopped-working-and-nobody-noticed).
12. [Musch et al., USENIX Security 2021](https://www.usenix.org/conference/usenixsecurity21/presentation/musch) · [OmniCrawl, PoPETs 2022](https://petsymposium.org/2022/files/papers/issue1/popets-2022-0012.pdf).
13. [Chrome Removing `--headless=old` (2024-10-23)](https://developer.chrome.com/blog/removing-headless-old-from-chrome) · [Chrome 136 Remote Debugging Security Change (2025-03-17)](https://developer.chrome.com/blog/remote-debugging-port) · [Chrome 144 Consented Remote Debugging (2026)](https://developer.chrome.com/blog/chrome-devtools-mcp-debug-your-browser-session) · [App-Bound Encryption (2024-07-30)](https://security.googleblog.com/2024/07/improving-security-of-chrome-cookies-on.html) · [DBSC GA on Chrome for Windows (2026-05-28)](https://workspaceupdates.googleblog.com/2026/05/prevent-account-takeovers-with-DBSC-now-generally-available-in-the-Chrome-browser-for-Windows.html).
14. Drivers & Forks: [Playwright `v1.65.2`](https://github.com/microsoft/playwright/blob/v1.65.2/packages/playwright-core/src/server/chromium/chromiumSwitches.ts) · [Puppeteer `v26.0.0`](https://github.com/puppeteer/puppeteer/blob/puppeteer-v26.0.0/packages/puppeteer-core/src/common/util.ts) · [`chromium-bidi` `CdpTarget.ts`](https://github.com/GoogleChromeLabs/chromium-bidi/blob/main/src/bidiMapper/modules/cdp/CdpTarget.ts) · [Selenium `5a09db185ec6` (2026-10-21)](https://github.com/SeleniumHQ/selenium/commit/5a09db185ec6e1ae5e9cf56b12b3c0aa6471cf8a) · [`rebrowser-patches` `v1.1.3` & PR `#135`](https://github.com/rebrowser/rebrowser-patches/pull/135) · [Patchright `v1.64.1`](https://github.com/Kaliiiiiiiiii-Vinyzu/patchright) · [Camoufox `v159.0-beta.44`](https://github.com/daijro/camoufox) · [Clearcote `v0.1.0-pre.26`](https://github.com/clearcotelabs/clearcote-browser/releases) · [CloakBrowser `v0.8.0` / Pro 158](https://github.com/CloakHQ/CloakBrowser/releases) · [BotBrowser `159.0.8154.58`](https://github.com/botswin/BotBrowser/releases) · [`fingerprint-chromium` `150.0.7871.186`](https://github.com/adryfish/fingerprint-chromium/releases) · [Zendriver `v0.20.0`](https://github.com/cdpdriver/zendriver/releases) · [Pydoll `3.0.1`](https://github.com/autoscrape-labs/pydoll/releases) · [SeleniumBase `v4.60.1`](https://github.com/seleniumbase/SeleniumBase/releases).

### Goodfetch Repository Baselines Audited (`8422b1fd6a69`, 2026-12-05)
15. ADRs: `docs/adr/0018`, `0019`, `0021`, `0035`, `0043`, `0052`, `0056`, `0074`, `0089`, `0121`, `0124`, `0150`.
16. Implementation, Tests & Research: [`proving-ground/pages/access/cdp-probe.js`](../../../../proving-ground/pages/access/cdp-probe.js), [`proving-ground/src/crawl/rungs.rs`](../../../../proving-ground/src/crawl/rungs.rs), [`proving-ground/src/launch_switches.rs`](../../../../proving-ground/src/launch_switches.rs), [`crates/goodfetch-page/src/cdp.rs`](../../../../crates/goodfetch-page/src/cdp.rs), [`crates/goodfetch-page/src/cdp/launch/arguments.rs`](../../../../crates/goodfetch-page/src/cdp/launch/arguments.rs), [`crates/goodfetch-page/src/page_events.rs`](../../../../crates/goodfetch-page/src/page_events.rs), [`crates/goodfetch-page/src/fingerprint_method.rs`](../../../../crates/goodfetch-page/src/fingerprint_method.rs), [`crates/goodfetch-page/src/cdp/driver/service_workers.rs`](../../../../crates/goodfetch-page/src/cdp/driver/service_workers.rs), [`crates/goodfetch-collie/src/pins.json`](../../../../crates/goodfetch-collie/src/pins.json), [`crates/goodfetch-collie/tests/it/relay_fingerprint.rs`](../../../../crates/goodfetch-collie/tests/it/relay_fingerprint.rs), `origin/research/{stealth-state-of-the-art,driver-interop,common-pitfalls}`.

---

[← Wiki Index](README.md) | [← Domain 03](03-browser-fingerprinting-consistency.md) | [Domain 05 →](05-behavioral-biometrics-deception.md)
