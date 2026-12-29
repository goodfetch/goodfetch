// Unit tests for `run.borrow(page | browser)` over an in-memory transport
// (ADRs 0056, 0078, 0089, 0114): covers Playwright and Puppeteer structural
// shapes, bidirectional CDP frame relaying under `$/credit`, scoped closing
// without closing the caller's page/browser, crawler page close reporting
// `closed`, `browser_borrowed`, `borrow_requires_cdp`, and `Collie.close()`
// ending every active borrow.
import { describe, expect, onTestFinished, test } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import {
  BorrowRequiresCDPError,
  BrowserBorrowedError,
  ClosedError,
  collieErrorClasses,
  collieOperationNames,
} from "./generated/index.ts";

interface FakeCdpCommand {
  readonly method: string;
  readonly params: Readonly<Record<string, unknown>> | undefined;
}

class FakeCdpSession {
  readonly sent: FakeCdpCommand[] = [];
  detached = false;
  readonly #listeners = new Map<string, Set<(payload: unknown) => void>>();
  readonly #handler: (
    method: string,
    params: Readonly<Record<string, unknown>> | undefined,
    session: FakeCdpSession,
  ) => unknown;

  constructor(
    handler: (
      method: string,
      params: Readonly<Record<string, unknown>> | undefined,
      session: FakeCdpSession,
    ) => unknown,
  ) {
    this.#handler = handler;
  }

  async send(method: string, params?: Readonly<Record<string, unknown>>): Promise<unknown> {
    this.sent.push({ method, params });
    return await this.#handler(method, params, this);
  }

  on(event: string, listener: (payload: unknown) => void): this {
    let bucket = this.#listeners.get(event);
    if (bucket === undefined) {
      bucket = new Set();
      this.#listeners.set(event, bucket);
    }
    bucket.add(listener);
    return this;
  }

  off(event: string, listener: (payload: unknown) => void): this {
    this.#listeners.get(event)?.delete(listener);
    return this;
  }

  emit(event: string, payload: unknown): void {
    for (const listener of Array.from(this.#listeners.get(event) ?? [])) {
      listener(payload);
    }
  }

  async detach(): Promise<void> {
    this.detached = true;
  }
}

async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

function paramsOf(message: Readonly<Record<string, unknown>>): Readonly<Record<string, unknown>> {
  return isRecord(message["params"]) ? message["params"] : {};
}

function parseJsonRecord(text: string): Readonly<Record<string, unknown>> {
  const parsed: unknown = JSON.parse(text);
  if (!isRecord(parsed)) {
    throw new Error(`expected JSON object, got ${text}`);
  }
  return parsed;
}

async function openPlayedConnection(): Promise<{
  readonly engine: PlayedEngine;
  readonly connection: ClientConnection;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
    },
  });
  const connection = await opening;
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });
  return { engine, connection };
}

async function startPlayedRun(engine: PlayedEngine, connection: ClientConnection, runId = "run-1") {
  const starting = connection.start({ runId });
  const startMsg = await engine.next();
  expect(startMsg["method"]).toBe("run.start");
  engine.send({
    id: startMsg["id"],
    result: {
      run_id: runId,
      started_as: "new",
      lifecycle: "running",
      run_epoch: 1,
    },
  });
  return await starting;
}

