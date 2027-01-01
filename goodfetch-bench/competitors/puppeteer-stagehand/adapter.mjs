/**
 * Layer 3 Puppeteer Core (`puppeteer-core@25.17.0`) and Stagehand
 * (`@browserbasehq/stagehand@4.4.0`) competitor adapter speaking symmetric
 * `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols
 * (spec #4144, ticket #4175; fairness & arm separation in #4728).
 */

import { channel } from "node:diagnostics_channel";
import { once } from "node:events";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  argValue,
  assertLaunchedBrowserParity,
  buildCollieActionabilityOutput,
  buildRenderedTrialOutput,
  extractChromeMajor,
  fetchProvingGroundTaskUrls,
  isW8ReportPage,
  isW8Scenario,
  libraryVisitor,
  nextInstanceId,
  observeChrome,
  parseW8TerminalReportBody,
  readProcessIdentity,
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

// Keep Stagehand's launch independent of Puppeteer's module initialization.
async function launch(options) {
  const puppeteer = await import("puppeteer-core");
  return puppeteer.launch(options);
}

function launchJobBrowser(spec, chromeInfo, timeout) {
  const matched = (spec.guarantee_axis ?? "matched") === "matched";
  return launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    defaultViewport: requestedViewportForSpec(spec),
    args: resolverArgsForSpec(spec),
    // A long navigation can outlive the SDK's separate CDP command deadline.
    ...(matched ? { timeout, protocolTimeout: timeout } : {}),
  });
}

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

async function performAction(page, step, timeout) {
  const signal = AbortSignal.timeout(timeout);
  // The shared CSS plan includes controls in open shadow roots. Use one
  // Puppeteer lookup for either tree and keep its first-match semantics.
  const target = await page.waitForSelector(`pierce/${step.selector}`, { timeout });
  try {
    signal.throwIfAborted();
    if (step.action === "click") {
      await target.click();
    } else if (step.action === "fill") {
      // Select existing form text and send one browser-native insertion.
      // Assigning value and dispatching events forges an untrusted input.
      await target.evaluate((field) => {
        field.focus();
        field.select();
      });
      signal.throwIfAborted();
      await page.keyboard.sendCharacter(step.value);
    } else if (step.action === "press") {
      await target.press(step.key);
    }
    signal.throwIfAborted();
  } finally {
    await target.dispose();
  }
}

// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
// keep the adapter process warm across `--warm` trials, but always launch and
// close a fresh Chromium instance per trial.
async function runCollieActionabilityTrial(spec, started) {
  const pgAddr = spec.proving_ground_addr;
  const timeout = Number(spec.timeout_ms || 30000);
  const actionTimeout = Number(spec.extra?.action_timeout_ms || 1000);
  const plan = Array.isArray(spec.extra?.plan) ? spec.extra.plan : [];
  const taskUrls = await fetchProvingGroundTaskUrls(pgAddr);

  const chromeInfo = resolvePuppeteerChrome(spec);
  const browser = await launchJobBrowser(spec, chromeInfo, timeout);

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
        timeoutMs: timeout,
        executeStep: (targetPage, step) => performAction(targetPage, step, actionTimeout),
        classifyError: (err) => (err.name === "TimeoutError" ? "timeout" : err.name),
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

// Stagehand 4.4 sends Browser.close, then immediately signals Chrome's
// process group. On Linux this can kill the zygote during shutdown. Let
// Chrome stop its own children first, keeping the SDK close as a backstop.
async function closeLinuxChrome(child) {
  if (child.exitCode !== null || child.signalCode !== null || !child.kill("SIGTERM")) {
    throw new Error("Stagehand Chrome exited before shutdown");
  }
  // Even an expired job needs the SDK's three-second termination grace.
  // The job's own deadline still includes all cleanup.
  const [code, signal] = await once(child, "exit", { signal: AbortSignal.timeout(3000) });
  if (code !== 0) throw new Error(`Stagehand Chrome exited with ${signal ?? code}`);
}

async function launchStagehandBrowser(localBrowser, options, cleanup, attempt) {
  if (process.platform !== "linux") {
    attempt.phase = "launch";
    return cleanup.adopt(await localBrowser.launch(options), (browser) => browser.close());
  }

  // The SDK exposes no ChildProcess. Match only this launch, by executable
  // and a private profile we own even if the SDK loses its CDP connection.
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), "stagehand-chrome-"));
  cleanup.defer(() => fs.rmSync(userDataDir, { recursive: true, force: true }));
  const launches = channel("child_process");
  const children = [];
  const record = ({ process }) => children.push(process);
  let browser;
  let child;
  launches.subscribe(record);
  try {
    attempt.phase = "launch";
    browser = await localBrowser.launch({ ...options, userDataDir });
  } finally {
    launches.unsubscribe(record);
    child = children.find(
      (candidate) =>
        candidate.spawnfile === options.executablePath &&
        candidate.spawnargs.includes(`--user-data-dir=${userDataDir}`),
    );
    if (child) {
      attempt.spawnObserved = Number.isInteger(child.pid) && child.pid > 0;
      cleanup.defer(async () => {
        if (child.exitCode === null && child.signalCode === null && child.kill("SIGKILL")) {
          await once(child, "exit");
        }
      });
    }
  }
  cleanup.defer(() => browser.close());
  if (!child) throw new Error("Stagehand did not launch the selected Chrome with its own profile");
  cleanup.defer(() => closeLinuxChrome(child));
  return browser;
}

