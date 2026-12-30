// Conformance test for `lendToPlaywright(page, chromium)` against a real
// Goodfetch Collie engine and Proving ground page using a pinned Playwright
// package (ADRs 0069, 0072, 0089, 0099; issue #1325).
import { Collie, SessionReservedError, lendToPlaywright } from "@goodfetch/collie";
import { failure, taskStartUrl, test } from "@goodfetch/test-support";
import { chromium } from "playwright";
import { describe, expect } from "vitest";

describe("lendToPlaywright on a lent Proving ground page", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 1325);
  test.override("withBrowser", true);

  test(
    "connects with noDefaults: true, drives the lent Proving ground page, and closing ends the attach without closing the browser",
    {
      tags: [
        "client_case/lend-to-playwright",
        "attached",
        "story:11-139",
        "operation:page.lend",
        "operation:cdp_endpoint.close",
      ],
    },
    async ({ env, provingGround, clientCase }) => {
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

      // 1. Drive the lent Proving ground page through `lendToPlaywright`, create a
      //    second tab inside the lent Session, then close the returned Playwright page.
      const pwPage = await lendToPlaywright(lentPage, chromium);
      const pwBrowser = pwPage.context().browser();
      expect(pwBrowser).not.toBeNull();

      const visibleContextCount = pwBrowser?.contexts().length ?? 0;
      const visiblePageCount = pwPage.context().pages().length;
      const viewportDuring = await pwPage.evaluate(() => [window.innerWidth, window.innerHeight]);
      const reservedWhileLent = await failure(siblingPage.lend());

      await pwPage.locator("#name").fill("PlaywrightHelper");
      const extraTab = await pwPage.context().newPage();
      await extraTab.goto(statusUrl);

      // Closing the helper's returned object ends the attach and closes library-created
      // tabs without closing Collie's page or the browser.
      await pwPage.close();
      await pwPage.close();

      const readBackByCollie = await lentPage.evaluate("document.querySelector('#name').value");
      const siblingStillAlive = await siblingPage.evaluate("1 + 1");

      // 2. Scoped `await using` also ends the attach cleanly and leaves Collie's page alive.
      {
        await using pwPage2 = await lendToPlaywright(lentPage, chromium);
        await pwPage2.locator("#name").fill("PlaywrightScoped");
      }
      const readBackAfterScoped = await lentPage.evaluate("document.querySelector('#name').value");

      // 3. Closing Playwright's browser directly also ends the attach without closing the browser.
      const pwPage3 = await lendToPlaywright(lentPage, chromium);
      await pwPage3.context().browser()?.close();
      const readBackAfterBrowserClose = await lentPage.evaluate(
        "document.querySelector('#name').value",
      );

      // Confirm another lend succeeds immediately and other Session stayed untouched.
      const finalEp = await lentPage.lend();
      await finalEp.close();
      const otherHref = await otherPage.evaluate("location.href");
      await run.finish();

      await clientCase.check(
        "Playwright sees only the lent page's Session, preserves viewport defaults, and drives the Proving ground page",
        () => {
          expect(visibleContextCount).toBe(1);
          expect(visiblePageCount).toBe(1);
          expect(viewportDuring).toEqual(viewportBefore);
          expect(reservedWhileLent).toBeInstanceOf(SessionReservedError);
          expect(readBackByCollie).toBe("PlaywrightHelper");
          expect(readBackAfterScoped).toBe("PlaywrightScoped");
          expect(readBackAfterBrowserClose).toBe("PlaywrightScoped");
        },
      );
      await clientCase.check(
        "closing the helper ends the attach and never closes Collie's page or browser",
        () => {
          expect(siblingStillAlive).toBe(2);
          expect(otherHref).toBe(statusUrl);
        },
      );
    },
  );
});
