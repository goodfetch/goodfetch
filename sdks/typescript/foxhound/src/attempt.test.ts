// Direct unit tests for the extracted `@goodfetch/foxhound` attempt and Hook
// runner module (Spec #5188 / #5191): drives `AttemptRunner` and
// `ActiveAttempts` through their injectable seam without constructing a full
// `CrawlRun` or `Foxhound` Connection.
import {
  CallCancelledError,
  ClosedError,
  HookFailedError,
  ProgramError,
  type KeyValueStore,
  type Page,
  type Response,
} from "@goodfetch/collie-client";
import type { Caller, PageResponse } from "@goodfetch/collie-client/generated";
import type { ClientConnection, Sequence } from "@goodfetch/collie-client/runtime";
import { describe, expect, test } from "vitest";
import { z } from "zod";
import { ActiveAttempts, AttemptRunner, type AttemptHandles } from "./attempt.ts";
import { Crawl } from "./crawl.ts";
import type { CrawlReadHost } from "./crawl-reads.ts";
import {
  AttemptEndedError,
  HandlerFailedError,
  ResponsesNotKeptError,
  RetryRequestedError,
} from "./generated/errors.ts";
import type {
  CrawlHookHandleParams,
  CrawlRequestHandleParams,
  Enqueued,
  FoxhoundOperationTypes,
} from "./generated/index.ts";

interface RecordedCall {
  readonly operation: string;
  readonly params: unknown;
  readonly signal: AbortSignal | undefined;
}

interface RecordedHandles {
  readonly pages: Array<{
    readonly pageId: string;
    readonly sessionId: string;
    readonly signal: AbortSignal;
    readonly attempt: { readonly crawlRequestId: string; readonly leaseEpoch: number };
  }>;
  readonly responses: Array<{
    readonly pageId: string;
    readonly sessionId: string;
    readonly signal: AbortSignal;
    readonly response: PageResponse;
  }>;
  readonly stores: Array<{
    readonly attempt: { readonly crawlRequestId: string; readonly leaseEpoch: number };
    readonly signal: AbortSignal;
  }>;
}

function captureError(fn: () => unknown): unknown {
  try {
    fn();
  } catch (error) {
    return error;
  }
  return undefined;
}

async function captureRejection(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  return undefined;
}

function expectInstance<T extends object>(
  value: unknown,
  ctor: abstract new (...args: never[]) => T,
): T {
  expect(value).toBeInstanceOf(ctor);
  if (!(value instanceof ctor)) {
    throw new Error(`Expected instance of ${ctor.name}`);
  }
  return value;
}

function makeFakeHost(
  onCall?: (operation: string, params: unknown, signal: AbortSignal | undefined) => unknown,
): {
  readonly crawlHost: CrawlReadHost;
  readonly calls: RecordedCall[];
} {
  const recorded: RecordedCall[] = [];
  const calls: Caller<FoxhoundOperationTypes> = {
    call: async (operation, params, options) => {
      options?.signal?.throwIfAborted();
      recorded.push({ operation, params, signal: options?.signal });
      const result = onCall ? onCall(operation, params, options?.signal) : {};
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- test stand-in returns the canned reply for the recorded operation.
      return result as never;
    },
  };
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- minimal stand-in satisfies `CrawlReadHost.connection` without opening a transport.
  const connection = { project: () => undefined } as unknown as ClientConnection;
  return { crawlHost: { connection, calls }, calls: recorded };
}

function makeFakeHandles(): {
  readonly handles: AttemptHandles;
  readonly recorded: RecordedHandles;
} {
  const recorded: RecordedHandles = { pages: [], responses: [], stores: [] };
  const handles: AttemptHandles = {
    pageOf: (pageId, sessionId, signal, attempt) => {
      recorded.pages.push({ pageId, sessionId, signal, attempt });
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- stand-in `Page` identity token for direct runner tests.
      return { __pageId: pageId, __sessionId: sessionId } as unknown as Page;
    },
    responseOf: (pageId, sessionId, signal, response) => {
      recorded.responses.push({ pageId, sessionId, signal, response });
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- stand-in `Response` identity token for direct runner tests.
      return {
        __pageId: pageId,
        __sessionId: sessionId,
        status: () => response.status,
        url: () => response.url,
      } as unknown as Response;
    },
    keyValueStoreOf: (attempt, signal) => {
      recorded.stores.push({ attempt, signal });
      // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- stand-in `KeyValueStore` identity token for direct runner tests.
      return { __attempt: attempt } as unknown as KeyValueStore;
    },
  };
  return { handles, recorded };
}

