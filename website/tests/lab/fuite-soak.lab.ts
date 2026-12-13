// On-demand 100-route fuite-style SPA memory-leak soak on the built
// documentation website. Navigates across 100 built routes using client-side
// SPA routing (asserting zero full-document reloads) and checks post-GC
// retained DOM nodes, JS event listeners, detached DOM nodes, and JS heap
// usage via Chrome DevTools Protocol.
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { expect, test } from "@goodfetch/test-support/playwright";
import type { CDPSession, Page } from "@playwright/test";
import {
  DEFAULT_LEAK_SOAK_BUDGETS,
  DEFAULT_SOAK_ROUTE_COUNT,
  evaluateLeakSoak,
  selectSoakRoutes,
  type HeapMetricsSnapshot,
} from "../../src/spa-leak-soak.ts";
import { base, built, serveSite, sitemapPages } from "../site.ts";

const REPORT_PATH = resolve(built, "..", "lab-fuite-soak.json");

function parseSoakRouteCount(): number {
  const raw = process.env["GOODFETCH_LAB_SOAK_ROUTES"];
  if (raw === undefined || raw.trim() === "") {
    return DEFAULT_SOAK_ROUTE_COUNT;
  }
  const parsed = Number.parseInt(raw, 10);
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new RangeError(`GOODFETCH_LAB_SOAK_ROUTES must be a positive integer, got ${raw}`);
  }
  return parsed;
}

async function forceGarbageCollection(cdp: CDPSession, page: Page): Promise<void> {
  await cdp.send("HeapProfiler.collectGarbage");
  await page.evaluate(
    () =>
      new Promise<void>((resolveFrame) => {
        requestAnimationFrame(() => {
          resolveFrame();
        });
      }),
  );
  await cdp.send("HeapProfiler.collectGarbage");
}

async function countDetachedDomNodes(cdp: CDPSession): Promise<number> {
  const proto = await cdp.send("Runtime.evaluate", {
    expression: "Node.prototype",
    returnByValue: false,
  });
  const protoId = proto.result.objectId;
  if (protoId === undefined) {
    return 0;
  }
  try {
    const queried = await cdp.send("Runtime.queryObjects", {
      prototypeObjectId: protoId,
    });
    const objectsId = queried.objects.objectId;
    if (objectsId === undefined) {
      return 0;
    }
    try {
      const counted = await cdp.send("Runtime.callFunctionOn", {
        objectId: objectsId,
        functionDeclaration: `function() {
          let detached = 0;
          for (let i = 0; i < this.length; i += 1) {
            const node = this[i];
            if (node && node.nodeType === 1 && node.isConnected === false) {
              detached += 1;
            }
          }
          return detached;
        }`,
        returnByValue: true,
      });
      return typeof counted.result.value === "number" ? counted.result.value : 0;
    } finally {
      await cdp.send("Runtime.releaseObject", { objectId: objectsId });
    }
  } finally {
    await cdp.send("Runtime.releaseObject", { objectId: protoId });
  }
}

async function collectHeapSnapshot(cdp: CDPSession, page: Page): Promise<HeapMetricsSnapshot> {
  await forceGarbageCollection(cdp, page);
  const metrics = await cdp.send("Performance.getMetrics");
  const byName = new Map(metrics.metrics.map((entry) => [entry.name, entry.value]));
  const detachedDomNodes = await countDetachedDomNodes(cdp);
  return {
    domNodes: byName.get("Nodes") ?? 0,
    jsEventListeners: byName.get("JSEventListeners") ?? 0,
    detachedDomNodes,
    jsHeapUsedBytes: byName.get("JSHeapUsedSize") ?? 0,
  };
}

interface RouteExpectation {
  readonly pathname: string;
  readonly expectedTitle: string;
  readonly expectedH1: string;
  readonly expectedDocIdClass: string | null;
}

function decodeHtmlEntities(input: string): string {
  return input
    .replaceAll("&amp;", "&")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&#x27;", "'");
}

