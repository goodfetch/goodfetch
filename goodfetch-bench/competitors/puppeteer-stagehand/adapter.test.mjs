import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { readProcessIdentity } from "../../scaffolds/node/runtime.mjs";
import {
  adapterTestEnv,
  assertWarmVersionGuard,
  observeAdapter,
} from "../../tests/adapter-test-env.mjs";

const execFileAsync = promisify(execFile);
const DIR = path.dirname(fileURLToPath(import.meta.url));
const ADAPTER = path.join(DIR, "adapter.mjs");
const COMPETITORS_DIR = path.dirname(DIR);
const sdk = import.meta.resolve("@browserbasehq/stagehand");

function findTestChromeBin() {
  if (process.env.CHROME_BIN && fs.existsSync(process.env.CHROME_BIN)) {
    return path.resolve(process.env.CHROME_BIN);
  }
  const candidates = [
    "/ms-playwright/chromium-1255/chrome-linux64/chrome",
    path.join(
      os.homedir(),
      ".cache",
      "goodfetch",
      "browsers",
      "browser",
      "chrome-for-testing",
      "159.0.8154.6",
      "files",
      "chrome-linux64",
      "chrome",
    ),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  throw new Error("no Chrome 159 binary found for adapter test");
}

function startFairnessServer({ shadowForm = false } = {}) {
  let inFlight = 0;
  let maxInFlight = 0;
  let lastFillStats = null;
  let loadChecks = 0;

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url || "/", "http://127.0.0.1");
    const reqPath = reqUrl.pathname;
    if (reqPath === "/favicon.ico") {
      res.writeHead(404);
      res.end();
      return;
    }
    if (reqPath === "/slow.svg") {
      setTimeout(() => {
        res.writeHead(200, { "content-type": "image/svg+xml" });
        res.end("<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'></svg>");
      }, 180);
      return;
    }
    if (reqPath === "/load-check") {
      loadChecks += 1;
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
      res.end(`<!doctype html><img src="/slow.svg" alt="slow">
        <main id="content">Café<span hidden>hidden</span></main>
        <script>window.addEventListener("load", () => {
          document.querySelector("main").insertAdjacentHTML("beforeend",
            '<p id="load-proof">page-load-ready-plain</p>');
        });</script>`);
      return;
    }
    if (reqPath === "/tasks") {
      const port = server.address().port;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          tasks: [
            { id: "actionability/fill-test", start_url: `http://127.0.0.1:${port}/fill-page` },
            { id: "actionability/missing", start_url: `http://127.0.0.1:${port}/fill-page` },
          ],
        }),
      );
      return;
    }
    if (reqPath === "/fill-page") {
      res.writeHead(200, { "content-type": "text/html" });
      const fields = `
        <input id="name" type="text" value="replace me" />
        <select id="region"><option>US</option><option>EU</option></select>
        <input id="consent" type="checkbox" />
        <button id="save" type="button">Save</button>`;
      res.end(`<!doctype html><title>Fill</title>
        <div id="form">${shadowForm ? `<template shadowrootmode="open">${fields}</template>` : fields}</div>
        <div id="done"></div>
        <script>
          let keydowns = 0;
          let inputs = 0;
          let trusted = false;
          const root = document.getElementById("form").shadowRoot ?? document;
          const el = root.getElementById("name");
          el.addEventListener("keydown", () => { keydowns += 1; });
          el.addEventListener("input", (event) => {
            inputs += 1;
            trusted = event.isTrusted;
          });
          root.getElementById("save").addEventListener("click", (event) => {
            const region = root.getElementById("region").value;
            const consent = root.getElementById("consent").checked;
            fetch("/effects", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ value: el.value, region, consent, keydowns, inputs, trusted, saved: event.isTrusted }),
            }).then(() => {
              document.getElementById("done").textContent = "done";
            });
          });
        </script>`);
      return;
    }
    if (reqPath === "/effects" && req.method === "POST") {
      let body = "";
      req.on("data", (chunk) => {
        body += chunk.toString("utf8");
      });
      req.on("end", () => {
        lastFillStats = JSON.parse(body);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true }));
      });
      return;
    }
    if (reqPath === "/oracle" && req.method === "POST") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ outcome: "verified" }));
      return;
    }

    // Rendered graph for concurrency test
    inFlight += 1;
    if (inFlight > maxInFlight) maxInFlight = inFlight;
    setTimeout(() => {
      inFlight -= 1;
      res.writeHead(200, { "content-type": "text/html" });
      if (reqPath === "/rendered/") {
        res.end(`<!doctype html><title>Root</title><ul id="links"></ul><script>
          const ul = document.getElementById("links");
          for (let i = 1; i <= 8; i += 1) {
            const li = document.createElement("li");
            const a = document.createElement("a");
            a.href = "/rendered/page/" + i;
            a.textContent = "Page " + i;
            li.appendChild(a);
            ul.appendChild(li);
          }
        </script>`);
        return;
      }
      res.end(`<!doctype html><title>${reqPath}</title><main>Body ${reqPath}</main>`);
    }, 100);
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        getMaxInFlight: () => maxInFlight,
        getLastFillStats: () => lastFillStats,
        getLoadChecks: () => loadChecks,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

