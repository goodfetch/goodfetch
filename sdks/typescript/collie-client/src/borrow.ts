// Borrowing the program's own Playwright or Puppeteer page or browser over the
// SDK's JSON-RPC connection (`run.borrow()`, ADRs 0056, 0078, 0089 and 0114):
// matches Playwright and Puppeteer objects structurally so `@goodfetch/collie-client`
// never depends on a third-party automation library (G7), relays raw CDP frames
// in both directions under `$/credit` with no listening port, maps each borrowed
// browser context to one Session of the Run, never closes the caller's page or
// browser, refuses Firefox and WebKit with `borrow_requires_cdp`, and ends on
// `$/cancel`, page/browser retirement, or Run/Connection close.
import type { ClientConnection, Stream } from "./client-connection.ts";
import { isRecord, type MessageId } from "./framing.ts";
import {
  BorrowRequiresCDPError,
  ClosedError,
  SettingInvalidError,
  type PageId,
  type SessionId,
} from "./generated/index.ts";
import { runtimeMessage } from "./goodfetch-error.ts";

/** Initial `$/credit` grant for engine -> client `$/borrow_command` frames. */
const INITIAL_COMMAND_CREDITS = 64;

/** Fallback session ID when borrowing a page shape that exposes no browser-level session. */
const PAGE_ONLY_SESSION_ID = "borrowed-page-session-1";

/** CDP notification names forwarded from a browser-level CDPSession. */
const BROWSER_TARGET_EVENTS: readonly string[] = [
  "Target.attachedToTarget",
  "Target.detachedFromTarget",
  "Target.targetCreated",
  "Target.targetDestroyed",
  "Target.targetCrashed",
  "Target.targetInfoChanged",
];

/** CDP notification names forwarded when falling back to a page-only CDPSession. */
const PAGE_FALLBACK_EVENTS: readonly string[] = [
  "Page.loadEventFired",
  "Page.domContentEventFired",
  "Page.frameNavigated",
  "Page.frameStartedLoading",
  "Page.frameStoppedLoading",
  "Page.lifecycleEvent",
  "Page.javascriptDialogOpening",
  "Page.javascriptDialogClosed",
  "Runtime.executionContextCreated",
  "Runtime.executionContextDestroyed",
  "Runtime.executionContextsCleared",
  "Runtime.consoleAPICalled",
  "Fetch.requestPaused",
  "Fetch.authRequired",
  "Network.requestWillBeSent",
  "Network.responseReceived",
  "Network.loadingFinished",
  "Network.loadingFailed",
  "Target.detachedFromTarget",
];

/**
 * Minimal Chrome DevTools Protocol session shape accepted by `run.borrow()`
 * (G7: matched structurally so `@goodfetch/collie-client` never depends on
 * Playwright or Puppeteer).
 */
export interface BorrowableCDPSession {
  send(method: never, params?: never): Promise<unknown>;
  detach(): Promise<void>;
}

/** Minimal Playwright-shaped browser type descriptor (`browser.browserType()`). */
export interface BorrowableBrowserType {
  name(): string;
}

/** Minimal Playwright-shaped browser (`browser.newBrowserCDPSession()`). */
export interface BorrowablePlaywrightBrowser {
  newBrowserCDPSession(): Promise<BorrowableCDPSession>;
  browserType?(): BorrowableBrowserType;
}

/** Minimal Playwright-shaped browser context (`page.context()`). */
export interface BorrowablePlaywrightContext {
  newCDPSession(page: never): Promise<BorrowableCDPSession>;
  browser?(): BorrowablePlaywrightBrowser | null;
}

/** Minimal Playwright-shaped page (`page.context().newCDPSession(page)`). */
export interface BorrowablePlaywrightPage {
  context(): BorrowablePlaywrightContext;
}

/** Minimal Puppeteer-shaped target (`browser.target()`). */
export interface BorrowablePuppeteerTarget {
  createCDPSession(): Promise<BorrowableCDPSession>;
}

/** Minimal Puppeteer-shaped browser (`browser.target().createCDPSession()`). */
export interface BorrowablePuppeteerBrowser {
  target(): BorrowablePuppeteerTarget;
}

/** Minimal Puppeteer-shaped page (`page.createCDPSession()`). */
export interface BorrowablePuppeteerPage {
  createCDPSession(): Promise<BorrowableCDPSession>;
  browser?(): BorrowablePuppeteerBrowser;
}

/** A Playwright or Puppeteer page accepted by `run.borrow(page)` (G7). */
export type BorrowablePage = BorrowablePlaywrightPage | BorrowablePuppeteerPage;

/** A Playwright or Puppeteer browser accepted by `run.borrow(browser)` (G7). */
export type BorrowableBrowser = BorrowablePlaywrightBrowser | BorrowablePuppeteerBrowser;

/**
 * Options for `run.borrow()` (ADRs 0056, 0078, 0089, 0114).
 *
 * `borrow()` intentionally has no `exclusive` option: a page held by another
 * driver is shared by construction, and `exclusive` stays a `cdp_url`
 * declaration alone.
 */
