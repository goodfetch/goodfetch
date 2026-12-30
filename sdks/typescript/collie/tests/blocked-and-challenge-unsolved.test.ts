// `blocked` and `challenge_unsolved`: typed facts and the Session stays open
// (ADRs 0035, 0079, 0092 and 0118; issue 1320):
// - Scripted engine (attached and daemon): `blocked` (`BlockedError`, a
//   `PageError`) from a waiting navigation (`goto`, `waitForURL`) and from the
//   page's next call after a non-waiting click (once, then the next call
//   succeeds), naming the Block cause as a wire value (keeping an unknown
//   cause as received), URL, status and `retryAfter` as a point in time (`Date`
//   in UTC, or `null`); `challenge_unsolved` (`ChallengeUnsolvedError`, a
//   `PageError`) with Block cause (`challenge`, `captcha`), URL, status and
//   ladder `steps`; and the Session stays open with its cookies.
// - Proving ground (attached): real Proving ground block pages (rate limit
//   with `Retry-After`, IP block via `goto`, click -> next-call, and
//   `waitForURL`) and an unsolved challenge raise `BlockedError` and
//   `ChallengeUnsolvedError`, keeping the Session open and its cookies intact.
import {
  type BlockedDetails,
  BlockedError,
  type ChallengeStepRecord,
  type ChallengeUnsolvedDetails,
  ChallengeUnsolvedError,
  Collie,
  PageError,
} from "@goodfetch/collie";
import {
  type ClientCaseRecord,
  failure,
  provingGroundObservations,
  provingGroundUrl,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const SITE_ASKS_FOR = new Date("2026-11-21T08:00:00Z");
const RETRY_AFTER_LONG_MS = 3_600_000;

const EXPECTED_CHALLENGE_STEPS: readonly ChallengeStepRecord[] = [
  { step: "filter_retry", outcome: "skipped", reason: "no_filter_hit" },
  { step: "timed_wait", outcome: "timed_out", reason: "timeout.challenge_wait" },
  { step: "human_pause", outcome: "skipped", reason: "human_pause_disabled" },
];

const EXPECTED_CAPTCHA_STEPS: readonly ChallengeStepRecord[] = [
  { step: "timed_wait", outcome: "not_cleared", reason: "captcha_requires_solve" },
];

const PROVING_GROUND_COVERS_TAGS = [
  "story:11-102",
  "error:blocked",
  "error:challenge_unsolved",
  "block-cause:rate_limit",
  "block-cause:ip_block",
  "block-cause:challenge",
] as const;

const COVERS_TAGS = [...PROVING_GROUND_COVERS_TAGS, "block-cause:captcha"] as const;

async function playBlockedAndChallengeUnsolved(
  open: (logger: ReturnType<typeof recordingLogger>["logger"]) => Promise<Collie>,
  clientCase: ClientCaseRecord,
): Promise<void> {
  const { logger, warned } = recordingLogger();
  const collie = await open(logger);
  const run = await collie.start();
  const session = await run.newSession({ source: null });
  await session.addCookies([
    {
      name: "session_tok",
      value: "kept-1320",
      domain: "shop.test",
      path: "/",
      httpOnly: false,
      secure: false,
      sameSite: "lax",
    },
  ]);

  const page = await session.newPage();

  const rateLimited = await failure(page.goto("https://shop.test/deals"));

  await page.locator('a[href="/blocked"]').click();
  const nextCallBlocked = await failure(page.evaluate("() => document.title"));
  const afterBlockTitle = await page.evaluate("() => document.title");

  const unknownCause = await failure(page.waitForURL({ kind: "glob", pattern: "**/abroad" }));

  const unsolvedChallenge = await failure(page.goto("https://shop.test/interstitial"));
  const unsolvedCaptcha = await failure(page.goto("https://shop.test/captcha"));

  const keptCookies = await session.cookies({ urls: ["https://shop.test/"] });
  const okResponse = await page.goto("https://shop.test/ok");

  await run.finish();
  await collie.close();

  await clientCase.check(
    "waiting navigation raises BlockedError with cause, URL, status and retryAfter as a UTC Date",
    () => {
      expect(rateLimited).toBeInstanceOf(BlockedError);
      expect(rateLimited).toBeInstanceOf(PageError);
      expect(rateLimited).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        url: "https://shop.test/deals",
        retryAfter: SITE_ASKS_FOR,
      });
      if (!(rateLimited instanceof BlockedError)) {
        throw new Error("expected BlockedError");
      }
      const typed: Readonly<BlockedDetails> | undefined = rateLimited.typedDetails;
      expect(typed).toEqual({
        cause: "rate_limit",
        status: 429,
        retryAfter: SITE_ASKS_FOR,
      });
    },
  );

  await clientCase.check(
    "non-waiting click surfaces BlockedError on the page's next call once and the following call succeeds",
    () => {
      expect(nextCallBlocked).toBeInstanceOf(BlockedError);
      expect(nextCallBlocked).toBeInstanceOf(PageError);
      expect(nextCallBlocked).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        url: "https://shop.test/blocked",
        retryAfter: null,
        typedDetails: {
          cause: "ip_block",
          status: 403,
          retryAfter: null,
        },
      });
      expect(afterBlockTitle).toBe("After block");
    },
  );

  await clientCase.check(
    "waitForURL raises BlockedError keeping an unknown Block cause as received",
    () => {
      expect(unknownCause).toBeInstanceOf(BlockedError);
      expect(unknownCause).toBeInstanceOf(PageError);
      expect(unknownCause).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        url: "https://shop.test/abroad",
        retryAfter: null,
        typedDetails: {
          cause: "geo_block",
          status: 451,
          retryAfter: null,
        },
      });
    },
  );

  await clientCase.check(
    "unsolved challenge and captcha raise ChallengeUnsolvedError (PageError) with Block cause and ladder steps",
    () => {
      expect(unsolvedChallenge).toBeInstanceOf(ChallengeUnsolvedError);
      expect(unsolvedChallenge).toBeInstanceOf(PageError);
      expect(unsolvedChallenge).toMatchObject({
        code: "challenge_unsolved",
        group: "page",
        retryable: false,
        url: "https://shop.test/interstitial",
      });
      if (!(unsolvedChallenge instanceof ChallengeUnsolvedError)) {
        throw new Error("expected ChallengeUnsolvedError");
      }
      const typed: Readonly<ChallengeUnsolvedDetails> | undefined = unsolvedChallenge.typedDetails;
      expect(typed).toEqual({
        blockCause: "challenge",
        status: 403,
        steps: EXPECTED_CHALLENGE_STEPS,
      });

      expect(unsolvedCaptcha).toBeInstanceOf(ChallengeUnsolvedError);
      expect(unsolvedCaptcha).toBeInstanceOf(PageError);
      expect(unsolvedCaptcha).toMatchObject({
        code: "challenge_unsolved",
        group: "page",
        retryable: false,
        url: "https://shop.test/captcha",
        typedDetails: {
          blockCause: "captcha",
          status: 200,
          steps: EXPECTED_CAPTCHA_STEPS,
        },
      });
    },
  );

  await clientCase.check("the Session stays open with its cookies and continues navigating", () => {
    expect(keptCookies).toHaveLength(1);
    expect(keptCookies[0]).toMatchObject({
      name: "session_tok",
      value: "kept-1320",
      domain: "shop.test",
      expires: null,
    });
    expect(okResponse?.status()).toBe(200);
  });

  await clientCase.check(
    "the Scripted engine saw the exact wire sequence with zero engine warnings",
    () => {
      expect(warned).toEqual([]);
    },
  );
}

