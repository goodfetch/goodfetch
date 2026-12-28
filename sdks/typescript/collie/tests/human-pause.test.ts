// Human pause and its endings (ADRs 0080, 0092, 0099 and 0113; issue 1313), on
// an Attached engine and a Daemon playing the Scripted engine's script (ADR 0069):
// `page.pause` takes `reason`, `until` (URL glob, `RegExp`, `UrlMatcher`, or
// visible `Locator`, including semantic and chained locators) and `timeout`
// (`null` for no limit; zero refused locally with `SettingInvalidError` naming
// `timeout.human_pause`), stops enclosing clocks so a pause longer than
// `timeout.action` leaves following reads and clicks succeeding, returns
// `HumanPauseResult`, surfaces `HumanPauseDeclinedError` (`person` and `note`),
// `DeadlineExceededError` naming `timeout.human_pause` in `limit`, sends
// `$/cancel` when aborted via `AbortSignal` without raising
// `CallCancelledError`, and surfaces `CallCancelledError` (`by: "browser"`,
// `closed: "page"` or `"browser"`) when the browser closes the page or quits
// — never `HumanPauseDeclinedError`.
import {
  CallCancelledError,
  Collie,
  DeadlineExceededError,
  HumanPauseDeclinedError,
  RefusedError,
  SettingInvalidError,
  UnavailableError,
  type CallCancelledDetails,
  type CancelledBy,
  type ClosedValue,
  type DeadlineExceededDetails,
  type HumanPause,
  type HumanPauseDeclinedDetails,
  type HumanPauseResult,
  type PauseResolvedBy,
  type PauseUntil,
  type PauseUntilInput,
  type UrlMatcher,
  type WaitedFor,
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

const COVERS_TAGS = [
  "story:11-49",
  "story:11-94",
  "story:11-96",
  "operation:page.pause",
  "error:human_pause_declined",
  "error:call_cancelled",
  "error:deadline_exceeded",
  "setting:timeout.human_pause",
] as const;

const ZERO_TIMEOUT = {
  code: "setting_invalid",
  limit: { key: "timeout.human_pause", value: 0, layer: "run", origin: "argument" },
  fix: expect.stringContaining("`timeout: null`"),
};

/** Compile-time check that every pause/ending type is exported from `@goodfetch/collie`. */
type ExportedPauseTypes = {
  readonly pause: HumanPause;
  readonly result: HumanPauseResult;
  readonly resolvedBy: PauseResolvedBy;
  readonly until: PauseUntil;
  readonly untilInput: PauseUntilInput;
  readonly matcher: UrlMatcher;
  readonly declined: HumanPauseDeclinedDetails;
  readonly cancelled: CallCancelledDetails;
  readonly cancelledBy: CancelledBy;
  readonly closedValue: ClosedValue;
  readonly deadline: DeadlineExceededDetails;
  readonly waitedFor: WaitedFor;
};

/** How long the test waits for the Scripted engine to read a message. */
const READ_DEADLINE_MS = 10_000;

/**
 * Waits until the Scripted engine under `home` has read `count` calls of
 * `method`; it signals nothing, so the wait polls its record.
 */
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

async function playHumanPause(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  home: string,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start({
    settings: {
      timeout: {
        action: 1000,
        humanPause: 5000,
      },
    },
  });
  const page = await run.newPage();

  // Zero timeout is refused locally before anything is sent.
  const zeroTimeout = await failure(page.pause({ timeout: 0 }));

  // (a) Pause resolved by a person, passing a URL glob string directly,
  // lasting longer than `timeout.action`, followed by a read and a click
  // that succeed because enclosing clocks stopped.
  const byPerson: HumanPauseResult = await page.pause({
    reason: "Complete MFA in the browser",
    until: "**/dashboard**",
    timeout: 30_000,
  });
  const title = await page.evaluate("() => document.title");
  await page.locator("#continue").click();

  // (b) Pause resolved by a semantic/chained visible `Locator` passed directly
  // with no timeout (`null`).
  const byCondition: HumanPauseResult = await page.pause({
    until: page.getByRole("button", { name: "Continue" }).first(),
    timeout: null,
  });

  // (c) Person declines the pause.
  const declined = await failure(page.pause({ reason: "Approve payment transfer" }));

  // (d) Pause times out against `timeout.human_pause`.
  const timedOut = await failure(page.pause({ reason: "Wait for operator review" }));

  // (e) Program cancels an in-flight pause via AbortSignal -> sends `$/cancel`
  // for its call id and rejects with `signal.reason`, never `CallCancelledError`.
  const pauseStop = new AbortController();
  const pauseStopped = new Error("the program ended the pause");
  const cancellingPause = failure(
    page.pause({
      reason: "Wait for check the program cancels",
      signal: pauseStop.signal,
    }),
  );
  await untilRead(home, "page.pause", 5);
  pauseStop.abort(pauseStopped);
  const programCancelled = await cancellingPause;

  // (f) Browser closes the page, then browser quits on a second page — both raise `call_cancelled`, never `human_pause_declined`.
  const pageClosed = await failure(page.pause({ reason: "Complete login" }));
  const page2 = await run.newPage();
  const browserQuit = await failure(page2.pause({ reason: "Complete verification" }));

  await run.finish();
  await collie.close();

  await clientCase.check(
    "zero timeout is refused locally with SettingInvalidError naming timeout.human_pause and timeout: null",
    () => {
      expect(zeroTimeout).toBeInstanceOf(SettingInvalidError);
      expect(zeroTimeout).toMatchObject(ZERO_TIMEOUT);
    },
  );

  await clientCase.check(
    "pause resolved by a person reports resolvedBy, person and waited > timeout.action while following evaluate and click succeed",
    () => {
      const resolvedBy: ExportedPauseTypes["resolvedBy"] = byPerson.resolvedBy;
      expect(resolvedBy).toBe("person");
      expect(byPerson.person).toBe("alice");
      expect(typeof byPerson.waited).toBe("number");
      expect(byPerson.waited).toBe(5000);
      expect(byPerson.waited).toBeGreaterThan(1000);
      expect(title).toBe("Dashboard");
    },
  );

  await clientCase.check(
    "pause resolved by a visible semantic/chained locator condition with timeout: null reports condition, waited ms and no person",
    () => {
      expect(byCondition.resolvedBy).toBe("condition");
      expect(typeof byCondition.waited).toBe("number");
      expect(byCondition.waited).toBe(1200);
      expect(byCondition.person).toBeUndefined();
    },
  );

  await clientCase.check(
    "a declined pause raises HumanPauseDeclinedError under RefusedError with typed person and note",
    () => {
      expect(declined).toBeInstanceOf(HumanPauseDeclinedError);
      expect(declined).toBeInstanceOf(RefusedError);
      if (!(declined instanceof HumanPauseDeclinedError)) {
        throw new Error("expected HumanPauseDeclinedError");
      }
      const typed: HumanPauseDeclinedDetails | undefined = declined.typedDetails;
      expect(declined).toMatchObject({
        code: "human_pause_declined",
        group: "refused",
        retryable: false,
      });
      expect(typed).toEqual({ person: "alice", note: "wrong account" });
    },
  );

  await clientCase.check(
    "a timed-out pause raises retryable DeadlineExceededError naming timeout.human_pause in limit",
    () => {
      expect(timedOut).toBeInstanceOf(DeadlineExceededError);
      expect(timedOut).toMatchObject({
        code: "deadline_exceeded",
        group: "deadline_exceeded",
        retryable: true,
        limit: {
          key: "timeout.human_pause",
          value: 5000,
          layer: "run",
        },
        details: {
          elapsed: 5000,
          waited_for: "answer",
        },
      });
    },
  );

  await clientCase.check(
    "cancelling an in-flight pause via AbortSignal sends $/cancel and rejects with signal.reason, never CallCancelledError",
    () => {
      expect(programCancelled).toBe(pauseStopped);
      expect(programCancelled).not.toBeInstanceOf(CallCancelledError);
      expect(scriptedEngineClientMethods(home)).toEqual([
        "hello",
        "run.start",
        "run.new_page",
        "page.pause",
        "page.evaluate",
        "locator.click",
        "page.pause",
        "page.pause",
        "page.pause",
        "page.pause",
        "$/cancel",
        "page.pause",
        "run.new_page",
        "page.pause",
        "run.finish",
      ]);
    },
  );

  await clientCase.check(
    "closing the page or quitting the browser raises CallCancelledError with by: browser and closed: page|browser, never HumanPauseDeclinedError",
    () => {
      expect(pageClosed).toBeInstanceOf(CallCancelledError);
      expect(pageClosed).toBeInstanceOf(UnavailableError);
      expect(pageClosed).not.toBeInstanceOf(HumanPauseDeclinedError);
      if (!(pageClosed instanceof CallCancelledError)) {
        throw new Error("expected CallCancelledError for browser-closed page");
      }
      const pageClosedDetails: CallCancelledDetails | undefined = pageClosed.typedDetails;
      expect(pageClosed).toMatchObject({
        code: "call_cancelled",
        group: "unavailable",
        retryable: false,
      });
      expect(pageClosedDetails).toEqual({ by: "browser", closed: "page" });

      expect(browserQuit).toBeInstanceOf(CallCancelledError);
      expect(browserQuit).toBeInstanceOf(UnavailableError);
      expect(browserQuit).not.toBeInstanceOf(HumanPauseDeclinedError);
      if (!(browserQuit instanceof CallCancelledError)) {
        throw new Error("expected CallCancelledError for browser quit");
      }
      const browserQuitDetails: CallCancelledDetails | undefined = browserQuit.typedDetails;
      expect(browserQuit).toMatchObject({
        code: "call_cancelled",
        group: "unavailable",
        retryable: false,
      });
      expect(browserQuitDetails).toEqual({ by: "browser", closed: "browser" });
    },
  );

  await clientCase.check(
    "the Scripted engine saw the exact wire sequence with zero warnings",
    () => {
      expect(warned).toEqual([]);
    },
  );
}

describe("Human pause and its endings", { tags: ["hermetic"] }, () => {
  test(
    "human-pause-and-endings (attached)",
    { tags: ["client_case/human-pause-and-endings", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/human-pause-and-endings.json");
      await playHumanPause((logger) => Collie.connect({ env, logger }), testEnv.home, clientCase);
    },
  );

  test(
    "human-pause-and-endings (daemon)",
    { tags: ["client_case/human-pause-and-endings", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/human-pause-and-endings-from-a-daemon.json",
        "socket",
        testEnv.home,
        undefined,
        true,
      );
      await playHumanPause(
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
