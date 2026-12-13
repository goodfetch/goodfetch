// On-demand paired Playwright + native browser PerformanceObserver lab check
// for the built documentation website (ADR 0071, decision D7, zero Lighthouse CI).
// Measures LCP, INP, W3C session-window CLS, and Long Animation Frames (>= 50 ms)
// across representative built routes, supporting optional paired A/B comparison
// via `GOODFETCH_LAB_BASE_DIR`.
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { expect, test } from "@goodfetch/test-support/playwright";
import { serveStatic } from "@goodfetch/test-support/serve-static";
import type { BrowserContext } from "@playwright/test";
import {
  comparePairedCwvRuns,
  computeInpMs,
  computeSessionWindowCls,
  DEFAULT_CWV_BUDGETS,
  evaluateCwvBudgets,
  filterLongAnimationFrames,
  summarizeRouteSamples,
  WEB_VITALS_INIT_SCRIPT,
  type CwvRouteSample,
  type CwvRouteSummary,
  type EventTimingSample,
  type LayoutShiftSample,
  type LoafSample,
} from "../../src/web-vitals-lab.ts";
import { base, built, serveSite, type Site } from "../site.ts";

interface RawWebVitalsStore {
  readonly lcpMs: number | null;
  readonly layoutShifts: readonly LayoutShiftSample[];
  readonly events: readonly EventTimingSample[];
  readonly loafs: readonly LoafSample[];
  readonly supported: {
    readonly lcp: boolean;
    readonly cls: boolean;
    readonly event: boolean;
    readonly loaf: boolean;
  };
}

const DEFAULT_LAB_ROUTES = [
  "",
  "collie",
  "collie/install",
  "collie/runs",
  "foxhound",
  "foxhound/runs",
  "accessibility",
] as const;

const REPORT_PATH = resolve(built, "..", "lab-cwv-report.json");

function parseLabRoutes(): string[] {
  const override = process.env["GOODFETCH_LAB_ROUTES"];
  if (override === undefined || override.trim() === "") {
    return [...DEFAULT_LAB_ROUTES];
  }
  return override
    .split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);
}

