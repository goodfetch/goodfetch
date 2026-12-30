// App-state waiters and the `waitForTimeout` tombstone (ADRs 0080 and 0081;
// issue 1299), on an Attached engine and a Daemon playing the Scripted engine's
// script (ADR 0069): `waitForResponse` arms synchronously on the wire before
// `locator.click`, `waitForRequest` (regex), `waitForRequestFinished` (glob),
// `waitForURL` (`domcontentloaded`), `waitForLoadState` (`networkidle`,
// `timeout: null`), `waitForFunction`, `locator.waitFor` (`visible`),
// `locator.waitForCount` (exact and bounded), `locator.waitForFunction`, and
// `waitForEvent` (`console` with predicate filtering and `$/cancel` on match)
// play their wire contracts; aborting an in-flight `waitForURL` sends
// `$/cancel` naming its call id and rejects with `signal.reason` without
// surfacing `CallCancelledError`; and `waitForTimeout` rejects locally with
// `RemovedError` without wire traffic.
import {
  CallCancelledError,
  Collie,
  Exchange,
  RemovedError,
  type ConsoleMessage,
  type CountInput,
  type PageRequest,
  type URLMatcherInput,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineClientMethods,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect, vi } from "vitest";

/** Compile-time check that waiter helper types are exported from `@goodfetch/collie`. */
type ExportedWaiterTypes = {
  readonly exchange: Exchange;
  readonly request: PageRequest;
  readonly consoleMessage: ConsoleMessage;
  readonly urlMatcher: URLMatcherInput;
  readonly countInput: CountInput;
};

const READ_DEADLINE_MS = 10_000;

async function untilRead(home: string, method: string, count: number): Promise<void> {
  // oxlint-disable-next-line vitest/no-restricted-vi-methods -- the Scripted engine is another process writing record.jsonl, with no in-process event.
  await vi.waitFor(
    () => {
      expect(scriptedEngineClientMethods(home).filter((read) => read === method)).toHaveLength(
        count,
      );
    },
    { timeout: READ_DEADLINE_MS, interval: 10 },
  );
}

async function playWaiters(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  home: string,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();
  const page = await run.newPage();

  // `waitForTimeout` rejects locally with `RemovedError` without sending anything.
  const methodsBeforeTombstone = scriptedEngineClientMethods(home).length;
  const untyped: { waitForTimeout(ms: number): Promise<never> } = page;
  // oxlint-disable-next-line no-restricted-properties -- runtime proof of the `waitForTimeout` tombstone (ADR 0080).
  const removedError = await failure(untyped.waitForTimeout(100));
  const methodsAfterTombstone = scriptedEngineClientMethods(home).length;

  // Arm `waitForResponse` before clicking `#submit`.
  const submitWait = page.waitForResponse("**/submit", { timeout: 5000 });
  await page.locator("#submit").click();
  const submitExchange: ExportedWaiterTypes["exchange"] = await submitWait;

  const request: ExportedWaiterTypes["request"] = await page.waitForRequest(/items-[0-9]+/);
  const finished = await page.waitForRequestFinished("**/items-*");

  await page.waitForURL("**/done", { waitUntil: "domcontentloaded" });
  await page.waitForLoadState("networkidle", { timeout: null });
  const pageFnValue = await page.waitForFunction("() => window.__ready");

  await page.locator("#ready").waitFor({ state: "visible" });
  const exactCount = await page.locator("#row").waitForCount(1);
  const rangeCount = await page.locator("#items li").waitForCount({ min: 2, max: 5 });
  const locatorFnValue = await page
    .locator("#status")
    .waitForFunction("(el) => el.textContent === 'ready'");

  const consoleMessage: ExportedWaiterTypes["consoleMessage"] = await page.waitForEvent("console", {
    predicate: (msg) => msg.text === "ready",
  });

  // Abort an in-flight `waitForURL` via `AbortSignal` -> sends `$/cancel` and rejects with `signal.reason`.
  const stop = new AbortController();
  const stopped = new Error("the program cancelled waitForURL");
  const cancelling = failure(page.waitForURL("**/never", { signal: stop.signal }));
  await untilRead(home, "page.wait_for_url", 2);
  stop.abort(stopped);
  const cancelledError = await cancelling;

  await run.finish();
  await collie.close();

  await clientCase.check(
    "waitForTimeout rejects locally with RemovedError without sending wire traffic",
    () => {
      expect(removedError).toBeInstanceOf(RemovedError);
      expect(removedError).toMatchObject({
        code: "removed",
        group: "program",
        retryable: false,
        fix: expect.stringMatching(/waitForResponse.*setTimeout/s),
      });
      expect(methodsAfterTombstone).toBe(methodsBeforeTombstone);
    },
  );

  await clientCase.check(
    "waitForResponse arms before click and waitForRequest / waitForRequestFinished return typed values",
    () => {
      expect(submitExchange).toBeInstanceOf(Exchange);
      expect(submitExchange.request.method).toBe("POST");
      expect(submitExchange.response.status()).toBe(201);
      expect(request.url).toBe("https://app.example.test/api/items-42");
      expect(finished).toBeInstanceOf(Exchange);
      expect(finished.response.status()).toBe(200);
    },
  );

  await clientCase.check(
    "URL, load-state, function, and locator waiters resolve with expected counts and values",
    () => {
      expect(pageFnValue).toBe(true);
      expect(exactCount).toBe(1);
      expect(rangeCount).toBe(4);
      expect(locatorFnValue).toBe(true);
    },
  );

  await clientCase.check(
    "waitForEvent skips non-matching console messages, resolves on match, and cancels page.on",
    () => {
      expect(consoleMessage.text).toBe("ready");
      expect(consoleMessage.type).toBe("info");
    },
  );

  await clientCase.check(
    "aborting an in-flight waitForURL sends $/cancel and rejects with signal.reason, never CallCancelledError",
    () => {
      expect(cancelledError).toBe(stopped);
      expect(cancelledError).not.toBeInstanceOf(CallCancelledError);
      expect(scriptedEngineClientMethods(home)).toEqual([
        "hello",
        "run.start",
        "run.new_page",
        "page.wait_for_response",
        "locator.click",
        "page.wait_for_request",
        "page.wait_for_request_finished",
        "page.wait_for_url",
        "page.wait_for_load_state",
        "page.wait_for_function",
        "locator.wait_for",
        "locator.wait_for_count",
        "locator.wait_for_count",
        "locator.wait_for_function",
        "page.on",
        "$/credit",
        "$/cancel",
        "page.wait_for_url",
        "$/cancel",
        "run.finish",
      ]);
      expect(warned).toEqual([]);
    },
  );
}

