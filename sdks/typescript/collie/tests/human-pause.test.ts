// The Human pause and how it ends (ADRs 0080, 0092 and 0113; issue 1313), on
// an Attached engine and a Daemon playing the Scripted engine's script
// (ADR 0069): `page.pause` takes `reason`, `until` (URL glob, `RegExp`, or
// composed `Locator`), and `timeout` (milliseconds or `null`), returns
// `HumanPauseResult` with `waited` in milliseconds, raises
// `HumanPauseDeclinedError` with `person` and `note`, raises
// `DeadlineExceededError` naming `timeout.human_pause`, and raises
// `CallCancelledError` with `by: "browser"` and `closed: "page"` (never
// `HumanPauseDeclinedError`) when the page window closes in the browser.
import {
  CallCancelledError,
  Collie,
  DeadlineExceededError,
  HumanPauseDeclinedError,
  RefusedError,
  UnavailableError,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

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

async function playHumanPause(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();
  const page = await run.newPage();

  const byPerson = await page.pause({
    reason: "Complete sign-in",
    until: "**/account",
  });

  const heading = page.getByRole("heading", { name: "Welcome" }).first();
  const byCondition = await page.pause({ until: heading });

  const declined = await failure(
    page.pause({
      reason: "Approve transfer",
      until: /\/confirm$/,
    }),
  );

  const timedOut = await failure(
    page.pause({
      reason: "Solve challenge",
      timeout: 5000,
    }),
  );

  const browserClosed = await failure(
    page.pause({
      reason: "Sign in in browser window",
      timeout: null,
    }),
  );

  await run.finish();
  await collie.close();

  await clientCase.check(
    "page.pause returns HumanPauseResult with resolvedBy, person, and waited in ms for both person and composed-locator condition endings",
    () => {
      expect(byPerson).toEqual({
        resolvedBy: "person",
        person: "alice",
        waited: 5250,
      });
      expect(byCondition).toEqual({
        resolvedBy: "condition",
        waited: 1500,
      });
    },
  );

  await clientCase.check(
    "a person's decline raises HumanPauseDeclinedError carrying person and note",
    () => {
      expect(declined).toBeInstanceOf(HumanPauseDeclinedError);
      expect(declined).toBeInstanceOf(RefusedError);
      expect(declined).toMatchObject({
        code: "human_pause_declined",
        group: "refused",
        retryable: false,
        typedDetails: {
          person: "alice",
          note: "wrong account",
        },
      });
    },
  );

  await clientCase.check(
    "a timed-out pause raises DeadlineExceededError naming timeout.human_pause",
    () => {
      expect(timedOut).toBeInstanceOf(DeadlineExceededError);
      expect(timedOut).toMatchObject({
        code: "deadline_exceeded",
        group: "deadline_exceeded",
        retryable: true,
        limit: { key: "timeout.human_pause", value: 5000, layer: "run", origin: "argument" },
      });
    },
  );

  await clientCase.check(
    "a page closed in the browser outside every Client raises CallCancelledError with by: browser and never HumanPauseDeclinedError",
    () => {
      expect(browserClosed).toBeInstanceOf(CallCancelledError);
      expect(browserClosed).toBeInstanceOf(UnavailableError);
      expect(browserClosed).not.toBeInstanceOf(HumanPauseDeclinedError);
      expect(browserClosed).toMatchObject({
        code: "call_cancelled",
        group: "unavailable",
        retryable: false,
        typedDetails: {
          by: "browser",
          closed: "page",
        },
      });
      expect(warned).toEqual([]);
    },
  );
}

describe("human-pause", { tags: ["hermetic"] }, () => {
  test(
    "human-pause-and-ending (attached)",
    { tags: ["client_case/human-pause-and-ending", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/human-pause-and-ending.json");
      await playHumanPause(
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        (logger) => Collie.connect({ env, logger }),
        clientCase,
      );
    },
  );

  test(
    "human-pause-and-ending (daemon)",
    { tags: ["client_case/human-pause-and-ending", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/human-pause-and-ending-from-a-daemon.json",
        "socket",
      );
      await playHumanPause(
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        (logger) => Collie.connect({ engine: "daemon", env: testEnv.env, logger }),
        clientCase,
      );
      const exit = await daemon.exit;
      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
    },
  );
});
