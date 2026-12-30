// Unit tests for page waiters (ADRs 0080 and 0081): URL matcher and count
// conversion, synchronous wire arming before the trigger call, `Exchange`
// wrapping, `waitForEvent` predicates/timeouts/signals/close-order, and the
// `waitForTimeout` runtime `RemovedError` tombstone.
import { describe, expect, onTestFinished, test, vi } from "vitest";
import { playedEngine, type PlayedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection } from "./client-connection.ts";
import {
  DeadlineExceededError,
  PatternUnsupportedError,
  RemovedError,
  SettingInvalidError,
} from "./generated/errors.ts";
import { collieErrorClasses, collieOperationNames, Page, WebSocket } from "./generated/index.ts";
import { Exchange, Response } from "./response.ts";
import { countOnWire, urlMatcherOnWire } from "./waiters.ts";

/** Opens a Connection, starts a Run, and opens one Page against `playedEngine`. */
async function openPage(
  timeouts: readonly {
    readonly key: string;
    readonly value: number | null;
    readonly layer: string;
  }[] = [],
): Promise<{
  readonly engine: PlayedEngine;
  readonly connection: ClientConnection;
  readonly page: Page;
}> {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });

  const hello = await engine.next();
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "eng-waiters",
      timeouts,
    },
  });
  const connection = await opening;
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });

  const starting = connection.start();
  const startReq = await engine.next();
  engine.send({
    id: startReq["id"],
    result: {
      run_id: "run-1",
      lifecycle: "running",
      outcome: "new",
    },
  });
  const run = await starting;

  const openingPage = run.newPage();
  const pageReq = await engine.next();
  engine.send({
    id: pageReq["id"],
    result: {
      page_id: "page-1",
      session_id: "sess-1",
    },
  });
  const page = await openingPage;
  return { engine, connection, page };
}

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

function sampleExchange(url: string): Record<string, unknown> {
  return {
    request: {
      request_id: "req-1",
      url,
      method: "POST",
      headers: { "content-type": "application/json" },
      resource_type: "fetch",
      is_navigation_request: false,
      redirect_chain: [],
    },
    response: {
      request_id: "req-1",
      url,
      status: 201,
      status_text: "Created",
      headers: { "content-type": "application/json" },
      from_service_worker: false,
      redirect_chain: [],
    },
  };
}