function makeHandlerRequest(
  overrides: Partial<CrawlRequestHandleParams> = {},
): CrawlRequestHandleParams {
  return {
    runId: "run-direct",
    crawlRequest: {
      id: "req-1",
      url: "https://shop.test/item/1",
      label: "page",
      method: "GET",
      headers: {},
      depth: 2,
    },
    attempt: 1,
    leaseEpoch: 3,
    pageId: "page-1",
    session: { id: "sess-1", proxyTier: "none", revalidate: false },
    tier: "http",
    response: {
      url: "https://shop.test/item/1",
      status: 200,
      statusText: "OK",
      headers: {},
      requestId: "net-1",
      fromServiceWorker: false,
    },
    ...overrides,
  };
}

function makeHookRequest(
  stage: CrawlHookHandleParams["stage"],
  hook: string,
  overrides: Partial<CrawlHookHandleParams> = {},
): CrawlHookHandleParams {
  return {
    runId: "run-direct",
    hook,
    stage,
    crawlRequest: {
      id: "req-hook-1",
      url: "https://shop.test/item/1",
      label: "page",
      method: "GET",
      headers: {},
      depth: 1,
    },
    attempt: 2,
    leaseEpoch: 4,
    tier: "http",
    ...overrides,
  };
}

function endedReason(error: unknown): string | undefined {
  if (!(error instanceof AttemptEndedError)) return undefined;
  return typeof error.details?.reason === "string" ? error.details.reason : undefined;
}