for (const arm of ["puppeteer", "stagehand"]) {
  void test(`${arm} waits for full load completion instead of domcontentloaded`, async (t) => {
    const { cwd, env } = await adapterTestEnv(t);
    const chromeBin = findTestChromeBin();
    const srv = await startFairnessServer();
    try {
      const specPath = path.join(cwd, `spec-${arm}.json`);
      const outPath = path.join(cwd, `out-${arm}.json`);
      fs.writeFileSync(
        specPath,
        JSON.stringify({
          scenario: "browser",
          seed_url: `http://127.0.0.1:${srv.port}/load-check`,
          proving_ground_addr: `127.0.0.1:${srv.port}`,
          expected_pages: 1,
          concurrency: 1,
          extra: { require_sandbox: false },
          render_js: true,
          timeout_ms: 20000,
        }),
      );

      await execFileAsync(
        process.execPath,
        [ADAPTER, "--arm", arm, "--spec", specPath, "--out", outPath],
        {
          cwd,
          env: { ...env, CHROME_BIN: chromeBin },
          timeout: 20000,
        },
      );

      const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
      assert.equal(result.ok, true, `${arm} failed: ${result.error}`);
      assert.equal(result.browser_launched, true);
      assert.equal(result.items[0].main_text, "Café\n\npage-load-ready-plain");
      assert.equal(result.items[0].script_marker, "page-load-ready-plain");
      assert.equal(result.items[0].format, "text");
      assert.equal(result.items[0].status, 200);
      assert.equal(result.items[0].url, `http://127.0.0.1:${srv.port}/load-check`);
      assert.ok(result.delivery_timing, `${arm} must emit delivery_timing`);
      assert.ok(result.rendered_lifetime, `${arm} must emit rendered_lifetime`);
      assert.equal(result.rendered_lifetime.sandbox.state, "disabled");
      assert.equal(result.items[0].rendered_page.sandbox.state, "disabled");
      if (process.platform === "linux") {
        assert.ok(result.rendered_lifetime.browser_processes[0].start_time_ticks > 0);
      }
      assert.equal(result.items[0]?.rendered_page?.viewport?.width, 1280);
      assert.equal(result.items[0]?.rendered_page?.viewport?.height, 720);
    } finally {
      await srv.close();
    }
  });
}

