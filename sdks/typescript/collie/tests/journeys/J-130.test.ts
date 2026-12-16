// J-130, "Open a Session from a Saved identity, keep Sessions isolated, and
// close each with its pages", on the `sdk-typescript` surface (ADRs 0056,
// 0063, 0078 and 0092; issue 1310). Rust's `tests/it/journeys/j130.rs` and
// Python's `tests/journeys/test_j130.py` are its twins.
//
// Covers: story:11-92
import {
  ClosedError,
  Collie,
  type Page,
  type Run,
  type RunSettings,
  type Session,
} from "@goodfetch/collie";
import {
  failure,
  journey,
  provingGroundObservations,
  provingGroundUrl,
  test,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const IDENTITY_NAME = "j130-portal";
const LOGIN_TOKEN = "j130-login-session-token";

function cookieHeaderFor(
  requests: readonly {
    readonly host: string;
    readonly target: string;
    readonly headers: readonly (readonly [string, string])[];
  }[],
  target: string,
): string | undefined {
  const req = requests.find((entry) => entry.host === "scope.test" && entry.target === target);
  if (req === undefined) {
    return undefined;
  }
  const found = req.headers.find(([name]) => name.toLowerCase() === "cookie");
  return found?.[1];
}

test(
  "J-130@sdk-typescript",
  { tags: ["browser", "J-130", "sdk-typescript", "story:11-92"] },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new TypeError("J-130 has a Proving ground");
      }
      const loginUrl = provingGroundUrl(provingGround, "scope.test", "/storage?mark=j130-login");
      const savedCheckUrl = provingGroundUrl(provingGround, "scope.test", "/?pass=saved");
      const freshCheckUrl = provingGroundUrl(provingGround, "scope.test", "/?pass=fresh");
      const resolve = Object.fromEntries(
        Object.entries(provingGround.resolve).map(([host, address]) => [host, [address]]),
      );
      const liveSite: RunSettings = {
        network: { resolve },
        egress: { privateRanges: Object.keys(provingGround.resolve) },
      };

      let collie: Collie | undefined;
      try {
        collie = await Collie.connect({ env: run.env });
        const client = collie;

        let savedCookieHeader: string | undefined;
        let freshCookieHeader: string | undefined;
        let closedError: unknown;
        let freshAndDefaultOk = false;
        let secondRun: Run | undefined;
        let savedSession: Session | undefined;
        let savedPage: Page | undefined;
        let freshSession: Session | undefined;

        await run.step(
          "Log in on the Proving ground in a fresh Session and save the Saved identity",
          async () => {
            const firstRun = await client.start({ settings: liveSite });
            const session = await firstRun.newSession({ source: null });
            const page = await session.newPage();
            await page.goto(loginUrl);
            await page.evaluate(
              "({ tok }) => { document.cookie = 'j130_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; return true; }",
              { arg: { tok: LOGIN_TOKEN } },
            );
            const savedName = await session.saveIdentity(IDENTITY_NAME);
            expect(savedName).toBe(IDENTITY_NAME);
            await firstRun.finish();
          },
        );

        await run.step(
          "Start a second Run, open one Session from the Saved identity and a second fresh Session, and load the Proving ground in each",
          async () => {
            secondRun = await client.start({ settings: liveSite });
            savedSession = await secondRun.newSession({
              source: { kind: "saved_identity", name: IDENTITY_NAME },
            });
            savedPage = await savedSession.newPage();
            await savedPage.goto(savedCheckUrl);

            freshSession = await secondRun.newSession({ source: null });
            const freshPage = await freshSession.newPage();
            await freshPage.goto(freshCheckUrl);

            const observations = await provingGroundObservations(provingGround);
            savedCookieHeader = cookieHeaderFor(observations.requests, "/?pass=saved");
            freshCookieHeader = cookieHeaderFor(observations.requests, "/?pass=fresh");
          },
        );

        await run.step(
          "Close the Saved identity Session and verify its page refuses calls with `closed` while the fresh Session and the Run's default Session keep working",
          async () => {
            if (
              secondRun === undefined ||
              savedSession === undefined ||
              savedPage === undefined ||
              freshSession === undefined
            ) {
              throw new Error("second Run did not open in prior step");
            }
            await savedSession.close();
            closedError = await failure(savedPage.goto(savedCheckUrl));

            const freshSecond = await freshSession.newPage();
            const defaultFirst = await secondRun.newPage();
            const defaultSecond = await secondRun.newPage();
            freshAndDefaultOk =
              defaultFirst.session() === defaultSecond.session() &&
              freshSecond.session() === freshSession &&
              defaultFirst.session() !== freshSession;
            await secondRun.finish();
          },
        );

        await run.check(
          "The Session opened from the Saved identity sends the saved login cookie to the Proving ground while the fresh Session in the same Run is isolated from it",
          () => {
            expect(savedCookieHeader).toContain(LOGIN_TOKEN);
            expect(freshCookieHeader ?? "").not.toContain(LOGIN_TOKEN);
          },
        );

        await run.check(
          "Closing the Saved identity Session closes its pages, while the fresh Session and the Run's default Session (reached through `page.session()`) still open pages",
          () => {
            expect(closedError).toBeInstanceOf(ClosedError);
            expect(closedError).toMatchObject({ code: "closed" });
            expect(freshAndDefaultOk).toBe(true);
          },
        );
      } finally {
        await collie?.close();
      }
    },
    { browser: true },
  ),
);