describe("AttemptRunner direct seam — handler attempts", () => {
  test("handles normal return, decodes payload, delegates seeds, aborts with returned, and enforces post-close attempt_ended", async () => {
    const crawl = new Crawl();
    const page = crawl.label("page", { payload: z.object({ sku: z.string() }) });
    let capturedSkip: ((message: string) => never) | undefined;
    let capturedRetry: ((message: string) => never) | undefined;
    let capturedEnqueue: (() => Promise<Enqueued>) | undefined;
    let seenTier: string | undefined;
    let seenSku: string | undefined;
    let seenRunId: string | undefined;
    let seenSeedResult: Enqueued | undefined;

    crawl.handle(page, async (ctx) => {
      seenTier = ctx.tier();
      seenSku = ctx.request.payload.sku;
      seenRunId = ctx.run.id();
      capturedSkip = (message) => ctx.skip(message);
      capturedRetry = (message) => ctx.retry(message);
      capturedEnqueue = () => ctx.enqueue("https://shop.test/next", page, { sku: "B" });
      seenSeedResult = await ctx.run.addSeed("https://shop.test/seed", page, { sku: "S" });
    });

    const attempts = new ActiveAttempts();
    const { crawlHost } = makeFakeHost();
    const { handles, recorded } = makeFakeHandles();
    const stagedSeeds: unknown[] = [];
    const runner = new AttemptRunner({
      runId: "run-direct",
      crawl,
      crawlHost,
      attempts,
      handles,
      seeds: {
        addSeed: async (seedOrUrl, _labelOrOptions, _rest, attempt, signal) => {
          signal.throwIfAborted();
          stagedSeeds.push({ seedOrUrl, attempt });
          const url =
            typeof seedOrUrl === "string" ? seedOrUrl : "url" in seedOrUrl ? seedOrUrl.url : "";
          return { kind: "added", id: "seed-1", url };
        },
        addSeeds: () => {
          // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- unused stub in this test.
          return {} as unknown as Sequence<Enqueued>;
        },
      },
    });

    const served = new AbortController();
    const result = await runner.handleRequest(
      makeHandlerRequest({
        crawlRequest: {
          id: "req-1",
          url: "https://shop.test/item/1",
          label: "page",
          method: "GET",
          headers: {},
          depth: 2,
          payload: { sku: "A" },
        },
      }),
      served.signal,
    );

    expect(result).toEqual({});
    expect(seenTier).toBe("http");
    expect(seenSku).toBe("A");
    expect(seenRunId).toBe("run-direct");
    expect(seenSeedResult).toEqual({
      kind: "added",
      id: "seed-1",
      url: "https://shop.test/seed",
    });
    expect(stagedSeeds).toEqual([
      {
        seedOrUrl: "https://shop.test/seed",
        attempt: { crawlRequestId: "req-1", leaseEpoch: 3 },
      },
    ]);
    expect(attempts.size).toBe(0);
    expect(recorded.pages[0]?.signal.aborted).toBe(true);
    expect(endedReason(recorded.pages[0]?.signal.reason)).toBe("returned");

    // Post-close calls fail with AttemptEndedError("returned").
    const postSkipErr = captureError(() => capturedSkip?.("too late"));
    expect(endedReason(postSkipErr)).toBe("returned");
    const postRetryErr = captureError(() => capturedRetry?.("too late"));
    expect(endedReason(postRetryErr)).toBe("returned");
    await expect(capturedEnqueue?.()).rejects.toBeInstanceOf(AttemptEndedError);
  });

  test("handles skipped and retry_requested endings even when handler catches the unwind error", async () => {
    const crawl = new Crawl();
    const skipLabel = crawl.label("skip-me");
    const retryLabel = crawl.label("retry-me");
    let skipUnwindErr: unknown;
    let postSkipErr: unknown;
    let retryUnwindErr: unknown;
    let postRetryErr: unknown;

    crawl.handle(skipLabel, async (ctx) => {
      skipUnwindErr = captureError(() => ctx.skip("duplicate item"));
      postSkipErr = await captureRejection(ctx.enqueue("https://shop.test/after", skipLabel));
    });

    crawl.handle(retryLabel, async (ctx) => {
      retryUnwindErr = captureError(() => ctx.retry("rate limited"));
      postRetryErr = await captureRejection(ctx.enqueue("https://shop.test/after", retryLabel));
    });

    const { crawlHost } = makeFakeHost();
    const { handles } = makeFakeHandles();
    const runner = new AttemptRunner({
      runId: "run-direct",
      crawl,
      crawlHost,
      handles,
    });
    const served = new AbortController();

    const skipped = await runner.handleRequest(
      makeHandlerRequest({
        crawlRequest: {
          id: "req-skip",
          url: "https://shop.test/1",
          label: "skip-me",
          method: "GET",
          headers: {},
        },
      }),
      served.signal,
    );
    expect(skipped).toEqual({ skipped: { message: "duplicate item" } });
    expect(endedReason(skipUnwindErr)).toBe("skipped");
    expect(endedReason(postSkipErr)).toBe("skipped");

    const retryThrown = await captureRejection(
      runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "req-retry",
            url: "https://shop.test/2",
            label: "retry-me",
            method: "GET",
            headers: {},
          },
        }),
        served.signal,
      ),
    );
    const retryErr = expectInstance(retryThrown, RetryRequestedError);
    expect(retryErr.details?.message).toBe("rate limited");
    expect(retryUnwindErr).toBeInstanceOf(RetryRequestedError);
    expect(endedReason(postRetryErr)).toBe("retry_requested");
  });

  test("preserves AttemptEndedError and GoodfetchError, wraps unexpected errors in HandlerFailedError, and refuses missing handlers", async () => {
    const crawl = new Crawl();
    const endedLabel = crawl.label("ended");
    const gfLabel = crawl.label("gf");
    const bugLabel = crawl.label("bug");
    crawl.label("unhandled");

    crawl.handle(endedLabel, async () => {
      throw new AttemptEndedError("lease expired", { details: { reason: "lease_expired" } });
    });
    crawl.handle(gfLabel, async () => {
      throw new ResponsesNotKeptError("not kept", { details: { label: "gf" } });
    });
    crawl.handle(bugLabel, async () => {
      const err = new TypeError("boom");
      err.stack = "TypeError: boom\n    at handler (test.ts:1:1)";
      throw err;
    });

    const { crawlHost } = makeFakeHost();
    const { handles, recorded } = makeFakeHandles();
    const runner = new AttemptRunner({ runId: "run-direct", crawl, crawlHost, handles });
    const served = new AbortController();

    await expect(
      runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "r1",
            url: "https://shop.test/1",
            label: "ended",
            method: "GET",
            headers: {},
          },
        }),
        served.signal,
      ),
    ).rejects.toBeInstanceOf(AttemptEndedError);
    expect(endedReason(recorded.pages[0]?.signal.reason)).toBe("lease_expired");

    await expect(
      runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "r2",
            url: "https://shop.test/2",
            label: "gf",
            method: "GET",
            headers: {},
          },
        }),
        served.signal,
      ),
    ).rejects.toBeInstanceOf(ResponsesNotKeptError);

    const bugThrown = await captureRejection(
      runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "r3",
            url: "https://shop.test/3",
            label: "bug",
            method: "GET",
            headers: {},
          },
        }),
        served.signal,
      ),
    );
    const handlerErr = expectInstance(bugThrown, HandlerFailedError);
    expect(handlerErr.details).toMatchObject({
      exception_type: "TypeError",
      exception_message: "boom",
      exception_stack: "    at handler (test.ts:1:1)",
    });

    await expect(
      runner.handleRequest(
        makeHandlerRequest({
          crawlRequest: {
            id: "r4",
            url: "https://shop.test/4",
            label: "unhandled",
            method: "GET",
            headers: {},
          },
        }),
        served.signal,
      ),
    ).rejects.toBeInstanceOf(HandlerFailedError);
  });

  test("propagates served-signal abort and ActiveAttempts.abortAll to in-flight handlers", async () => {
    const crawl = new Crawl();
    const slow = crawl.label("slow");
    const observedSignals: AbortSignal[] = [];

    crawl.handle(slow, async (ctx) => {
      await new Promise<void>((_resolve, reject) => {
        const sig = recorded.pages.at(-1)?.signal;
        if (sig === undefined) {
          reject(new Error("missing signal"));
          return;
        }
        observedSignals.push(sig);
        sig.addEventListener("abort", () => {
          reject(sig.reason);
        });
      });
      await ctx.enqueue("https://shop.test/unreachable", slow);
    });

    const attempts = new ActiveAttempts();
    const { crawlHost } = makeFakeHost();
    const { handles, recorded } = makeFakeHandles();
    const runner = new AttemptRunner({ runId: "run-direct", crawl, crawlHost, attempts, handles });

    // 1. Served-signal abort.
    const served1 = new AbortController();
    const p1 = runner.handleRequest(
      makeHandlerRequest({
        crawlRequest: {
          id: "r-served",
          url: "https://shop.test/s",
          label: "slow",
          method: "GET",
          headers: {},
        },
      }),
      served1.signal,
    );
    await Promise.resolve();
    const cancelled = new CallCancelledError("cancelled by engine");
    served1.abort(cancelled);
    await expect(p1).rejects.toBe(cancelled);
    expect(attempts.size).toBe(0);

    // 2. Registry abortAll (Run closed).
    const served2 = new AbortController();
    const p2 = runner.handleRequest(
      makeHandlerRequest({
        crawlRequest: {
          id: "r-close",
          url: "https://shop.test/c",
          label: "slow",
          method: "GET",
          headers: {},
        },
      }),
      served2.signal,
    );
    await Promise.resolve();
    expect(attempts.size).toBe(1);
    const closed = new ClosedError("run closed");
    attempts.abortAll(closed);
    expect(attempts.size).toBe(0);
    await expect(p2).rejects.toBe(closed);
    expect(observedSignals).toHaveLength(2);
  });
});