async function startSandboxedStagehand(t, timeoutMs, preload = "") {
  const { cwd, env } = await adapterTestEnv(t);
  const server = await startFairnessServer();
  t.after(server.close);
  const address = `127.0.0.1:${server.port}`;
  fs.writeFileSync(
    path.join(cwd, "spec.json"),
    JSON.stringify({
      scenario: "browser",
      seed_url: `http://${address}/load-check`,
      proving_ground_addr: address,
      expected_pages: 1,
      concurrency: 1,
      extra: { require_sandbox: true },
      timeout_ms: timeoutMs,
    }),
  );
  const chromeBin = findTestChromeBin();
  const out = path.join(cwd, "out.json");
  const imports = preload
    ? ["--import", `data:text/javascript,${encodeURIComponent(preload)}`]
    : [];
  const trial = observeAdapter(
    [...imports, ADAPTER, "--arm", "stagehand", "--spec", "spec.json", "--out", out],
    { cwd, env: { ...env, CHROME_BIN: chromeBin }, timeout: 20000 },
  );
  return { ...trial, cwd, server, chromeBin, out };
}

function failureDetail(trial) {
  assert.equal(fs.existsSync(trial.out), false);
  const bytes = fs.readFileSync(`${trial.out}.failure.json`);
  assert.ok(bytes.length <= 256);
  return JSON.parse(bytes.toString("utf8"));
}

void test("a cold Stagehand input failure records setup at the full requested path", async (t) => {
  const { cwd, env } = await adapterTestEnv(t);
  const out = path.join(cwd, "trial.result.json");
  fs.writeFileSync(path.join(cwd, "spec.json"), "{");
  const trial = observeAdapter(
    [ADAPTER, "--arm", "stagehand", "--spec", "spec.json", "--out", out],
    { cwd, env, timeout: 10000 },
  );
  await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
  assert.deepEqual(trial.launches(), []);
  assert.deepEqual(failureDetail({ out }), {
    phase: "setup",
    reason: "exception",
    spawn_observed: false,
    cleanup_failed: false,
  });
});

void test("a warm Stagehand error stays on the session even with an output argument", async (t) => {
  const { cwd, env } = await adapterTestEnv(t);
  const out = path.join(cwd, "out.json");
  const trial = observeAdapter([ADAPTER, "--arm", "stagehand", "--warm", "--out", out], {
    cwd,
    env: { ...env, CHROME_BIN: findTestChromeBin() },
    timeout: 10000,
  });
  const spec = { extra: { expected_chrome_version: "999.0.0.0" } };
  trial.run.child.stdin.end(JSON.stringify({ type: "run", id: 1, spec }) + '\n{"type":"quit"}\n');
  const { stdout } = await trial.run;
  const [ready, error] = stdout.trim().split("\n");
  assert.equal(JSON.parse(ready).type, "ready");
  assert.partialDeepStrictEqual(JSON.parse(error), { type: "error", id: 1 });
  assert.deepEqual(trial.launches(), []);
  assert.equal(fs.existsSync(out), false);
  assert.equal(fs.existsSync(`${out}.failure.json`), false);
});

void test("an existing reply precludes a cold Stagehand failure file", async (t) => {
  const preload = `
    import { writeFileSync } from "node:fs";
    import { localBrowser } from "${sdk}";
    writeFileSync("out.json", '{"ok":false}');
    localBrowser.launch = async () => { throw new Error("launch"); };
  `;
  const trial = await startSandboxedStagehand(t, 90000, preload);
  await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
  assert.equal(fs.readFileSync(trial.out, "utf8"), '{"ok":false}');
  assert.equal(fs.existsSync(`${trial.out}.failure.json`), false);
});

void test("an unrelated launch error cannot claim the Stagehand initialization timer", async (t) => {
  const preload = `
    import { localBrowser } from "${sdk}";
    localBrowser.launch = async () => {
      throw new TypeError("Stagehand initialization timed out after 60000ms");
    };
  `;
  const trial = await startSandboxedStagehand(t, 90000, preload);
  await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
  assert.deepEqual(failureDetail(trial), {
    phase: "launch",
    reason: "exception",
    spawn_observed: false,
    cleanup_failed: false,
  });
});

// Fire the pinned SDK's own initialization timer at a known event in this
// isolated CLI process. The real SDK supplies both the error and the launch.
function expireInitialization(schedule) {
  return `
    import { subscribe } from "node:diagnostics_channel";
    const original = globalThis.setTimeout;
    globalThis.setTimeout = (fire, ms, ...args) => {
      if (ms !== 60000) return original(fire, ms, ...args);
      globalThis.setTimeout = original;
      ${schedule}
    };
  `;
}

