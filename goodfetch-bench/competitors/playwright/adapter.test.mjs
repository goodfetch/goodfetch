import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { chromium } from "playwright";

import {
  adapterTestEnv,
  assertWarmVersionGuard,
  observeAdapter,
} from "../../tests/adapter-test-env.mjs";

const execFileAsync = promisify(execFile);
const DIR = path.dirname(fileURLToPath(import.meta.url));
const ADAPTER = path.join(DIR, "adapter.mjs");

function startRenderedGraphServer({ pageCount, delayMs }) {
  let inFlight = 0;
  let maxInFlight = 0;
  let plainVisits = 0;

  const server = http.createServer((req, res) => {
    const reqPath = new URL(req.url || "/", "http://127.0.0.1").pathname;
    if (reqPath === "/favicon.ico") {
      res.writeHead(404);
      res.end();
      return;
    }
    if (reqPath === "/plain") {
      plainVisits += 1;
      res.writeHead(200, { "content-type": "text/html" });
      res.end('<main id="content"><p id="load-proof">page-load-ready-plain</p></main>');
      return;
    }
    inFlight += 1;
    if (inFlight > maxInFlight) maxInFlight = inFlight;

    setTimeout(() => {
      inFlight -= 1;
      res.writeHead(200, { "content-type": "text/html" });
      if (reqPath === "/") {
        res.end(`<!doctype html><title>Root</title><ul class="pages" id="links"></ul><script>
          const ul = document.getElementById("links");
          ul.dataset.renderedMarker = "root";
          for (let i = 1; i < ${pageCount}; i += 1) {
            const li = document.createElement("li");
            const a = document.createElement("a");
            a.href = "/page/" + i;
            a.textContent = "Page " + i;
            li.appendChild(a);
            ul.appendChild(li);
          }
        </script>`);
        return;
      }
      res.end(`<!doctype html><title>${reqPath}</title><ul class="pages"></ul>
        <script>document.querySelector("ul").dataset.renderedMarker = location.pathname</script>`);
    }, delayMs);
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        getMaxInFlight: () => maxInFlight,
        getPlainVisits: () => plainVisits,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

void test("playwright fails closed when injected CHROME_BIN does not exist", async (t) => {
  const { cwd, env } = await adapterTestEnv(t);
  const server = await startRenderedGraphServer({ pageCount: 1, delayMs: 0 });
  t.after(server.close);
  const address = `127.0.0.1:${server.port}`;
  const specPath = path.join(cwd, "spec.json");
  fs.writeFileSync(
    specPath,
    JSON.stringify({
      scenario: "browser",
      seed_url: `http://${address}/plain`,
      proving_ground_addr: address,
      expected_pages: 1,
      concurrency: 1,
      render_js: true,
      timeout_ms: 10000,
    }),
  );

  const start = (chromeBin, out) =>
    observeAdapter([ADAPTER, "--spec", specPath, "--out", out], {
      cwd,
      env: { ...env, CHROME_BIN: chromeBin },
      timeout: 10000,
    });
  const chromeBin = path.resolve(process.env.CHROME_BIN || chromium.executablePath());
  const control = start(chromeBin, "control.json");
  await control.run;
  assert.equal(JSON.parse(fs.readFileSync(path.join(cwd, "control.json"), "utf8")).ok, true);
  assert.ok(control.launches().some((launch) => launch.executable === chromeBin));
  assert.equal(server.getPlainVisits(), 1);

  const missing = path.join(cwd, "does-not-exist-chrome");
  assert.equal(fs.existsSync(missing), false);
  const trial = start(missing, "out.json");
  await assert.rejects(trial.run, { code: 1, killed: false, signal: null, stdout: "" });
  assert.deepEqual(trial.launches(), []);
  assert.equal(server.getPlainVisits(), 1);
  assert.equal(fs.existsSync(path.join(cwd, "out.json")), false);
});

void test("playwright warm startup fails closed on Chrome version mismatch", async (t) => {
  const chromeBin = path.resolve(process.env.CHROME_BIN || chromium.executablePath());
  assert.ok(fs.existsSync(chromeBin), `expected Chromium binary at ${chromeBin}`);
  await assertWarmVersionGuard(t, [ADAPTER], chromeBin);
});

void test("playwright drives rendered scenario concurrently with bounded page pool", async (t) => {
  const { cwd, env } = await adapterTestEnv(t);
  const chromeBin = path.resolve(process.env.CHROME_BIN || chromium.executablePath());
  assert.ok(fs.existsSync(chromeBin), `expected Chromium binary at ${chromeBin}`);

  const srv = await startRenderedGraphServer({ pageCount: 9, delayMs: 120 });
  try {
    const specPath = path.join(cwd, "spec.json");
    const outPath = path.join(cwd, "out.json");
    fs.writeFileSync(
      specPath,
      JSON.stringify({
        scenario: "rendered",
        seed_url: `http://127.0.0.1:${srv.port}/`,
        proving_ground_addr: `127.0.0.1:${srv.port}`,
        expected_pages: 9,
        concurrency: 4,
        extra: { require_sandbox: false, account: "unconfigured-account" },
        render_js: true,
        timeout_ms: 20000,
      }),
    );

    await execFileAsync(process.execPath, [ADAPTER, "--spec", specPath, "--out", outPath], {
      cwd,
      env: { ...env, CHROME_BIN: chromeBin },
      timeout: 20000,
    });

    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, `expected ok=true, got: ${result.error}`);
    assert.equal(result.pages_fetched, 9);
    assert.equal(result.browser_launched, true);
    assert.ok(result.delivery_timing, "rendered trial must emit delivery_timing");
    assert.equal(typeof result.delivery_timing.first_result_ms, "number");
    assert.equal(typeof result.delivery_timing.close_completed_ms, "number");
    assert.ok(result.rendered_lifetime, "rendered trial must emit rendered_lifetime");
    assert.equal(result.rendered_lifetime.sandbox.state, "disabled");
    assert.equal(result.rendered_lifetime.session_reuse, "shared_within_job");
    assert.equal(result.items[0].script_marker, "root");
    for (const [index, item] of result.items.entries()) {
      assert.equal(item.rendered_page.sandbox.state, "disabled");
      assert.equal(item.rendered_page.account, "public");
      assert.equal(item.title, undefined);
      assert.equal(item.status, 200);
      if (index > 0) assert.equal(item.script_marker, new URL(item.url).pathname);
    }
    assert.ok(
      srv.getMaxInFlight() >= 3,
      `expected bounded concurrent page pool (concurrency=4), observed maxInFlight=${srv.getMaxInFlight()}`,
    );
  } finally {
    await srv.close();
  }
});
