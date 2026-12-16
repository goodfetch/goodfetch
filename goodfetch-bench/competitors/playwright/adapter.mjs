// Layer 3 Playwright (`playwright 1.64.1`) competitor adapter speaking symmetric
// `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON) protocols
// (spec #4144, ticket #4175; fairness & Chrome parity fixes in #4728).
import { chromium } from "playwright";
import {
  assertLaunchedBrowserParity,
  buildChromeHostResolverArgs,
  buildCollieActionabilityOutput,
  buildRenderedTrialOutput,
  extractChromeMajor,
  extractHostIp,
  fetchProvingGroundTaskUrls,
  isW8ReportPage,
  isW8Scenario,
  nextInstanceId,
  parseW8TerminalReportBody,
  readRenderedPageEvidence,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
  runColliePlan,
  runW8Plan,
  sandboxFromLaunchArgs,
  w8UrlPathname,
} from "../../scaffolds/node/runtime.mjs";

function resolvePlaywrightChrome(spec) {
  return resolveCanonicalChrome(spec, {
    fallbackExecutable: () => chromium.executablePath(),
    missingMessage:
      "no canonical Chromium binary available (set CHROME_BIN or install Playwright's pinned Chromium)",
  });
}

// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
// keep the adapter process warm across `--warm` trials, but launch and close a
// fresh Chromium instance per trial so no adapter skips browser launch cost.
async function runCollieActionabilityTrial(spec, started) {
  const chromeInfo = resolvePlaywrightChrome(spec);
  const pgAddr = spec.proving_ground_addr;
  const hostIp = extractHostIp(pgAddr);
  const force = Boolean(spec.extra?.force);
  const guardMode = force ? "guard-off" : "guard-on";
  const actionTimeout = Math.max(100, Number(spec.extra?.action_timeout_ms || 1000));
  const plan = Array.isArray(spec.extra?.plan) ? spec.extra.plan : [];
  const taskUrls = await fetchProvingGroundTaskUrls(pgAddr);

  const browser = await chromium.launch({
    headless: true,
    executablePath: chromeInfo.executablePath,
    args: buildChromeHostResolverArgs(hostIp),
  });

  let outcome;
  try {
    assertLaunchedBrowserParity(browser.version(), chromeInfo, "Playwright");
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();
    outcome = await runColliePlan({
      pgAddr,
      taskUrls,
      plan,
      page,
      timeoutMs: spec.timeout_ms || 30000,
      executeStep: async (targetPage, step) => {
        if (step.action === "click") {
          await targetPage.locator(step.selector).click({ force, timeout: actionTimeout });
        } else if (step.action === "fill") {
          await targetPage
            .locator(step.selector)
            .fill(step.value, { force, timeout: actionTimeout });
        } else if (step.action === "press") {
          await targetPage.locator(step.selector).press(step.key, { timeout: actionTimeout });
        }
      },
      classifyError: (err) => {
        const msg = String(err?.message || "");
        if (msg.includes("strict mode violation")) return "strict_mode_violation";
        if (msg.includes("Timeout")) return "timeout";
        return err?.name ? String(err.name) : "action_error";
      },
    });
    await context.close();
  } finally {
    await browser.close();
  }

  return buildCollieActionabilityOutput({
    guardMode,
    force,
    totalAttempted: outcome.totalAttempted,
    totalSucceeded: outcome.totalSucceeded,
    results: outcome.results,
    items: outcome.items,
    started,
  });
}

function isW8TerminalReportResponse(res, expectedPathname) {
  const req = res.request();
  if (req.method() !== "POST") return false;
  if (!w8UrlPathname(res.url(), "").endsWith("/reports")) return false;
  return parseW8TerminalReportBody(req.postData() || "", expectedPathname);
}

async function gotoW8Page(page, url, taskPath, timeoutMs) {
  const pathname = w8UrlPathname(url, taskPath);
  const reportWaiter = isW8ReportPage(pathname)
    ? page
        .waitForResponse((res) => isW8TerminalReportResponse(res, pathname), {
          timeout: Math.min(timeoutMs, 16_000),
        })
        .catch(() => null)
    : null;
  const resp = await page.goto(url, { waitUntil: "load", timeout: timeoutMs });
  if (reportWaiter) {
    await reportWaiter;
  } else {
    await page
      .waitForLoadState("networkidle", { timeout: Math.min(timeoutMs, 5_000) })
      .catch(() => null);
  }
  return resp;
}