void test("a Stagehand launch timeout before Chrome leaves only a bounded diagnostic", async (t) => {
  const trial = await startSandboxedStagehand(
    t,
    90000,
    expireInitialization("queueMicrotask(fire);"),
  );
  await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
  assert.deepEqual(trial.launches(), []);
  assert.deepEqual(failureDetail(trial), {
    phase: "launch",
    reason: "sdk_init_timeout",
    spawn_observed: false,
    cleanup_failed: false,
  });
});

if (process.platform === "linux") {
  void test("a failed Stagehand spawn without a PID is no evidence of Chrome", async (t) => {
    const preload = `
      import { spawn } from "node:child_process";
      import { once } from "node:events";
      import { localBrowser } from "${sdk}";
      localBrowser.launch = async ({ executablePath, userDataDir }) => {
        const child = spawn(executablePath, ["--user-data-dir=" + userDataDir], {
          cwd: userDataDir + "/missing",
        });
        const [error] = await once(child, "error");
        throw error;
      };
    `;
    const trial = await startSandboxedStagehand(t, 90000, preload);
    await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
    const launches = trial.launches();
    assert.equal(launches.length, 1);
    assert.equal(launches[0].pid, undefined);
    assert.deepEqual(failureDetail(trial), {
      phase: "launch",
      reason: "exception",
      spawn_observed: false,
      cleanup_failed: false,
    });
  });

  void test("a Stagehand launch timeout after the matched Chrome spawn still reaps it", async (t) => {
    const preload = expireInitialization(`
      subscribe("child_process", ({ process: child }) => {
        child.once("spawn", () => {
          if (child.spawnfile === process.env.CHROME_BIN) fire();
        });
      });
    `);
    const trial = await startSandboxedStagehand(t, 90000, preload);
    await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
    const launches = trial.launches();
    assert.equal(launches.length, 1);
    assert.equal(launches[0].executable, trial.chromeBin);
    assert.ok(launches[0].pid > 0);
    assert.ok(launches[0].exitCode !== null || launches[0].signal !== null);
    assert.deepEqual(
      fs.readdirSync(trial.cwd).filter((name) => name.startsWith("stagehand-chrome-")),
      [],
    );
    assert.deepEqual(failureDetail(trial), {
      phase: "launch",
      reason: "sdk_init_timeout",
      spawn_observed: true,
      cleanup_failed: false,
    });
  });
}

function assertStagehandClosed({ launches, cwd, chromeBin }) {
  const records = launches().filter((launch) => launch.executable === chromeBin);
  assert.equal(records.length, 1);
  const [chrome] = records;
  assert.ok(chrome.profile, "expected a connection to Chrome with a live profile");
  assert.equal(path.dirname(chrome.profile), fs.realpathSync(cwd));
  assert.equal(fs.existsSync(chrome.profile), false);
  assert.ok(chrome.exitCode !== null || chrome.signal !== null);
  assert.deepEqual(
    fs.readdirSync(cwd).filter((name) => name.startsWith("stagehand-chrome-")),
    [],
  );
  if (process.platform === "linux") {
    assert.equal(chrome.exitCode, 0);
    assert.equal(chrome.signal, null);
    assert.ok(chrome.identities.length > 1);
    assert.equal(chrome.identities[0].pid, chrome.pid);
    for (const { pid, start_time_ticks: ticks } of chrome.identities) {
      assert.notEqual(readProcessIdentity(pid).start_time_ticks, ticks, `live PID ${pid}`);
    }
  }
  return chrome.identities[0];
}

