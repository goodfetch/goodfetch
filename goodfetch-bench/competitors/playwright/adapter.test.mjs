import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { chromium } from "playwright";

const execFileAsync = promisify(execFile);
const DIR = path.dirname(fileURLToPath(import.meta.url));
const ADAPTER = path.join(DIR, "adapter.mjs");

function startRenderedGraphServer({ pageCount, delayMs }) {
  let inFlight = 0;
  let maxInFlight = 0;

  const server = http.createServer((req, res) => {
    const reqPath = new URL(req.url || "/", "http://127.0.0.1").pathname;
    if (reqPath === "/favicon.ico") {
      res.writeHead(404);
      res.end();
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
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

void test("playwright fails closed when injected CHROME_BIN does not exist", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pw-missing-bin-"));
  try {
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
    fs.writeFileSync(
      specPath,
      JSON.stringify({
        scenario: "browser",
        seed_url: "http://127.0.0.1:1/",
        proving_ground_addr: "127.0.0.1:1",
        expected_pages: 1,
        concurrency: 1,
        render_js: true,
        timeout_ms: 10000,
      }),
    );

    let failed = false;
    try {
      await execFileAsync(process.execPath, [ADAPTER, "--spec", specPath, "--out", outPath], {
        env: { ...process.env, CHROME_BIN: path.join(tmp, "does-not-exist-chrome") },
        timeout: 10000,
      });
    } catch {
      failed = true;
    }

    if (!failed && fs.existsSync(outPath)) {
      const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
      assert.equal(result.ok, false, "must fail closed when CHROME_BIN does not exist");
      assert.match(String(result.error || ""), /CHROME_BIN/i);
    } else {
      assert.equal(failed, true);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

void test("playwright warm startup fails closed on Chrome version mismatch", async () => {
  const chromeBin = process.env.CHROME_BIN || chromium.executablePath();
  assert.ok(fs.existsSync(chromeBin), `expected Chromium binary at ${chromeBin}`);

  const child = spawn(process.execPath, [ADAPTER, "--warm"], {
    env: {
      ...process.env,
      CHROME_BIN: chromeBin,
      GOODFETCH_EXPECTED_CHROME_VERSION: "Google Chrome for Testing 999.0.0.0",
    },
    stdio: ["pipe", "pipe", "pipe"],
  });

  const outcome = await new Promise((resolve) => {
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
    });
    const timer = setTimeout(() => {
      child.kill("SIGKILL");
      resolve({ code: null, stdout, stderr, timedOut: true });
    }, 5000);
    child.on("close", (code) => {
      clearTimeout(timer);
      resolve({ code, stdout, stderr, timedOut: false });
    });
  });

  assert.equal(
    outcome.timedOut,
    false,
    `warm startup should fail closed immediately instead of hanging (stdout=${outcome.stdout})`,
  );
  assert.notEqual(outcome.code, 0, `expected non-zero exit on version mismatch, got 0`);
  assert.match(outcome.stderr, /version/i);
});

void test("playwright drives rendered scenario concurrently with bounded page pool", async () => {
  const chromeBin = process.env.CHROME_BIN || chromium.executablePath();
  assert.ok(fs.existsSync(chromeBin), `expected Chromium binary at ${chromeBin}`);

  const srv = await startRenderedGraphServer({ pageCount: 9, delayMs: 120 });
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pw-pool-"));
  try {
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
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
      env: { ...process.env, CHROME_BIN: chromeBin },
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
    fs.rmSync(tmp, { recursive: true, force: true });
    await srv.close();
  }
});
