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

async function startSandboxedStagehand(t, timeoutMs) {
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
  const trial = observeAdapter(
    [ADAPTER, "--arm", "stagehand", "--spec", "spec.json", "--out", out],
    { cwd, env: { ...env, CHROME_BIN: chromeBin }, timeout: 20000 },
  );
  return { ...trial, cwd, server, chromeBin, out };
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

void test("an expired Stagehand job still shuts Chrome down cleanly", async (t) => {
  const trial = await startSandboxedStagehand(t, 1);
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
});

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
