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
});
