// Conformance test for `lendToPuppeteer(page, puppeteer)` with a pinned
// pre-`wsOptions` Puppeteer version (puppeteer-core 25.9.0) against a real
// Goodfetch Collie engine and Proving ground page: verifies shape detection
// falls back to top-level `headers` and caches it, drives the lent page with
// `defaultViewport: null`, and closing ends the attach without closing the
// browser (ADRs 0069, 0072, 0089, 0099; issue #1325).
import { createRequire } from "node:module";
import {
  Collie,
  SessionReservedError,
  lendToPuppeteer,
  type PuppeteerConnectOptions,
} from "@goodfetch/collie";
import { failure, taskStartUrl, test } from "@goodfetch/test-support";
import puppeteer, { connect as puppeteerConnect } from "puppeteer-core";
import { describe, expect } from "vitest";

const localRequire = createRequire(import.meta.url);

describe(
  "lendToPuppeteer with top-level headers fallback (puppeteer-core 25.9.0)",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 1325);
    test.override("withBrowser", true);

    test(
      "detects legacy Puppeteer by shape, falls back to top-level headers with defaultViewport: null, drives the Proving ground page, and closing ends the attach without closing the browser",
      {
        tags: [
          "client_case/lend-to-puppeteer",
          "attached",
          "story:11-139",
          "operation:page.lend",
          "operation:cdp_endpoint.close",
        ],
      },
      async ({ env, provingGround, clientCase }) => {
        const pkg: unknown = localRequire("puppeteer-core/package.json");
        const version =
          typeof pkg === "object" && pkg !== null ? Reflect.get(pkg, "version") : undefined;
        expect(version).toBe("25.9.0");

        const formUrl = await taskStartUrl(provingGround, "actionability/20");
        const statusUrl = await taskStartUrl(provingGround, "statuses/1");

        await using collie = await Collie.connect({ env });
        const run = await collie.start();

        const lentPage = await run.newPage();
        const siblingPage = await run.newPage();
        const otherSession = await run.newSession();
        const otherPage = await otherSession.newPage();

        await lentPage.goto(formUrl);
        await otherPage.goto(statusUrl);

        const viewportBefore = await lentPage.evaluate("[window.innerWidth, window.innerHeight]");

        const observedCalls: {
          readonly defaultViewport: null;
          readonly hasWsOptions: boolean;
          readonly hasTopLevelHeaders: boolean;
          readonly topLevelHasAuth: boolean;
        }[] = [];

        const observedPuppeteer = {
          connect: async (options: PuppeteerConnectOptions) => {
            const hasWsOptions = "wsOptions" in options;
            const hasTopLevelHeaders = "headers" in options;
            const topAuth = "headers" in options ? (options.headers["Authorization"] ?? "") : "";
            observedCalls.push({
              defaultViewport: options.defaultViewport,
              hasWsOptions,
              hasTopLevelHeaders,
              topLevelHasAuth: topAuth.startsWith("Bearer ") && topAuth.length > 15,
            });
            return await puppeteerConnect(options);
          },
        };

        // 1. First lend probes `wsOptions` (ignored by 25.9.0 -> 401 without reading
        //    `wsOptions.headers`), then retries with top-level `headers` and succeeds.
        const pptrPage = await lendToPuppeteer(lentPage, observedPuppeteer);
        const visiblePages = await pptrPage.browser().pages();
        const reservedWhileLent = await failure(siblingPage.lend());
        const viewportDuring = await pptrPage.evaluate(() => [
          window.innerWidth,
          window.innerHeight,
        ]);

        await pptrPage.evaluate(() => {
          const el = document.querySelector("#name");
          if (el instanceof HTMLInputElement) {
            el.value = "PuppeteerLegacyHeaders";
          }
        });
        await pptrPage.close();

        const readBack1 = await lentPage.evaluate("document.querySelector('#name').value");

        // 2. Second lend reuses the cached top-level `headers` mode directly in one attempt.
        const pptrPage2 = await lendToPuppeteer(lentPage, observedPuppeteer);
        await pptrPage2.evaluate(() => {
          const el = document.querySelector("#name");
          if (el instanceof HTMLInputElement) {
            el.value = "PuppeteerLegacyCached";
          }
        });
        await pptrPage2.browser().close();

        // 3. Also verify the unmodified `puppeteer` default export works directly.
        const pptrPage3 = await lendToPuppeteer(lentPage, puppeteer);
        await pptrPage3.close();

        const readBack2 = await lentPage.evaluate("document.querySelector('#name').value");
        const siblingStillAlive = await siblingPage.evaluate("3 + 3");
        const otherHref = await otherPage.evaluate("location.href");
        await run.finish();

        await clientCase.check(
          "lendToPuppeteer falls back to top-level headers on Puppeteer 25.9.0 and caches that mode for subsequent lends",
          () => {
            expect(observedCalls).toEqual([
              {
                defaultViewport: null,
                hasWsOptions: true,
                hasTopLevelHeaders: false,
                topLevelHasAuth: false,
              },
              {
                defaultViewport: null,
                hasWsOptions: false,
                hasTopLevelHeaders: true,
                topLevelHasAuth: true,
              },
              {
                defaultViewport: null,
                hasWsOptions: false,
                hasTopLevelHeaders: true,
                topLevelHasAuth: true,
              },
            ]);
            expect(viewportDuring).toEqual(viewportBefore);
          },
        );
        await clientCase.check(
          "Puppeteer 25.9.0 drives the lent Proving ground page and closing ends the attach without closing the browser",
          () => {
            expect(visiblePages).toHaveLength(1);
            expect(reservedWhileLent).toBeInstanceOf(SessionReservedError);
            expect(readBack1).toBe("PuppeteerLegacyHeaders");
            expect(readBack2).toBe("PuppeteerLegacyCached");
            expect(siblingStillAlive).toBe(6);
            expect(otherHref).toBe(statusUrl);
          },
        );
      },
    );
  },
);
