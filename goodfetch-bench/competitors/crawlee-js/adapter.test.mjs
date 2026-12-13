import assert from "node:assert/strict";
import { execFile } from "node:child_process";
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

function startDelayedGraphServer({ pageCount, delayMs }) {
  let inFlight = 0;
  let maxInFlight = 0;
  const hitPaths = [];

  const server = http.createServer((req, res) => {
    const reqPath = new URL(req.url || "/", "http://127.0.0.1").pathname;
    hitPaths.push(reqPath);
    if (reqPath === "/robots.txt") {
      res.writeHead(200, { "content-type": "text/plain" });
      res.end("User-agent: *\nDisallow: /private\n");
      return;
    }
    inFlight += 1;
    if (inFlight > maxInFlight) maxInFlight = inFlight;

    setTimeout(() => {
      inFlight -= 1;
      if (reqPath === "/") {
        const links = Array.from(
          { length: pageCount - 1 },
          (_, idx) => `<a href="/page/${idx + 1}">Page ${idx + 1}</a>`,
        ).join("\n");
        res.writeHead(200, { "content-type": "text/html" });
        res.end(
          `<!doctype html><title>Root</title><main>${links}<a href="/private">Private</a></main>`,
        );
        return;
      }
      res.writeHead(200, { "content-type": "text/html" });
      res.end(`<!doctype html><title>${reqPath}</title><main>Body for ${reqPath}</main>`);
    }, delayMs);
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        getMaxInFlight: () => maxInFlight,
        getHitPaths: () => hitPaths,
        close: () => new Promise((done) => server.close(done)),
      });
    });
  });
}

void test("crawlee-js sustains target concurrency immediately via minConcurrency + maxConcurrency", async () => {
  const srv = await startDelayedGraphServer({ pageCount: 17, delayMs: 80 });
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-crawlee-js-test-"));
  try {
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
    const spec = {
      scenario: "raw",
      seed_url: `http://127.0.0.1:${srv.port}/`,
      proving_ground_addr: `127.0.0.1:${srv.port}`,
      expected_pages: 17,
      concurrency: 16,
      compile_axis: "base",
      guarantee_axis: "matched",
      profile_name: "base-matched",
      respect_robots: true,
      render_js: false,
      extract_main_content: false,
      timeout_ms: 15000,
    };
    fs.writeFileSync(specPath, JSON.stringify(spec));

    await execFileAsync(process.execPath, [ADAPTER, "--spec", specPath, "--out", outPath], {
      timeout: 15000,
    });

    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, `expected ok=true, got: ${result.error}`);
    assert.equal(result.pages_fetched, 17);
    assert.equal(result.browser_launched, false);
    assert.ok(
      !srv.getHitPaths().includes("/private"),
      "respect_robots must skip disallowed /private path",
    );
    assert.ok(
      srv.getMaxInFlight() >= 16,
      `expected crawlee-js to reach target concurrency 16 immediately (minConcurrency), observed maxInFlight=${srv.getMaxInFlight()}`,
    );
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
    await srv.close();
  }
});

void test("crawlee-js handled scenario extracts all twenty structured fields", async () => {
  const html = `<!doctype html>
<html>
<head><title>  Oak Bench &amp; Co.  </title></head>
<body>
<header><p>Tidewater Supply masthead</p></header>
<nav>
<p>Catalogue index navigation</p>
<a href="/sites/1/1">Home</a>
<ul class="pages"></ul>
</nav>
<main>
<article class="item" data-id="S-0000001">
<h1 class="name">Oak Bench</h1>
<p>First paragraph.</p>
<div class="ad-slot"><p>Sponsored offer</p></div>
<p>Second paragraph.</p>
<p>Third paragraph.</p>
</article>
</main>
<footer><p>Tidewater Supply imprint and terms</p></footer>
</body>
</html>`;
  const server = http.createServer((_req, res) => {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end(html);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-crawlee-js-handled-"));
  try {
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
    fs.writeFileSync(
      specPath,
      JSON.stringify({
        scenario: "handled",
        seed_url: `http://127.0.0.1:${port}/sites/1/1`,
        proving_ground_addr: `127.0.0.1:${port}`,
        expected_pages: 1,
        concurrency: 1,
        compile_axis: "base",
        guarantee_axis: "matched",
        profile_name: "base-matched",
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        timeout_ms: 15000,
      }),
    );
    await execFileAsync(process.execPath, [ADAPTER, "--spec", specPath, "--out", outPath], {
      timeout: 15000,
    });
    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, result.error);
    assert.equal(result.items.length, 1);
    const fields = result.items[0].fields;
    assert.equal(Object.keys(fields).length, 20);
    assert.equal(fields.title, "Oak Bench & Co.");
    assert.equal(fields.id, "S-0000001");
    assert.equal(fields.home, "/sites/1/1");
    assert.equal(fields.paragraph_1, "First paragraph.");
    assert.equal(fields.paragraph_3, "Third paragraph.");
    assert.equal(fields.paragraph_4, null);
    assert.equal(fields.first_child, null);

    // Extraction mode must emit `format: "text"` alongside `main_text`.
    const extSpecPath = path.join(tmp, "ext-spec.json");
    const extOutPath = path.join(tmp, "ext-out.json");
    fs.writeFileSync(
      extSpecPath,
      JSON.stringify({
        scenario: "extraction",
        seed_url: `http://127.0.0.1:${port}/sites/1/1`,
        proving_ground_addr: `127.0.0.1:${port}`,
        expected_pages: 1,
        concurrency: 1,
        compile_axis: "base",
        guarantee_axis: "matched",
        profile_name: "base-matched",
        respect_robots: false,
        render_js: false,
        extract_main_content: true,
        timeout_ms: 15000,
      }),
    );
    await execFileAsync(process.execPath, [ADAPTER, "--spec", extSpecPath, "--out", extOutPath], {
      timeout: 15000,
    });
    const extResult = JSON.parse(fs.readFileSync(extOutPath, "utf8"));
    assert.equal(extResult.ok, true, extResult.error);
    assert.equal(extResult.items[0]?.format, "text");
    assert.match(extResult.items[0]?.main_text ?? "", /Oak Bench/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
    await new Promise((done) => server.close(done));
  }
});
