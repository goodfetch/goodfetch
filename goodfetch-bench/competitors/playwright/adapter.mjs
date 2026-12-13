// Layer 3 Playwright (`playwright 1.64.1`) competitor adapter speaking symmetric
// `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON) protocols
// (spec #4144, ticket #4175; fairness & Chrome parity fixes in #4728).
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import readline from "node:readline";
import { chromium } from "playwright";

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

function resolveCanonicalChrome(spec) {
  const envBin = (process.env.CHROME_BIN || "").trim();
  let executablePath;
  if (envBin) {
    if (!fs.existsSync(envBin)) {
      throw new Error(`injected CHROME_BIN does not exist: ${envBin}`);
    }
    executablePath = envBin;
  } else {
    const pinned = chromium.executablePath();
    if (!pinned || !fs.existsSync(pinned)) {
      throw new Error(
        `no canonical Chromium binary available (set CHROME_BIN or install Playwright's pinned Chromium; expected ${pinned || "<unset>"})`,
      );
    }
    executablePath = pinned;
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

function assertLaunchedBrowserParity(browser, chromeInfo) {
  const launchedVersion = String(browser.version() || "").trim();
  const launchedNumeric = extractChromeNumericVersion(launchedVersion);
  if (
    chromeInfo.numericVersion &&
    launchedNumeric &&
    launchedNumeric !== chromeInfo.numericVersion
  ) {
    throw new Error(
      `launched Playwright browser version \`${launchedVersion}\` does not match CHROME_BIN \`${chromeInfo.versionString}\``,
    );
  }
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

// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
// keep the adapter process warm across `--warm` trials, but launch and close a
// fresh Chromium instance per trial so no adapter skips browser launch cost.
async function runCollieActionabilityTrial(spec, started) {
  const chromeInfo = resolveCanonicalChrome(spec);
  const pgAddr = spec.proving_ground_addr;
  const hostIp = pgAddr.slice(0, pgAddr.lastIndexOf(":"));
  const force = Boolean(spec.extra?.force);
  const guardMode = force ? "guard-off" : "guard-on";
  const actionTimeout = Math.max(100, Number(spec.extra?.action_timeout_ms || 1000));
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

  const browser = await chromium.launch({
    headless: true,
    executablePath: chromeInfo.executablePath,
    args: [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`],
  });

  const items = [];
  const results = [];
  let totalAttempted = 0;
  let totalSucceeded = 0;

  try {
    assertLaunchedBrowserParity(browser, chromeInfo);
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();
    for (const entry of plan) {
      const url = taskUrls.get(entry.task);
      if (!url) {
        throw new Error(`Proving ground /tasks missing ${entry.task}`);
      }
      await page.goto(url, { waitUntil: "load", timeout: spec.timeout_ms || 30000 });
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
            await page.locator(step.selector).click({ force, timeout: actionTimeout });
          } else if (step.action === "fill") {
            await page.locator(step.selector).fill(step.value, { force, timeout: actionTimeout });
          } else if (step.action === "press") {
            await page.locator(step.selector).press(step.key, { timeout: actionTimeout });
          }
          succeeded += 1;
          totalSucceeded += 1;
        } catch (err) {
          toolSucceeded = false;
          const msg = String(err?.message || "");
          if (msg.includes("strict mode violation")) {
            toolErrorCode = "strict_mode_violation";
          } else if (msg.includes("Timeout")) {
            toolErrorCode = "timeout";
          } else {
            toolErrorCode = err?.name ? String(err.name) : "action_error";
          }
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
    await context.close();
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
      guard_mode: guardMode,
      force,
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

function sandboxFromLaunchArgs(args) {
  const hasNoSandbox = Array.isArray(args) && args.includes("--no-sandbox");
  return { state: hasNoSandbox ? "disabled" : "full" };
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
      // ignore unavailable /proc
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

async function crawlRenderedPool(
  context,
  seedUrl,
  targetPages,
  concurrency,
  timeoutMs,
  started,
  account,
  sandbox,
) {
  const poolSize = Math.min(Math.max(1, concurrency), targetPages);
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

  const worker = async () => {
    const page = await context.newPage();
    try {
      while (items.length < targetPages) {
        const url = queue.shift();
        if (!url) {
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
          const resp = await page.goto(url, { waitUntil: "load", timeout: timeoutMs });
          const status = resp?.status() ?? 0;
          if (status === 200 && items.length < targetPages) {
            const html = await page.content();
            const pageEvidence = await page.evaluate(() => ({
              scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
              width: window.innerWidth,
              height: window.innerHeight,
            }));
            if (items.length < targetPages) {
              const nowMs = performance.now() - started;
              if (firstResultMs === null) firstResultMs = nowMs;
              lastConsumedMs = nowMs;
              items.push({
                url,
                status,
                script_marker: pageEvidence.scriptMarker,
                rendered_page: {
                  account,
                  viewport: { width: pageEvidence.width, height: pageEvidence.height },
                  sandbox,
                },
                bytes: Buffer.byteLength(html),
              });
            }
            if (items.length < targetPages) {
              const hrefs = await page.evaluate(() =>
                Array.from(document.querySelectorAll("a[href]")).map((a) => a.href),
              );
              let enqueued = false;
              for (const href of hrefs) {
                try {
                  const parsed = new URL(href);
                  parsed.hash = "";
                  if (
                    (parsed.protocol === "http:" || parsed.protocol === "https:") &&
                    !visited.has(parsed.href)
                  ) {
                    visited.add(parsed.href);
                    queue.push(parsed.href);
                    enqueued = true;
                  }
                } catch {
                  // ignore malformed hrefs
                }
              }
              if (enqueued) {
                wakeAll();
              }
            }
          }
        } finally {
          inFlight -= 1;
          if (items.length >= targetPages || (queue.length === 0 && inFlight === 0)) {
            wakeAll();
          }
        }
      }
    } finally {
      await page.close();
    }
  };

  await Promise.all(Array.from({ length: poolSize }, () => worker()));
  return { items, firstResultMs, lastConsumedMs };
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

function isW8TerminalReportResponse(res, expectedPathname) {
  const req = res.request();
  if (req.method() !== "POST") return false;
  if (!w8UrlPathname(res.url(), "").endsWith("/reports")) return false;
  const body = req.postData() || "";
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
    await page
      .waitForLoadState("networkidle", { timeout: Math.min(timeoutMs, 5_000) })
      .catch(() => null);
  }
  return resp;
}

async function runW8AntibotTrial(spec, started, warmEngineInstanceId = null) {
  const chromeInfo = resolveCanonicalChrome(spec);
  const timeoutMs = Math.max(5000, Number(spec.timeout_ms || 30000));
  const pgAddr = String(spec.proving_ground_addr || "127.0.0.1:80");
  const colonIdx = pgAddr.lastIndexOf(":");
  const hostIp = pgAddr.slice(0, colonIdx);
  const pgPort = pgAddr.slice(colonIdx + 1);
  const launchArgs = [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`];
  if (spec?.extra?.require_sandbox === false) {
    launchArgs.push("--no-sandbox");
  }
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const reqVp = spec?.extra?.viewport;
  const viewport =
    Number.isInteger(Number(reqVp?.width)) &&
    Number(reqVp?.width) > 0 &&
    Number.isInteger(Number(reqVp?.height)) &&
    Number(reqVp?.height) > 0
      ? { width: Number(reqVp.width), height: Number(reqVp.height) }
      : { width: 1280, height: 720 };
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

  const items = [];
  let firstResultMs = null;
  let lastConsumedMs = null;
  try {
    assertLaunchedBrowserParity(browser, chromeInfo);
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport });
    try {
      const page = await context.newPage();
      try {
        for (const task of plan) {
          const taskId = String(task.task_id || "");
          const host = String(task.host || "2.access.test");
          const taskPath = String(task.path || "/probe");
          const url = String(urlOverrides[taskId] || `http://${host}:${pgPort}${taskPath}`);
          const resp = await gotoW8Page(page, url, taskPath, timeoutMs);
          const status = resp?.status() ?? 0;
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
            bytes: Buffer.byteLength(html),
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
    control: isStockHeadful ? "stock_headful" : "stock_headless",
  };
  for (const item of items) {
    item.fields.access_dimensions = dimensions;
    if (observedUa !== null) {
      item.fields.user_agent = observedUa;
    }
  }

  const closeCompletedMs = performance.now() - started;
  const targetPages = Math.max(1, Number(spec.expected_pages || plan.length));
  const ok = items.length >= targetPages;
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  return {
    ok,
    error: ok ? null : `Playwright completed ${items.length}/${targetPages} W8 tasks`,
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
    rendered_lifetime: {
      driver_process: driverProcess,
      engine_process: driverProcess,
      engine_instance_id: engineInstanceId,
      browser_processes: [],
      browser_instance_ids: [browserInstanceId],
      browser_lifetime: "fresh_per_job",
      session_reuse: "fresh_per_job",
      requested_page_cache: parsePageCacheMode(spec?.extra?.page_cache),
      applied_page_cache: parsePageCacheMode(spec?.extra?.applied_page_cache),
      requested_browser_cache_verify: "changed",
      applied_browser_cache_verify: "changed",
      opening_metrics: {
        cpu_seconds: missingMetric,
        bytes_read: missingMetric,
        elapsed_opening_ms: { status: "measured", data: openElapsedMs },
        cache_verify_mode: "changed",
      },
      lending_isolation: {
        distinct_context_per_session: true,
        lending_quarantine_respected: true,
        borrowed_browser_preserved: true,
      },
      sandbox,
      chrome_version: chromeInfo.versionString,
    },
  };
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
  const chromeInfo = resolveCanonicalChrome(spec);
  const pgAddr = spec.proving_ground_addr;
  const hostIp = pgAddr.slice(0, pgAddr.lastIndexOf(":"));
  const launchArgs = [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`];
  if (spec?.extra?.require_sandbox === false) {
    launchArgs.push("--no-sandbox");
  }
  const sandbox = sandboxFromLaunchArgs(launchArgs);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const reqVp = spec?.extra?.viewport;
  const viewport =
    Number.isInteger(Number(reqVp?.width)) &&
    Number.isInteger(Number(reqVp?.height)) &&
    Number(reqVp?.width) > 0 &&
    Number(reqVp?.height) > 0
      ? { width: Number(reqVp.width), height: Number(reqVp.height) }
      : { width: 1280, height: 720 };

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
    assertLaunchedBrowserParity(browser, chromeInfo);
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport });
    try {
      crawlResult = await crawlRenderedPool(
        context,
        spec.seed_url,
        targetPages,
        concurrency,
        timeoutMs,
        started,
        account,
        sandbox,
      );
    } finally {
      await context.close();
    }
  } finally {
    await browser.close();
  }

  const closeCompletedMs = performance.now() - started;
  const { items, firstResultMs, lastConsumedMs } = crawlResult;
  const ok = items.length >= targetPages;
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  return {
    ok,
    error: ok ? null : `Playwright fetched ${items.length}/${targetPages} pages`,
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
    rendered_lifetime: {
      driver_process: driverProcess,
      engine_process: driverProcess,
      engine_instance_id: engineInstanceId,
      browser_processes: [],
      browser_instance_ids: [browserInstanceId],
      browser_lifetime: "fresh_per_job",
      session_reuse: "fresh_per_job",
      requested_page_cache: parsePageCacheMode(spec?.extra?.page_cache),
      applied_page_cache: parsePageCacheMode(spec?.extra?.applied_page_cache),
      requested_browser_cache_verify: "changed",
      applied_browser_cache_verify: "changed",
      opening_metrics: {
        cpu_seconds: missingMetric,
        bytes_read: missingMetric,
        elapsed_opening_ms: { status: "measured", data: openElapsedMs },
        cache_verify_mode: "changed",
      },
      lending_isolation: {
        distinct_context_per_session: true,
        lending_quarantine_respected: true,
        borrowed_browser_preserved: true,
      },
      sandbox,
      chrome_version: chromeInfo.versionString,
    },
  };
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("--warm")) {
    // Verify canonical CHROME_BIN and version parity at browser-arm startup (fail closed).
    resolveCanonicalChrome(null);
    const warmEngineInstanceId = nextInstanceId("playwright-warm");
    process.stdout.write(`${JSON.stringify({ type: "ready", protocol: 1, pid: process.pid })}\n`);
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    for await (const line of rl) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const msg = JSON.parse(trimmed);
      if (msg.type === "quit") {
        rl.close();
        process.exit(0);
      }
      if (msg.type === "run") {
        try {
          const result = await runTrial(msg.spec, warmEngineInstanceId);
          process.stdout.write(`${JSON.stringify({ type: "done", id: msg.id, result })}\n`);
        } catch (err) {
          process.stdout.write(
            `${JSON.stringify({ type: "error", id: msg.id, message: String(err) })}\n`,
          );
        }
      }
    }
    return;
  }
  const specIdx = args.indexOf("--spec");
  const outIdx = args.indexOf("--out");
  if (specIdx === -1 || outIdx === -1) {
    process.stderr.write("usage: adapter.mjs --spec <spec.json> --out <out.json> | --warm\n");
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(args[specIdx + 1], "utf8"));
  const result = await runTrial(spec);
  fs.writeFileSync(args[outIdx + 1], JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