void test("a sandboxed Stagehand job releases its Chrome process and profile before completion", async (t) => {
  const trial = await startSandboxedStagehand(t, 20000);
  await trial.run;
  assert.equal(fs.existsSync(`${trial.out}.failure.json`), false);
  const observed = assertStagehandClosed(trial);
  assert.equal(trial.server.getLoadChecks(), 1);
  const result = JSON.parse(fs.readFileSync(trial.out, "utf8"));
  assert.equal(result.ok, true, result.error);
  if (process.platform === "linux") {
    assert.equal(result.rendered_lifetime.sandbox.state, "full");
    const [chrome] = result.rendered_lifetime.browser_processes;
    assert.ok(chrome.start_time_ticks > 0);
    assert.deepEqual(chrome, observed);
  }
});

async function assertOpenDeadline(trial) {
  await assert.rejects(trial.run, ({ code, killed, signal, stdout, stderr }) => {
    assert.deepEqual(
      { code, killed, signal, stdout },
      { code: 1, killed: false, signal: null, stdout: "" },
    );
    assert.partialDeepStrictEqual(JSON.parse(stderr.trimEnd().split("\n").at(-1)), {
      code: "ERR_STAGEHAND_DEADLINE",
      phase: "open",
    });
    return true;
  });
  assertStagehandClosed(trial);
  assert.equal(trial.server.getLoadChecks(), 0);
  assert.equal(fs.existsSync(trial.out), false);
}

void test("an expired Stagehand job still shuts Chrome down cleanly", async (t) => {
  const trial = await startSandboxedStagehand(t, 1);
  await assertOpenDeadline(trial);
  assert.deepEqual(failureDetail(trial), {
    phase: "page",
    reason: "job_deadline",
    spawn_observed: process.platform === "linux",
    cleanup_failed: false,
  });
});

void test("an existing failure file stays intact without obscuring a Stagehand deadline", async (t) => {
  const preload = `
    import { writeFileSync } from "node:fs";
    writeFileSync("out.json.failure.json", "untouched");
  `;
  const trial = await startSandboxedStagehand(t, 1, preload);
  await assertOpenDeadline(trial);
  assert.equal(fs.readFileSync(`${trial.out}.failure.json`, "utf8"), "untouched");
});

const failClose = `
  const close = Stagehand.prototype.close;
  Stagehand.prototype.close = async function () {
    await close.call(this);
    throw new Error("close");
  };`;

void test("a Stagehand disposal failure preserves the typed deadline", async (t) => {
  const preload = `import { Stagehand } from "${sdk}"; ${failClose}`;
  const trial = await startSandboxedStagehand(t, 1, preload);
  await assertOpenDeadline(trial);
  assert.deepEqual(failureDetail(trial), {
    phase: "page",
    reason: "job_deadline",
    spawn_observed: process.platform === "linux",
    cleanup_failed: true,
  });
});

const initTimeout = 'new Error("Stagehand initialization timed out after 60000ms")';

for (const { name, fault, phase, reason, cleanupFailed } of [
  {
    name: "creation timeout",
    fault: `Stagehand.create = async () => { throw ${initTimeout}; };`,
    phase: "create",
    reason: "sdk_init_timeout",
    cleanupFailed: false,
  },
  {
    name: "creation timeout followed by an SDK invalidation failure",
    fault: `
      Stagehand.create = async () => {
        const cause = ${initTimeout};
        throw new AggregateError([cause, new Error("cleanup")], "invalidation", { cause });
      };`,
    phase: "create",
    reason: "sdk_init_timeout",
    cleanupFailed: true,
  },
  {
    name: "viewport setup failure",
    fault: `Page.prototype.setViewportSize = async () => { throw new Error("viewport"); };`,
    phase: "page",
    reason: "exception",
    cleanupFailed: false,
  },
  {
    name: "navigation failure with the same text as an initialization timeout",
    fault: `Page.prototype.goto = async () => { throw ${initTimeout}; };`,
    phase: "navigation",
    reason: "exception",
    cleanupFailed: false,
  },
  {
    name: "navigation failure followed by a page close failure",
    fault: `
      Page.prototype.goto = async () => { throw new Error("navigation"); };
      Page.prototype.close = async () => { throw new Error("cleanup"); };`,
    phase: "navigation",
    reason: "exception",
    cleanupFailed: true,
  },
  {
    name: "shutdown failure after a successful visit",
    fault: failClose,
    phase: "close",
    reason: "exception",
    cleanupFailed: false,
  },
]) {
  void test(`cold Stagehand records a ${name} without publishing a reply`, async (t) => {
    const preload = `import { Stagehand, Page } from "${sdk}"; ${fault}`;
    const trial = await startSandboxedStagehand(t, 90000, preload);
    await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
    assertStagehandClosed(trial);
    assert.deepEqual(failureDetail(trial), {
      phase,
      reason,
      spawn_observed: process.platform === "linux",
      cleanup_failed: cleanupFailed,
    });
  });
}

