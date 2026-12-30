// Attended Session turn-taking (#1696; ADR 0151) through the TypeScript SDK
// against a real Collie Attached engine and Proving ground:
// `session.takeControl()`, `SessionControlHeldError`, `session.handBack()`,
// and `session.control()` (`Sequence`).
import { ClosedError, Collie, RefusedError, SessionControlHeldError } from "@goodfetch/collie";
import { failure, taskStartUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

describe("Attended Session turn-taking in the TypeScript SDK", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1696);
  test.override("withBrowser", true);

  test(
    "takes control, refuses Gestures with SessionControlHeldError, follows control state, and runs after handBack",
    {
      tags: [
        "attached",
        "operation:session.take_control",
        "operation:session.hand_back",
        "operation:session.control",
        "error:session_control_held",
        "setting:session.attended.enabled",
      ],
    },
    async ({ env, provingGround }) => {
      const formUrl = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start({ settings: { session: { attended: { enabled: true } } } });
      const session = await run.newSession();
      const page = await session.newPage();
      await page.goto(formUrl);

      const states = session.control()[Symbol.asyncIterator]();
      const initial = await states.next();

      const taken = await session.takeControl();
      const takenAgain = await session.takeControl();
      const whileHeld = await states.next();

      const refused = await failure(page.goto(formUrl));

      await session.handBack();
      const afterHandBack = await states.next();

      const navigated = await page.goto(formUrl);

      await session.close();
      const ended = await states.next();
      const done = await states.next();
      expect(() => session.control()).toThrow(ClosedError);
      await run.finish();

      expect(taken).toEqual({ status: "granted" });
      expect(takenAgain).toEqual({ status: "granted" });

      expect(refused).toBeInstanceOf(SessionControlHeldError);
      expect(refused).toBeInstanceOf(RefusedError);
      expect(refused).toMatchObject({
        code: "session_control_held",
        group: "refused",
        retryable: true,
        typedDetails: {
          setting: "session.attended.enabled",
          holder: expect.any(String),
        },
      });

      expect(initial.done).toBe(false);
      expect(initial.value).toMatchObject({ acting: "waiting", last: false });
      expect(whileHeld.done).toBe(false);
      expect(whileHeld.value).toMatchObject({ acting: "person", last: false });
      expect(afterHandBack.done).toBe(false);
      expect(afterHandBack.value).toMatchObject({ acting: "waiting", last: false });
      expect(ended.done).toBe(false);
      expect(ended.value).toMatchObject({ last: true });
      expect(done.done).toBe(true);

      expect(navigated?.status()).toBe(200);
    },
  );
});