describe("blocked and challenge_unsolved", { tags: ["hermetic"] }, () => {
  test(
    "blocked-and-challenge-unsolved (attached)",
    { tags: ["client_case/blocked-and-challenge-unsolved", "attached", ...COVERS_TAGS] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/blocked-and-challenge-unsolved.json");
      await playBlockedAndChallengeUnsolved(
        (logger) => Collie.connect({ env, logger }),
        clientCase,
      );
    },
  );

  test(
    "blocked-and-challenge-unsolved (daemon)",
    { tags: ["client_case/blocked-and-challenge-unsolved", "daemon", ...COVERS_TAGS] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/blocked-and-challenge-unsolved-from-a-daemon.json",
        "socket",
      );
      await playBlockedAndChallengeUnsolved(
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

describe("blocked and challenge_unsolved on Proving ground", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1320);
  test.override("withBrowser", true);

  test(
    "raises typed BlockedError and ChallengeUnsolvedError while keeping the Session open with its cookies",
    { tags: [...PROVING_GROUND_COVERS_TAGS] },
    async ({ env, provingGround }) => {
      const storageUrl = provingGroundUrl(provingGround, "scope.test", "/storage?mark=ts1320");
      const rateLimitUrl = provingGroundUrl(
        provingGround,
        "fetch-edge.test",
        "/retry-after/429/seconds/long",
      );
      const ipBlockUrl = provingGroundUrl(provingGround, "5.access.test", "/corpus/ip-block");
      const corpusIndexUrl = provingGroundUrl(provingGround, "5.access.test", "/corpus");
      const interstitialUrl = provingGroundUrl(
        provingGround,
        "5.access.test",
        "/corpus/interstitial",
      );

      await using collie = await Collie.connect({ env });
      const run = await collie.start({
        settings: {
          timeout: { challengeWait: 150 },
          session: { recovery: { humanPause: false } },
        },
      });
      const session = await run.newSession({ source: null });
      const page = await session.newPage();

      // Establish a Session cookie on scope.test before hitting blocks.
      const stored = await page.goto(storageUrl);
      expect(stored?.status()).toBe(200);

      // 1. Waiting navigation to a 429 rate-limit page with Retry-After (point in time).
      const before = Date.now();
      const rateLimited = await failure(page.goto(rateLimitUrl));
      const after = Date.now();
      expect(rateLimited).toBeInstanceOf(BlockedError);
      expect(rateLimited).toBeInstanceOf(PageError);
      expect(rateLimited).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        url: rateLimitUrl,
        typedDetails: {
          cause: "rate_limit",
          status: 429,
        },
      });
      if (!(rateLimited instanceof BlockedError)) {
        throw new Error("expected BlockedError");
      }
      expect(rateLimited.retryAfter).toBeInstanceOf(Date);
      const askedMs = rateLimited.retryAfter?.getTime() ?? 0;
      expect(askedMs).toBeGreaterThanOrEqual(before + RETRY_AFTER_LONG_MS - 2_000);
      expect(askedMs).toBeLessThanOrEqual(after + RETRY_AFTER_LONG_MS + 2_000);
      expect(rateLimited.typedDetails?.retryAfter?.getTime()).toBe(askedMs);

      // 2. Waiting navigation to an IP-block page (no Retry-After).
      const ipBlocked = await failure(page.goto(ipBlockUrl));
      expect(ipBlocked).toBeInstanceOf(BlockedError);
      expect(ipBlocked).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        url: ipBlockUrl,
        retryAfter: null,
        typedDetails: {
          cause: "ip_block",
          status: 403,
          retryAfter: null,
        },
      });

      // 3. Non-waiting click surfaces BlockedError on the page's next call, once.
      const listed = await page.goto(corpusIndexUrl);
      expect(listed?.status()).toBe(200);
      await page.locator('a[href="/corpus/cloudflare-block"]').click();
      let nextCallError: unknown;
      try {
        await page.waitForFunction(
          "() => location.pathname === '/corpus/cloudflare-block' && document.readyState === 'complete'",
        );
      } catch (caught) {
        nextCallError = caught;
      }
      if (nextCallError === undefined) {
        nextCallError = await failure(page.evaluate("() => document.title"));
      }
      expect(nextCallError).toBeInstanceOf(BlockedError);
      expect(nextCallError).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        typedDetails: {
          cause: "ip_block",
          status: 403,
        },
      });
      if (!(nextCallError instanceof BlockedError)) {
        throw new Error("expected BlockedError");
      }
      expect(nextCallError.url?.endsWith("/corpus/cloudflare-block")).toBe(true);
      const afterTitle = await page.evaluate("() => document.title");
      expect(typeof afterTitle).toBe("string");

      // 4. waitForURL raises BlockedError itself when waiting on a blocked navigation.
      await page.goto(corpusIndexUrl);
      await page.locator('a[href="/corpus/incapsula-block"]').click();
      const waitedBlock = await failure(
        page.waitForURL({ kind: "glob", pattern: "**/corpus/incapsula-block" }),
      );
      expect(waitedBlock).toBeInstanceOf(BlockedError);
      expect(waitedBlock).toMatchObject({
        code: "blocked",
        group: "page",
        retryable: false,
        typedDetails: {
          cause: "ip_block",
          status: 403,
        },
      });
      if (!(waitedBlock instanceof BlockedError)) {
        throw new Error("expected BlockedError");
      }
      expect(waitedBlock.url?.endsWith("/corpus/incapsula-block")).toBe(true);

      // 5. Unsolved challenge raises ChallengeUnsolvedError with ladder steps.
      const unsolved = await failure(page.goto(interstitialUrl));
      expect(unsolved).toBeInstanceOf(ChallengeUnsolvedError);
      expect(unsolved).toBeInstanceOf(PageError);
      expect(unsolved).toMatchObject({
        code: "challenge_unsolved",
        group: "page",
        retryable: false,
        url: interstitialUrl,
        typedDetails: {
          blockCause: "challenge",
          status: 403,
        },
      });
      if (!(unsolved instanceof ChallengeUnsolvedError)) {
        throw new Error("expected ChallengeUnsolvedError");
      }
      expect(unsolved.typedDetails?.steps).toEqual(
        expect.arrayContaining([
          expect.objectContaining({
            step: "timed_wait",
            outcome: "timed_out",
            reason: "timeout.challenge_wait",
          }),
        ]),
      );

      // 6. Session stays open and keeps its cookies for subsequent navigations.
      const cookies = await session.cookies({ urls: [storageUrl] });
      expect(cookies).toEqual(
        expect.arrayContaining([expect.objectContaining({ name: "mark", value: "ts1320" })]),
      );
      const back = await page.goto(storageUrl);
      expect(back?.status()).toBe(200);

      await run.finish();

      const observations = await provingGroundObservations(provingGround);
      const storageCookies = observations.requests
        .filter(({ host, target }) => host === "scope.test" && target === "/storage?mark=ts1320")
        .map(({ cookies: sent }) => sent);
      expect(storageCookies).toEqual([[], [["mark", "ts1320"]]]);
    },
  );
});
