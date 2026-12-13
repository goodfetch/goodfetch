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
  const args = ["--no-sandbox", "--disable-dev-shm-usage"];
  const addr = typeof spec?.proving_ground_addr === "string" ? spec.proving_ground_addr : "";
  const idx = addr.lastIndexOf(":");
  if (idx > 0) {
    const hostIp = addr.slice(0, idx);
    args.push(`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`);
  }
  return args;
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

async function runBoundedCrawl({ seedUrl, seedOrigin, target, concurrency, openPage, visitPage }) {
  const poolSize = Math.min(Math.max(1, concurrency), target);
  const items = [];
  const visited = new Set([seedUrl]);
  const queue = [seedUrl];
  const waiters = [];
  let inFlight = 0;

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
            items.push({
              url: current,
              status: visit.status,
              title: visit.title,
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
  return items;
}

async function runStagehandTrial(spec, started) {
  const { Stagehand, localBrowser } = await import("@browserbasehq/stagehand");
  const chromeInfo = resolveCanonicalChrome(spec);
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Math.max(5000, Number(spec.timeout_ms || 30000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;

  const browser = await localBrowser.launch({
    executablePath: chromeInfo.executablePath,
    headless: true,
    args: resolverArgsForSpec(spec),
  });
  let stagehand = null;
  try {
    stagehand = await Stagehand.create({
      browser,
      logging: { level: "off" },
    });
    const ctx = stagehand.browser.context;
    const initialPages = await ctx.pages();
    const firstPage = initialPages[0] ?? (await ctx.newPage());

    const items = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target,
      concurrency,
      openPage: async (index) => {
        if (index === 0) {
          return { page: firstPage, close: async () => {} };
        }
        const page = await ctx.newPage();
        return { page, close: () => page.close() };
      },
      visitPage: async (page, url) => {
        const resp = await page.goto(url, { waitUntil: "load", timeout });
        const status = typeof resp?.status === "function" ? resp.status() : (resp?.status ?? 200);
        const title = await page.title();
        const html = await page.evaluate(() => document.documentElement.outerHTML);
        const hrefs =
          target > 1
            ? await page.evaluate(() =>
                Array.from(document.querySelectorAll("a[href]")).map(
                  (a) => a.getAttribute("href") || "",
                ),
              )
            : [];
        return { status, title, bytes: Buffer.byteLength(html, "utf8"), hrefs };
      },
    });

    const fetched = items.length;
    const ok = fetched >= target;
    return {
      ok,
      error: ok ? null : `Stagehand fetched ${fetched}/${target} pages`,
      pages_fetched: fetched,
      items,
      browser_launched: true,
      elapsed_ms: performance.now() - started,
    };
  } finally {
    if (stagehand) {
      await stagehand.close();
    }
    await browser.close();
  }
}

async function runTrial(spec, sharedBrowserState, arm) {
  const started = performance.now();
  const useStagehand = arm === "stagehand" || spec.extra?.stagehand === true;
  if (useStagehand) {
    return runStagehandTrial(spec, started);
  }
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const timeout = Math.max(5000, Number(spec.timeout_ms || 30000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const chromeInfo = resolveCanonicalChrome(spec);

  let browser = sharedBrowserState?.browser ?? null;
  let ownsBrowser = false;
  if (!browser) {
    browser = await launch({
      executablePath: chromeInfo.executablePath,
      headless: true,
      args: resolverArgsForSpec(spec),
    });
    if (sharedBrowserState) {
      sharedBrowserState.browser = browser;
    } else {
      ownsBrowser = true;
    }
  }

  let items = [];
  try {
    assertLaunchedBrowserParity(await browser.version(), chromeInfo, "Puppeteer");
    const context = await browser.createBrowserContext();
    try {
      items = await runBoundedCrawl({
        seedUrl,
        seedOrigin,
        target,
        concurrency,
        openPage: async () => {
          const page = await context.newPage();
          return { page, close: () => page.close() };
        },
        visitPage: async (page, url) => {
          const resp = await page.goto(url, { waitUntil: "load", timeout });
          const status = resp ? resp.status() : 200;
          const html = await page.content();
          const title = await page.title();
          const hrefs =
            target > 1
              ? await page.$$eval("a[href]", (anchors) =>
                  anchors.map((a) => a.getAttribute("href") || ""),
                )
              : [];
          return { status, title, bytes: Buffer.byteLength(html, "utf8"), hrefs };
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

  const fetched = items.length;
  const ok = fetched >= target;
  return {
    ok,
    error: ok ? null : `Puppeteer fetched ${fetched}/${target} pages`,
    pages_fetched: fetched,
    items,
    browser_launched: true,
    elapsed_ms: performance.now() - started,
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
    const sharedBrowserState = { browser: null };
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