class StagehandDeadlineError extends Error {
  constructor(phase) {
    super("Stagehand job deadline expired");
    this.code = "ERR_STAGEHAND_DEADLINE";
    this.phase = phase;
  }
}

function writeStagehandFailure(out, detail) {
  if (!out || fs.existsSync(out)) return;
  try {
    fs.writeFileSync(`${out}.failure.json`, JSON.stringify(detail), { flag: "wx", mode: 0o600 });
  } catch {
    // A diagnostic is secondary. Leave the original error and any existing file intact.
    return;
  }
}

function reportStagehandFailure(attempt, error) {
  // Async disposal nests earlier failures in suppressed. The SDK also pairs
  // an initialization error with a failed Chrome cleanup or invalidation.
  let cause = error;
  while (cause instanceof SuppressedError) cause = cause.suppressed;
  const phase = attempt.pageErrors?.has(cause) ? "page" : attempt.phase;
  const initializing = phase === "launch" || phase === "create";
  if (
    initializing &&
    cause instanceof AggregateError &&
    cause.cause instanceof Error &&
    cause.errors.length === 2 &&
    cause.errors[0] === cause.cause
  ) {
    cause = cause.cause;
  }
  let reason = "exception";
  if (cause instanceof StagehandDeadlineError) {
    reason = "job_deadline";
  } else if (
    initializing &&
    cause instanceof Error &&
    cause.constructor === Error &&
    cause.message === "Stagehand initialization timed out after 60000ms"
  ) {
    // Stagehand 4.4.0's fixed initialization timer raises a plain Error.
    reason = "sdk_init_timeout";
  }
  writeStagehandFailure(attempt.out, {
    phase,
    reason,
    spawn_observed: attempt.spawnObserved,
    cleanup_failed: !Object.is(cause, error),
  });
  return cause;
}

async function closeStagehandPage(page, cleanup) {
  try {
    await page.close();
  } catch (error) {
    // runBoundedCrawl closes in finally. Let disposal combine the close
    // error with any pending navigation failure instead of replacing it.
    cleanup.defer(() => {
      throw error;
    });
  }
}