async function runW8AntibotTrial(spec, started, warmEngineInstanceId = null) {
  const chromeInfo = resolvePlaywrightChrome(spec);
  const hostIp = extractHostIp(spec.proving_ground_addr || "127.0.0.1:80");
  const launchArgs = buildChromeHostResolverArgs(hostIp, {
    requireSandbox: spec?.extra?.require_sandbox,
  });
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const viewport = requestedViewportForSpec(spec);

  const w8Arm =
    typeof spec?.extra?.w8_arm === "string" ? spec.extra.w8_arm.trim().toLowerCase() : "";
  const isStockHeadful =
    w8Arm === "stock-headful-chrome" ||
    spec?.extra?.w8_access_dimensions?.control === "stock_headful";

  const openStart = performance.now();
  const browser = await chromium.launch({
    headless: !isStockHeadful,
    executablePath: chromeInfo.executablePath,
    args: launchArgs,
  });
  const openElapsedMs = performance.now() - openStart;
  const browserInstanceId = nextInstanceId("playwright-browser");
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId("playwright-cold");

  let w8Result;
  try {
    assertLaunchedBrowserParity(browser.version(), chromeInfo, "Playwright");
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport });
    try {
      const page = await context.newPage();
      try {
        w8Result = await runW8Plan({
          spec,
          started,
          fallbackMajor: extractChromeMajor(chromeInfo.versionString, 159),
          control: isStockHeadful ? "stock_headful" : "stock_headless",
          visitTask: async ({ url, taskPath, timeoutMs, readUserAgent }) => {
            const resp = await gotoW8Page(page, url, taskPath, timeoutMs);
            const html = await page.content();
            const title = await page.title();
            const userAgent = readUserAgent ? await page.evaluate(() => navigator.userAgent) : null;
            return { status: resp?.status() ?? 0, html, title, userAgent };
          },
        });
      } finally {
        await page.close();
      }
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  return buildRenderedTrialOutput({
    label: "Playwright",
    targetPages: w8Result.targetPages,
    items: w8Result.items,
    launched: true,
    firstResultMs: w8Result.firstResultMs,
    lastConsumedMs: w8Result.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
    errorVerb: "completed",
    errorUnit: "W8 tasks",
  });
}

async function runTrial(spec, warmEngineInstanceId = null) {
  const started = performance.now();
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  if (isW8Scenario(spec.scenario)) {
    return runW8AntibotTrial(spec, started, warmEngineInstanceId);
  }
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeoutMs = Math.max(5000, Number(spec.timeout_ms || 30000));
  const chromeInfo = resolvePlaywrightChrome(spec);
  const hostIp = extractHostIp(spec.proving_ground_addr);
  const launchArgs = buildChromeHostResolverArgs(hostIp, {
    requireSandbox: spec?.extra?.require_sandbox,
  });
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const viewport = requestedViewportForSpec(spec);

  const openStart = performance.now();
  const browser = await chromium.launch({
    headless: true,
    executablePath: chromeInfo.executablePath,
    args: launchArgs,
  });
  const openElapsedMs = performance.now() - openStart;
  const browserInstanceId = nextInstanceId("playwright-browser");
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId("playwright-cold");

  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };
  try {
    assertLaunchedBrowserParity(browser.version(), chromeInfo, "Playwright");
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport });
    try {
      crawlResult = await runBoundedCrawl({
        seedUrl: spec.seed_url,
        seedOrigin: null,
        target: targetPages,
        concurrency,
        started,
        openPage: async () => {
          const page = await context.newPage();
          return { page, close: () => page.close() };
        },
        visitPage: async (page, url) => {
          const resp = await page.goto(url, { waitUntil: "load", timeout: timeoutMs });
          const status = resp?.status() ?? 0;
          if (status !== 200) {
            return { status, bytes: 0, hrefs: [] };
          }
          const html = await page.content();
          const pageEvidence = await page.evaluate(readRenderedPageEvidence);
          const hrefs =
            targetPages > 1
              ? await page.evaluate(() =>
                  Array.from(document.querySelectorAll("a[href]")).map((a) => a.href),
                )
              : [];
          return {
            status,
            scriptMarker: pageEvidence.scriptMarker,
            renderedPage: {
              account,
              viewport: { width: pageEvidence.width, height: pageEvidence.height },
              sandbox,
            },
            bytes: Buffer.byteLength(html),
            hrefs,
          };
        },
      });
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  return buildRenderedTrialOutput({
    label: "Playwright",
    targetPages,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
  });
}

runAdapterCli({
  onWarmStart: () => {
    // Verify canonical CHROME_BIN and version parity at browser-arm startup (fail closed).
    resolvePlaywrightChrome(null);
    return nextInstanceId("playwright-warm");
  },
  runTrial: (spec, warmEngineInstanceId) => runTrial(spec, warmEngineInstanceId ?? null),
}).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