describe("App-state waiters and waitForTimeout tombstone", { tags: ["hermetic"] }, () => {
  test(
    "waiters-arm-when-called-and-wait-for-timeout-is-removed (attached)",
    {
      tags: [
        "client_case/waiters-arm-when-called-and-wait-for-timeout-is-removed",
        "attached",
        "story:11-44",
        "story:11-45",
        "story:11-46",
        "story:11-177",
        "error:removed",
        "operation:page.wait_for_url",
        "operation:page.wait_for_response",
        "operation:page.wait_for_request",
        "operation:page.wait_for_request_finished",
        "operation:page.wait_for_load_state",
        "operation:page.wait_for_function",
        "operation:locator.wait_for",
        "operation:locator.wait_for_count",
        "operation:locator.wait_for_function",
      ],
    },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(
        testEnv,
        "collie",
        "time/waiters-arm-when-called-and-wait-for-timeout-is-removed.json",
      );
      await playWaiters((logger) => Collie.connect({ env, logger }), testEnv.home, clientCase);
    },
  );

  test(
    "waiters-arm-when-called-and-wait-for-timeout-is-removed (daemon)",
    {
      tags: [
        "client_case/waiters-arm-when-called-and-wait-for-timeout-is-removed",
        "daemon",
        "story:11-44",
        "story:11-45",
        "story:11-46",
        "story:11-177",
        "error:removed",
        "operation:page.wait_for_url",
        "operation:page.wait_for_response",
        "operation:page.wait_for_request",
        "operation:page.wait_for_request_finished",
        "operation:page.wait_for_load_state",
        "operation:page.wait_for_function",
        "operation:locator.wait_for",
        "operation:locator.wait_for_count",
        "operation:locator.wait_for_function",
      ],
    },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "time/waiters-arm-when-called-and-wait-for-timeout-is-removed-from-a-daemon.json",
        "socket",
        testEnv.home,
        undefined,
        true,
      );
      await playWaiters(
        (logger) => Collie.connect({ engine: "daemon", env: testEnv.env, logger }),
        testEnv.home,
        clientCase,
      );
      const exit = await daemon.exit;
      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
    },
  );
});