function parseTrials(): number {
  const raw = process.env["GOODFETCH_LAB_TRIALS"];
  if (raw === undefined || raw.trim() === "") {
    return 2;
  }
  const parsed = Number.parseInt(raw, 10);
  if (!Number.isInteger(parsed) || parsed < 1) {
    throw new RangeError(`GOODFETCH_LAB_TRIALS must be a positive integer, got ${raw}`);
  }
  return parsed;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function parseRawWebVitals(value: unknown): RawWebVitalsStore {
  if (!isRecord(value)) {
    throw new Error("window.goodfetchWebVitals was not initialized");
  }
  const supportedRaw = value["supported"];
  const supported = isRecord(supportedRaw)
    ? {
        lcp: Boolean(supportedRaw["lcp"]),
        cls: Boolean(supportedRaw["cls"]),
        event: Boolean(supportedRaw["event"]),
        loaf: Boolean(supportedRaw["loaf"]),
      }
    : { lcp: false, cls: false, event: false, loaf: false };

  const rawLcp = value["lcpMs"];
  const lcpMs = typeof rawLcp === "number" && Number.isFinite(rawLcp) ? rawLcp : null;

  const layoutShifts: LayoutShiftSample[] = [];
  if (Array.isArray(value["layoutShifts"])) {
    for (const item of value["layoutShifts"]) {
      if (isRecord(item)) {
        layoutShifts.push({
          startTime: Number(item["startTime"] ?? 0),
          value: Number(item["value"] ?? 0),
          hadRecentInput: Boolean(item["hadRecentInput"]),
        });
      }
    }
  }

  const events: EventTimingSample[] = [];
  if (Array.isArray(value["events"])) {
    for (const item of value["events"]) {
      if (isRecord(item)) {
        events.push({
          interactionId: Number(item["interactionId"] ?? 0),
          duration: Number(item["duration"] ?? 0),
          name: typeof item["name"] === "string" ? item["name"] : "",
        });
      }
    }
  }

  const loafs: LoafSample[] = [];
  if (Array.isArray(value["loafs"])) {
    for (const item of value["loafs"]) {
      if (isRecord(item)) {
        loafs.push({
          startTime: Number(item["startTime"] ?? 0),
          duration: Number(item["duration"] ?? 0),
          blockingDuration: Number(item["blockingDuration"] ?? 0),
        });
      }
    }
  }

  return { lcpMs, layoutShifts, events, loafs, supported };
}

async function measureRoute(
  context: BrowserContext,
  site: Site,
  route: string,
): Promise<{ sample: CwvRouteSample; supported: RawWebVitalsStore["supported"] }> {
  const page = await context.newPage();
  try {
    await page.addInitScript({ content: WEB_VITALS_INIT_SCRIPT });
    const response = await page.goto(site.at(route), { waitUntil: "load" });
    expect(response?.status(), `${route || "/"} HTTP status`).toBe(200);
    await expect(page.locator("html")).toHaveAttribute("data-has-hydrated", "true");

    // Wait two animation frames so initial paint & LCP finalize before interaction.
    await page.evaluate(
      () =>
        new Promise<void>((resolveFrame) => {
          requestAnimationFrame(() => {
            requestAnimationFrame(() => {
              resolveFrame();
            });
          });
        }),
    );

    // Trigger a real user interaction so PerformanceObserver("event") records an
    // interactionId for INP without navigating away from the route.
    const themeToggle = page.getByRole("button", { name: /mode/i }).first();
    const detailsToggle = page.locator("details summary").first();
    if ((await themeToggle.count()) > 0 && (await themeToggle.isVisible())) {
      await themeToggle.click();
    } else if ((await detailsToggle.count()) > 0 && (await detailsToggle.isVisible())) {
      await detailsToggle.click();
    } else {
      await page
        .locator("main")
        .first()
        .click({ position: { x: 8, y: 8 } });
    }

    // Allow the interaction paint and buffered PerformanceObserver callbacks to flush.
    await page.evaluate(
      () =>
        new Promise<void>((resolveFrame) => {
          requestAnimationFrame(() => {
            requestAnimationFrame(() => {
              resolveFrame();
            });
          });
        }),
    );

    const raw: unknown = await page.evaluate(() => Reflect.get(globalThis, "goodfetchWebVitals"));
    const parsed = parseRawWebVitals(raw);
    const sample: CwvRouteSample = {
      route: route === "" ? "/" : route,
      lcpMs: parsed.lcpMs,
      inpMs: computeInpMs(parsed.events),
      cls: computeSessionWindowCls(parsed.layoutShifts),
      loafs: filterLongAnimationFrames(parsed.loafs),
    };
    return { sample, supported: parsed.supported };
  } finally {
    await page.close();
  }
}

async function serveBuiltDir(dir: string): Promise<Site> {
  if (!existsSync(join(dir, "sitemap.xml"))) {
    throw new Error(`${dir} holds no built docs site (missing sitemap.xml)`);
  }
  const server = await serveStatic(dir, base);
  return { ...server, at: (path) => new URL(path, server.url).href };
}

test("measures paired LCP, INP, CLS, and LoAF >= 50 ms via native PerformanceObserver", async ({
  context,
}) => {
  const routes = parseLabRoutes();
  const trials = parseTrials();
  const headSite = await serveSite();
  const baseDir = process.env["GOODFETCH_LAB_BASE_DIR"];
  const baseSite = baseDir !== undefined && baseDir !== "" ? await serveBuiltDir(baseDir) : null;

  try {
    const headSamples = new Map<string, CwvRouteSample[]>();
    const baseSamples = new Map<string, CwvRouteSample[]>();
    let observedSupport: RawWebVitalsStore["supported"] | null = null;

    for (let trial = 0; trial < trials; trial += 1) {
      for (const route of routes) {
        const routeKey = route === "" ? "/" : route;
        // Alternate A/B order across trials when paired with a base build to cancel warm-cache drift.
        const order: readonly ("head" | "base")[] =
          baseSite === null ? ["head"] : trial % 2 === 0 ? ["base", "head"] : ["head", "base"];

        for (const side of order) {
          const targetSite = side === "head" ? headSite : baseSite;
          if (targetSite === null) {
            continue;
          }
          const measured = await measureRoute(context, targetSite, route);
          observedSupport = measured.supported;
          const bucket = side === "head" ? headSamples : baseSamples;
          const existing = bucket.get(routeKey) ?? [];
          existing.push(measured.sample);
          bucket.set(routeKey, existing);
        }
      }
    }

    expect(observedSupport, "PerformanceObserver support flags captured").not.toBeNull();
    expect(observedSupport?.lcp, "Chromium supports largest-contentful-paint").toBe(true);
    expect(observedSupport?.cls, "Chromium supports layout-shift").toBe(true);
    expect(observedSupport?.event, "Chromium supports event timing (INP)").toBe(true);
    expect(observedSupport?.loaf, "Chromium supports long-animation-frame").toBe(true);

    const headSummaries: CwvRouteSummary[] = routes.map((route) => {
      const routeKey = route === "" ? "/" : route;
      return summarizeRouteSamples(routeKey, headSamples.get(routeKey) ?? []);
    });

    const baseSummaries: CwvRouteSummary[] | null =
      baseSite === null
        ? null
        : routes.map((route) => {
            const routeKey = route === "" ? "/" : route;
            return summarizeRouteSamples(routeKey, baseSamples.get(routeKey) ?? []);
          });

    const paired =
      baseSummaries === null ? null : comparePairedCwvRuns(baseSummaries, headSummaries);
    const evaluation = evaluateCwvBudgets(headSummaries, DEFAULT_CWV_BUDGETS);

    mkdirSync(dirname(REPORT_PATH), { recursive: true });
    writeFileSync(
      REPORT_PATH,
      `${JSON.stringify(
        {
          trials,
          budgets: DEFAULT_CWV_BUDGETS,
          head: headSummaries,
          ...(baseSummaries !== null ? { base: baseSummaries } : {}),
          ...(paired !== null ? { paired } : {}),
          evaluation,
        },
        null,
        2,
      )}\n`,
      "utf8",
    );

    for (const summary of headSummaries) {
      expect(summary.lcpMedianMs, `${summary.route} captured LCP`).not.toBeNull();
      expect(summary.inpMedianMs, `${summary.route} captured INP`).not.toBeNull();
    }
    expect(
      evaluation.failures,
      `CWV/LoAF budget failures: ${JSON.stringify(evaluation.failures)}`,
    ).toEqual([]);
  } finally {
    await headSite.close();
    if (baseSite !== null) {
      await baseSite.close();
    }
  }
});
