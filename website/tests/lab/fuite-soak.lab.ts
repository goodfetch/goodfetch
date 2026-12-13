// On-demand 100-route fuite-style SPA memory-leak soak on the built
// documentation website. Navigates across 100 built routes using client-side
// SPA routing (asserting zero full-document reloads) and checks post-GC
// retained DOM nodes, JS event listeners, detached DOM nodes, and JS heap
// usage via Chrome DevTools Protocol.
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { expect, test, type CDPSession, type Page } from "@playwright/test";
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

/**
 * Triggers a client-side Docusaurus SPA navigation to `targetPathname` by
 * clicking a real internal link when present, or dispatching a React Router
 * client navigation via History API + popstate when the route is not linked
 * directly on the current page.
 */
async function spaNavigate(page: Page, targetPathname: string): Promise<void> {
  const clicked = await page.evaluate((pathname) => {
    const anchors = document.querySelectorAll("a[href]");
    for (const anchor of anchors) {
      if (anchor instanceof HTMLAnchorElement) {
        const url = new URL(anchor.href, window.location.origin);
        if (url.origin === window.location.origin && url.pathname === pathname) {
          anchor.click();
          return true;
        }
      }
    }
    window.history.pushState(null, "", pathname);
    window.dispatchEvent(new PopStateEvent("popstate"));
    return false;
  }, targetPathname);
  void clicked;
  await expect(page).toHaveURL((url) => url.pathname === targetPathname, { timeout: 15_000 });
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
    const startRoute = "collie";
    const startPathname = `${base}${startRoute}`;

    const response = await page.goto(site.at(startRoute), { waitUntil: "load" });
    expect(response?.status()).toBe(200);
    await expect(page.locator("html")).toHaveAttribute("data-has-hydrated", "true");

    // Pass 1: warm up lazy webpack chunk caches and one-time `<link rel="prefetch">`
    // entries across the 100 soak routes so Pass 2 isolates true per-navigation leaks
    // (matching fuite's warmup + repeated-iteration methodology).
    for (const warmupRoute of soakRoutes) {
      const targetPathname = warmupRoute === "" ? base : `${base}${warmupRoute}`;
      await spaNavigate(page, targetPathname);
    }
    await spaNavigate(page, startPathname);

    const baseline = await collectHeapSnapshot(cdp, page);

    // Pass 2: execute 100 client-side SPA navigations and verify zero unbounded
    // growth in DOM nodes, event listeners, detached DOM nodes, or JS heap.
    for (const route of soakRoutes) {
      const targetPathname = route === "" ? base : `${base}${route}`;
      await spaNavigate(page, targetPathname);
    }
    await spaNavigate(page, startPathname);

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