export interface BorrowOptions {
  /** Cancels the borrow setup wait when aborted before it attaches. */
  readonly signal?: AbortSignal | undefined;
}

/** What an established `run.borrow` relay exposes to `Run`. */
export interface ActiveBorrow {
  readonly sessionId: SessionId;
  readonly pageId: PageId | undefined;
  readonly browserContextId: string;
  /** Ends the borrow cleanly via `$/cancel`, awaits engine cleanup, and detaches the CDP session. */
  end(): Promise<void>;
  /** Registers a callback fired once when the borrow ends (from either side). */
  onEnded(listener: () => void): void;
}

/** Internal runtime view of a validated event-emitting object. */
interface EventSource {
  on(event: string, listener: (payload: unknown) => void): void;
  off(event: string, listener: (payload: unknown) => void): void;
}

/** Internal runtime view of a validated CDP session. */
interface RuntimeCdpSession extends EventSource {
  send(method: string, params?: Record<string, unknown>): Promise<unknown>;
  detach(): Promise<void>;
}

interface TargetInfo {
  readonly targetId: string;
  readonly browserContextId: string | undefined;
  readonly raw: Record<string, unknown>;
}

type OutgoingBorrowFrame =
  | { readonly kind: "frame"; readonly frame: string }
  | { readonly kind: "end" };

type ParsedTarget =
  | {
      readonly kind: "playwright-page";
      readonly page: BorrowablePlaywrightPage;
      readonly context: BorrowablePlaywrightContext;
      readonly browser: BorrowablePlaywrightBrowser | undefined;
      readonly browserName: string;
    }
  | {
      readonly kind: "puppeteer-page";
      readonly page: BorrowablePuppeteerPage;
      readonly browser: BorrowablePuppeteerBrowser | undefined;
      readonly browserName: string;
    }
  | {
      readonly kind: "playwright-browser";
      readonly browser: BorrowablePlaywrightBrowser;
      readonly browserName: string;
    }
  | {
      readonly kind: "puppeteer-browser";
      readonly browser: BorrowablePuppeteerBrowser;
      readonly browserName: string;
    };

/** Adapts an unknown event-emitting target (`on`/`off`/`removeListener`) safely. */
function asEventSource(target: unknown): EventSource {
  const onFn =
    isRecord(target) && typeof target["on"] === "function"
      ? // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary validation checked `typeof target.on === "function"`.
        (target["on"] as (event: string, listener: (payload: unknown) => void) => unknown)
      : undefined;
  const offRaw =
    isRecord(target) && typeof target["off"] === "function"
      ? target["off"]
      : isRecord(target) && typeof target["removeListener"] === "function"
        ? target["removeListener"]
        : undefined;
  const offFn =
    typeof offRaw === "function"
      ? // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary validation checked `typeof offRaw === "function"`.
        (offRaw as (event: string, listener: (payload: unknown) => void) => unknown)
      : undefined;
  return {
    on(event, listener) {
      onFn?.call(target, event, listener);
    },
    off(event, listener) {
      offFn?.call(target, event, listener);
    },
  };
}

/** Validates a structural `BorrowableCDPSession` once at the boundary. */
function asRuntimeCdpSession(session: BorrowableCDPSession): RuntimeCdpSession {
  const raw: unknown = session;
  if (!isRecord(raw) || typeof raw["send"] !== "function" || typeof raw["detach"] !== "function") {
    throw new SettingInvalidError(
      runtimeMessage("the borrowed page or browser returned an object that is not a CDP session", {
        operation: "run.borrow",
        fix: "Pass a Playwright or Puppeteer Chromium Page or Browser to `run.borrow()`.",
      }),
      {
        operation: "run.borrow",
        fix: "Pass a Playwright or Puppeteer Chromium Page or Browser to `run.borrow()`.",
        details: { key: "run.borrow", layer: "run", reason: "invalid CDP session shape" },
      },
    );
  }
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary validation verified `send` and `detach` are functions.
  const sendFn = raw["send"] as (
    method: string,
    params?: Record<string, unknown>,
  ) => Promise<unknown>;
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary validation verified `detach` is a function.
  const detachFn = raw["detach"] as () => Promise<void>;
  const events = asEventSource(raw);
  return {
    send: (method, params) =>
      params === undefined ? sendFn.call(raw, method) : sendFn.call(raw, method, params),
    detach: () => detachFn.call(raw),
    on: (event, listener) => {
      events.on(event, listener);
    },
    off: (event, listener) => {
      events.off(event, listener);
    },
  };
}