async function checkPuppeteerForm(t, options) {
  const { cwd, env } = await adapterTestEnv(t);
  const chromeBin = findTestChromeBin();
  const srv = await startFairnessServer(options);
  try {
    const specPath = path.join(cwd, "spec.json");
    const outPath = path.join(cwd, "out.json");
    fs.writeFileSync(
      specPath,
      JSON.stringify({
        scenario: "collie",
        seed_url: `http://127.0.0.1:${srv.port}/fill-page`,
        proving_ground_addr: `127.0.0.1:${srv.port}`,
        expected_pages: 2,
        concurrency: 1,
        render_js: true,
        timeout_ms: 20000,
        extra: {
          require_sandbox: false,
          action_timeout_ms: 1000,
          plan: [
            {
              task: "actionability/fill-test",
              steps: [
                { action: "fill", selector: "#name", value: "GoodfetchDirectFill" },
                { action: "press", selector: "#region", key: "e" },
                { action: "click", selector: "#consent" },
                { action: "click", selector: "#save" },
              ],
            },
            {
              task: "actionability/missing",
              steps: [{ action: "click", selector: "#missing" }],
            },
          ],
        },
      }),
    );

    await execFileAsync(
      process.execPath,
      [ADAPTER, "--arm", "puppeteer", "--spec", specPath, "--out", outPath],
      {
        cwd,
        env: { ...env, CHROME_BIN: chromeBin },
        timeout: 20000,
      },
    );

    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, `expected ok=true, got: ${result.error}`);
    const stats = srv.getLastFillStats();
    assert.ok(stats, "expected /effects payload from fill test");
    assert.equal(stats.value, "GoodfetchDirectFill");
    assert.equal(stats.region, "EU");
    assert.equal(stats.consent, true);
    assert.equal(stats.saved, true);
    assert.equal(stats.inputs, 1);
    assert.equal(stats.trusted, true);
    assert.equal(result.collie_actions.actionability_results[0].actions_succeeded, 4);
    assert.equal(result.collie_actions.actionability_results[1].tool_error_code, "timeout");
    assert.equal(
      stats.keydowns,
      0,
      `direct fill must not type character-by-character (observed ${stats.keydowns} keydown events)`,
    );
  } finally {
    await srv.close();
  }
}

void test("puppeteer collie fill uses direct input parity without character-by-character typing", async (t) => {
  await checkPuppeteerForm(t, { shadowForm: false });
});

void test("puppeteer collie fills, selects and clicks through an open shadow root", async (t) => {
  await checkPuppeteerForm(t, { shadowForm: true });
});

for (const arm of ["puppeteer", "stagehand"]) {
  void test(`${arm} warm startup fails closed on Chrome version mismatch`, async (t) => {
    await assertWarmVersionGuard(t, [ADAPTER, "--arm", arm], findTestChromeBin());
  });
}

void test("separated puppeteer and stagehand manifests and licenses.toml exist", () => {
  for (const rel of [
    "puppeteer-stagehand/licenses.toml",
    "puppeteer/competitor.toml",
    "puppeteer/licenses.toml",
    "stagehand/competitor.toml",
    "stagehand/licenses.toml",
  ]) {
    const full = path.join(COMPETITORS_DIR, rel);
    assert.ok(fs.existsSync(full), `expected file to exist: ${rel}`);
  }
});
