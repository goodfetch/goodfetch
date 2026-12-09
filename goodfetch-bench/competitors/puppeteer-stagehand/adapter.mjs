/**
 * Layer 3 Puppeteer Core (`puppeteer-core@25.17.0`) / Stagehand (`@browserbasehq/stagehand@4.4.0`)
 * competitor adapter speaking symmetric `cold` (`--spec <in> --out <out>`) and
 * `warm` (`--warm` NDJSON `ready` -> `run` -> `done` -> `quit`) protocols
 * (spec #4144, ticket #4175).
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { launch } from "puppeteer-core";

function discoverChromeBinary() {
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
  return null;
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

  const executablePath = discoverChromeBinary();
  if (!executablePath) {
    return {
      ok: false,
      error: "no Chromium binary found (set CHROME_BIN or install chrome-for-testing)",
      pages_fetched: 0,
      items: [],
      browser_launched: false,
      elapsed_ms: performance.now() - started,
    };
  }
  const browser = await launch({
    executablePath,
    headless: true,
    args: resolverArgsForSpec(spec),
  });

  const items = [];
  const results = [];
  let totalAttempted = 0;
  let totalSucceeded = 0;

  try {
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
        for (const step of entry.steps || []) {
          attempted += 1;
          totalAttempted += 1;
          try {
            if (step.action === "click") {
              await page.click(step.selector);
            } else if (step.action === "fill") {
              await page.focus(step.selector);
              await page.type(step.selector, step.value);
            } else if (step.action === "press") {
              await page.focus(step.selector);
              await page.keyboard.press(step.key);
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

async function runTrial(spec, sharedBrowserState) {
  const started = performance.now();
  if (spec.scenario === "collie") {
    return runCollieActionabilityTrial(spec, started);
  }
  const target = Math.max(1, Number(spec.expected_pages || 1));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;

  if (spec.extra?.stagehand === true) {
    const { Stagehand } = await import("@browserbasehq/stagehand");
    const executablePath = discoverChromeBinary();
    const stagehand = new Stagehand({
      env: "LOCAL",
      localBrowserLaunchOptions: {
        executablePath: executablePath ?? undefined,
        headless: true,
        args: resolverArgsForSpec(spec),
      },
    });
    await stagehand.init();
    try {
      const page = stagehand.context.pages()[0];
      await page.goto(seedUrl, {
        waitUntil: "domcontentloaded",
        timeoutMs: Math.max(5000, Number(spec.timeout_ms || 30000)),
      });
      const title = await page.title();
      const html = await page.evaluate(() => document.documentElement.outerHTML);
      return {
        ok: true,
        error: null,
        pages_fetched: 1,
        items: [{ url: seedUrl, status: 200, title, bytes: Buffer.byteLength(html, "utf8") }],
        browser_launched: true,
        elapsed_ms: performance.now() - started,
      };
    } finally {
      await stagehand.close();
    }
  }

  let browser = sharedBrowserState?.browser ?? null;
  let ownsBrowser = false;
  if (!browser) {
    const executablePath = discoverChromeBinary();
    if (!executablePath) {
      return {
        ok: false,
        error: "no Chromium binary found (set CHROME_BIN or install chrome-for-testing)",
        pages_fetched: 0,
        items: [],
        browser_launched: false,
        elapsed_ms: performance.now() - started,
      };
    }
    browser = await launch({
      executablePath,
      headless: true,
      args: resolverArgsForSpec(spec),
    });
    if (sharedBrowserState) {
      sharedBrowserState.browser = browser;
    } else {
      ownsBrowser = true;
    }
  }

  const items = [];
  const visited = new Set();
  const queue = [seedUrl];

  try {
    const context = await browser.createBrowserContext();
    try {
      const page = await context.newPage();
      while (queue.length > 0 && items.length < target) {
        const current = queue.shift();
        if (!current || visited.has(current)) continue;
        visited.add(current);
        const resp = await page.goto(current, {
          waitUntil: "domcontentloaded",
          timeout: Math.max(5000, Number(spec.timeout_ms || 30000)),
        });
        const status = resp ? resp.status() : 200;
        const html = await page.content();
        const title = await page.title();
        if (status === 200) {
          items.push({
            url: current,
            status,
            title,
            bytes: Buffer.byteLength(html, "utf8"),
          });
        }
        if (items.length < target) {
          const hrefs = await page.$$eval("a[href]", (anchors) =>
            anchors.map((a) => a.getAttribute("href") || ""),
          );
          for (const href of hrefs) {
            try {
              const resolved = new URL(href, current);
              resolved.hash = "";
              if (resolved.origin === seedOrigin && !visited.has(resolved.href)) {
                queue.push(resolved.href);
              }
            } catch {
              // ignore malformed href
            }
          }
        }
      }
      await page.close();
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
  if (args.includes("--warm")) {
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
          const result = await runTrial(msg.spec, sharedBrowserState);
          emit({ type: "done", id: msg.id, result });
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
    process.stderr.write("usage: adapter.mjs --spec <in.json> --out <out.json> | --warm\n");
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(specPath, "utf8"));
  const result = await runTrial(spec, null);
  fs.writeFileSync(outPath, JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${err instanceof Error ? err.stack || err.message : String(err)}\n`);
  process.exit(1);
});