function browserTypeName(browser: unknown): string {
  if (!isRecord(browser) || typeof browser["browserType"] !== "function") {
    return "chromium";
  }
  try {
    // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary check verified `browserType` is a function.
    const bt: unknown = (browser["browserType"] as () => unknown).call(browser);
    if (isRecord(bt) && typeof bt["name"] === "function") {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- boundary check verified `name` is a function.
      const name: unknown = (bt["name"] as () => unknown).call(bt);
      if (typeof name === "string" && name.trim().length > 0) {
        return name.trim().toLowerCase();
      }
    }
  } catch {
    // Fall back to chromium if browserType() is absent or throws.
  }
  return "chromium";
}

function isChromiumFamily(name: string): boolean {
  const lower = name.trim().toLowerCase();
  return (
    lower === "" ||
    lower === "chromium" ||
    lower === "chromium-headless-shell" ||
    lower === "chrome" ||
    lower === "edge" ||
    lower === "brave" ||
    lower === "msedge"
  );
}

/** Classifies `target` by shape into a Playwright or Puppeteer page or browser. */
function parseTarget(target: unknown): ParsedTarget {
  if (isRecord(target)) {
    if (typeof target["context"] === "function") {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified `context` is a function.
      const ctx: unknown = (target["context"] as () => unknown).call(target);
      if (isRecord(ctx) && typeof ctx["newCDPSession"] === "function") {
        let rawBrowser: unknown;
        let browser: BorrowablePlaywrightBrowser | undefined;
        if (typeof ctx["browser"] === "function") {
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified `browser` is a function.
          rawBrowser = (ctx["browser"] as () => unknown).call(ctx);
          if (isRecord(rawBrowser) && typeof rawBrowser["newBrowserCDPSession"] === "function") {
            // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Playwright Browser shape.
            browser = rawBrowser as unknown as BorrowablePlaywrightBrowser;
          }
        }
        return {
          kind: "playwright-page",
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Playwright Page shape.
          page: target as unknown as BorrowablePlaywrightPage,
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Playwright Context shape.
          context: ctx as unknown as BorrowablePlaywrightContext,
          browser,
          browserName: browserTypeName(rawBrowser),
        };
      }
    }
    if (typeof target["createCDPSession"] === "function") {
      let rawBrowser: unknown;
      let browser: BorrowablePuppeteerBrowser | undefined;
      if (typeof target["browser"] === "function") {
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified `browser` is a function.
        rawBrowser = (target["browser"] as () => unknown).call(target);
        if (isRecord(rawBrowser) && typeof rawBrowser["target"] === "function") {
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Puppeteer Browser shape.
          browser = rawBrowser as unknown as BorrowablePuppeteerBrowser;
        }
      }
      return {
        kind: "puppeteer-page",
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Puppeteer Page shape.
        page: target as unknown as BorrowablePuppeteerPage,
        browser,
        browserName: browserTypeName(rawBrowser),
      };
    }
    if (typeof target["newBrowserCDPSession"] === "function") {
      return {
        kind: "playwright-browser",
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Playwright Browser shape.
        browser: target as unknown as BorrowablePlaywrightBrowser,
        browserName: browserTypeName(target),
      };
    }
    if (typeof target["target"] === "function") {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified `target` is a function.
      const tgt: unknown = (target["target"] as () => unknown).call(target);
      if (isRecord(tgt) && typeof tgt["createCDPSession"] === "function") {
        return {
          kind: "puppeteer-browser",
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- verified Puppeteer Browser shape.
          browser: target as unknown as BorrowablePuppeteerBrowser,
          browserName: browserTypeName(target),
        };
      }
    }
  }
  throw new SettingInvalidError(
    runtimeMessage("`run.borrow()` requires a Playwright or Puppeteer Page or Browser", {
      operation: "run.borrow",
      fix: "Pass a Playwright Page/Browser (`context().newCDPSession` / `newBrowserCDPSession`) or a Puppeteer Page/Browser (`createCDPSession` / `target().createCDPSession`).",
    }),
    {
      operation: "run.borrow",
      fix: "Pass a Playwright Page/Browser or Puppeteer Page/Browser to `run.borrow()`.",
      details: {
        key: "run.borrow",
        layer: "run",
        reason: "value does not match BorrowablePage or BorrowableBrowser",
      },
    },
  );
}

/** Whether `error` is Playwright's non-Chromium CDP refusal (Firefox/WebKit). */
function looksLikeNonChromiumCdpError(error: unknown): boolean {
  const text = error instanceof Error ? error.message : String(error);
  return /CDP session is only available in Chromium|not supported.*CDP|Protocol.*CDP/i.test(text);
}

async function detachQuietly(session: RuntimeCdpSession | undefined): Promise<void> {
  if (session === undefined) return;
  try {
    await session.detach();
  } catch {
    // Target or browser may already have closed.
  }
}

async function readTargetInfo(session: RuntimeCdpSession): Promise<TargetInfo> {
  const raw = await session.send("Target.getTargetInfo");
  const info = isRecord(raw) && isRecord(raw["targetInfo"]) ? raw["targetInfo"] : {};
  const targetId = typeof info["targetId"] === "string" ? info["targetId"] : "";
  const browserContextId =
    typeof info["browserContextId"] === "string" && info["browserContextId"].length > 0
      ? info["browserContextId"]
      : undefined;
  return { targetId, browserContextId, raw: info };
}