describe("AttemptRunner direct seam — Hook stages, endings, errors, and canonical diffing", () => {
  test("exercises every Hook stage and canonical Record no-op diffing", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");

    crawl.beforeRequest(
      (ctx) => {
        expect(ctx.previousError).toEqual({
          attempt: 1,
          code: "response_unavailable",
          message: "503",
        });
        expect(ctx.tier()).toBe("http");
        return {
          url: "https://shop.test/rewritten",
          headers: {
            "x-tag": "1",
            "x-drop": null,
            "x-secret": { form: "value", placeholder: "secret:tok" },
          },
          secretHeaders: {
            authorization: { form: "basic", username: "bot", placeholder: "secret:auth" },
          },
        };
      },
      { name: "h-before-req" },
    );

    crawl.afterResponse(
      (ctx) => {
        expect(ctx.response.status()).toBe(200);
        return { body: "hello" };
      },
      { name: "h-after-res-str" },
    );

    crawl.afterResponse(
      () => ({
        body: new Uint8Array([0x41, 0x42]),
      }),
      { name: "h-after-res-bytes" },
    );

    const seenPageStages: string[] = [];
    crawl.beforeNavigation(
      (ctx) => {
        seenPageStages.push(ctx.stage);
      },
      { name: "h-before-nav" },
    );
    crawl.afterNavigation(
      (ctx) => {
        seenPageStages.push(ctx.stage);
      },
      { name: "h-after-nav" },
    );
    crawl.pageReady(
      (ctx) => {
        seenPageStages.push(ctx.stage);
      },
      { name: "h-page-ready" },
    );

    crawl.beforeRecordCommit(
      (ctx) => {
        expect(ctx.dataset).toBe("items");
        // Same semantic record with reordered keys (nested too) -> no-op `{}`.
        return { b: 2, a: { y: 1, x: 0 } };
      },
      { name: "h-noop-record" },
    );

    crawl.beforeRecordCommit(
      () => ({
        a: { x: 0, y: 99 },
        b: 2,
      }),
      { name: "h-changed-record" },
    );

    const { crawlHost } = makeFakeHost();
    const { handles, recorded } = makeFakeHandles();
    const runner = new AttemptRunner({ runId: "run-direct", crawl, crawlHost, handles });
    const served = new AbortController();

    const beforeReq = await runner.handleHook(
      makeHookRequest("before_request", "h-before-req", {
        previousError: { attempt: 1, code: "response_unavailable", message: "503" },
      }),
      served.signal,
    );
    expect(beforeReq).toEqual({
      url: "https://shop.test/rewritten",
      headers: { "x-tag": "1", "x-drop": null },
      secretHeaders: {
        "x-secret": { form: "value", placeholder: "secret:tok" },
        authorization: { form: "basic", username: "bot", placeholder: "secret:auth" },
      },
    });

    const pageRef = { pageId: "p-1", sessionId: "s-1" };
    const afterResStr = await runner.handleHook(
      makeHookRequest("after_response", "h-after-res-str", {
        page: pageRef,
        response: {
          url: "https://shop.test/item/1",
          status: 200,
          statusText: "OK",
          headers: {},
          requestId: "r-1",
          fromServiceWorker: false,
        },
      }),
      served.signal,
    );
    expect(afterResStr).toEqual({ body: Buffer.from("hello", "utf8").toString("base64") });

    const afterResBytes = await runner.handleHook(
      makeHookRequest("after_response", "h-after-res-bytes", { page: pageRef }),
      served.signal,
    );
    expect(afterResBytes).toEqual({ body: Buffer.from([0x41, 0x42]).toString("base64") });

    expect(
      await runner.handleHook(
        makeHookRequest("before_navigation", "h-before-nav", { page: pageRef }),
        served.signal,
      ),
    ).toEqual({});
    expect(
      await runner.handleHook(
        makeHookRequest("after_navigation", "h-after-nav", { page: pageRef }),
        served.signal,
      ),
    ).toEqual({});
    expect(
      await runner.handleHook(
        makeHookRequest("page_ready", "h-page-ready", { page: pageRef }),
        served.signal,
      ),
    ).toEqual({});
    expect(seenPageStages).toEqual(["before_navigation", "after_navigation", "page_ready"]);
    expect(recorded.pages).toHaveLength(3);

    const noopCommit = await runner.handleHook(
      makeHookRequest("before_record_commit", "h-noop-record", {
        record: { dataset: "items", data: { a: { x: 0, y: 1 }, b: 2 } },
      }),
      served.signal,
    );
    expect(noopCommit).toEqual({});

    const changedCommit = await runner.handleHook(
      makeHookRequest("before_record_commit", "h-changed-record", {
        record: { dataset: "items", data: { a: { x: 0, y: 1 }, b: 2 } },
      }),
      served.signal,
    );
    expect(changedCommit).toEqual({ record: { a: { x: 0, y: 99 }, b: 2 } });
  });

  test("exercises every Hook ending (skip, block, retry, drop, reject) and post-close attempt_ended", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");

    let staleSkip: ((msg: string) => never) | undefined;
    let staleDrop: ((reason: string) => never) | undefined;

    crawl.beforeRequest(
      (ctx) => {
        staleSkip = (msg) => ctx.skip(msg);
        ctx.skip("skip-reason");
      },
      { name: "h-skip" },
    );
    crawl.afterResponse(
      (ctx) => {
        ctx.block("captcha", "saw captcha");
      },
      { name: "h-block" },
    );
    crawl.afterResponse(
      (ctx) => {
        ctx.retry("try again");
      },
      { name: "h-retry" },
    );
    crawl.beforeRecordCommit(
      (ctx) => {
        staleDrop = (reason) => ctx.drop(reason);
        captureError(() => ctx.drop("drop-reason"));
        // Even if caught, first ending wins.
        return { ignored: true };
      },
      { name: "h-drop" },
    );
    crawl.beforeRecordCommit(
      (ctx) => {
        ctx.reject("reject-reason");
      },
      { name: "h-reject" },
    );
    crawl.beforeRequest(
      (ctx) => {
        staleSkip = (msg) => ctx.skip(msg);
      },
      { name: "h-return-hold" },
    );

    const { crawlHost } = makeFakeHost();
    const { handles } = makeFakeHandles();
    const runner = new AttemptRunner({ runId: "run-direct", crawl, crawlHost, handles });
    const served = new AbortController();
    const pageRef = { pageId: "p-1", sessionId: "s-1" };

    expect(
      await runner.handleHook(makeHookRequest("before_request", "h-skip"), served.signal),
    ).toEqual({ ending: { kind: "skip", message: "skip-reason" } });
    // Post-close call on a skipped Hook throws AttemptEndedError with reason "skipped".
    expect(endedReason(captureError(() => staleSkip?.("after-close")))).toBe("skipped");

    expect(
      await runner.handleHook(
        makeHookRequest("after_response", "h-block", { page: pageRef }),
        served.signal,
      ),
    ).toEqual({ ending: { kind: "block", cause: "captcha", message: "saw captcha" } });

    expect(
      await runner.handleHook(
        makeHookRequest("after_response", "h-retry", { page: pageRef }),
        served.signal,
      ),
    ).toEqual({ ending: { kind: "retry", message: "try again" } });

    expect(
      await runner.handleHook(
        makeHookRequest("before_record_commit", "h-drop", {
          record: { dataset: "items", data: { a: 1 } },
        }),
        served.signal,
      ),
    ).toEqual({ ending: { kind: "drop", reason: "drop-reason" } });
    expect(endedReason(captureError(() => staleDrop?.("after-drop")))).toBe("dropped");

    expect(
      await runner.handleHook(
        makeHookRequest("before_record_commit", "h-reject", {
          record: { dataset: "items", data: { a: 1 } },
        }),
        served.signal,
      ),
    ).toEqual({ ending: { kind: "reject", reason: "reject-reason" } });

    // Post-close call on a normally-returned Hook throws AttemptEndedError("returned").
    expect(
      await runner.handleHook(makeHookRequest("before_request", "h-return-hold"), served.signal),
    ).toEqual({});
    expect(endedReason(captureError(() => staleSkip?.("after-return")))).toBe("returned");
  });

  test("handles missing page, unsupported stage, missing Hook, call_cancelled/closed pass-through, and HookFailedError wrapping", async () => {
    const crawl = new Crawl();
    crawl.label("page");
    crawl.dataset("items");

    crawl.afterResponse(() => undefined, { name: "h-needs-page" });
    crawl.beforeRequest(
      () => {
        throw new CallCancelledError("cancelled");
      },
      { name: "h-cancel" },
    );
    crawl.beforeRequest(
      () => {
        throw new ClosedError("closed");
      },
      { name: "h-closed" },
    );
    crawl.beforeRequest(
      () => {
        const err = new RangeError("bad range");
        err.stack = "RangeError: bad range\n    at hook (h.ts:9:3)";
        throw err;
      },
      { name: "h-plain-err" },
    );
    crawl.beforeRequest(
      () => {
        throw new ResponsesNotKeptError("not kept", { details: { label: "page" } });
      },
      { name: "h-gf-err" },
    );
    crawl.beforeRecordCommit(() => 42, { name: "h-non-record" });

    const { crawlHost } = makeFakeHost();
    const { handles } = makeFakeHandles();
    const runner = new AttemptRunner({ runId: "run-direct", crawl, crawlHost, handles });
    const served = new AbortController();

    // Missing page on after_response.
    const missingPageErr = expectInstance(
      await captureRejection(
        runner.handleHook(makeHookRequest("after_response", "h-needs-page"), served.signal),
      ),
      ProgramError,
    );
    expect(missingPageErr.code).toBe("hook_failed");
    expect(missingPageErr.details?.wrapped_code).toBe("invalid_params");

    // Unsupported stage.
    const unsupportedStageErr = expectInstance(
      await captureRejection(
        runner.handleHook(makeHookRequest("bogus_stage", "h-needs-page"), served.signal),
      ),
      ProgramError,
    );
    expect(unsupportedStageErr.code).toBe("hook_failed");
    expect(unsupportedStageErr.details?.wrapped_code).toBe("invalid_params");

    // Missing Hook declaration.
    await expect(
      runner.handleHook(makeHookRequest("before_request", "no-such-hook"), served.signal),
    ).rejects.toBeInstanceOf(HookFailedError);

    // call_cancelled and closed pass through unwrapped.
    await expect(
      runner.handleHook(makeHookRequest("before_request", "h-cancel"), served.signal),
    ).rejects.toBeInstanceOf(CallCancelledError);
    await expect(
      runner.handleHook(makeHookRequest("before_request", "h-closed"), served.signal),
    ).rejects.toBeInstanceOf(ClosedError);

    // Ordinary Error wraps into HookFailedError with wrapped_code: null.
    const plainWrapped = expectInstance(
      await captureRejection(
        runner.handleHook(makeHookRequest("before_request", "h-plain-err"), served.signal),
      ),
      HookFailedError,
    );
    expect(plainWrapped.details).toMatchObject({
      stage: "before_request",
      hook: "h-plain-err",
      label: "page",
      exception_type: "RangeError",
      exception_message: "bad range",
      exception_stack: "    at hook (h.ts:9:3)",
      wrapped_code: null,
    });

    // Non-cancelled/non-closed GoodfetchError wraps into ProgramError("hook_failed") with wrapped_code.
    const gfWrapped = expectInstance(
      await captureRejection(
        runner.handleHook(makeHookRequest("before_request", "h-gf-err"), served.signal),
      ),
      ProgramError,
    );
    expect(gfWrapped.code).toBe("hook_failed");
    expect(gfWrapped.details?.wrapped_code).toBe("responses_not_kept");

    // Non-plain record return from before_record_commit wraps TypeError in HookFailedError.
    const nonRecordWrapped = expectInstance(
      await captureRejection(
        runner.handleHook(
          makeHookRequest("before_record_commit", "h-non-record", {
            record: { dataset: "items", data: { a: 1 } },
          }),
          served.signal,
        ),
      ),
      HookFailedError,
    );
    expect(nonRecordWrapped.details?.exception_type).toBe("TypeError");
  });
});