describe("urlMatcherOnWire and countOnWire", () => {
  test("converts glob strings, RegExp, and explicit UrlMatcher values", () => {
    expect(urlMatcherOnWire("**/api/items")).toEqual({ kind: "glob", pattern: "**/api/items" });
    expect(urlMatcherOnWire(/\/api\/\d+/i)).toEqual({
      kind: "regex",
      pattern: "(?i:\\/api\\/(?-u:\\d)+)".replace(/\\\//g, "/"),
    });
    expect(urlMatcherOnWire({ kind: "regex", pattern: "^https://example\\.com" })).toEqual({
      kind: "regex",
      pattern: "^https://example\\.com",
    });
    expect(() => urlMatcherOnWire(/(?=lookahead)/)).toThrow(PatternUnsupportedError);
  });

  test("converts exact integer counts (including 0) and explicit bounds", () => {
    expect(countOnWire(0)).toEqual({ min: 0, max: 0 });
    expect(countOnWire(3)).toEqual({ min: 3, max: 3 });
    expect(countOnWire({ min: 2, max: 5 })).toEqual({ min: 2, max: 5 });
    expect(countOnWire({ min: 1 })).toEqual({ min: 1 });
  });
});

describe("page and locator waiters", () => {
  test("waitForResponse arms on wire before a subsequent click and returns Exchange", async () => {
    const { engine, page } = await openPage();

    const waiting = page.waitForResponse("**/submit", { timeout: 5_000 });
    const clicking = page.locator("#submit").click();

    const first = await engine.next();
    const second = await engine.next();

    expect(first["method"]).toBe("page.wait_for_response");
    expect(first["params"]).toEqual({
      page_id: "page-1",
      url: { kind: "glob", pattern: "**/submit" },
      timeout: 5_000,
    });
    expect(second["method"]).toBe("locator.click");

    engine.send({ id: second["id"], result: {} });
    engine.send({ id: first["id"], result: sampleExchange("https://example.test/submit") });

    await clicking;
    const exchange = await waiting;
    expect(exchange).toBeInstanceOf(Exchange);
    expect(exchange.request.url).toBe("https://example.test/submit");
    expect(exchange.request.method).toBe("POST");
    expect(exchange.response).toBeInstanceOf(Response);
    expect(exchange.response.status()).toBe(201);
    expect(exchange.response.ok()).toBe(true);
  });

  test("waitForLoadState, waitForURL, waitForRequestFinished, and waitForCount encode promoted inputs", async () => {
    const { engine, page } = await openPage();

    const loadState = page.waitForLoadState("networkidle", { timeout: null });
    const reqLoad = await engine.next();
    expect(reqLoad["method"]).toBe("page.wait_for_load_state");
    expect(reqLoad["params"]).toEqual({
      page_id: "page-1",
      state: "networkidle",
      timeout: null,
    });
    engine.send({ id: reqLoad["id"], result: {} });
    await loadState;

    const urlWait = page.waitForURL(/\/done$/, { waitUntil: "domcontentloaded" });
    const reqUrl = await engine.next();
    expect(reqUrl["method"]).toBe("page.wait_for_url");
    expect(reqUrl["params"]).toEqual({
      page_id: "page-1",
      url: { kind: "regex", pattern: "/done$" },
      wait_until: "domcontentloaded",
    });
    engine.send({ id: reqUrl["id"], result: {} });
    await urlWait;

    const finishedWait = page.waitForRequestFinished();
    const reqFin = await engine.next();
    expect(reqFin["method"]).toBe("page.wait_for_request_finished");
    expect(reqFin["params"]).toEqual({ page_id: "page-1" });
    engine.send({ id: reqFin["id"], result: sampleExchange("https://example.test/data") });
    const finished = await finishedWait;
    expect(finished).toBeInstanceOf(Exchange);
    expect(finished.response.url()).toBe("https://example.test/data");

    const countExact = page.locator("li").waitForCount(4);
    const reqCount = await engine.next();
    expect(reqCount["method"]).toBe("locator.wait_for_count");
    expect(reqCount["params"]).toEqual({
      locator: { page_id: "page-1", selector: "li" },
      count: { min: 4, max: 4 },
    });
    engine.send({ id: reqCount["id"], result: { count: 4 } });
    expect(await countExact).toBe(4);

    const countRange = page.locator("li").waitForCount({ min: 2, max: 6 });
    const reqRange = await engine.next();
    expect(reqRange["params"]).toEqual({
      locator: { page_id: "page-1", selector: "li" },
      count: { min: 2, max: 6 },
    });
    engine.send({ id: reqRange["id"], result: { count: 3 } });
    expect(await countRange).toBe(3);

    const waitVisible = page.locator("#ready").waitFor({ state: "attached" });
    const reqVisible = await engine.next();
    expect(reqVisible["method"]).toBe("locator.wait_for");
    expect(reqVisible["params"]).toEqual({
      locator: { page_id: "page-1", selector: "#ready" },
      state: "attached",
    });
    engine.send({ id: reqVisible["id"], result: {} });
    await waitVisible;
  });

  test("waitForEvent arms page.on synchronously, filters via predicate, and cancels on match", async () => {
    const { engine, page } = await openPage();

    const waiting = page.waitForEvent("console", {
      predicate: async (msg) => {
        await Promise.resolve();
        return msg.text === "ready";
      },
    });
    const clicking = page.locator("#go").click();

    const onReq = await engine.next();
    const creditNote = await engine.next();
    const clickReq = await engine.next();

    expect(onReq["method"]).toBe("page.on");
    expect(onReq["params"]).toEqual({ page_id: "page-1", event: "console" });
    expect(creditNote["method"]).toBe("$/credit");
    expect(clickReq["method"]).toBe("locator.click");

    engine.send({ id: clickReq["id"], result: {} });
    await clicking;

    engine.send({
      method: "$/events",
      params: {
        id: onReq["id"],
        events: [
          { position: 1, event: "page.console", data: { type: "log", text: "ignored" } },
          { position: 2, event: "page.console", data: { type: "info", text: "ready" } },
        ],
      },
    });

    const matched = await waiting;
    expect(matched).toEqual({ type: "info", text: "ready" });

    const cancelNote = await engine.next();
    expect(cancelNote["method"]).toBe("$/cancel");
    expect(cancelNote["params"]).toEqual({ id: onReq["id"] });
  });

  test("waitForEvent resolves page.close even when page.on answers right after $/events", async () => {
    const { engine, page } = await openPage();

    const waiting = page.waitForEvent("close");
    const onReq = await engine.next();
    await engine.next(); // $/credit

    engine.send({
      method: "$/events",
      params: {
        id: onReq["id"],
        events: [{ position: 1, event: "page.close", data: { page_id: "page-1" } }],
      },
    });
    engine.send({ id: onReq["id"], result: {} });

    const fired = await waiting;
    expect(fired).toEqual({ pageId: "page-1" });
  });

  test("waitForEvent opens a live WebSocket handle that delivers frames and cancels page.on on close", async () => {
    const { engine, page } = await openPage();

    const waiting = page.waitForEvent("websocket", {
      predicate: (socket) => socket.url.endsWith("/live"),
    });
    const onReq = await engine.next();
    await engine.next(); // $/credit

    // Emit a rejected socket, then the matched socket with a same-batch frame.
    engine.send({
      method: "$/events",
      params: {
        id: onReq["id"],
        events: [
          {
            position: 1,
            event: "page.web_socket",
            data: { page_id: "page-1", web_socket_id: "ws-skip", url: "wss://example.test/other" },
          },
          {
            position: 2,
            event: "web_socket.frame_received",
            data: { web_socket_id: "ws-skip", payload: "ignored" },
          },
          {
            position: 3,
            event: "page.web_socket",
            data: { page_id: "page-1", web_socket_id: "ws-1", url: "wss://example.test/live" },
          },
          {
            position: 4,
            event: "web_socket.frame_received",
            data: { web_socket_id: "ws-1", payload: "hello-1" },
          },
        ],
      },
    });

    const ws = await waiting;
    expect(ws).toBeInstanceOf(WebSocket);
    expect(ws.url).toBe("wss://example.test/live");

    const received: string[] = [];
    const sent: string[] = [];
    let closed = false;
    ws.on("framereceived", (frame) => {
      received.push(frame.payload);
    });
    ws.on("framesent", (frame) => {
      sent.push(frame.payload);
    });
    ws.on("close", () => {
      closed = true;
    });

    // Must not cancel `page.on` while the matched WebSocket is still live.
    await Promise.resolve();
    await Promise.resolve();
    expect(engine.written.some((msg) => msg["method"] === "$/cancel")).toBe(false);

    // Subsequent events (including an unrelated socket) deliver only ws-1's events.
    engine.send({
      method: "$/events",
      params: {
        id: onReq["id"],
        events: [
          {
            position: 5,
            event: "page.web_socket",
            data: { page_id: "page-1", web_socket_id: "ws-2", url: "wss://example.test/later" },
          },
          {
            position: 6,
            event: "web_socket.frame_received",
            data: { web_socket_id: "ws-2", payload: "wrong-socket" },
          },
          {
            position: 7,
            event: "web_socket.frame_sent",
            data: { web_socket_id: "ws-1", payload: "ping" },
          },
          {
            position: 8,
            event: "web_socket.frame_received",
            data: { web_socket_id: "ws-1", payload: "pong" },
          },
          {
            position: 9,
            event: "web_socket.close",
            data: { web_socket_id: "ws-1" },
          },
        ],
      },
    });

    // Event 8 triggers a credit regrant (REGRANT = 8), then event 9 (close) cancels `page.on`.
    const regrantNote = await engine.next();
    expect(regrantNote["method"]).toBe("$/credit");
    const cancelNote = await engine.next();
    expect(cancelNote["method"]).toBe("$/cancel");
    expect(cancelNote["params"]).toEqual({ id: onReq["id"] });
    expect(received).toEqual(["hello-1", "pong"]);
    expect(sent).toEqual(["ping"]);
    expect(closed).toBe(true);
  });

  test("Promise.all arms waitForResponse before the trigger click", async () => {
    const { engine, page } = await openPage();

    const both = Promise.all([page.waitForResponse("**/submit"), page.locator("#submit").click()]);
    const first = await engine.next();
    const second = await engine.next();
    expect(first["method"]).toBe("page.wait_for_response");
    expect(second["method"]).toBe("locator.click");

    engine.send({ id: second["id"], result: {} });
    engine.send({ id: first["id"], result: sampleExchange("https://example.test/submit") });

    const [exchange] = await both;
    expect(exchange).toBeInstanceOf(Exchange);
    expect(exchange.response.status()).toBe(201);
  });

  test("waitForEvent rejects cleanly when an event payload fails to build", async () => {
    const { engine, page } = await openPage();

    const waiting = failure(page.waitForEvent("websocket"));
    const onReq = await engine.next();
    await engine.next(); // $/credit

    engine.send({
      method: "$/events",
      params: {
        id: onReq["id"],
        events: [{ position: 1, event: "page.web_socket", data: null }],
      },
    });

    const err = await waiting;
    expect(err).toBeInstanceOf(TypeError);
    const cancelNote = await engine.next();
    expect(cancelNote["method"]).toBe("$/cancel");
  });

  test("waitForEvent rejects with signal.reason on abort, DeadlineExceededError on timeout, and SettingInvalidError on 0", async () => {
    const { engine, page } = await openPage();

    const zero = await failure(page.waitForEvent("console", { timeout: 0 }));
    expect(zero).toBeInstanceOf(SettingInvalidError);
    expect(zero).toMatchObject({
      code: "setting_invalid",
      limit: { key: "timeout.wait", value: 0 },
    });

    const controller = new AbortController();
    const reason = new Error("caller aborted event wait");
    const abortedWait = failure(page.waitForEvent("console", { signal: controller.signal }));
    const onReq = await engine.next();
    await engine.next(); // $/credit
    controller.abort(reason);
    expect(await abortedWait).toBe(reason);
    const cancelNote = await engine.next();
    expect(cancelNote["method"]).toBe("$/cancel");
    expect(cancelNote["params"]).toEqual({ id: onReq["id"] });

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const timedWait = failure(page.waitForEvent("console", { timeout: 50 }));
      const timedReq = await engine.next();
      await engine.next(); // $/credit
      await vi.advanceTimersByTimeAsync(50);
      const err = await timedWait;
      expect(err).toBeInstanceOf(DeadlineExceededError);
      expect(err).toMatchObject({
        code: "deadline_exceeded",
        limit: { key: "timeout.wait", value: 50, layer: "run", origin: "argument" },
        details: { waited_for: "page.console" },
      });
      const timedCancel = await engine.next();
      expect(timedCancel["method"]).toBe("$/cancel");
      expect(timedCancel["params"]).toEqual({ id: timedReq["id"] });
    } finally {
      vi.useRealTimers();
    }
  });

  test("waitForTimeout tombstone rejects with RemovedError and sends nothing", async () => {
    const { engine, page } = await openPage();
    const writtenBefore = engine.written.length;

    const untyped: { waitForTimeout(ms: number): Promise<never> } = page;
    // oxlint-disable-next-line no-restricted-properties -- runtime proof of the `waitForTimeout` tombstone (ADR 0080).
    const error = await failure(untyped.waitForTimeout(100));

    expect(error).toBeInstanceOf(RemovedError);
    expect(error).toMatchObject({
      code: "removed",
      group: "program",
      retryable: false,
      fix: expect.stringMatching(/waitForResponse.*setTimeout/s),
    });
    expect(engine.written).toHaveLength(writtenBefore);
  });
});
