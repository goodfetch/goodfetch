// A call whose promise includes "no" returns its outcome and never throws
// (story 11-29, ADR 0079; issue 3160): `count()` of nothing is `0`,
// `isVisible()` on an absent or hidden target is `false`, and a `goto()`
// meeting HTTP 404 returns the `Response`.
import { Collie, type Page } from "@goodfetch/collie";
import { recordingLogger, scriptedEngineEnv, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";

type NoOutcome =
  | { readonly kind: "count"; readonly count: number }
  | { readonly kind: "visible"; readonly visible: boolean }
  | {
      readonly kind: "response";
      readonly response: { readonly status: number; readonly url: string } | null;
    };

interface NoOutcomeCase {
  readonly name: string;
  readonly script: string;
  readonly call: (page: Page) => Promise<NoOutcome>;
  readonly expected: NoOutcome;
}

const CASES: readonly NoOutcomeCase[] = [
  {
    name: "locator.count() of nothing returns 0",
    script: "page/no-outcome-count-zero.json",
    call: async (page) => ({
      kind: "count",
      count: await page.locator("#missing").count(),
    }),
    expected: { kind: "count", count: 0 },
  },
  {
    name: "locator.isVisible() of an absent or hidden target returns false",
    script: "page/no-outcome-is-visible-false.json",
    call: async (page) => ({
      kind: "visible",
      visible: await page.locator("#hidden").isVisible(),
    }),
    expected: { kind: "visible", visible: false },
  },
  {
    name: "page.goto() meeting HTTP 404 returns the Response",
    script: "page/no-outcome-goto-404.json",
    call: async (page) => {
      const response = await page.goto("https://shop.test/missing");
      return {
        kind: "response",
        response: response === null ? null : { status: response.status(), url: response.url() },
      };
    },
    expected: {
      kind: "response",
      response: { status: 404, url: "https://shop.test/missing" },
    },
  },
];

describe(
  'Calls whose promise includes "no" return their outcome (Scripted engine)',
  { tags: ["hermetic"] },
  () => {
    test.for(CASES)(
      "$name",
      { tags: ["story:11-29"] },
      async ({ script, call, expected }, { testEnv }) => {
        const env = scriptedEngineEnv(testEnv, "collie", script);
        const { logger, warned } = recordingLogger();
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        const collie = await Collie.connect({ env, logger });
        const run = await collie.start();
        const page = await run.newPage();

        const actual = await call(page);

        await run.finish();
        await collie.close();

        expect(actual).toEqual(expected);
        expect(warned).toEqual([]);
      },
    );
  },
);
