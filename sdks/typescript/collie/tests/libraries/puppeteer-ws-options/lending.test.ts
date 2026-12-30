// Conformance test for `lendToPuppeteer(page, puppeteer)` with a pinned
// Puppeteer version that accepts `wsOptions.headers` (puppeteer-core 26.3.0)
// against a real Goodfetch Collie engine and Proving ground page
// (ADRs 0069, 0072, 0089, 0099; issue #1325).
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
  "lendToPuppeteer with wsOptions.headers (puppeteer-core 26.3.0)",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 1325);
    test.override("withBrowser", true);

    test(
      "sends token through wsOptions.headers with defaultViewport: null, drives the Proving ground page, and closing ends the attach without closing the browser",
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
        expect(version).toBe("26.3.0");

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
          readonly usedWsOptionsHeaders: boolean;
          readonly usedTopLevelHeaders: boolean;
          readonly tokenInUrl: boolean;
        }[] = [];

        const observedPuppeteer = {
          connect: async (options: PuppeteerConnectOptions) => {
            const browser = await puppeteerConnect(options);
            const hasTopLevelHeaders = "headers" in options;
            const wsHeaders = "wsOptions" in options ? options.wsOptions.headers : undefined;
            const auth = wsHeaders?.["Authorization"] ?? "";
            const token = auth.replace(/^Bearer /, "");
            observedCalls.push({
              defaultViewport: options.defaultViewport,
              usedWsOptionsHeaders: auth.startsWith("Bearer ") && token.length > 8,
              usedTopLevelHeaders: hasTopLevelHeaders,
              tokenInUrl: token.length > 0 && options.browserWSEndpoint.includes(token),
            });
            return browser;
          },
        };

        // 1. Drive the lent Proving ground page through `lendToPuppeteer`, open a
        //    second tab, then close the returned Puppeteer page object.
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
            el.value = "PuppeteerWsOptions";
          }
        });

        const extraTab = await pptrPage.browser().newPage();
        await extraTab.goto(statusUrl);

        await pptrPage.close();
        await pptrPage.close();

        const readBackByCollie = await lentPage.evaluate("document.querySelector('#name').value");
        const siblingStillAlive = await siblingPage.evaluate("2 + 2");

        // 2. Direct `browser.close()` (which sends CDP `Browser.close`) via the
        //    unmodified `puppeteer` default export ends the attach and never closes
        //    the browser or Collie's page.
        const pptrPage2 = await lendToPuppeteer(lentPage, puppeteer);
        await pptrPage2.evaluate(() => {
          const el = document.querySelector("#name");
          if (el instanceof HTMLInputElement) {
            el.value = "PuppeteerBrowserClose";
          }
        });
        await pptrPage2.browser().close();

        // 3. Second call through `observedPuppeteer` hits the cached `wsOptions.headers` path.
        const pptrPage3 = await lendToPuppeteer(lentPage, observedPuppeteer);
        await pptrPage3.close();

        const readBackAfterBrowserClose = await lentPage.evaluate(
          "document.querySelector('#name').value",
        );

        // Verify a fresh lend succeeds immediately and the other Session stayed intact.
        const finalEp = await lentPage.lend();
        await finalEp.close();
        const otherHref = await otherPage.evaluate("location.href");
        await run.finish();

        await clientCase.check(
          "lendToPuppeteer sends the attach token through wsOptions.headers (without top-level headers) and sets defaultViewport: null",
          () => {
            expect(observedCalls).toEqual([
              {
                defaultViewport: null,
                usedWsOptionsHeaders: true,
                usedTopLevelHeaders: false,
                tokenInUrl: false,
              },
              {
                defaultViewport: null,
                usedWsOptionsHeaders: true,
                usedTopLevelHeaders: false,
                tokenInUrl: false,
              },
            ]);
            expect(viewportDuring).toEqual(viewportBefore);
          },
        );
        await clientCase.check(
          "Puppeteer sees only the lent page's Session and drives the Proving ground page",
          () => {
            expect(visiblePages).toHaveLength(1);
            expect(reservedWhileLent).toBeInstanceOf(SessionReservedError);
            expect(readBackByCollie).toBe("PuppeteerWsOptions");
            expect(readBackAfterBrowserClose).toBe("PuppeteerBrowserClose");
          },
        );
        await clientCase.check(
          "closing the helper or Browser.close ends the attach and never closes the browser",
          () => {
            expect(siblingStillAlive).toBe(4);
            expect(otherHref).toBe(statusUrl);
          },
        );
      },
    );
  },
);