function cdpErrorObject(error: unknown): { readonly code: number; readonly message: string } {
  const message = error instanceof Error ? error.message : String(error);
  const code = isRecord(error) && typeof error["code"] === "number" ? error["code"] : -32000;
  return { code, message };
}

/** Attaches `sessionId` to a raw CDP JSON frame from `Target.receivedMessageFromTarget`. */
function attachSessionId(rawMessage: string, sessionId: string): string {
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawMessage);
  } catch {
    return rawMessage;
  }
  if (!isRecord(parsed)) {
    return rawMessage;
  }
  if (
    parsed["method"] === "Target.receivedMessageFromTarget" &&
    isRecord(parsed["params"]) &&
    typeof parsed["params"]["sessionId"] === "string" &&
    typeof parsed["params"]["message"] === "string"
  ) {
    return attachSessionId(parsed["params"]["message"], parsed["params"]["sessionId"]);
  }
  return JSON.stringify({ ...parsed, sessionId });
}

interface OpenedCdp {
  readonly mode: "browser" | "page-only";
  readonly session: RuntimeCdpSession;
  readonly targetInfo: TargetInfo | undefined;
  readonly pageEvents: EventSource | undefined;
  readonly browserEvents: EventSource | undefined;
}

async function openCdpForTarget(parsed: ParsedTarget): Promise<OpenedCdp> {
  switch (parsed.kind) {
    case "playwright-page": {
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- `newCDPSession` takes `page` at runtime; signature uses `never` for contravariant assignability.
      const rawSession = await parsed.context.newCDPSession(parsed.page as never);
      const pageSession = asRuntimeCdpSession(rawSession);
      let targetInfo: TargetInfo;
      try {
        targetInfo = await readTargetInfo(pageSession);
      } catch (error) {
        await detachQuietly(pageSession);
        throw error;
      }
      if (parsed.browser !== undefined) {
        try {
          const browserSession = asRuntimeCdpSession(await parsed.browser.newBrowserCDPSession());
          await detachQuietly(pageSession);
          return {
            mode: "browser",
            session: browserSession,
            targetInfo,
            pageEvents: asEventSource(parsed.page),
            browserEvents: asEventSource(parsed.browser),
          };
        } catch {
          // Fall back to page-only session if browser-level session cannot open.
        }
      }
      return {
        mode: "page-only",
        session: pageSession,
        targetInfo,
        pageEvents: asEventSource(parsed.page),
        browserEvents: parsed.browser === undefined ? undefined : asEventSource(parsed.browser),
      };
    }
    case "puppeteer-page": {
      const pageSession = asRuntimeCdpSession(await parsed.page.createCDPSession());
      let targetInfo: TargetInfo;
      try {
        targetInfo = await readTargetInfo(pageSession);
      } catch (error) {
        await detachQuietly(pageSession);
        throw error;
      }
      if (parsed.browser !== undefined) {
        try {
          const browserTarget = parsed.browser.target();
          const browserSession = asRuntimeCdpSession(await browserTarget.createCDPSession());
          await detachQuietly(pageSession);
          return {
            mode: "browser",
            session: browserSession,
            targetInfo,
            pageEvents: asEventSource(parsed.page),
            browserEvents: asEventSource(parsed.browser),
          };
        } catch {
          // Fall back to page-only session if browser-level session cannot open.
        }
      }
      return {
        mode: "page-only",
        session: pageSession,
        targetInfo,
        pageEvents: asEventSource(parsed.page),
        browserEvents: parsed.browser === undefined ? undefined : asEventSource(parsed.browser),
      };
    }
    case "playwright-browser": {
      const browserSession = asRuntimeCdpSession(await parsed.browser.newBrowserCDPSession());
      return {
        mode: "browser",
        session: browserSession,
        targetInfo: undefined,
        pageEvents: undefined,
        browserEvents: asEventSource(parsed.browser),
      };
    }
    case "puppeteer-browser": {
      const browserSession = asRuntimeCdpSession(await parsed.browser.target().createCDPSession());
      return {
        mode: "browser",
        session: browserSession,
        targetInfo: undefined,
        pageEvents: undefined,
        browserEvents: asEventSource(parsed.browser),
      };
    }
    default: {
      const exhaustive: never = parsed;
      return exhaustive;
    }
  }
}

function closedBeforeAttachError(): ClosedError {
  return new ClosedError(
    runtimeMessage("the borrowed page or browser closed before the borrow attached", {
      operation: "run.borrow",
      fix: "Borrow an open page or browser and keep it open until `run.borrow()` resolves.",
    }),
    {
      operation: "run.borrow",
      fix: "Borrow an open page or browser and keep it open until `run.borrow()` resolves.",
    },
  );
}

/**
 * Starts `run.borrow` on `connection` for `runId` and `target`, relaying CDP
 * frames until `$/borrow_ready` arrives and keeping the relay running until
 * ended by `end()`, crawler page/browser close, or Run end.
 */
