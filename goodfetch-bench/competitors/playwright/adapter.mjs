// Layer 3 Playwright (`playwright 1.64.1`) competitor adapter speaking symmetric
// `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON) protocols
// (spec #4144, ticket #4175).
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { chromium } from "playwright";

function findChromiumExecutable() {
  const envBin = process.env.CHROME_BIN || process.env.GOODFETCH_CHROME_BIN;
  if (envBin && fs.existsSync(envBin)) {
    return envBin;
  }
  const home = os.homedir();
  const roots = [
    path.join(home, ".cache", "goodfetch", "chrome-for-testing"),
    path.join(home, ".cache", "puppeteer", "chrome-headless-shell"),
    path.join(home, ".cache", "puppeteer", "chrome"),
  ];
  const candidateNames =
    process.platform === "win32"
      ? ["chrome.exe", "chrome-headless-shell.exe"]
      : ["chrome", "chrome-headless-shell", "Chromium"];
  for (const root of roots) {
    if (!fs.existsSync(root)) continue;
    const queue = [root];
    while (queue.length > 0) {
      const current = queue.shift();
      let entries;
      try {
        entries = fs.readdirSync(current, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const entry of entries) {
        const full = path.join(current, entry.name);
        if (entry.isDirectory()) {
          queue.push(full);
        } else if (candidateNames.includes(entry.name)) {
          return full;
        }
      }
    }
  }
  return undefined;
}

const COLLIE_DONE_WAIT_TIMEOUT_MS = 2000;

function installEffectsTracker() {
  if (window.gfEffectsTracker) return;
  const state = { started: 0, pending: 0, waiters: [] };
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
            const ws = state.waiters.splice(0);
            for (const w of ws) w();
          }
        });
      }
    };
    p.then(settle, settle);
    return p;
  };
  window.gfEffectsTracker = state;
}

function waitForEffectsAndDone(timeoutMs) {
  return new Promise((resolve) => {
    const state = window.gfEffectsTracker;
    if (
      document.querySelector("#done")?.textContent === "done" &&
      (!state || state.pending === 0)
    ) {
      resolve(true);
      return;
    }
    if (state && state.started === 0) {
      resolve(false);
      return;
    }
    let settled = false;
    const finish = (ok) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (observer) observer.disconnect();
      resolve(ok);
    };
    const check = () => {
      const done = document.querySelector("#done")?.textContent === "done";
      if (done && (!state || state.pending === 0)) {
        finish(true);
      } else if (state && state.pending === 0) {
        queueMicrotask(() => {
          if (!state || state.pending === 0) {
            finish(document.querySelector("#done")?.textContent === "done");
          }
        });
      }
    };
    const doneEl = document.querySelector("#done");
    const observer = doneEl ? new MutationObserver(check) : null;
    if (observer && doneEl) {
      observer.observe(doneEl, { childList: true, characterData: true, subtree: true });
    }
    if (state) state.waiters.push(check);
    const timer = setTimeout(
      () => finish(document.querySelector("#done")?.textContent === "done"),
      timeoutMs,
    );
    check();
  });
}

// Symmetric collie-scenario lifecycle across Collie, Playwright, and Puppeteer:
// keep the adapter process warm across `--warm` trials, but launch and close a
// fresh Chromium instance per trial so no adapter skips browser launch cost.
async function runCollieActionabilityTrial(spec, started) {
  const executablePath = findChromiumExecutable();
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
    executablePath,
    args: [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`],
  });

  const items = [];
  const results = [];
  let totalAttempted = 0;
  let totalSucceeded = 0;

  try {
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
        } catch {
          toolSucceeded = false;
          break;
        }
      }

      if (toolSucceeded) {
        await page.evaluate(waitForEffectsAndDone, COLLIE_DONE_WAIT_TIMEOUT_MS);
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
      const oracleJson = await oracleRes.json();
      const outcome = String(oracleJson.outcome || "unknown");
      results.push({
        task: entry.task,
        tool_succeeded: toolSucceeded,
        oracle_outcome: outcome,
        verified: outcome === "verified",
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

async function runTrial(spec) {
  const started = performance.now();
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const executablePath = findChromiumExecutable();
  const pgAddr = spec.proving_ground_addr;
  const hostIp = pgAddr.slice(0, pgAddr.lastIndexOf(":"));
  const browser = await chromium.launch({
    headless: true,
    executablePath,
    args: [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`],
  });

  const items = [];
  const seen = new Set();
  const queue = [spec.seed_url];

  try {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();
    while (queue.length > 0 && items.length < targetPages) {
      const url = queue.shift();
      if (seen.has(url)) continue;
      seen.add(url);
      const resp = await page.goto(url, { waitUntil: "load", timeout: spec.timeout_ms || 30000 });
      const status = resp?.status() ?? 0;
      if (status === 200) {
        const html = await page.content();
        items.push({ url, status, bytes: Buffer.byteLength(html) });
        if (items.length < targetPages) {
          const hrefs = await page.evaluate(() =>
            Array.from(document.querySelectorAll("a[href]")).map((a) => a.href),
          );
          for (const href of hrefs) {
            if (!seen.has(href)) queue.push(href);
          }
        }
      }
    }
    await context.close();
  } finally {
    await browser.close();
  }

  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : `Playwright fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: true,
    elapsed_ms: performance.now() - started,
  };
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("--warm")) {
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
          const result = await runTrial(msg.spec);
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