describe("run.borrow() unit relay", () => {
  test("relays Playwright-shaped page frames under credits and ends cleanly on scoped close without closing the page", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    let pageClosed = false;
    let browserClosed = false;
    const pageLookupSession = new FakeCdpSession((method) => {
      if (method === "Target.getTargetInfo") {
        return { targetInfo: { targetId: "T-1", browserContextId: "CTX-1" } };
      }
      return {};
    });
    const attachCalls: Array<Readonly<Record<string, unknown>> | undefined> = [];
    const browserSession = new FakeCdpSession((method, params, self) => {
      if (method === "Browser.getVersion") {
        return { product: "Chrome/159.0.0.0", protocolVersion: "1.3" };
      }
      if (method === "Target.attachToTarget") {
        attachCalls.push(params);
        return { sessionId: "S-1" };
      }
      if (method === "Target.sendMessageToTarget") {
        const inner = parseJsonRecord(String(params?.["message"]));
        queueMicrotask(() => {
          self.emit("Target.receivedMessageFromTarget", {
            sessionId: String(params?.["sessionId"]),
            message: JSON.stringify({ id: inner["id"], result: { echoed: inner["method"] } }),
          });
        });
        return {};
      }
      return {};
    });

    const pwBrowser = {
      browserType: () => ({ name: () => "chromium" }),
      newBrowserCDPSession: async () => browserSession,
      close: async () => {
        browserClosed = true;
      },
    };
    const pwPage = {
      context: () => ({
        newCDPSession: async () => pageLookupSession,
        browser: () => pwBrowser,
      }),
      close: async () => {
        pageClosed = true;
      },
    };

    const borrowing = run.borrow(pwPage);

    const borrowReq = await engine.next();
    expect(borrowReq["method"]).toBe("run.borrow");
    expect(paramsOf(borrowReq)).toEqual({
      run_id: "run-1",
      browser: "chromium",
      target_id: "T-1",
      browser_context_id: "CTX-1",
    });
    const borrowId = borrowReq["id"];

    const creditFromClient = await engine.next();
    expect(creditFromClient["method"]).toBe("$/credit");
    expect(paramsOf(creditFromClient)["id"]).toBe(borrowId);

    // Engine grants client input credits and sends Browser.getVersion,
    // Target.setAutoAttach (browser-level), Target.attachToTarget, and a
    // session-scoped command.
    engine.send({ method: "$/credit", params: { id: borrowId, credits: 64 } });
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({ id: 1, method: "Browser.getVersion", params: {} }),
      },
    });
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 2,
          method: "Target.setAutoAttach",
          params: { autoAttach: true, waitForDebuggerOnStart: false, flatten: true },
        }),
      },
    });
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 3,
          method: "Target.attachToTarget",
          params: { targetId: "T-1", flatten: true },
        }),
      },
    });

    const frames: Array<Readonly<Record<string, unknown>>> = [];
    while (frames.length < 3) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame") {
        frames.push(parseJsonRecord(String(paramsOf(msg)["frame"])));
      }
    }
    expect(attachCalls).toEqual([expect.objectContaining({ targetId: "T-1", flatten: false })]);
    expect(frames).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          id: 1,
          result: { product: "Chrome/159.0.0.0", protocolVersion: "1.3" },
        }),
        expect.objectContaining({ id: 2, result: {} }),
        expect.objectContaining({ id: 3, result: { sessionId: "S-1" } }),
      ]),
    );

    // Target-level command routed via Target.sendMessageToTarget and returned with sessionId.
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({ id: 4, sessionId: "S-1", method: "Page.enable", params: {} }),
      },
    });
    let pageEnableReply: Readonly<Record<string, unknown>> | undefined;
    while (pageEnableReply === undefined) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame") {
        pageEnableReply = parseJsonRecord(String(paramsOf(msg)["frame"]));
      }
    }
    expect(pageEnableReply).toEqual({ id: 4, sessionId: "S-1", result: { echoed: "Page.enable" } });

    engine.send({
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-1",
        page_id: "page-1",
        browser_context_id: "CTX-1",
      },
    });

    const page = await borrowing;
    expect(pageLookupSession.detached).toBe(true);

    // Scoped close ends the borrow with `$/cancel` (never `page.close`), waits
    // for the engine's `BorrowEnded`, and detaches the CDP session without
    // closing the Playwright page or browser.
    const closing = page.close();
    let sawCancel = false;
    while (!sawCancel) {
      const msg = await engine.next();
      expect(msg["method"]).not.toBe("page.close");
      if (msg["method"] === "$/cancel" && paramsOf(msg)["id"] === borrowId) {
        sawCancel = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "cancelled" } });
    await closing;

    expect(pageClosed).toBe(false);
    expect(browserClosed).toBe(false);
    expect(browserSession.detached).toBe(true);
    expect(await failure(page.content())).toBeInstanceOf(ClosedError);
  });

  test("relays Puppeteer-shaped page and browser shapes and ends every borrow on connection.close()", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const browserSession = new FakeCdpSession((method) => {
      if (method === "Target.getTargetInfo") {
        return { targetInfo: { targetId: "T-P", browserContextId: "CTX-P" } };
      }
      return {};
    });
    const pageSession = new FakeCdpSession((method) => {
      if (method === "Target.getTargetInfo") {
        return { targetInfo: { targetId: "T-P", browserContextId: "CTX-P" } };
      }
      return {};
    });

    const pptrBrowser = {
      target: () => ({ createCDPSession: async () => browserSession }),
    };
    const pptrPage = {
      createCDPSession: async () => pageSession,
      browser: () => pptrBrowser,
    };

    const borrowingPage = run.borrow(pptrPage);
    const req1 = await engine.next();
    expect(req1["method"]).toBe("run.borrow");
    expect(paramsOf(req1)).toEqual({
      run_id: "run-1",
      browser: "chromium",
      target_id: "T-P",
      browser_context_id: "CTX-P",
    });
    engine.send({
      method: "$/borrow_ready",
      params: {
        id: req1["id"],
        session_id: "sess-p",
        page_id: "page-p",
        browser_context_id: "CTX-P",
      },
    });
    const page = await borrowingPage;

    // Drain initial credit notification from page borrow.
    const nextAfterPage = await engine.next();
    expect(nextAfterPage["method"]).toBe("$/credit");

    const borrowingBrowser = run.borrow(pptrBrowser);
    const req2 = await engine.next();
    expect(req2["method"]).toBe("run.borrow");
    expect(paramsOf(req2)).toEqual({
      run_id: "run-1",
      browser: "chromium",
    });
    engine.send({
      method: "$/borrow_ready",
      params: { id: req2["id"], session_id: "sess-b", browser_context_id: "CTX-DEFAULT" },
    });
    const session = await borrowingBrowser;
    expect(session).not.toBe(page.session());

    // Closing the Connection ends every active borrow and aborts the Run.
    const closingConnection = connection.close();
    const cancelled = new Set<unknown>();
    let aborted = false;
    while (cancelled.size < 2 || !aborted) {
      const msg = await engine.next();
      if (msg["method"] === "$/cancel") {
        const id = paramsOf(msg)["id"];
        cancelled.add(id);
        engine.send({ id, result: { reason: "cancelled" } });
      } else if (msg["method"] === "run.abort") {
        aborted = true;
        engine.send({
          id: msg["id"],
          result: {
            run_id: "run-1",
            lifecycle: "stopped",
            completeness: "incomplete",
          },
        });
      }
    }
    await closingConnection;
    expect(browserSession.detached).toBe(true);
  });

  test("refuses Firefox and WebKit pages with BorrowRequiresCDPError and surfaces BrowserBorrowedError", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const firefoxPage = {
      context: () => ({
        newCDPSession: async () => {
          throw new Error("CDP session is only available in Chromium");
        },
        browser: () => ({
          browserType: () => ({ name: () => "firefox" }),
          newBrowserCDPSession: async () => {
            throw new Error("CDP session is only available in Chromium");
          },
        }),
      }),
    };

    const firefoxCall = failure(run.borrow(firefoxPage));
    const firefoxReq = await engine.next();
    expect(firefoxReq["method"]).toBe("run.borrow");
    expect(paramsOf(firefoxReq)).toEqual({ run_id: "run-1", browser: "firefox" });
    engine.send({
      id: firefoxReq["id"],
      error: {
        code: -32000,
        message: "Firefox exposes no CDP",
        data: {
          code: "borrow_requires_cdp",
          group: "program",
          retryable: false,
          browser: "firefox",
          fix: "Borrow a Chromium-family browser",
        },
      },
    });
    const firefoxErr = await firefoxCall;
    expect(firefoxErr).toBeInstanceOf(BorrowRequiresCDPError);
    expect(firefoxErr).toMatchObject({ code: "borrow_requires_cdp" });

    // Second Run borrowing the same browser raises BrowserBorrowedError and detaches its CDP session.
    const secondBrowserSession = new FakeCdpSession(() => ({}));
    const secondCall = failure(
      run.borrow({
        browserType: () => ({ name: () => "chromium" }),
        newBrowserCDPSession: async () => secondBrowserSession,
      }),
    );
    const borrowReq = await engine.next();
    expect(borrowReq["method"]).toBe("run.borrow");
    engine.send({
      id: borrowReq["id"],
      error: {
        code: -32000,
        message: "already borrowed",
        data: {
          code: "browser_borrowed",
          group: "refused",
          retryable: false,
          target: "client_browser:DEFAULT",
          source: "client_browser",
          fix: "finish the Run borrowing this browser",
        },
      },
    });
    const borrowedErr = await secondCall;
    expect(borrowedErr).toBeInstanceOf(BrowserBorrowedError);
    expect(secondBrowserSession.detached).toBe(true);
  });

  test("marks borrowed Page closed when crawler closes its page", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const pageListeners = new Map<string, Set<() => void>>();
    const lookupSession = new FakeCdpSession(() => ({
      targetInfo: { targetId: "T-CLOSE", browserContextId: "CTX-1" },
    }));
    const browserSession = new FakeCdpSession(() => ({}));
    const pwPage = {
      context: () => ({
        newCDPSession: async () => lookupSession,
        browser: () => ({
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => browserSession,
        }),
      }),
      on: (event: string, listener: () => void) => {
        let bucket = pageListeners.get(event);
        if (bucket === undefined) {
          bucket = new Set();
          pageListeners.set(event, bucket);
        }
        bucket.add(listener);
      },
      off: (event: string, listener: () => void) => {
        pageListeners.get(event)?.delete(listener);
      },
    };

    const borrowing = run.borrow(pwPage);
    const req = await engine.next();
    const borrowId = req["id"];
    const credit = await engine.next();
    expect(credit["method"]).toBe("$/credit");
    engine.send({ method: "$/credit", params: { id: borrowId, credits: 64 } });
    engine.send({
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-1",
        page_id: "page-close",
        browser_context_id: "CTX-1",
      },
    });
    const page = await borrowing;

    // Simulate crawler closing its page: emits "close" on page.
    for (const listener of Array.from(pageListeners.get("close") ?? [])) {
      listener();
    }

    let sawEnd = false;
    while (!sawEnd) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame" && paramsOf(msg)["end"] === true) {
        sawEnd = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "browser_closed" } });
    await new Promise((resolve) => setImmediate(resolve));

    expect(await failure(page.content())).toBeInstanceOf(ClosedError);
    // Closing an already crawler-closed borrowed Page is idempotent.
    await page.close();
  });

  test("aborting a queued or in-flight borrow prevents late dispatch and awaits teardown", async () => {
    // 1. Queued borrow behind max_calls_in_flight=1: aborting before dispatch
    //    removes it from the queue so `run.borrow` is never sent to the engine.
    const engine = playedEngine();
    const opening = ClientConnection.open({
      transport: engine.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    const hello = await engine.next();
    expect(hello["method"]).toBe("hello");
    engine.send({
      id: hello["id"],
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.0.0",
        engine_instance: "0123456789abcdef",
        max_calls_in_flight: 1,
      },
    });
    const connection = await opening;
    onTestFinished(async () => {
      engine.end();
      await connection.close().catch(() => undefined);
    });
    const run = await startPlayedRun(engine, connection);

    // Occupy the single in-flight slot with an unanswered call.
    const blockerCall = connection.call("config.explain", {});
    const blockerMsg = await engine.next();
    expect(blockerMsg["method"]).toBe("config.explain");

    const queuedCdp = new FakeCdpSession(() => ({}));
    const queuedAbort = new AbortController();
    const queuedBorrow = failure(
      run.borrow(
        {
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => queuedCdp,
        },
        { signal: queuedAbort.signal },
      ),
    );

    // Give startBorrow time to open CDP and enqueue `run.borrow` behind blocker.
    await new Promise((resolve) => setTimeout(resolve, 25));
    const abortReason = new Error("caller aborted queued borrow");
    queuedAbort.abort(abortReason);
    expect(await queuedBorrow).toBe(abortReason);
    expect(queuedCdp.detached).toBe(true);

    // Release the blocker and make another call: the engine must NOT receive
    // the aborted `run.borrow` ahead of it.
    engine.send({ id: blockerMsg["id"], result: { keys: [] } });
    await blockerCall;

    const probeCall = connection.call("config.explain", {});
    const nextMsg = await engine.next();
    expect(nextMsg["method"]).toBe("config.explain");
    engine.send({ id: nextMsg["id"], result: { keys: [] } });
    await probeCall;

    // 2. In-flight borrow aborted during setup waits for engine BorrowEnded
    //    (so RelayedBrowserClaim is dropped) before rejecting.
    const inFlightCdp = new FakeCdpSession(() => ({}));
    const inFlightAbort = new AbortController();
    let inFlightSettled = false;
    const inFlightBorrow = failure(
      run.borrow(
        {
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => inFlightCdp,
        },
        { signal: inFlightAbort.signal },
      ),
    ).finally(() => {
      inFlightSettled = true;
    });

    const inFlightReq = await engine.next();
    expect(inFlightReq["method"]).toBe("run.borrow");
    const creditMsg = await engine.next();
    expect(creditMsg["method"]).toBe("$/credit");

    const inFlightReason = new Error("caller aborted in-flight borrow");
    inFlightAbort.abort(inFlightReason);

    const cancelMsg = await engine.next();
    expect(cancelMsg["method"]).toBe("$/cancel");
    expect(paramsOf(cancelMsg)["id"]).toBe(inFlightReq["id"]);

    // Must NOT have settled before the engine replies with BorrowEnded.
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(inFlightSettled).toBe(false);

    engine.send({ id: inFlightReq["id"], result: { reason: "cancelled" } });
    expect(await inFlightBorrow).toBe(inFlightReason);
    expect(inFlightCdp.detached).toBe(true);
  });

  test("ignores unrelated Target.detachedFromTarget, suppresses synthetic nested command acks, and maps early close to ClosedError", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const lookupSession = new FakeCdpSession(() => ({
      targetInfo: { targetId: "T-MAIN", browserContextId: "CTX-1" },
    }));
    const browserSession = new FakeCdpSession((method, params, session) => {
      if (method === "Target.attachToTarget") {
        return { sessionId: "SID-MAIN" };
      }
      if (method === "Target.sendMessageToTarget" && params !== undefined) {
        const sid = params["sessionId"];
        const rawMsg = params["message"];
        if (sid === "SID-MAIN" && typeof rawMsg === "string") {
          const inner = parseJsonRecord(rawMsg);
          if (inner["method"] === "Target.sendMessageToTarget" && isRecord(inner["params"])) {
            // Simulate Chrome answering the outer wrapper with its synthetic id,
            // plus answering the inner child command with the engine's real id.
            session.emit("Target.receivedMessageFromTarget", {
              sessionId: "SID-MAIN",
              message: JSON.stringify({ id: inner["id"], result: {} }),
            });
            const childMsg = parseJsonRecord(String(inner["params"]["message"]));
            session.emit("Target.receivedMessageFromTarget", {
              sessionId: "SID-MAIN",
              message: JSON.stringify({
                method: "Target.receivedMessageFromTarget",
                params: {
                  sessionId: inner["params"]["sessionId"],
                  message: JSON.stringify({ id: childMsg["id"], result: { ok: true } }),
                },
              }),
            });
          }
        }
      }
      return {};
    });

    const pwPage = {
      context: () => ({
        newCDPSession: async () => lookupSession,
        browser: () => ({
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => browserSession,
        }),
      }),
    };

    const borrowing = run.borrow(pwPage);
    const req = await engine.next();
    const borrowId = req["id"];
    expect((await engine.next())["method"]).toBe("$/credit");
    engine.send({ method: "$/credit", params: { id: borrowId, credits: 64 } });

    // Engine attaches to T-MAIN -> borrowedPageSessionId = "SID-MAIN".
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 1,
          method: "Target.attachToTarget",
          params: { targetId: "T-MAIN", flatten: true },
        }),
      },
    });
    const attachReplyMsg = await engine.next();
    expect(attachReplyMsg["method"]).toBe("$/borrow_frame");
    expect(parseJsonRecord(String(paramsOf(attachReplyMsg)["frame"]))).toEqual({
      id: 1,
      result: { sessionId: "SID-MAIN" },
    });
    expect((await engine.next())["method"]).toBe("$/credit");

    engine.send({
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-1",
        page_id: "page-main",
        browser_context_id: "CTX-1",
      },
    });
    const page = await borrowing;

    // 1. An unrelated CDP session (e.g., DevTools or crawler's own session) on
    //    the SAME targetId "T-MAIN" detaches: must NOT end the active borrow!
    browserSession.emit("Target.detachedFromTarget", {
      sessionId: "SID-UNRELATED",
      targetId: "T-MAIN",
    });
    const detachFwd = await engine.next();
    expect(detachFwd["method"]).toBe("$/borrow_frame");
    expect(paramsOf(detachFwd)["end"]).toBeUndefined();

    // 2. Child frame attaches under SID-MAIN, receives a nested command whose
    //    wrapper ack must NOT be forwarded as an unsolicited frame, then detaches
    //    (cleaning parentSessions).
    browserSession.emit("Target.receivedMessageFromTarget", {
      sessionId: "SID-MAIN",
      message: JSON.stringify({
        method: "Target.attachedToTarget",
        params: { sessionId: "SID-CHILD", targetInfo: { targetId: "T-CHILD" } },
      }),
    });
    expect((await engine.next())["method"]).toBe("$/borrow_frame");

    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 42,
          sessionId: "SID-CHILD",
          method: "Runtime.evaluate",
          params: { expression: "1+1" },
        }),
      },
    });

    // Only the real child reply (id: 42, sessionId: "SID-CHILD") should be
    // forwarded — NOT the synthetic wrapper ack.
    let childReplyFrame: Readonly<Record<string, unknown>> | undefined;
    let sawCredit = false;
    while (childReplyFrame === undefined || !sawCredit) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame") {
        childReplyFrame = parseJsonRecord(String(paramsOf(msg)["frame"]));
      } else if (msg["method"] === "$/credit") {
        sawCredit = true;
      }
    }
    expect(childReplyFrame["id"]).toBe(42);
    expect(childReplyFrame["sessionId"]).toBe("SID-CHILD");

    // Detach SID-CHILD inside SID-MAIN: must clean up parentSessions and NOT end borrow.
    browserSession.emit("Target.receivedMessageFromTarget", {
      sessionId: "SID-MAIN",
      message: JSON.stringify({
        method: "Target.detachedFromTarget",
        params: { sessionId: "SID-CHILD" },
      }),
    });
    const childDetach = await engine.next();
    expect(childDetach["method"]).toBe("$/borrow_frame");
    expect(paramsOf(childDetach)["end"]).toBeUndefined();

    // Now detach SID-MAIN itself -> MUST enqueue end:true!
    browserSession.emit("Target.detachedFromTarget", {
      sessionId: "SID-MAIN",
      targetId: "T-MAIN",
    });
    let sawEnd = false;
    while (!sawEnd) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame" && paramsOf(msg)["end"] === true) {
        sawEnd = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "browser_closed" } });
    await new Promise((resolve) => setImmediate(resolve));
    expect(await failure(page.content())).toBeInstanceOf(ClosedError);

    // 3. Page closing before $/borrow_ready resolves maps to ClosedError (not raw Error).
    const earlyCloseCdp = new FakeCdpSession(() => ({}));
    const earlyBorrow = failure(
      run.borrow({
        browserType: () => ({ name: () => "chromium" }),
        newBrowserCDPSession: async () => earlyCloseCdp,
      }),
    );
    const earlyReq = await engine.next();
    expect(earlyReq["method"]).toBe("run.borrow");
    expect((await engine.next())["method"]).toBe("$/credit");
    engine.send({ id: earlyReq["id"], result: { reason: "browser_closed" } });
    expect(await earlyBorrow).toBeInstanceOf(ClosedError);
    expect(earlyCloseCdp.detached).toBe(true);

    // 4. Browser without newBrowserCDPSession still checks browserType() on rawBrowser
    //    (e.g. a Firefox page whose browser lacks newBrowserCDPSession).
    const partialFirefoxBrowser: {
      browserType(): { name(): string };
      newBrowserCDPSession(): Promise<FakeCdpSession>;
    } = {
      browserType: () => ({ name: () => "firefox" }),
      newBrowserCDPSession: async () => {
        throw new Error("should not open CDP on firefox");
      },
    };
    Reflect.deleteProperty(partialFirefoxBrowser, "newBrowserCDPSession");
    const partialFirefoxPage = {
      context: () => ({
        newCDPSession: async () => {
          throw new Error("should not open CDP on firefox");
        },
        browser: () => partialFirefoxBrowser,
      }),
    };
    const partialFf = failure(run.borrow(partialFirefoxPage));
    const ffReq = await engine.next();
    expect(ffReq["method"]).toBe("run.borrow");
    expect(paramsOf(ffReq)).toEqual({ run_id: "run-1", browser: "firefox" });
    engine.send({
      id: ffReq["id"],
      error: {
        code: -32000,
        message: "Firefox exposes no CDP",
        data: {
          code: "borrow_requires_cdp",
          group: "program",
          retryable: false,
          browser: "firefox",
          fix: "Borrow a Chromium-family browser",
        },
      },
    });
    expect(await partialFf).toBeInstanceOf(BorrowRequiresCDPError);
  });

  test("ignores signal.abort() fired synchronously after $/borrow_ready before await resumes", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const abortController = new AbortController();
    const cdp = new FakeCdpSession((method) => {
      if (method === "Browser.getVersion") {
        // Fired synchronously in the same transport chunk right after
        // `$/borrow_ready` settled `readyDeferred`, BEFORE `await borrowing`
        // resumes on the microtask queue.
        abortController.abort(new Error("late abort after borrow_ready"));
      }
      return { product: "Chrome/159.0.0.0" };
    });
    const borrowing = run.borrow(
      {
        browserType: () => ({ name: () => "chromium" }),
        newBrowserCDPSession: async () => cdp,
      },
      { signal: abortController.signal },
    );

    const req = await engine.next();
    expect(req["method"]).toBe("run.borrow");
    const borrowId = req["id"];
    expect((await engine.next())["method"]).toBe("$/credit");

    // Deliver $/borrow_ready and a $/borrow_command in ONE transport chunk so
    // the command dispatches synchronously after resolveReady before the
    // microtask resuming `await readyPromise` executes.
    const readyLine = JSON.stringify({
      jsonrpc: "2.0",
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-race",
        browser_context_id: "CTX-RACE",
      },
    });
    const cmdLine = JSON.stringify({
      jsonrpc: "2.0",
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({ id: 7, method: "Browser.getVersion", params: {} }),
      },
    });
    engine.sendLine(`${readyLine}\n${cmdLine}`);

    const session = await borrowing;
    expect(abortController.signal.aborted).toBe(true);

    // Confirm the returned Session is live (not DOA) and ZERO `$/cancel` was
    // emitted for borrowId in the ready+abort microtask gap.
    const cookiesCall = session.cookies();
    let cookiesSessionId: unknown;
    let sawCancelBeforeClose = false;
    for (;;) {
      const msg = await engine.next();
      if (msg["method"] === "$/cancel") {
        sawCancelBeforeClose = true;
      }
      if (msg["method"] === "session.cookies") {
        cookiesSessionId = paramsOf(msg)["session_id"];
        engine.send({ id: msg["id"], result: { cookies: [] } });
        break;
      }
    }
    expect(sawCancelBeforeClose).toBe(false);
    expect(cookiesSessionId).toBe("sess-race");
    expect(await cookiesCall).toEqual([]);

    // Closing the returned Session cleans up cleanly.
    const closing = session.close();
    for (;;) {
      const msg = await engine.next();
      if (msg["method"] === "session.close") {
        engine.send({ id: msg["id"], result: {} });
        break;
      }
    }
    let sawCancel = false;
    while (!sawCancel) {
      const msg = await engine.next();
      if (msg["method"] === "$/cancel" && paramsOf(msg)["id"] === borrowId) {
        sawCancel = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "cancelled" } });
    await closing;
    expect(cdp.detached).toBe(true);
  });

  test("keeps authoritative first Target.attachToTarget sessionId when a second attach occurs", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const lookupSession = new FakeCdpSession(() => ({
      targetInfo: { targetId: "T-MAIN", browserContextId: "CTX-1" },
    }));
    let attachCount = 0;
    const browserSession = new FakeCdpSession((method) => {
      if (method === "Target.attachToTarget") {
        attachCount += 1;
        return { sessionId: attachCount === 1 ? "SID-MAIN" : "SID-SECOND" };
      }
      return {};
    });
    const pwPage = {
      context: () => ({
        newCDPSession: async () => lookupSession,
        browser: () => ({
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => browserSession,
        }),
      }),
    };

    const borrowing = run.borrow(pwPage);
    const req = await engine.next();
    const borrowId = req["id"];
    expect((await engine.next())["method"]).toBe("$/credit");
    engine.send({ method: "$/credit", params: { id: borrowId, credits: 64 } });

    // Early unrelated Target.attachedToTarget before engine's attach.
    browserSession.emit("Target.attachedToTarget", {
      sessionId: "SID-EARLY",
      targetInfo: { targetId: "T-MAIN" },
    });
    expect((await engine.next())["method"]).toBe("$/borrow_frame");

    // Engine's first (authoritative) Target.attachToTarget -> SID-MAIN.
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 1,
          method: "Target.attachToTarget",
          params: { targetId: "T-MAIN", flatten: true },
        }),
      },
    });
    const reply1 = await engine.next();
    expect(reply1["method"]).toBe("$/borrow_frame");
    expect(parseJsonRecord(String(paramsOf(reply1)["frame"]))).toEqual({
      id: 1,
      result: { sessionId: "SID-MAIN" },
    });
    expect((await engine.next())["method"]).toBe("$/credit");

    // Second Target.attachToTarget on T-MAIN -> SID-SECOND (must NOT overwrite).
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 2,
          method: "Target.attachToTarget",
          params: { targetId: "T-MAIN", flatten: true },
        }),
      },
    });
    const reply2 = await engine.next();
    expect(reply2["method"]).toBe("$/borrow_frame");
    expect(parseJsonRecord(String(paramsOf(reply2)["frame"]))).toEqual({
      id: 2,
      result: { sessionId: "SID-SECOND" },
    });
    expect((await engine.next())["method"]).toBe("$/credit");

    engine.send({
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-1",
        page_id: "page-main",
        browser_context_id: "CTX-1",
      },
    });
    const page = await borrowing;

    for (const [idx, sid] of ["SID-EARLY", "SID-SECOND"].entries()) {
      const marker = `T-MARKER-${idx}`;
      browserSession.emit("Target.detachedFromTarget", {
        sessionId: sid,
        targetId: "T-MAIN",
      });
      browserSession.emit("Target.targetInfoChanged", {
        targetInfo: { targetId: marker },
      });
      let sawUnexpectedEnd = false;
      for (;;) {
        const fwd = await engine.next();
        if (fwd["method"] === "$/borrow_frame") {
          if (paramsOf(fwd)["end"] === true) {
            sawUnexpectedEnd = true;
            break;
          }
          const frame = parseJsonRecord(String(paramsOf(fwd)["frame"]));
          const info = isRecord(frame["params"]) ? frame["params"]["targetInfo"] : undefined;
          if (
            frame["method"] === "Target.targetInfoChanged" &&
            isRecord(info) &&
            info["targetId"] === marker
          ) {
            break;
          }
        }
      }
      expect(sawUnexpectedEnd).toBe(false);
    }

    // Detaching authoritative SID-MAIN MUST send end:true.
    browserSession.emit("Target.detachedFromTarget", {
      sessionId: "SID-MAIN",
      targetId: "T-MAIN",
    });
    let sawEnd = false;
    while (!sawEnd) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame" && paramsOf(msg)["end"] === true) {
        sawEnd = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "browser_closed" } });
    await new Promise((resolve) => setImmediate(resolve));
    expect(await failure(page.content())).toBeInstanceOf(ClosedError);
  });

  test("ignores early unrelated Target.detachedFromTarget before engine Target.attachToTarget confirms sessionId", async () => {
    const { engine, connection } = await openPlayedConnection();
    const run = await startPlayedRun(engine, connection);

    const lookupSession = new FakeCdpSession(() => ({
      targetInfo: { targetId: "T-MAIN", browserContextId: "CTX-1" },
    }));
    const browserSession = new FakeCdpSession((method) => {
      if (method === "Target.attachToTarget") {
        return { sessionId: "SID-MAIN" };
      }
      return {};
    });
    const pwPage = {
      context: () => ({
        newCDPSession: async () => lookupSession,
        browser: () => ({
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => browserSession,
        }),
      }),
    };

    const borrowing = run.borrow(pwPage);
    const req = await engine.next();
    const borrowId = req["id"];
    expect((await engine.next())["method"]).toBe("$/credit");
    engine.send({ method: "$/credit", params: { id: borrowId, credits: 64 } });

    // Early unrelated third-party session attaches AND detaches on T-MAIN
    // BEFORE the engine sends its first Target.attachToTarget.
    browserSession.emit("Target.attachedToTarget", {
      sessionId: "SID-EARLY",
      targetInfo: { targetId: "T-MAIN" },
    });
    browserSession.emit("Target.detachedFromTarget", {
      sessionId: "SID-EARLY",
      targetId: "T-MAIN",
    });
    browserSession.emit("Target.targetInfoChanged", {
      targetInfo: { targetId: "T-MARKER-EARLY" },
    });

    let sawUnexpectedEnd = false;
    for (;;) {
      const fwd = await engine.next();
      if (fwd["method"] === "$/borrow_frame") {
        if (paramsOf(fwd)["end"] === true) {
          sawUnexpectedEnd = true;
          break;
        }
        const frame = parseJsonRecord(String(paramsOf(fwd)["frame"]));
        const info = isRecord(frame["params"]) ? frame["params"]["targetInfo"] : undefined;
        if (
          frame["method"] === "Target.targetInfoChanged" &&
          isRecord(info) &&
          info["targetId"] === "T-MARKER-EARLY"
        ) {
          break;
        }
      }
    }
    expect(sawUnexpectedEnd).toBe(false);

    // Engine now attaches authoritatively -> SID-MAIN, and completes borrow.
    engine.send({
      method: "$/borrow_command",
      params: {
        id: borrowId,
        frame: JSON.stringify({
          id: 1,
          method: "Target.attachToTarget",
          params: { targetId: "T-MAIN", flatten: true },
        }),
      },
    });
    const reply = await engine.next();
    expect(reply["method"]).toBe("$/borrow_frame");
    expect(parseJsonRecord(String(paramsOf(reply)["frame"]))).toEqual({
      id: 1,
      result: { sessionId: "SID-MAIN" },
    });
    expect((await engine.next())["method"]).toBe("$/credit");

    engine.send({
      method: "$/borrow_ready",
      params: {
        id: borrowId,
        session_id: "sess-1",
        page_id: "page-main",
        browser_context_id: "CTX-1",
      },
    });
    const page = await borrowing;

    // Detaching confirmed SID-MAIN MUST send end:true.
    browserSession.emit("Target.detachedFromTarget", {
      sessionId: "SID-MAIN",
      targetId: "T-MAIN",
    });
    let sawEnd = false;
    while (!sawEnd) {
      const msg = await engine.next();
      if (msg["method"] === "$/borrow_frame" && paramsOf(msg)["end"] === true) {
        sawEnd = true;
      }
    }
    engine.send({ id: borrowId, result: { reason: "browser_closed" } });
    await new Promise((resolve) => setImmediate(resolve));
    expect(await failure(page.content())).toBeInstanceOf(ClosedError);
  });

  test("fails fast with ClosedError when crawler closes page while run.borrow is queued", async () => {
    const engine = playedEngine();
    const opening = ClientConnection.open({
      transport: engine.transport,
      needs: "collie",
      errorClasses: collieErrorClasses,
      operationNames: collieOperationNames,
    });
    const hello = await engine.next();
    expect(hello["method"]).toBe("hello");
    engine.send({
      id: hello["id"],
      result: {
        protocol_version: "0.1",
        product: "collie",
        product_version: "0.0.0",
        engine_instance: "0123456789abcdef",
        max_calls_in_flight: 1,
      },
    });
    const connection = await opening;
    onTestFinished(async () => {
      engine.end();
      await connection.close().catch(() => undefined);
    });
    const run = await startPlayedRun(engine, connection);

    // Occupy the single in-flight slot.
    const blockerCall = connection.call("config.explain", {});
    const blockerMsg = await engine.next();
    expect(blockerMsg["method"]).toBe("config.explain");

    const pageListeners = new Map<string, Set<() => void>>();
    const lookupSession = new FakeCdpSession(() => ({
      targetInfo: { targetId: "T-QCLOSE", browserContextId: "CTX-1" },
    }));
    const browserSession = new FakeCdpSession(() => ({}));
    const pwPage = {
      context: () => ({
        newCDPSession: async () => lookupSession,
        browser: () => ({
          browserType: () => ({ name: () => "chromium" }),
          newBrowserCDPSession: async () => browserSession,
        }),
      }),
      on: (event: string, listener: () => void) => {
        let bucket = pageListeners.get(event);
        if (bucket === undefined) {
          bucket = new Set();
          pageListeners.set(event, bucket);
        }
        bucket.add(listener);
      },
      off: (event: string, listener: () => void) => {
        pageListeners.get(event)?.delete(listener);
      },
    };

    const queuedBorrow = failure(run.borrow(pwPage));
    await new Promise((resolve) => setTimeout(resolve, 25));

    // Emit crawler page close while blocker is STILL unanswered: must reject
    // promptly with ClosedError and detach CDP without waiting on blocker.
    for (const listener of Array.from(pageListeners.get("close") ?? [])) {
      listener();
    }
    expect(await queuedBorrow).toBeInstanceOf(ClosedError);
    expect(browserSession.detached).toBe(true);

    // Release blocker and run a probe call: no late `run.borrow` may dispatch.
    engine.send({ id: blockerMsg["id"], result: { keys: [] } });
    await blockerCall;

    const probeCall = connection.call("config.explain", {});
    const nextMsg = await engine.next();
    expect(nextMsg["method"]).toBe("config.explain");
    engine.send({ id: nextMsg["id"], result: { keys: [] } });
    await probeCall;
  });
});