export async function startBorrow(
  connection: ClientConnection,
  runId: string,
  target: BorrowablePage | BorrowableBrowser,
  options: BorrowOptions = {},
): Promise<ActiveBorrow> {
  const { signal } = options;
  signal?.throwIfAborted();
  const parsed = parseTarget(target);

  // Non-Chromium Playwright browsers (Firefox, WebKit) expose no CDP: send the
  // engine `run.borrow` with `browser` so the engine returns its canonical
  // `borrow_requires_cdp` error (ADRs 0056 and 0089).
  if (!isChromiumFamily(parsed.browserName)) {
    const stream = connection.stream(
      "run.borrow",
      { run_id: runId, browser: parsed.browserName },
      { signal },
    );
    await stream.result;
    throw new BorrowRequiresCDPError(
      `\`run.borrow()\` requires a Chromium-family browser speaking CDP; \`${parsed.browserName}\` exposes no CDP.`,
      {
        operation: "run.borrow",
        details: {
          browser: parsed.browserName,
          fix: "Borrow a Chromium-family browser (Chrome, Edge, Brave, or Playwright Chromium), or use `cdp_url`.",
        },
      },
    );
  }

  let opened: OpenedCdp;
  try {
    opened = await openCdpForTarget(parsed);
  } catch (error) {
    if (looksLikeNonChromiumCdpError(error)) {
      const stream = connection.stream(
        "run.borrow",
        { run_id: runId, browser: "non-chromium" },
        { signal },
      );
      await stream.result;
    }
    throw error;
  }

  if (signal?.aborted === true) {
    await detachQuietly(opened.session);
    throw signal.reason;
  }

  const wireParams: Record<string, unknown> = {
    run_id: runId,
    browser: parsed.browserName,
    ...(opened.targetInfo !== undefined && opened.targetInfo.targetId.length > 0
      ? { target_id: opened.targetInfo.targetId }
      : {}),
    ...(opened.targetInfo?.browserContextId !== undefined
      ? { browser_context_id: opened.targetInfo.browserContextId }
      : {}),
  };

  let engineCredits = 0;
  const pendingFrames: OutgoingBorrowFrame[] = [];
  let relayEnded = false;
  let endFrameQueued = false;
  let cancelSent = false;
  let streamRef: Stream | undefined;
  let streamId: MessageId | undefined;
  const endListeners = new Set<() => void>();
  const cleanupCallbacks: Array<() => void> = [];
  const attachedTargets = new Map<string, string>();
  const parentSessions = new Map<string, string>();
  const syntheticNestedIds = new Set<number>();
  let nextNestedId = 1_000_000_000;
  let borrowedPageSessionId: string | undefined;
  let borrowedPageSessionConfirmed = false;
  let dispatched = false;
  const setupAbort = new AbortController();

  const notifyEnded = (): void => {
    for (const listener of Array.from(endListeners)) {
      listener();
    }
    endListeners.clear();
  };

  const cleanup = async (): Promise<void> => {
    if (relayEnded) return;
    relayEnded = true;
    for (const undo of cleanupCallbacks.splice(0)) {
      undo();
    }
    await detachQuietly(opened.session);
    notifyEnded();
  };

  let cleaningUp: Promise<void> | undefined;
  const finishCleanup = (): Promise<void> => {
    cleaningUp ??= cleanup();
    return cleaningUp;
  };

  const readyDeferred = Promise.withResolvers<{
    readonly sessionId: SessionId;
    readonly pageId: PageId | undefined;
    readonly browserContextId: string;
  }>();
  let readySettled = false;
  let detachSetupAbort: (() => void) | undefined;
  const resolveReady = (value: {
    readonly sessionId: SessionId;
    readonly pageId: PageId | undefined;
    readonly browserContextId: string;
  }): void => {
    if (!readySettled) {
      readySettled = true;
      detachSetupAbort?.();
      readyDeferred.resolve(value);
    }
  };
  const rejectReady = (error: unknown): void => {
    if (!readySettled) {
      readySettled = true;
      detachSetupAbort?.();
      readyDeferred.reject(error);
    }
  };
  const readyPromise = readyDeferred.promise;

  const drainPending = (): void => {
    const stream = streamRef;
    if (stream === undefined || streamId === undefined || relayEnded) {
      return;
    }
    while (engineCredits > 0 && pendingFrames.length > 0) {
      const next = pendingFrames.shift();
      if (next === undefined) break;
      engineCredits -= 1;
      if (next.kind === "end") {
        stream.notify?.("$/borrow_frame", { id: streamId, end: true });
      } else {
        stream.notify?.("$/borrow_frame", { id: streamId, frame: next.frame });
      }
    }
  };

  const enqueueFrame = (frame: string): void => {
    if (relayEnded || endFrameQueued) return;
    pendingFrames.push({ kind: "frame", frame });
    drainPending();
  };

  const enqueueEnd = (): void => {
    if (relayEnded || endFrameQueued) return;
    endFrameQueued = true;
    if (!dispatched && streamRef !== undefined) {
      const closed = closedBeforeAttachError();
      setupAbort.abort(closed);
      rejectReady(closed);
      return;
    }
    pendingFrames.push({ kind: "end" });
    drainPending();
  };

  const sendNestedCommand = async (targetSessionId: string, payload: string): Promise<void> => {
    const parent = parentSessions.get(targetSessionId);
    if (parent !== undefined) {
      const wrapperId = nextNestedId;
      nextNestedId += 1;
      syntheticNestedIds.add(wrapperId);
      const wrapped = JSON.stringify({
        id: wrapperId,
        method: "Target.sendMessageToTarget",
        params: { sessionId: targetSessionId, message: payload },
      });
      await sendNestedCommand(parent, wrapped);
      return;
    }
    await opened.session.send("Target.sendMessageToTarget", {
      sessionId: targetSessionId,
      message: payload,
    });
  };

  const handleBrowserCommand = async (
    cdpId: unknown,
    method: string,
    params: Record<string, unknown> | undefined,
    sessionId: string | undefined,
  ): Promise<void> => {
    if (sessionId !== undefined) {
      const rewrittenParams =
        (method === "Target.attachToTarget" || method === "Target.setAutoAttach") &&
        params !== undefined
          ? { ...params, flatten: false }
          : params;
      const inner = JSON.stringify({
        ...(cdpId === undefined ? {} : { id: cdpId }),
        method,
        params: rewrittenParams ?? {},
      });
      try {
        await sendNestedCommand(sessionId, inner);
      } catch (error) {
        if (cdpId !== undefined) {
          enqueueFrame(JSON.stringify({ id: cdpId, sessionId, error: cdpErrorObject(error) }));
        }
      }
      return;
    }

    if (method === "Target.setAutoAttach") {
      // Chromium refuses `flatten: false` at browser-level `Target.setAutoAttach`,
      // while `flatten: true` creates flat sessions unreachable via `Target.sendMessageToTarget`.
      if (cdpId !== undefined) {
        enqueueFrame(JSON.stringify({ id: cdpId, result: {} }));
      }
      return;
    }

    const effectiveParams =
      method === "Target.attachToTarget" && params !== undefined
        ? { ...params, flatten: false }
        : params;
    try {
      const result = await opened.session.send(method, effectiveParams);
      if (
        method === "Target.attachToTarget" &&
        isRecord(result) &&
        typeof result["sessionId"] === "string" &&
        params !== undefined &&
        typeof params["targetId"] === "string"
      ) {
        attachedTargets.set(result["sessionId"], params["targetId"]);
        if (!borrowedPageSessionConfirmed && params["targetId"] === opened.targetInfo?.targetId) {
          borrowedPageSessionId = result["sessionId"];
          borrowedPageSessionConfirmed = true;
        }
      }
      if (cdpId !== undefined) {
        enqueueFrame(JSON.stringify({ id: cdpId, result: result ?? {} }));
      }
    } catch (error) {
      if (cdpId !== undefined) {
        enqueueFrame(JSON.stringify({ id: cdpId, error: cdpErrorObject(error) }));
      }
    }
  };

  const handlePageOnlyCommand = async (
    cdpId: unknown,
    method: string,
    params: Record<string, unknown> | undefined,
    sessionId: string | undefined,
  ): Promise<void> => {
    const fallbackCtx = opened.targetInfo?.browserContextId ?? "borrowed-context";
    if (sessionId === undefined) {
      try {
        let result: unknown;
        if (method === "Browser.getVersion") {
          try {
            result = await opened.session.send("Browser.getVersion");
          } catch {
            result = {
              protocolVersion: "1.3",
              product: "Chrome/0.0.0.0",
              revision: "@borrowed",
              userAgent: "",
              jsVersion: "",
            };
          }
        } else if (method === "Target.getBrowserContexts") {
          result = {
            browserContextIds: [],
            defaultBrowserContextId: fallbackCtx,
          };
        } else if (method === "Target.getTargetInfo") {
          try {
            result = await opened.session.send("Target.getTargetInfo");
          } catch {
            result = { targetInfo: opened.targetInfo?.raw ?? {} };
          }
        } else if (method === "Target.setAutoAttach" || method === "Target.detachFromTarget") {
          result = {};
        } else if (method === "Target.attachToTarget") {
          borrowedPageSessionId = PAGE_ONLY_SESSION_ID;
          borrowedPageSessionConfirmed = true;
          result = { sessionId: PAGE_ONLY_SESSION_ID };
        } else {
          result = await opened.session.send(method, params);
        }
        if (cdpId !== undefined) {
          enqueueFrame(JSON.stringify({ id: cdpId, result: result ?? {} }));
        }
      } catch (error) {
        if (cdpId !== undefined) {
          enqueueFrame(JSON.stringify({ id: cdpId, error: cdpErrorObject(error) }));
        }
      }
      return;
    }

    try {
      const result = await opened.session.send(method, params);
      if (cdpId !== undefined) {
        enqueueFrame(JSON.stringify({ id: cdpId, sessionId, result: result ?? {} }));
      }
    } catch (error) {
      if (cdpId !== undefined) {
        enqueueFrame(JSON.stringify({ id: cdpId, sessionId, error: cdpErrorObject(error) }));
      }
    }
  };

  const dispatchCommand = (rawFrame: string): void => {
    let parsedFrame: unknown;
    try {
      parsedFrame = JSON.parse(rawFrame);
    } catch {
      streamRef?.grant(1);
      return;
    }
    if (!isRecord(parsedFrame) || typeof parsedFrame["method"] !== "string") {
      streamRef?.grant(1);
      return;
    }
    const cdpId = parsedFrame["id"];
    const method = parsedFrame["method"];
    const params = isRecord(parsedFrame["params"]) ? parsedFrame["params"] : undefined;
    const sessionId =
      typeof parsedFrame["sessionId"] === "string" ? parsedFrame["sessionId"] : undefined;

    const work =
      opened.mode === "browser"
        ? handleBrowserCommand(cdpId, method, params, sessionId)
        : handlePageOnlyCommand(cdpId, method, params, sessionId);
    void work.finally(() => {
      if (!relayEnded) {
        streamRef?.grant(1);
      }
    });
  };

  const registerListener = (
    source: EventSource,
    event: string,
    listener: (payload: unknown) => void,
  ): void => {
    source.on(event, listener);
    cleanupCallbacks.push(() => {
      source.off(event, listener);
    });
  };

  if (opened.mode === "browser") {
    const forwardTargetMessage = (sid: string, message: string): void => {
      try {
        const parsedMsg: unknown = JSON.parse(message);
        if (isRecord(parsedMsg)) {
          const responseId = parsedMsg["id"];
          if (
            typeof responseId === "number" &&
            parsedMsg["method"] === undefined &&
            syntheticNestedIds.delete(responseId)
          ) {
            return;
          }
          if (isRecord(parsedMsg["params"])) {
            const method = parsedMsg["method"];
            if (
              method === "Target.attachedToTarget" &&
              typeof parsedMsg["params"]["sessionId"] === "string"
            ) {
              parentSessions.set(parsedMsg["params"]["sessionId"], sid);
            } else if (
              method === "Target.detachedFromTarget" &&
              typeof parsedMsg["params"]["sessionId"] === "string"
            ) {
              parentSessions.delete(parsedMsg["params"]["sessionId"]);
            } else if (
              method === "Target.receivedMessageFromTarget" &&
              typeof parsedMsg["params"]["sessionId"] === "string" &&
              typeof parsedMsg["params"]["message"] === "string"
            ) {
              forwardTargetMessage(
                parsedMsg["params"]["sessionId"],
                parsedMsg["params"]["message"],
              );
              return;
            }
          }
        }
      } catch {
        // Non-JSON payload passed through unchanged.
      }
      enqueueFrame(attachSessionId(message, sid));
    };

    registerListener(opened.session, "Target.receivedMessageFromTarget", (payload) => {
      if (!isRecord(payload)) return;
      const sid = payload["sessionId"];
      const message = payload["message"];
      if (typeof sid !== "string" || typeof message !== "string") return;
      forwardTargetMessage(sid, message);
    });

    for (const eventName of BROWSER_TARGET_EVENTS) {
      registerListener(opened.session, eventName, (payload) => {
        enqueueFrame(JSON.stringify({ method: eventName, params: payload ?? {} }));
        if (eventName === "Target.attachedToTarget" && isRecord(payload)) {
          const sid = payload["sessionId"];
          const info = payload["targetInfo"];
          if (typeof sid === "string" && isRecord(info) && typeof info["targetId"] === "string") {
            attachedTargets.set(sid, info["targetId"]);
            if (
              !borrowedPageSessionConfirmed &&
              borrowedPageSessionId === undefined &&
              info["targetId"] === opened.targetInfo?.targetId
            ) {
              borrowedPageSessionId = sid;
            }
          }
        }
        if (eventName === "Target.detachedFromTarget" && isRecord(payload)) {
          const sid = typeof payload["sessionId"] === "string" ? payload["sessionId"] : undefined;
          const tid = typeof payload["targetId"] === "string" ? payload["targetId"] : undefined;
          if (sid !== undefined) {
            attachedTargets.delete(sid);
            parentSessions.delete(sid);
          }
          if (!borrowedPageSessionConfirmed && sid !== undefined && sid === borrowedPageSessionId) {
            borrowedPageSessionId = undefined;
          }
          const detachedBorrowed =
            opened.targetInfo !== undefined &&
            (sid !== undefined
              ? borrowedPageSessionConfirmed && sid === borrowedPageSessionId
              : tid !== undefined && tid === opened.targetInfo.targetId);
          if (detachedBorrowed) {
            borrowedPageSessionId = undefined;
            enqueueEnd();
          }
        }
      });
    }
  } else {
    for (const eventName of PAGE_FALLBACK_EVENTS) {
      registerListener(opened.session, eventName, (payload) => {
        enqueueFrame(
          JSON.stringify({
            method: eventName,
            sessionId: PAGE_ONLY_SESSION_ID,
            params: payload ?? {},
          }),
        );
      });
    }
  }

  if (opened.pageEvents !== undefined) {
    registerListener(opened.pageEvents, "close", () => {
      if (borrowedPageSessionId !== undefined && opened.targetInfo !== undefined) {
        const sid = borrowedPageSessionId;
        borrowedPageSessionId = undefined;
        enqueueFrame(
          JSON.stringify({
            method: "Target.detachedFromTarget",
            params: { sessionId: sid, targetId: opened.targetInfo.targetId },
          }),
        );
      }
      enqueueEnd();
    });
  }
  if (opened.browserEvents !== undefined) {
    registerListener(opened.browserEvents, "disconnected", () => {
      enqueueEnd();
    });
  }

  if (endFrameQueued) {
    await finishCleanup();
    throw closedBeforeAttachError();
  }

  const stream = connection.stream("run.borrow", wireParams, {
    signal: setupAbort.signal,
    onDispatch: () => {
      dispatched = true;
    },
    notified: (method, rawParams) => {
      if (!isRecord(rawParams)) return;
      if (method === "$/credit") {
        const granted = rawParams["credits"];
        if (typeof granted === "number" && granted > 0) {
          engineCredits += granted;
          drainPending();
        }
        return;
      }
      if (method === "$/borrow_command") {
        const frame = rawParams["frame"];
        if (typeof frame === "string") {
          dispatchCommand(frame);
        }
        return;
      }
      if (method === "$/borrow_ready") {
        const sessionId = rawParams["session_id"];
        const pageId = rawParams["page_id"];
        const browserContextId = rawParams["browser_context_id"];
        if (typeof sessionId === "string" && typeof browserContextId === "string") {
          resolveReady({
            sessionId,
            pageId: typeof pageId === "string" ? pageId : undefined,
            browserContextId,
          });
        }
      }
    },
  });
  streamRef = stream;
  streamId = stream.id;
  stream.grant(INITIAL_COMMAND_CREDITS);

  const streamSettled = stream.result.then(
    async () => {
      await finishCleanup();
      if (!readySettled) {
        rejectReady(closedBeforeAttachError());
      }
      return undefined;
    },
    async (error: unknown) => {
      await finishCleanup();
      rejectReady(error);
      return undefined;
    },
  );
  // Prevent unhandled rejection when failure happens after `readyPromise` settled.
  void streamSettled.catch(() => undefined);

  const onSetupAbort = (): void => {
    if (readySettled) return;
    if (!dispatched) {
      // Queued behind `max_calls_in_flight` or `hello`: aborting the stream
      // removes it from the channel queue unsent so it can never dispatch late.
      setupAbort.abort(signal?.reason);
    } else if (!cancelSent && !relayEnded && streamId !== undefined) {
      // Already sent to the engine: send `$/cancel` without detaching the
      // channel waiter so `streamSettled` waits for the engine's `BorrowEnded`
      // reply (which drops `RelayedBrowserClaim`).
      cancelSent = true;
      stream.notify?.("$/cancel", { id: streamId });
    }
    rejectReady(signal?.reason);
  };
  if (signal !== undefined && !readySettled) {
    signal.addEventListener("abort", onSetupAbort, { once: true });
    detachSetupAbort = () => {
      signal.removeEventListener("abort", onSetupAbort);
    };
    if (signal.aborted) {
      onSetupAbort();
    }
  }

  let ready: {
    readonly sessionId: SessionId;
    readonly pageId: PageId | undefined;
    readonly browserContextId: string;
  };
  try {
    ready = await readyPromise;
  } catch (error) {
    detachSetupAbort?.();
    if (!dispatched) {
      setupAbort.abort(error);
    } else if (!cancelSent && !relayEnded && streamId !== undefined) {
      cancelSent = true;
      stream.notify?.("$/cancel", { id: streamId });
    }
    await streamSettled;
    await finishCleanup();
    throw error;
  }
  detachSetupAbort?.();

  let ending: Promise<void> | undefined;
  return {
    sessionId: ready.sessionId,
    pageId: ready.pageId,
    browserContextId: ready.browserContextId,
    end(): Promise<void> {
      ending ??= (async () => {
        if (!cancelSent && !relayEnded && streamId !== undefined) {
          cancelSent = true;
          stream.notify?.("$/cancel", { id: streamId });
        }
        await streamSettled;
        await finishCleanup();
      })();
      return ending;
    },
    onEnded(listener: () => void): void {
      if (relayEnded) {
        listener();
      } else {
        endListeners.add(listener);
      }
    },
  };
}
