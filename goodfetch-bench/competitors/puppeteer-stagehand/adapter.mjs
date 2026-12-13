/**
 * Layer 3 Puppeteer Core (`puppeteer-core@25.17.0`) and Stagehand
 * (`@browserbasehq/stagehand@4.4.0`) competitor adapter speaking symmetric
 * `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols
 * (spec #4144, ticket #4175; fairness & arm separation in #4728).
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";
import { launch } from "puppeteer-core";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const CHROME_VERSION_CACHE = new Map();

function extractChromeNumericVersion(versionText) {
  const match = String(versionText || "").match(/\b(\d+\.\d+\.\d+\.\d+)\b/);
  return match ? match[1] : null;
}

function probeChromeVersion(executablePath) {
  if (CHROME_VERSION_CACHE.has(executablePath)) {
    return CHROME_VERSION_CACHE.get(executablePath);
  }
  let stdout;
  try {
    stdout = execFileSync(executablePath, ["--version"], {
      encoding: "utf8",
      timeout: 10_000,
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch (err) {
    throw new Error(
      `failed to probe Chrome version via \`${executablePath} --version\`: ${err instanceof Error ? err.message : String(err)}`,
      { cause: err },
    );
  }
  const versionString = stdout.trim();
  if (!versionString) {
    throw new Error(`\`${executablePath} --version\` returned an empty version string`);
  }
  const info = {
    executablePath,
    versionString,
    numericVersion: extractChromeNumericVersion(versionString),
  };
  CHROME_VERSION_CACHE.set(executablePath, info);
  return info;
}

function assertChromeVersionMatches(actualInfo, expectedRaw) {
  const expected = typeof expectedRaw === "string" ? expectedRaw.trim() : "";
  if (!expected) {
    return;
  }
  const expectedNumeric = extractChromeNumericVersion(expected);
  const matchesFull = actualInfo.versionString === expected;
  const matchesNumeric =
    expectedNumeric !== null &&
    actualInfo.numericVersion !== null &&
    expected === expectedNumeric &&
    actualInfo.numericVersion === expectedNumeric;
  if (!matchesFull && !matchesNumeric) {
    throw new Error(
      `CHROME_BIN version mismatch for \`${actualInfo.executablePath}\`: expected \`${expected}\`, got \`${actualInfo.versionString}\``,
    );
  }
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

function resolveCanonicalChrome(spec) {
  const envBin = (process.env.CHROME_BIN || "").trim();
  let executablePath;
  if (envBin) {
    if (!fs.existsSync(envBin)) {
      throw new Error(`injected CHROME_BIN does not exist: ${envBin}`);
    }
    executablePath = envBin;
  } else {
    executablePath = resolveFallbackPinnedChrome();
    if (!executablePath) {
      throw new Error(
        "no canonical Chromium binary found (inject CHROME_BIN or prepare GOODFETCH_BROWSERS_PATH)",
      );
    }
  }
  const info = probeChromeVersion(executablePath);
  const expectedVersion =
    spec?.extra?.expected_chrome_version ||
    process.env.GOODFETCH_EXPECTED_CHROME_VERSION ||
    process.env.EXPECTED_CHROME_VERSION ||
    "";
  assertChromeVersionMatches(info, expectedVersion);
  return info;
}

function assertLaunchedBrowserParity(launchedVersionRaw, chromeInfo, armLabel) {
  const launchedVersion = String(launchedVersionRaw || "").trim();
  const launchedNumeric = extractChromeNumericVersion(launchedVersion);
  if (
    chromeInfo.numericVersion &&
    launchedNumeric &&
    launchedNumeric !== chromeInfo.numericVersion
  ) {
    throw new Error(
      `launched ${armLabel} browser version \`${launchedVersion}\` does not match CHROME_BIN \`${chromeInfo.versionString}\``,
    );
  }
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

function sandboxFromLaunchArgs(args) {
  const hasNoSandbox = Array.isArray(args) && args.includes("--no-sandbox");
  return { state: hasNoSandbox ? "disabled" : "full" };
}

function requestedViewportForSpec(spec) {
  const vp = spec?.extra?.viewport;
  const width = Number(vp?.width);
  const height = Number(vp?.height);
  if (Number.isInteger(width) && width > 0 && Number.isInteger(height) && height > 0) {
    return { width, height };
  }
  return { width: 1280, height: 720 };
}

function parsePageCacheMode(raw) {
  if (raw === "cold" || raw === "warm" || raw === "unchanged") {
    return raw;
  }
  return "unchanged";
}

function readProcessIdentity(pid) {
  const numericPid = Number(pid);
  if (!Number.isInteger(numericPid) || numericPid <= 0) {
    return null;
  }
  const identity = { pid: numericPid };
  if (process.platform === "linux") {
    try {
      const stat = fs.readFileSync(`/proc/${numericPid}/stat`, "utf8");
      const rparen = stat.lastIndexOf(")");
      if (rparen >= 0) {
        const fields = stat
          .slice(rparen + 1)
          .trimStart()
          .split(/\s+/);
        const ticks = Number(fields[19]);
        if (Number.isInteger(ticks) && ticks >= 0) {
          identity.start_time_ticks = ticks;
        }
      }
    } catch {
      // process may have exited or /proc unavailable
    }
    try {
      const bootId = fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
      if (bootId) {
        identity.boot_id = bootId;
      }
    } catch {
      // ignore unavailable boot_id
    }
  }
  return identity;
}

function computeSteadyRatePerSec(deliveredCount, firstResultMs, lastConsumedMs) {
  if (
    deliveredCount < 2 ||
    firstResultMs === null ||
    lastConsumedMs === null ||
    !Number.isFinite(firstResultMs) ||
    !Number.isFinite(lastConsumedMs) ||
    firstResultMs < 0 ||
    lastConsumedMs <= firstResultMs
  ) {
    return null;
  }
  return (deliveredCount - 1) / ((lastConsumedMs - firstResultMs) / 1000);
}

let RENDERED_INSTANCE_SEQ = 0;
function nextInstanceId(prefix) {
  RENDERED_INSTANCE_SEQ += 1;
  return `${prefix}-${process.pid}-${RENDERED_INSTANCE_SEQ}`;
}

function buildRenderedLifetime({
  spec,
  engineInstanceId,
  browserPid,
  browserInstanceId,
  browserLifetime,
  launchArgs,
  chromeVersion,
  openElapsedMs,
}) {
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const browserProc = browserPid ? readProcessIdentity(browserPid) : null;
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  return {
    driver_process: driverProcess,
    engine_process: driverProcess,
    engine_instance_id: engineInstanceId,
    browser_processes: browserProc ? [browserProc] : [],
    browser_instance_ids: browserInstanceId ? [browserInstanceId] : [],
    browser_lifetime: browserLifetime,
    session_reuse: "fresh_per_job",
    requested_page_cache: parsePageCacheMode(spec?.extra?.page_cache),
    applied_page_cache: parsePageCacheMode(spec?.extra?.applied_page_cache),
    requested_browser_cache_verify: "changed",
    applied_browser_cache_verify: "changed",
    opening_metrics: {
      cpu_seconds: missingMetric,
      bytes_read: missingMetric,
      elapsed_opening_ms:
        typeof openElapsedMs === "number" && Number.isFinite(openElapsedMs)
          ? { status: "measured", data: openElapsedMs }
          : missingMetric,
      cache_verify_mode: "changed",
    },
    lending_isolation: {
      distinct_context_per_session: true,
      lending_quarantine_respected: true,
      borrowed_browser_preserved: true,
    },
    sandbox: sandboxFromLaunchArgs(launchArgs),
    ...(chromeVersion ? { chrome_version: chromeVersion } : {}),
  };
}

const COLLIE_DONE_WAIT_TIMEOUT_MS = 2000;
const COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS = 5000;

function installEffectsTracker() {
  if (window.gfEffectsTracker) return;
  const state = { started: 0, pending: 0, failed: 0, non2xx: 0, waiters: [] };
  const orig = window.fetch.bind(window);
  window.fetch = (...args) => {
    state.started += 1;
    state.pending += 1;
    const p = orig(...args);
    const settle = () => {
      state.pending -= 1;
      if (state.pending === 0) {
        queueMicrotask(() => {
          if (state.pending === 0) {
            for (const w of state.waiters.slice()) w();
          }
        });
      }
    };
    p.then(
      (res) => {
        if (!res || !res.ok) state.non2xx += 1;
        settle();
        return res;
      },
      () => {
        state.failed += 1;
        settle();
      },
    );
    return p;
  };
  window.gfEffectsTracker = state;
}

function waitForEffectsAndDone({ timeoutMs, requireDone, expectedEffects }) {
  return new Promise((resolve) => {
    const state = window.gfEffectsTracker;
    const allStarted = () => !state || state.started >= (expectedEffects || 0);
    const ready = () =>
      document.querySelector("#done")?.textContent === "done" &&
      (!state || state.pending === 0) &&
      allStarted();
    const snapshot = (ok) => ({
      ok,
      done: document.querySelector("#done")?.textContent === "done",
      started: state ? state.started : 0,
      pending: state ? state.pending : 0,
      failed: state ? state.failed : 0,
      non2xx: state ? state.non2xx : 0,
      count: document.querySelector("#count")?.textContent ?? null,
    });
    if (ready()) {
      resolve(snapshot(true));
      return;
    }
    if (!requireDone && state && state.started === 0) {
      resolve(snapshot(false));
      return;
    }
    let settled = false;
    const finish = (ok) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (observer) observer.disconnect();
      if (state) {
        const idx = state.waiters.indexOf(check);
        if (idx !== -1) state.waiters.splice(idx, 1);
      }
      resolve(snapshot(ok));
    };
    const check = () => {
      if (ready()) {
        finish(true);
      } else if (!requireDone && state && state.pending === 0) {
        queueMicrotask(() => {
          if (!state || state.pending === 0) finish(ready());
        });
      }
    };
    const doneEl = document.querySelector("#done");
    const observer = doneEl ? new MutationObserver(check) : null;
    if (observer && doneEl) {
      observer.observe(doneEl, { childList: true, characterData: true, subtree: true });
    }
    if (state) state.waiters.push(check);
    const timer = setTimeout(() => finish(ready()), timeoutMs);
    check();
  });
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

  const tasksRes = await fetch(`http://${pgAddr}/tasks`);
  if (!tasksRes.ok) {
    throw new Error(`GET /tasks returned HTTP ${tasksRes.status}`);
  }
  const tasksPayload = await tasksRes.json();
  const taskUrls = new Map();
  for (const t of tasksPayload.tasks || []) {
    if (t.id && t.start_url) {
      taskUrls.set(t.id, t.start_url);
    }
  }

  const chromeInfo = resolveCanonicalChrome(spec);
  const browser = await launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    args: resolverArgsForSpec(spec),
  });

  const items = [];
  const results = [];
  let totalAttempted = 0;
  let totalSucceeded = 0;

  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      const page = await context.newPage();
      for (const entry of plan) {
        const url = taskUrls.get(entry.task);
        if (!url) {
          throw new Error(`Proving ground /tasks missing ${entry.task}`);
        }
        await page.goto(url, {
          waitUntil: "load",
          timeout: Math.max(5000, Number(spec.timeout_ms || 30000)),
        });
        await page.evaluate(installEffectsTracker);
        items.push({ url, status: 200, bytes: 0 });

        let attempted = 0;
        let succeeded = 0;
        let toolSucceeded = true;
        let toolErrorCode = null;
        for (const step of entry.steps || []) {
          attempted += 1;
          totalAttempted += 1;
          try {
            if (step.action === "click") {
              await page.click(step.selector);
            } else if (step.action === "fill") {
              await directFillInput(page, step.selector, step.value);
            } else if (step.action === "press") {
              await page.focus(step.selector);
              await page.keyboard.press(step.key);
            }
            succeeded += 1;
            totalSucceeded += 1;
          } catch (err) {
            toolSucceeded = false;
            toolErrorCode = err?.name ? String(err.name) : "action_error";
            break;
          }
        }

        if (toolSucceeded) {
          const isClicks = entry.task === "actionability/26";
          await page.evaluate(waitForEffectsAndDone, {
            timeoutMs: isClicks ? COLLIE_CLICKS_DONE_WAIT_TIMEOUT_MS : COLLIE_DONE_WAIT_TIMEOUT_MS,
            requireDone: isClicks,
            expectedEffects: isClicks ? (entry.steps || []).length : 0,
          });
        }

        const oracleRes = await fetch(`http://${pgAddr}/oracle`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            task: entry.task,
            status: toolSucceeded ? "success" : "failure",
            records: [],
            files: [],
          }),
        });
        const oracleJson = oracleRes.ok ? await oracleRes.json().catch(() => ({})) : {};
        const rawOutcome = typeof oracleJson.outcome === "string" ? oracleJson.outcome : "unknown";
        const knownOutcome =
          rawOutcome === "verified" ||
          rawOutcome === "failed" ||
          rawOutcome === "false_success" ||
          rawOutcome === "incomplete";
        const oracleObservationValid = oracleRes.ok && knownOutcome;
        results.push({
          task: entry.task,
          tool_succeeded: toolSucceeded,
          tool_error_code: toolErrorCode,
          oracle_outcome: rawOutcome,
          verified: oracleObservationValid && rawOutcome === "verified",
          oracle_observation_valid: oracleObservationValid,
          oracle_observation_error: oracleObservationValid
            ? null
            : `Proving ground /oracle returned HTTP ${oracleRes.status} outcome=${rawOutcome}`,
          oracle_missing_effects: Array.isArray(oracleJson.missing_effects)
            ? oracleJson.missing_effects.length
            : 0,
          oracle_extra_effects: Array.isArray(oracleJson.extra_effects)
            ? oracleJson.extra_effects.length
            : 0,
          oracle_findings: Array.isArray(oracleJson.findings) ? oracleJson.findings.length : 0,
          actions_attempted: attempted,
          actions_succeeded: succeeded,
        });
      }
      await page.close();
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  const pagesRight = results.filter((r) => r.verified).length;
  return {
    ok: true,
    error: null,
    pages_fetched: results.length,
    items,
    browser_launched: true,
    elapsed_ms: performance.now() - started,
    collie_actions: {
      guard_mode: "guard-off",
      force: true,
      actions_attempted: totalAttempted,
      actions_succeeded: totalSucceeded,
      actionability_pages_ran: results.length,
      actionability_pages_right: pagesRight,
      actionability_results: results,
      provenance_unguarded_actions: null,
      provenance_forced_missing_unguarded: 0,
      cdp_commands: null,
    },
  };
}

async function runBoundedCrawl({
  seedUrl,
  seedOrigin,
  target,
  concurrency,
  started,
  openPage,
  visitPage,
}) {
  const poolSize = Math.min(Math.max(1, concurrency), target);
  const items = [];
  const visited = new Set([seedUrl]);
  const queue = [seedUrl];
  const waiters = [];
  let inFlight = 0;
  let firstResultMs = null;
  let lastConsumedMs = null;

  const wakeAll = () => {
    while (waiters.length > 0) {
      const resolve = waiters.shift();
      resolve();
    }
  };

  const worker = async (workerIndex) => {
    const { page, close } = await openPage(workerIndex);
    try {
      while (items.length < target) {
        const current = queue.shift();
        if (!current) {
          if (inFlight === 0) {
            wakeAll();
            break;
          }
          await new Promise((resolve) => {
            waiters.push(resolve);
          });
          continue;
        }
        inFlight += 1;
        try {
          const visit = await visitPage(page, current);
          if (visit.status === 200 && items.length < target) {
            const nowMs = performance.now() - started;
            if (firstResultMs === null) firstResultMs = nowMs;
            lastConsumedMs = nowMs;
            items.push({
              url: current,
              status: visit.status,
              title: visit.title,
              ...(visit.scriptMarker !== undefined ? { script_marker: visit.scriptMarker } : {}),
              ...(visit.renderedPage !== undefined ? { rendered_page: visit.renderedPage } : {}),
              bytes: visit.bytes,
            });
          }
          if (items.length < target) {
            let enqueued = false;
            for (const href of visit.hrefs) {
              try {
                const resolved = new URL(href, current);
                resolved.hash = "";
                if (
                  (resolved.protocol === "http:" || resolved.protocol === "https:") &&
                  resolved.origin === seedOrigin &&
                  !visited.has(resolved.href)
                ) {
                  visited.add(resolved.href);
                  queue.push(resolved.href);
                  enqueued = true;
                }
              } catch {
                // ignore malformed href
              }
            }
            if (enqueued) {
              wakeAll();
            }
          }
        } finally {
          inFlight -= 1;
          if (items.length >= target || (queue.length === 0 && inFlight === 0)) {
            wakeAll();
          }
        }
      }
    } finally {
      await close();
    }
  };

  await Promise.all(Array.from({ length: poolSize }, (_, index) => worker(index)));
  return { items, firstResultMs, lastConsumedMs };
}

async function runStagehandTrial(spec, started, engineInstanceId) {
  const { Stagehand, localBrowser } = await import("@browserbasehq/stagehand");
  const chromeInfo = resolveCanonicalChrome(spec);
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
        const pageEvidence = await page.evaluate(() => ({
          scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
          width: window.innerWidth,
          height: window.innerHeight,
        }));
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

  const closeCompletedMs = performance.now() - started;
  const { items, firstResultMs, lastConsumedMs } = crawlResult;
  const fetched = items.length;
  const ok = fetched >= target;
  return {
    ok,
    error: ok ? null : `Stagehand fetched ${fetched}/${target} pages`,
    pages_fetched: fetched,
    items,
    browser_launched: true,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: computeSteadyRatePerSec(fetched, firstResultMs, lastConsumedMs),
    },
    rendered_lifetime: buildRenderedLifetime({
      spec,
      engineInstanceId,
      browserPid,
      browserInstanceId,
      browserLifetime: "fresh_per_job",
      launchArgs,
      chromeVersion: chromeInfo.versionString,
      openElapsedMs,
    }),
  };
}

const W8_DEFAULT_AS_OF = "2026-12-08";
const W8_CHROME_STABLE = [
  [136, "2025-04-29"],
  [137, "2025-05-27"],
  [138, "2025-06-24"],
  [139, "2025-08-05"],
  [140, "2025-09-02"],
  [141, "2025-09-30"],
  [142, "2025-10-28"],
  [143, "2025-12-02"],
  [144, "2026-01-13"],
  [145, "2026-02-10"],
  [146, "2026-03-10"],
  [147, "2026-04-07"],
  [148, "2026-05-05"],
  [149, "2026-06-02"],
  [150, "2026-06-30"],
  [151, "2026-07-28"],
  [152, "2026-08-25"],
  [153, "2026-09-08"],
  [154, "2026-09-22"],
  [155, "2026-10-06"],
  [156, "2026-10-20"],
  [157, "2026-11-03"],
  [158, "2026-11-17"],
  [159, "2026-12-08"],
  [160, "2027-01-05"],
  [161, "2027-01-19"],
  [162, "2027-02-02"],
];
const W8_DEFAULT_PLAN = [
  { task_id: "access/2", host: "2.access.test", path: "/probe" },
  { task_id: "access/3", host: "3.access.test", path: "/cdp-probe" },
  { task_id: "access/4", host: "4.access.test", path: "/version" },
];

function isW8Scenario(scenario) {
  const norm = String(scenario || "")
    .trim()
    .toLowerCase();
  return norm === "w8-antibot" || norm === "w8" || norm.startsWith("w8-") || norm.startsWith("w8_");
}

function gradeChromeBuildAge(browserMajor, asOf = W8_DEFAULT_AS_OF) {
  let stableMajor = 159;
  for (const [major, date] of W8_CHROME_STABLE) {
    if (date <= asOf) {
      stableMajor = major;
    }
  }
  const versionsBehind = Math.max(0, stableMajor - browserMajor);
  let level = "warning";
  if (versionsBehind === 0) level = "current";
  else if (versionsBehind === 1) level = "info";
  else if (versionsBehind <= 3) level = "notice";
  return {
    as_of: asOf,
    browser_major: browserMajor,
    stable_major: stableMajor,
    versions_behind: versionsBehind,
    level,
  };
}

function parseW8HtmlRecords(html) {
  const records = [];
  const articleRe =
    /<article\b[^>]*class="[^"]*\brecord\b[^"]*"[^>]*data-id="([^"]+)"[^>]*>([\s\S]*?)<\/article>/g;
  const codeRe = /<span\b[^>]*class="[^"]*\bcode\b[^"]*"[^>]*>([\s\S]*?)<\/span>/;
  for (const match of String(html || "").matchAll(articleRe)) {
    const codeMatch = match[2].match(codeRe);
    if (codeMatch) {
      records.push({ id: match[1], code: codeMatch[1].trim() });
    }
  }
  return records;
}

function extractChromeMajor(text, fallback) {
  const match = String(text || "").match(/Chrome\/(\d+)|Chromium\s+(\d+)|Chrome\s+(\d+)/);
  if (match) {
    const raw = match[1] || match[2] || match[3];
    if (raw) return Number(raw);
  }
  return fallback;
}

function w8UrlPathname(url, fallbackPath) {
  try {
    return new URL(url).pathname || fallbackPath;
  } catch {
    return fallbackPath;
  }
}

function isW8ReportPage(pathname) {
  return pathname === "/probe" || pathname === "/cdp-probe" || pathname.startsWith("/detectors/");
}

async function isW8TerminalReportResponse(res, expectedPathname) {
  const req = res.request();
  if (req.method() !== "POST") return false;
  if (!w8UrlPathname(res.url(), "").endsWith("/reports")) return false;
  const body =
    req.postData() ?? (req.hasPostData() ? await req.fetchPostData().catch(() => "") : "") ?? "";
  try {
    const parsed = JSON.parse(body);
    if (parsed?.check !== "ran" && parsed?.check !== "detector_error") return false;
    return typeof parsed?.page !== "string" || parsed.page === expectedPathname;
  } catch {
    return body.includes('"ran"') || body.includes('"detector_error"');
  }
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
  const timeout = Math.max(5000, Number(spec.timeout_ms || 30000));
  const pgAddr = String(spec.proving_ground_addr || "127.0.0.1:80");
  const colonIdx = pgAddr.lastIndexOf(":");
  const pgPort = pgAddr.slice(colonIdx + 1);
  const chromeInfo = resolveCanonicalChrome(spec);
  const launchArgs = resolverArgsForSpec(spec);
  const viewport = requestedViewportForSpec(spec);
  const plan =
    Array.isArray(spec?.extra?.w8_plan) && spec.extra.w8_plan.length > 0
      ? spec.extra.w8_plan
      : W8_DEFAULT_PLAN;
  const urlOverrides =
    spec?.extra?.w8_task_urls && typeof spec.extra.w8_task_urls === "object"
      ? spec.extra.w8_task_urls
      : {};

  const fallbackMajor = extractChromeMajor(chromeInfo.versionString, 159);
  let observedMajor = fallbackMajor;
  let observedUa = null;
  let observedAsOf = W8_DEFAULT_AS_OF;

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

  const items = [];
  let firstResultMs = null;
  let lastConsumedMs = null;
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      const page = await context.newPage();
      try {
        await page.setViewport(viewport);
        for (const task of plan) {
          const taskId = String(task.task_id || "");
          const host = String(task.host || "2.access.test");
          const taskPath = String(task.path || "/probe");
          const url = String(urlOverrides[taskId] || `http://${host}:${pgPort}${taskPath}`);
          const resp = await gotoW8Page(page, url, taskPath, timeout);
          const status = resp ? resp.status() : 0;
          const html = await page.content();
          const title = await page.title();
          let records;
          if (taskId === "access/4" || taskPath === "/version") {
            const uaVal = await page.evaluate(() => navigator.userAgent);
            if (typeof uaVal === "string" && uaVal.length > 0) {
              observedUa = uaVal;
              observedMajor = extractChromeMajor(uaVal, fallbackMajor);
            }
            const timeMatch = html.match(/<time\b[^>]*datetime="([^"]+)"/);
            if (timeMatch) {
              observedAsOf = timeMatch[1];
            }
            const age = gradeChromeBuildAge(observedMajor, observedAsOf);
            records = [{ id: "version-check", major: String(observedMajor), level: age.level }];
          } else {
            records = parseW8HtmlRecords(html);
          }
          const nowMs = performance.now() - started;
          if (firstResultMs === null) firstResultMs = nowMs;
          lastConsumedMs = nowMs;
          items.push({
            url,
            status,
            title,
            fields: {
              task_id: taskId,
              records,
            },
            bytes: Buffer.byteLength(html, "utf8"),
          });
        }
      } finally {
        await page.close();
      }
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  const dimensions = {
    fingerprint_method: "none",
    engine: "chromium",
    access_mode: "standard",
    browser_major: observedMajor,
    build_age: gradeChromeBuildAge(observedMajor, observedAsOf),
    control: "stock_headless",
  };
  for (const item of items) {
    item.fields.access_dimensions = dimensions;
    if (observedUa !== null) {
      item.fields.user_agent = observedUa;
    }
  }

  const closeCompletedMs = performance.now() - started;
  const target = Math.max(1, Number(spec.expected_pages || plan.length));
  const ok = items.length >= target;
  return {
    ok,
    error: ok ? null : `Puppeteer completed ${items.length}/${target} W8 tasks`,
    pages_fetched: items.length,
    items,
    browser_launched: true,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: computeSteadyRatePerSec(items.length, firstResultMs, lastConsumedMs),
    },
    rendered_lifetime: buildRenderedLifetime({
      spec,
      engineInstanceId,
      browserPid,
      browserInstanceId,
      browserLifetime: "fresh_per_job",
      launchArgs,
      chromeVersion: chromeInfo.versionString,
      openElapsedMs,
    }),
  };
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
  const chromeInfo = resolveCanonicalChrome(spec);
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
          const pageEvidence = await page.evaluate(() => ({
            scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
            width: window.innerWidth,
            height: window.innerHeight,
          }));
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

  const closeCompletedMs = performance.now() - started;
  const { items, firstResultMs, lastConsumedMs } = crawlResult;
  const fetched = items.length;
  const ok = fetched >= target;
  return {
    ok,
    error: ok ? null : `Puppeteer fetched ${fetched}/${target} pages`,
    pages_fetched: fetched,
    items,
    browser_launched: true,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: computeSteadyRatePerSec(fetched, firstResultMs, lastConsumedMs),
    },
    rendered_lifetime: buildRenderedLifetime({
      spec,
      engineInstanceId,
      browserPid,
      browserInstanceId,
      browserLifetime: reusedBrowser ? "reused_across_jobs" : "fresh_per_job",
      launchArgs,
      chromeVersion: chromeInfo.versionString,
      openElapsedMs,
    }),
  };
}

function argValue(args, flag) {
  const idx = args.indexOf(flag);
  return idx >= 0 && idx + 1 < args.length ? args[idx + 1] : null;
}

function emit(payload) {
  process.stdout.write(`${JSON.stringify(payload)}\n`);
}

async function main() {
  const args = process.argv.slice(2);
  const arm = argValue(args, "--arm") || "puppeteer";
  if (arm !== "puppeteer" && arm !== "stagehand") {
    process.stderr.write(`invalid --arm value: ${arm} (expected puppeteer or stagehand)\n`);
    process.exit(2);
  }

  if (args.includes("--warm")) {
    // Verify canonical CHROME_BIN and version parity at browser-arm startup (fail closed).
    resolveCanonicalChrome(null);
    const sharedBrowserState = {
      browser: null,
      browserInstanceId: null,
      launchKey: null,
      engineInstanceId: nextInstanceId(`${arm}-warm`),
    };
    emit({ type: "ready", protocol: 1, pid: process.pid });
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    try {
      for await (const raw of rl) {
        const trimmed = raw.trim();
        if (!trimmed) continue;
        let msg;
        try {
          msg = JSON.parse(trimmed);
        } catch {
          continue;
        }
        if (msg.type === "quit") break;
        if (msg.type === "run") {
          try {
            const result = await runTrial(msg.spec, sharedBrowserState, arm);
            emit({ type: "done", id: msg.id, result });
          } catch (err) {
            emit({
              type: "error",
              id: msg.id,
              message: err instanceof Error ? err.message : String(err),
            });
          }
        }
      }
    } finally {
      if (sharedBrowserState.browser) {
        await sharedBrowserState.browser.close();
      }
    }
    return;
  }

  const specPath = argValue(args, "--spec");
  const outPath = argValue(args, "--out");
  if (!specPath || !outPath) {
    process.stderr.write(
      "usage: adapter.mjs [--arm puppeteer|stagehand] --spec <in.json> --out <out.json> | --warm\n",
    );
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(specPath, "utf8"));
  const result = await runTrial(spec, null, arm);
  fs.writeFileSync(outPath, JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${err instanceof Error ? err.stack || err.message : String(err)}\n`);
  process.exit(1);
});