function loadRouteExpectation(route: string): RouteExpectation {
  const htmlPath = route === "" ? join(built, "index.html") : join(built, `${route}.html`);
  const actualPath = existsSync(htmlPath) ? htmlPath : join(built, route, "index.html");
  if (!existsSync(actualPath)) {
    throw new Error(`Built HTML missing for soak route "${route}" under ${built}`);
  }
  const html = readFileSync(actualPath, "utf8");
  const titleMatch = html.match(/<title[^>]*>([^<]+)<\/title>/);
  const mainMatch = html.match(/<main[\s\S]*?<\/main>/);
  const h1Source = mainMatch?.[0] ?? html;
  const h1Match = h1Source.match(/<h1[^>]*>([\s\S]*?)<\/h1>/);
  const docIdMatch = html.match(/docs-doc-id-[^\s"]+/);
  if (titleMatch?.[1] === undefined || h1Match?.[1] === undefined) {
    throw new Error(`Built HTML for "${route}" missing <title> or <h1>`);
  }
  const expectedTitle = decodeHtmlEntities(titleMatch[1]).replace(/\s+/g, " ").trim();
  const expectedH1 = decodeHtmlEntities(h1Match[1].replace(/<[^>]+>/g, ""))
    .replace(/\s+/g, " ")
    .trim();
  return {
    pathname: route === "" ? base : `${base}${route}`,
    expectedTitle,
    expectedH1,
    expectedDocIdClass: docIdMatch?.[0] ?? null,
  };
}

/**
 * Triggers a client-side Docusaurus SPA navigation to `target` by clicking a
 * real internal link when present, or dispatching a React Router client
 * navigation via History API + popstate when the route is not linked directly
 * on the current page, then waits for the target route's async chunk to mount
 * and render (canonical URL, document title, doc-id class, and non-404 `<h1>`).
 */
async function spaNavigate(page: Page, target: RouteExpectation): Promise<void> {
  await page.evaluate((pathname) => {
    const anchors = document.querySelectorAll("a[href]");
    for (const anchor of anchors) {
      if (anchor instanceof HTMLAnchorElement) {
        const url = new URL(anchor.href, window.location.origin);
        if (url.origin === window.location.origin && url.pathname === pathname) {
          anchor.click();
          return;
        }
      }
    }
    window.history.pushState(null, "", pathname);
    window.dispatchEvent(new PopStateEvent("popstate"));
  }, target.pathname);
  await page.waitForFunction(
    (expected) => {
      if (window.location.pathname !== expected.pathname) {
        return false;
      }
      const canonical = document.querySelector('link[rel="canonical"]');
      if (!(canonical instanceof HTMLLinkElement)) {
        return false;
      }
      try {
        if (new URL(canonical.href, window.location.origin).pathname !== expected.pathname) {
          return false;
        }
      } catch {
        return false;
      }
      if (document.title.replace(/\s+/g, " ").trim() !== expected.expectedTitle) {
        return false;
      }
      if (
        expected.expectedDocIdClass !== null &&
        !document.documentElement.classList.contains(expected.expectedDocIdClass)
      ) {
        return false;
      }
      const h1 = document.querySelector("main h1");
      if (h1 === null) {
        return false;
      }
      const heading = (h1.textContent ?? "").replace(/\s+/g, " ").trim();
      return heading === expected.expectedH1 && !/page not found/i.test(heading);
    },
    target,
    { timeout: 15_000 },
  );
  await expect(page.locator("main")).toBeVisible({ timeout: 15_000 });
}

test("100-route fuite-style SPA navigation soak leaks no retained DOM nodes, listeners, or detached heap", async ({
  context,
  page,
}) => {
  const site = await serveSite();
  const cdp = await context.newCDPSession(page);
  await cdp.send("Performance.enable");
  await cdp.send("HeapProfiler.enable");

  try {
    const allPages = sitemapPages();
    const routeCount = parseSoakRouteCount();
    const soakRoutes = selectSoakRoutes(allPages, routeCount);
    const soakTargets = soakRoutes.map((route) => loadRouteExpectation(route));
    const startRoute = "collie";
    const startTarget = loadRouteExpectation(startRoute);

    const response = await page.goto(site.at(startRoute), { waitUntil: "load" });
    expect(response?.status()).toBe(200);
    await expect(page.locator("html")).toHaveAttribute("data-has-hydrated", "true");

    // Pass 1: warm up lazy webpack chunk caches and one-time `<link rel="prefetch">`
    // entries across the 100 soak routes so Pass 2 isolates true per-navigation leaks
    // (matching fuite's warmup + repeated-iteration methodology).
    for (const warmupTarget of soakTargets) {
      await spaNavigate(page, warmupTarget);
    }
    await spaNavigate(page, startTarget);

    const baseline = await collectHeapSnapshot(cdp, page);

    // Pass 2: execute 100 client-side SPA navigations and verify zero unbounded
    // growth in DOM nodes, event listeners, detached DOM nodes, or JS heap.
    for (const target of soakTargets) {
      await spaNavigate(page, target);
    }
    await spaNavigate(page, startTarget);

    const final = await collectHeapSnapshot(cdp, page);

    const documentNavigations = await page.evaluate(
      () => performance.getEntriesByType("navigation").length,
    );
    expect(documentNavigations, "soak stayed strictly client-side SPA navigation").toBe(1);

    const evaluation = evaluateLeakSoak(
      baseline,
      final,
      soakRoutes.length,
      DEFAULT_LEAK_SOAK_BUDGETS,
    );

    mkdirSync(dirname(REPORT_PATH), { recursive: true });
    writeFileSync(
      REPORT_PATH,
      `${JSON.stringify(
        {
          routeCount: soakRoutes.length,
          startRoute,
          budgets: DEFAULT_LEAK_SOAK_BUDGETS,
          baseline,
          final,
          evaluation,
        },
        null,
        2,
      )}\n`,
      "utf8",
    );

    expect(
      evaluation.failures,
      `SPA memory-leak soak failures: ${JSON.stringify(evaluation.failures)}`,
    ).toEqual([]);
  } finally {
    await cdp.detach();
    await site.close();
  }
});