async function runStagehandTrial(spec, started, attempt = {}) {
  const { Stagehand, localBrowser } = await import("@browserbasehq/stagehand");
  const chromeInfo = resolvePuppeteerChrome(spec);
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Number(spec.timeout_ms || 30000);
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const launchArgs = resolverArgsForSpec(spec);
  const viewport = requestedViewportForSpec(spec);

  function elapsedWithinDeadline(phase) {
    const elapsedMs = performance.now() - started;
    if (elapsedMs >= timeout) throw new StagehandDeadlineError(phase);
    return elapsedMs;
  }

  let observed;
  let openElapsedMs;
  let engineInstanceId;
  let crawlResult;
  {
    await using cleanup = new AsyncDisposableStack();
    const browser = await launchStagehandBrowser(
      localBrowser,
      {
        executablePath: chromeInfo.executablePath,
        headless: true,
        chromiumSandbox: spec.extra?.require_sandbox !== false,
        viewport,
        args: launchArgs,
      },
      cleanup,
      attempt,
    );
    observed = observeChrome(chromeInfo);
    attempt.phase = "create";
    const stagehand = await Stagehand.create({
      browser,
      logging: { level: "off" },
    });
    cleanup.defer(() => stagehand.close());
    attempt.phase = "page";
    engineInstanceId = nextInstanceId("stagehand");
    const ctx = stagehand.browser.context;
    const initialPages = await ctx.pages();
    const firstPage = initialPages[0] ?? (await ctx.newPage());

    openElapsedMs = elapsedWithinDeadline("open");
    attempt.phase = "navigation";
    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target,
      concurrency,
      started,
      openPage: async (index) => {
        let page;
        try {
          page = index === 0 ? firstPage : await ctx.newPage();
          await page.setViewportSize(viewport.width, viewport.height);
        } catch (error) {
          // Other workers can already be navigating.
          (attempt.pageErrors ??= new Set()).add(error);
          throw error;
        }
        return {
          page,
          close: () => (attempt.out ? closeStagehandPage(page, cleanup) : page.close()),
        };
      },
      visitPage: libraryVisitor({ scenario: spec.scenario, sandbox: observed.sandbox, timeout }),
    });
    attempt.phase = "close";
  }

  return buildRenderedTrialOutput({
    label: "Stagehand",
    targetPages: target,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: elapsedWithinDeadline("close"),
    openElapsedMs,
    engineInstanceId,
    spec,
    ...observed,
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

async function runTrial(spec, warmEngineInstanceId, { arm, coldStagehand }) {
  const started = performance.now();
  if (arm === "stagehand") {
    return runStagehandTrial(spec, started, coldStagehand);
  }
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId(`${arm}-cold`);
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  if (isW8Scenario(spec.scenario)) {
    return runW8AntibotTrial(spec, started, engineInstanceId);
  }
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Number(spec.timeout_ms || 30000);
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const chromeInfo = resolvePuppeteerChrome(spec);
  const browser = await launchJobBrowser(spec, chromeInfo, timeout);
  const browserProcess = readProcessIdentity(browser.process()?.pid);
  const sandbox = sandboxFromLaunchArgs(browser.process()?.spawnargs);
  let openElapsedMs;
  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      openElapsedMs = performance.now() - started;
      crawlResult = await runBoundedCrawl({
        seedUrl,
        seedOrigin,
        target,
        concurrency,
        started,
        openPage: async () => {
          const page = await context.newPage();
          return { page, close: () => page.close() };
        },
        visitPage: libraryVisitor({ scenario: spec.scenario, sandbox, timeout }),
      });
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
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
    browserProcess,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
  });
}

async function main() {
  let coldStagehand;
  try {
    await runAdapterCli({
      parseExtraArgs: (args) => {
        const arm = argValue(args, "--arm") || "puppeteer";
        if (arm !== "puppeteer" && arm !== "stagehand") {
          process.stderr.write(`invalid --arm value: ${arm} (expected puppeteer or stagehand)\n`);
          process.exit(2);
        }
        if (arm === "stagehand") {
          // Stagehand disables the sandbox when CI is set. This process runs one arm only.
          delete process.env.CI;
          if (!args.includes("--warm")) {
            coldStagehand = { out: argValue(args, "--out"), phase: "setup", spawnObserved: false };
          }
        }
        return { arm, coldStagehand };
      },
      onWarmStart: async ({ arm }) => {
        resolvePuppeteerChrome(null);
        if (arm === "stagehand") {
          // Only Node and the module persist. Each job owns a new Stagehand instance.
          await import("@browserbasehq/stagehand");
          return null;
        }
        await import("puppeteer-core");
        return nextInstanceId("puppeteer-warm");
      },
      runTrial,
      usage:
        "usage: adapter.mjs [--arm puppeteer|stagehand] --spec <in.json> --out <out.json> | --warm\n",
      ignoreInvalidWarmJson: true,
    });
  } catch (error) {
    throw coldStagehand ? reportStagehandFailure(coldStagehand, error) : error;
  }
}

main().catch((err) => {
  const detail = err instanceof Error ? err.stack || err.message : String(err);
  const diagnostic =
    err instanceof StagehandDeadlineError
      ? JSON.stringify({ code: err.code, phase: err.phase, detail })
      : detail;
  process.stderr.write(`${diagnostic}\n`);
  process.exit(1);
});
