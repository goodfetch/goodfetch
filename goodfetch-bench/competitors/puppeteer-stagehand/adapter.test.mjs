import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const DIR = path.dirname(fileURLToPath(import.meta.url));
const ADAPTER = path.join(DIR, "adapter.mjs");
const COMPETITORS_DIR = path.dirname(DIR);

function findTestChromeBin() {
  if (process.env.CHROME_BIN && fs.existsSync(process.env.CHROME_BIN)) {
    return process.env.CHROME_BIN;
  }
  const candidates = [
    "/ms-playwright/chromium-1248/chrome-linux64/chrome",
    path.join(
      os.homedir(),
      ".cache",
      "goodfetch",
      "browsers",
      "browser",
      "chrome-for-testing",
      "156.0.8078.4",
      "files",
      "chrome-linux64",
      "chrome",
    ),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate;
  }
  throw new Error("no Chrome 156 binary found for adapter test");
}

function startFairnessServer() {
  let inFlight = 0;
  let maxInFlight = 0;
  let lastFillStats = null;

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
      res.writeHead(200, { "content-type": "text/html" });
      res.end(
        "<!doctype html><title>BeforeLoad</title><img src='/slow.svg' alt='slow' /><script>window.addEventListener('load', () => { document.title = 'LoadComplete'; });</script><main>Hello</main>",
      );
      return;
    }
    if (reqPath === "/tasks") {
      const port = server.address().port;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          tasks: [
            { id: "actionability/fill-test", start_url: `http://127.0.0.1:${port}/fill-page` },
          ],
        }),
      );
      return;
    }
    if (reqPath === "/fill-page") {
      res.writeHead(200, { "content-type": "text/html" });
      res.end(`<!doctype html><title>Fill</title>
        <input id="name" type="text" />
        <button id="save" type="button">Save</button>
        <div id="done"></div>
        <script>
          let keydowns = 0;
          let inputs = 0;
          const el = document.getElementById("name");
          el.addEventListener("keydown", () => { keydowns += 1; });
          el.addEventListener("input", () => { inputs += 1; });
          document.getElementById("save").addEventListener("click", () => {
            fetch("/effects", {
              method: "POST",
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ value: el.value, keydowns, inputs }),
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
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

void test("puppeteer and stagehand wait for full load completion instead of domcontentloaded", async () => {
  const chromeBin = findTestChromeBin();
  const srv = await startFairnessServer();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pup-load-"));
  try {
    for (const arm of ["puppeteer", "stagehand"]) {
      const specPath = path.join(tmp, `spec-${arm}.json`);
      const outPath = path.join(tmp, `out-${arm}.json`);
      fs.writeFileSync(
        specPath,
        JSON.stringify({
          scenario: "browser",
          seed_url: `http://127.0.0.1:${srv.port}/load-check`,
          proving_ground_addr: `127.0.0.1:${srv.port}`,
          expected_pages: 1,
          concurrency: 1,
          render_js: true,
          timeout_ms: 20000,
        }),
      );

      await execFileAsync(
        process.execPath,
        [ADAPTER, "--arm", arm, "--spec", specPath, "--out", outPath],
        {
          env: { ...process.env, CHROME_BIN: chromeBin },
          timeout: 20000,
        },
      );

      const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
      assert.equal(result.ok, true, `${arm} failed: ${result.error}`);
      assert.equal(result.browser_launched, true);
      assert.equal(
        result.items[0]?.title,
        "LoadComplete",
        `${arm} must wait for load event (got title=${result.items[0]?.title})`,
      );
      assert.ok(result.delivery_timing, `${arm} must emit delivery_timing`);
      assert.ok(result.rendered_lifetime, `${arm} must emit rendered_lifetime`);
      assert.equal(
        result.rendered_lifetime.sandbox?.state,
        "full",
        `${arm} must launch with sandbox enabled by default`,
      );
      assert.equal(result.items[0]?.rendered_page?.sandbox?.state, "full");
      assert.equal(result.items[0]?.rendered_page?.viewport?.width, 1280);
      assert.equal(result.items[0]?.rendered_page?.viewport?.height, 720);
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
    await srv.close();
  }
});

void test("puppeteer collie fill uses direct input parity without character-by-character typing", async () => {
  const chromeBin = findTestChromeBin();
  const srv = await startFairnessServer();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pup-fill-"));
  try {
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
    fs.writeFileSync(
      specPath,
      JSON.stringify({
        scenario: "collie",
        seed_url: `http://127.0.0.1:${srv.port}/fill-page`,
        proving_ground_addr: `127.0.0.1:${srv.port}`,
        expected_pages: 1,
        concurrency: 1,
        render_js: true,
        timeout_ms: 20000,
        extra: {
          plan: [
            {
              task: "actionability/fill-test",
              steps: [
                { action: "fill", selector: "#name", value: "GoodfetchDirectFill" },
                { action: "click", selector: "#save" },
              ],
            },
          ],
        },
      }),
    );

    await execFileAsync(
      process.execPath,
      [ADAPTER, "--arm", "puppeteer", "--spec", specPath, "--out", outPath],
      {
        env: { ...process.env, CHROME_BIN: chromeBin },
        timeout: 20000,
      },
    );

    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, `expected ok=true, got: ${result.error}`);
    const stats = srv.getLastFillStats();
    assert.ok(stats, "expected /effects payload from fill test");
    assert.equal(stats.value, "GoodfetchDirectFill");
    assert.ok(stats.inputs >= 1, "direct fill must dispatch input event");
    assert.equal(
      stats.keydowns,
      0,
      `direct fill must not type character-by-character (observed ${stats.keydowns} keydown events)`,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
    await srv.close();
  }
});

void test("puppeteer and stagehand warm startup fail closed on Chrome version mismatch", async () => {
  const chromeBin = findTestChromeBin();
  for (const arm of ["puppeteer", "stagehand"]) {
    const child = spawn(process.execPath, [ADAPTER, "--arm", arm, "--warm"], {
      env: {
        ...process.env,
        CHROME_BIN: chromeBin,
        GOODFETCH_EXPECTED_CHROME_VERSION: "Google Chrome for Testing 999.0.0.0",
      },
      stdio: ["pipe", "pipe", "pipe"],
    });

    const outcome = await new Promise((resolve) => {
      let stderr = "";
      child.stderr.on("data", (chunk) => {
        stderr += chunk.toString("utf8");
      });
      const timer = setTimeout(() => {
        child.kill("SIGKILL");
        resolve({ code: null, stderr, timedOut: true });
      }, 5000);
      child.on("close", (code) => {
        clearTimeout(timer);
        resolve({ code, stderr, timedOut: false });
      });
    });

    assert.equal(outcome.timedOut, false, `${arm} warm startup must fail closed immediately`);
    assert.notEqual(outcome.code, 0, `${arm} must exit non-zero on version mismatch`);
    assert.match(outcome.stderr, /version/i);
  }
});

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
