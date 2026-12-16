// J-169, "An unattended program meets a Challenge and gets challenge_unsolved
// at once, then a person completes one in the Live view", on the
// `sdk-typescript` surface (ADRs 0006, 0035, 0063, 0092 and 0102; spec #599,
// ticket #1067). Rust's `tests/it/journeys/j169.rs` and Python's
// `tests/journeys/test_j169.py` are its twins.
//
// Covers: story:8-72, story:8-73, story:8-74
import { ChallengeUnsolvedError, Collie, type RunSettings } from "@goodfetch/collie";
import { failure, journey, provingGroundUrl, test } from "@goodfetch/test-support";
import { expect } from "vitest";

test(
  "J-169@sdk-typescript",
  {
    tags: ["browser", "J-169", "sdk-typescript", "story:8-72", "story:8-73", "story:8-74"],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new TypeError("J-169 has a Proving ground");
      }
      const challengeUrl = provingGroundUrl(provingGround, "5.access.test", "/corpus/interstitial");
      const versionUrl = provingGroundUrl(provingGround, "5.access.test", "/version");
      const resolve = Object.fromEntries(
        Object.entries(provingGround.resolve).map(([host, address]) => [host, [address]]),
      );
      const unattendedSettings: RunSettings = {
        network: { resolve },
        egress: { privateRanges: Object.keys(provingGround.resolve) },
        session: { recovery: { humanPause: false } },
        timeout: { challengeWait: 150, humanPause: 60_000 },
      };

      let collie: Collie | undefined;
      try {
        collie = await Collie.connect({ env: run.env });
        const client = collie;

        let caught: unknown;
        let hasSteps = false;
        let hasHumanPauseStep = true;
        let sessionStayedOpen = false;

        await run.step(
          "Start an unattended Run with `session.recovery.human_pause: false`, navigate to a Proving ground Challenge that no earlier step clears, and verify `challenge_unsolved` is raised at once with no Human pause step while the Session stays open",
          async () => {
            const activeRun = await client.start({ settings: unattendedSettings });
            const page = await activeRun.newPage();
            caught = await failure(page.goto(challengeUrl));
            if (caught instanceof ChallengeUnsolvedError) {
              const steps = caught.typedDetails?.steps ?? [];
              hasSteps = steps.length > 0;
              hasHumanPauseStep = steps.some((step) => step.step === "human_pause");
            }
            const after = await page.goto(versionUrl);
            sessionStayedOpen = after?.status() === 200;
            await activeRun.finish();
          },
        );

        await run.check(
          "The unattended Challenge raises typed `challenge_unsolved` at once with `steps` showing no `human_pause`, and the Session remains open for the next navigation",
          () => {
            expect(caught).toBeInstanceOf(ChallengeUnsolvedError);
            expect(hasSteps).toBe(true);
            expect(hasHumanPauseStep).toBe(false);
            expect(sessionStayedOpen).toBe(true);
          },
        );
      } finally {
        await collie?.close();
      }
    },
    { browser: true },
  ),
);
