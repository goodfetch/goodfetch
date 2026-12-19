/**
 * Layer 3 Puppeteer Core (`puppeteer-core@25.17.0`) and Stagehand
 * (`@browserbasehq/stagehand@4.4.0`) competitor adapter speaking symmetric
 * `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols
 * (spec #4144, ticket #4175; fairness & arm separation in #4728).
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { launch } from "puppeteer-core";
import {
  argValue,
  assertLaunchedBrowserParity,
  buildCollieActionabilityOutput,
  buildRenderedTrialOutput,
  extractChromeMajor,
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

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));

function readPinnedChromeBuild() {
  const pinsPath = path.resolve(
    ADAPTER_DIR,
    "..",
    "..",
    "..",
    "crates",
    "goodfetch-collie",
    "src",
    "pins.json",
  );
  try {
    const parsed = JSON.parse(fs.readFileSync(pinsPath, "utf8"));
    const build = parsed?.chrome_for_testing?.build;
    return typeof build === "string" && build.trim() ? build.trim() : null;
  } catch {
    return null;
  }
}

function platformChromeRelPath() {
  if (process.platform === "win32") {
    return path.join("chrome-win64", "chrome.exe");
  }
  if (process.platform === "darwin") {
    const archDir = process.arch === "arm64" ? "chrome-mac-arm64" : "chrome-mac-x64";
    return path.join(
      archDir,
      "Google Chrome for Testing.app",
      "Contents",
      "MacOS",
      "Google Chrome for Testing",
    );
  }
  return path.join("chrome-linux64", "chrome");
}

function resolveFallbackPinnedChrome() {
  const relExe = platformChromeRelPath();
  const pinnedBuild = readPinnedChromeBuild();
  const browsersRoots = [];
  if (process.env.GOODFETCH_BROWSERS_PATH) {
    browsersRoots.push(process.env.GOODFETCH_BROWSERS_PATH);
  }
  const home = os.homedir();
  browsersRoots.push(path.join(home, ".cache", "goodfetch", "browsers"));
  if (process.env.XDG_CACHE_HOME) {
    browsersRoots.push(path.join(process.env.XDG_CACHE_HOME, "goodfetch", "browsers"));
  }
  if (process.platform === "darwin") {
    browsersRoots.push(path.join(home, "Library", "Caches", "goodfetch", "browsers"));
    browsersRoots.push(path.join(home, "Library", "Application Support", "goodfetch", "browsers"));
  }

  for (const root of browsersRoots) {
    if (pinnedBuild) {
      const exact = path.join(root, "browser", "chrome-for-testing", pinnedBuild, "files", relExe);
      if (fs.existsSync(exact)) {
        return exact;
      }
    }
  }

  // Fallback to Playwright's installed Chromium root when CHROME_BIN and
  // GOODFETCH_BROWSERS_PATH are both unset during standalone validation.
  const pwRoots = [
    process.env.PLAYWRIGHT_BROWSERS_PATH,
    "/ms-playwright",
    path.join(home, ".cache", "ms-playwright"),
    ...(process.platform === "darwin"
      ? [path.join(home, "Library", "Caches", "ms-playwright")]
      : []),
  ].filter(Boolean);
  for (const root of pwRoots) {
    if (!fs.existsSync(root)) continue;
    let entries;
    try {
      entries = fs.readdirSync(root, { withFileTypes: true });
    } catch {
      continue;
    }
    const dirs = entries
      .filter((entry) => entry.isDirectory() && entry.name.startsWith("chromium-"))
      .map((entry) => entry.name)
      .toSorted((a, b) => b.localeCompare(a));
    for (const dirName of dirs) {
      const candidate = path.join(root, dirName, relExe);
      if (fs.existsSync(candidate)) {
        return candidate;
      }
    }
  }
  return null;
}

function resolvePuppeteerChrome(spec) {
  return resolveCanonicalChrome(spec, {
    fallbackExecutable: resolveFallbackPinnedChrome,
    missingMessage:
      "no canonical Chromium binary found (inject CHROME_BIN or prepare GOODFETCH_BROWSERS_PATH)",
  });
}

function resolverArgsForSpec(spec) {
  const args = ["--disable-dev-shm-usage"];
  if (spec?.extra?.require_sandbox === false) {
    args.push("--no-sandbox");
  }
  const addr = typeof spec?.proving_ground_addr === "string" ? spec.proving_ground_addr : "";
  const idx = addr.lastIndexOf(":");
  if (idx > 0) {
    const hostIp = addr.slice(0, idx);
    args.push(`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`);
  }
  return args;
}

// Direct input parity matching Collie and Playwright `fill` without
// character-by-character `page.type()` keystroke inflation.
async function directFillInput(page, selector, value) {
  await page.focus(selector);
  await page.$eval(
    selector,
    (el, newValue) => {
      const valString = String(newValue);
      if (el.isContentEditable) {
        el.innerText = valString;
      } else {
        el.value = valString;
      }
      el.dispatchEvent(new Event("input", { bubbles: true }));
      el.dispatchEvent(new Event("change", { bubbles: true }));
    },
    value,
  );
}

// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
// keep the adapter process warm across `--warm` trials, but always launch and
// close a fresh Chromium instance per trial (never reusing `sharedBrowserState`).
async function runCollieActionabilityTrial(spec, started) {
  const pgAddr = spec.proving_ground_addr;
  const plan = Array.isArray(spec.extra?.plan) ? spec.extra.plan : [];
  const taskUrls = await fetchProvingGroundTaskUrls(pgAddr);

  const chromeInfo = resolvePuppeteerChrome(spec);
  const browser = await launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    args: resolverArgsForSpec(spec),
  });

  let outcome;
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      const page = await context.newPage();
      outcome = await runColliePlan({
        pgAddr,
        taskUrls,
        plan,
        page,
        timeoutMs: Math.max(5000, Number(spec.timeout_ms || 30000)),
        executeStep: async (targetPage, step) => {
          if (step.action === "click") {
            await targetPage.click(step.selector);
          } else if (step.action === "fill") {
            await directFillInput(targetPage, step.selector, step.value);
          } else if (step.action === "press") {
            await targetPage.focus(step.selector);
            await targetPage.keyboard.press(step.key);
          }
        },
      });
      await page.close();
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  return buildCollieActionabilityOutput({
    guardMode: "guard-off",
    force: true,
    totalAttempted: outcome.totalAttempted,
    totalSucceeded: outcome.totalSucceeded,
    results: outcome.results,
    items: outcome.items,
    started,
  });
}

async function runStagehandTrial(spec, started, engineInstanceId) {
  const { Stagehand, localBrowser } = await import("@browserbasehq/stagehand");
  const chromeInfo = resolvePuppeteerChrome(spec);
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Math.max(5000, Number(spec.timeout_ms || 30000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const launchArgs = resolverArgsForSpec(spec);
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";

  const openStart = performance.now();
  const browser = await localBrowser.launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    args: [...launchArgs, `--window-size=${viewport.width},${viewport.height}`],
  });
  const openElapsedMs = performance.now() - openStart;
  const browserPid =
    typeof browser?.process === "function" ? (browser.process()?.pid ?? null) : null;
  const browserInstanceId = nextInstanceId("stagehand-browser");
  let stagehand = null;
  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };
  try {
    stagehand = await Stagehand.create({
      browser,
      logging: { level: "off" },
    });
    const ctx = stagehand.browser.context;
    const initialPages = await ctx.pages();
    const firstPage = initialPages[0] ?? (await ctx.newPage());

    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target,
      concurrency,
      started,
      openPage: async (index) => {
        if (index === 0) {
          if (typeof firstPage.setViewportSize === "function") {
            await firstPage.setViewportSize(viewport.width, viewport.height);
          }
          return { page: firstPage, close: async () => {} };
        }
        const page = await ctx.newPage();
        if (typeof page.setViewportSize === "function") {
          await page.setViewportSize(viewport.width, viewport.height);
        }
        return { page, close: () => page.close() };
      },
      visitPage: async (page, url) => {
        const resp = await page.goto(url, { waitUntil: "load", timeout });
        const status = typeof resp?.status === "function" ? resp.status() : (resp?.status ?? 200);
        const title = await page.title();
        const html = await page.evaluate(() => document.documentElement.outerHTML);
        const pageEvidence = await page.evaluate(readRenderedPageEvidence);
        const hrefs =
          target > 1
            ? await page.evaluate(() =>
                Array.from(document.querySelectorAll("a[href]")).map(
                  (a) => a.getAttribute("href") || "",
                ),
              )
            : [];
        return {
          status,
          title,
          scriptMarker: pageEvidence.scriptMarker,
          renderedPage: {
            account,
            viewport: { width: pageEvidence.width, height: pageEvidence.height },
            sandbox,
          },
          bytes: Buffer.byteLength(html, "utf8"),
          hrefs,
        };
      },
    });
  } finally {
    if (stagehand) {
      await stagehand.close();
    }
    await browser.close();
  }

  return buildRenderedTrialOutput({
    label: "Stagehand",
    targetPages: target,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    browserPid,
    browserLifetime: "fresh_per_job",
    spec,
    launchArgs,
    chromeVersion: chromeInfo.versionString,
  });
}

async function isW8TerminalReportResponse(res, expectedPathname) {
  const req = res.request();
  if (req.method() !== "POST") return false;
  if (!w8UrlPathname(res.url(), "").endsWith("/reports")) return false;
  const body =
    req.postData() ?? (req.hasPostData() ? await req.fetchPostData().catch(() => "") : "") ?? "";
  return parseW8TerminalReportBody(body, expectedPathname);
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
    await page.waitForNetworkIdle({ timeout: Math.min(timeoutMs, 5_000) }).catch(() => null);
  }
  return resp;
}

async function runW8AntibotTrial(spec, started, engineInstanceId) {
  const chromeInfo = resolvePuppeteerChrome(spec);
  const launchArgs = resolverArgsForSpec(spec);
  const viewport = requestedViewportForSpec(spec);

  const openStart = performance.now();
  const browser = await launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    defaultViewport: viewport,
    args: launchArgs,
  });
  const openElapsedMs = performance.now() - openStart;
  const browserPid =
    typeof browser?.process === "function" ? (browser.process()?.pid ?? null) : null;
  const browserInstanceId = nextInstanceId("puppeteer-browser");

  let w8Result;
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      const page = await context.newPage();
      try {
        await page.setViewport(viewport);
        w8Result = await runW8Plan({
          spec,
          started,
          fallbackMajor: extractChromeMajor(chromeInfo.versionString, 159),
          control: "stock_headless",
          visitTask: async ({ url, taskPath, timeoutMs, readUserAgent }) => {
            const resp = await gotoW8Page(page, url, taskPath, timeoutMs);
            const html = await page.content();
            const title = await page.title();
            const userAgent = readUserAgent ? await page.evaluate(() => navigator.userAgent) : null;
            return { status: resp ? resp.status() : 0, html, title, userAgent };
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
    label: "Puppeteer",
    targetPages: w8Result.targetPages,
    items: w8Result.items,
    launched: true,
    firstResultMs: w8Result.firstResultMs,
    lastConsumedMs: w8Result.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    browserPid,
    browserLifetime: "fresh_per_job",
    spec,
    launchArgs,
    chromeVersion: chromeInfo.versionString,
    errorVerb: "completed",
    errorUnit: "W8 tasks",
  });
}

async function runTrial(spec, sharedBrowserState, arm) {
  const started = performance.now();
  const engineInstanceId = sharedBrowserState?.engineInstanceId ?? nextInstanceId(`${arm}-cold`);
  const useStagehand = arm === "stagehand" || spec.extra?.stagehand === true;
  if (useStagehand) {
    return runStagehandTrial(spec, started, engineInstanceId);
  }
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  if (isW8Scenario(spec.scenario)) {
    return runW8AntibotTrial(spec, started, engineInstanceId);
  }
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Math.max(5000, Number(spec.timeout_ms || 30000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const chromeInfo = resolvePuppeteerChrome(spec);
  const launchArgs = resolverArgsForSpec(spec);
  const launchKey = JSON.stringify(launchArgs);
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";

  let browser = sharedBrowserState?.browser ?? null;
  let reusedBrowser = false;
  let ownsBrowser = false;
  let openElapsedMs = 0;
  if (browser && sharedBrowserState?.launchKey !== launchKey) {
    await browser.close();
    sharedBrowserState.browser = null;
    sharedBrowserState.browserInstanceId = null;
    sharedBrowserState.launchKey = null;
    browser = null;
  }
  if (browser) {
    reusedBrowser = true;
  } else {
    const openStart = performance.now();
    browser = await launch({
      executablePath: chromeInfo.executablePath,
      headless: true,
      defaultViewport: viewport,
      args: launchArgs,
    });
    openElapsedMs = performance.now() - openStart;
    const newBrowserId = nextInstanceId("puppeteer-browser");
    if (sharedBrowserState) {
      sharedBrowserState.browser = browser;
      sharedBrowserState.browserInstanceId = newBrowserId;
      sharedBrowserState.launchKey = launchKey;
    } else {
      ownsBrowser = true;
    }
  }
  const browserPid =
    typeof browser?.process === "function" ? (browser.process()?.pid ?? null) : null;
  const browserInstanceId =
    sharedBrowserState?.browserInstanceId ?? nextInstanceId("puppeteer-browser");

  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      crawlResult = await runBoundedCrawl({
        seedUrl,
        seedOrigin,
        target,
        concurrency,
        started,
        openPage: async () => {
          const page = await context.newPage();
          await page.setViewport(viewport);
          return { page, close: () => page.close() };
        },
        visitPage: async (page, url) => {
          const resp = await page.goto(url, { waitUntil: "load", timeout });
          const status = resp ? resp.status() : 200;
          const html = await page.content();
          const title = await page.title();
          const pageEvidence = await page.evaluate(readRenderedPageEvidence);
          const hrefs =
            target > 1
              ? await page.$$eval("a[href]", (anchors) =>
                  anchors.map((a) => a.getAttribute("href") || ""),
                )
              : [];
          return {
            status,
            title,
            scriptMarker: pageEvidence.scriptMarker,
            renderedPage: {
              account,
              viewport: { width: pageEvidence.width, height: pageEvidence.height },
              sandbox,
            },
            bytes: Buffer.byteLength(html, "utf8"),
            hrefs,
          };
        },
      });
    } finally {
      await context.close();
    }
  } finally {
    if (ownsBrowser && browser) {
      await browser.close();
    }
  }

  return buildRenderedTrialOutput({
    label: "Puppeteer",
    targetPages: target,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    browserPid,
    browserLifetime: reusedBrowser ? "reused_across_jobs" : "fresh_per_job",
    spec,
    launchArgs,
    chromeVersion: chromeInfo.versionString,
  });
}

runAdapterCli({
  parseExtraArgs: (args) => {
    const arm = argValue(args, "--arm") || "puppeteer";
    if (arm !== "puppeteer" && arm !== "stagehand") {
      process.stderr.write(`invalid --arm value: ${arm} (expected puppeteer or stagehand)\n`);
      process.exit(2);
    }
    return { arm };
  },
  onWarmStart: ({ arm }) => {
    // Verify canonical CHROME_BIN and version parity at browser-arm startup (fail closed).
    resolvePuppeteerChrome(null);
    return {
      browser: null,
      browserInstanceId: null,
      launchKey: null,
      engineInstanceId: nextInstanceId(`${arm}-warm`),
    };
  },
  onWarmClose: async (sharedBrowserState) => {
    if (sharedBrowserState?.browser) {
      await sharedBrowserState.browser.close();
    }
  },
  runTrial: (spec, sharedBrowserState, { arm }) => runTrial(spec, sharedBrowserState ?? null, arm),
  usage:
    "usage: adapter.mjs [--arm puppeteer|stagehand] --spec <in.json> --out <out.json> | --warm\n",
  ignoreInvalidWarmJson: true,
}).catch((err) => {
  process.stderr.write(`${err instanceof Error ? err.stack || err.message : String(err)}\n`);
  process.exit(1);
});
