import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { adapterTestEnv } from "../../tests/adapter-test-env.mjs";

const execFileAsync = promisify(execFile);
const DIR = path.dirname(fileURLToPath(import.meta.url));
const ADAPTER = path.join(DIR, "adapter.mjs");

async function runPoliteTrial(t, handler, expectedPages, guaranteeAxis) {
  const launch = await adapterTestEnv(t);
  const server = http.createServer(handler);
  // An alternate loopback address makes accidental system DNS observable.
  const peer = process.platform === "linux" ? "127.0.0.2" : "127.0.0.1";
  await new Promise((resolve) => server.listen(0, peer, resolve));
  const port = server.address().port;
  try {
    const spec = {
      scenario: "polite",
      guarantee_axis: guaranteeAxis,
      seed_url: `http://polite-1.localhost:${port}/sites/5/1`,
      proving_ground_addr: `${peer}:${port}`,
      expected_pages: expectedPages,
      concurrency: 4,
      respect_robots: true,
      timeout_ms: 5000,
    };
    const specPath = path.join(launch.cwd, "spec.json");
    const outPath = path.join(launch.cwd, "out.json");
    fs.writeFileSync(specPath, JSON.stringify(spec));
    await execFileAsync(process.execPath, [ADAPTER, "--spec", specPath, "--out", outPath], {
      ...launch,
      timeout: 15000,
    });
    return JSON.parse(fs.readFileSync(outPath, "utf8"));
  } finally {
    await new Promise((done) => server.close(done));
  }
}

void test("warm trials release page and robots connections before the next job", async (t) => {
  const launch = await adapterTestEnv(t);
  const sockets = [];
  const server = http.createServer((request, response) => {
    sockets.push(request.socket);
    if (request.url === "/robots.txt") {
      response.writeHead(200, { "content-type": "text/plain" });
      response.end("User-agent: *\nAllow: /\n");
    } else {
      response.writeHead(200, { "content-type": "text/html" });
      response.end("<p>end</p>");
    }
  });
  server.keepAliveTimeout = 30_000;
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  const spec = {
    scenario: "polite",
    seed_url: `http://polite-1.localhost:${port}/sites/1/1`,
    proving_ground_addr: `127.0.0.1:${port}`,
    expected_pages: 1,
    concurrency: 1,
    respect_robots: true,
    timeout_ms: 5000,
  };
  try {
    const run = execFileAsync(process.execPath, [ADAPTER, "--warm"], {
      ...launch,
      timeout: 15_000,
    });
    const commands = [
      { type: "run", id: "first", spec },
      { type: "run", id: "second", spec: { ...spec, concurrency: 4 } },
      { type: "quit" },
    ];
    run.child.stdin.end(commands.map((msg) => JSON.stringify(msg)).join("\n") + "\n");
    const { stdout } = await run;
    const replies = stdout
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    const jobs = replies.filter((reply) => reply.type === "done");
    assert.deepEqual(
      jobs.map((reply) => [reply.id, reply.result.ok]),
      [
        ["first", true],
        ["second", true],
      ],
    );
    assert.equal(sockets.length, 4);
    assert.ok(sockets.slice(2).every((socket) => !sockets.slice(0, 2).includes(socket)));
    assert.deepEqual(
      jobs.map(({ result: { http_client: client } }) => [
        client.page_attempts,
        client.budget_rejections,
        client.settings.worker_limit,
      ]),
      [
        [1, 0, 1],
        [1, 0, 4],
      ],
    );
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
});

void test("polite coalesces concurrent rule reads and filters each origin independently", async (t) => {
  const hits = [];
  const out = await runPoliteTrial(
    t,
    (req, res) => {
      const [host, port] = req.headers.host.split(":");
      const domain = host === "polite-1.localhost" ? 1 : 2;
      hits.push(`${domain}${req.url}`);
      if (req.url === "/robots.txt") {
        res.writeHead(200, { "content-type": "text/plain" });
        setTimeout(
          () => res.end(`User-agent: *\nDisallow: /sites/*/restricted-${domain}-only\n`),
          100,
        );
        return;
      }
      res.writeHead(200, { "content-type": "text/html" });
      if (req.url === "/sites/5/1") {
        res.end(`<a href="/sites/5/2">two</a><a href="/sites/5/3">three</a>
        <a href="/sites/5/restricted-1-only">blocked</a>`);
      } else if (domain === 1) {
        const base = `http://polite-2.localhost:${port}/sites/5`;
        res.end(`<a href="${base}/restricted-2-only">blocked</a>
        <a href="${base}/restricted-1-only">allowed here</a><a href="${base}/5">five</a>`);
      } else {
        res.end("<p>end</p>");
      }
    },
    5,
  );
  assert.equal(out.ok, true, out.error);
  assert.deepEqual(
    hits.toSorted((left, right) => left.localeCompare(right)),
    [
      "1/robots.txt",
      "1/sites/5/1",
      "1/sites/5/2",
      "1/sites/5/3",
      "2/robots.txt",
      "2/sites/5/5",
      "2/sites/5/restricted-1-only",
    ],
  );
});

void test("polite counts admitted navigations separately from redirects and budget refusals", async (t) => {
  const hits = [];
  const out = await runPoliteTrial(
    t,
    (req, res) => {
      hits.push(req.url);
      if (req.url === "/robots.txt") {
        res.writeHead(200, { "content-type": "text/plain" });
        res.end("User-agent: *\nDisallow: /private\n");
      } else if (req.url === "/sites/5/1") {
        res.writeHead(302, { location: "/index" });
        res.end();
      } else {
        res.writeHead(200, { "content-type": "text/html" });
        res.end(
          req.url === "/index"
            ? '<a href="/private">private</a><a href="/a">A</a><a href="/b">B</a>'
            : "<p>done</p>",
        );
      }
    },
    2,
  );
  assert.equal(out.ok, false);
  assert.deepEqual(hits.slice(0, 3), ["/robots.txt", "/sites/5/1", "/index"]);
  assert.equal(hits.length, 4);
  assert.ok(["/a", "/b"].includes(hits[3]));
  assert.deepEqual(out.http_client, {
    page_attempts: 2,
    budget_rejections: 1,
    settings: {
      worker_limit: 4,
      page_budget: 2,
      request_timeout_ms: 5000,
      retry_limit: 0,
      transport_retry_limit: 0,
      client_scope: "job",
      policy_scope: "job",
      document_cache: "bypassed",
    },
  });
});

void test("polite rejects a failed robots read without retrying or visiting a page", async (t) => {
  const hits = [];
  const out = await runPoliteTrial(
    t,
    (req, res) => {
      hits.push(req.url);
      if (req.url === "/robots.txt") {
        res.writeHead(429, { "content-type": "text/plain" });
        res.end("Slow down");
        return;
      }
      res.writeHead(200, { "content-type": "text/html" });
      res.end("<p>should not be served</p>");
    },
    1,
  );
  assert.deepEqual(hits, ["/robots.txt"]);
  assert.equal(out.ok, false);
  assert.equal(out.http_client.page_attempts, 0);
  assert.equal(out.http_client.budget_rejections, 0);
  assert.match(out.error, /429/);
});

void test("polite permits missing rules and records a page error without retrying", async (t) => {
  const hits = [];
  const out = await runPoliteTrial(
    t,
    (req, res) => {
      hits.push(req.url);
      res.writeHead(req.url === "/robots.txt" ? 404 : 429, { "content-type": "text/html" });
      res.end("<p>rate limited</p>");
    },
    1,
  );
  assert.deepEqual(hits, ["/robots.txt", "/sites/5/1"]);
  assert.equal(out.ok, false);
  assert.equal(out.http_client.page_attempts, 1);
  assert.equal(out.http_client.budget_rejections, 0);
  assert.match(out.error, /429/);
});

for (const axis of ["default", "matched"]) {
  void test(`polite never retries a dropped page with spare budget on the ${axis} axis`, async (t) => {
    const hits = [];
    const out = await runPoliteTrial(
      t,
      (req, res) => {
        hits.push(req.url);
        if (req.url === "/robots.txt") {
          res.writeHead(200, { "content-type": "text/plain" });
          res.end("User-agent: *\nAllow: /\n");
        } else {
          req.socket.resetAndDestroy();
        }
      },
      2,
      axis,
    );
    assert.deepEqual(hits, ["/robots.txt", "/sites/5/1"]);
    assert.equal(out.ok, false);
    assert.equal(out.pages_fetched, 0);
    assert.equal(out.http_client.page_attempts, 1);
    assert.equal(out.http_client.budget_rejections, 0);
    assert.equal(out.http_client.settings.page_budget, 2);
    assert.equal(out.http_client.settings.retry_limit, 0);
    assert.equal(out.http_client.settings.transport_retry_limit, 0);
  });
}

void test("polite reports rules unavailable on a discovered origin", async (t) => {
  const hits = [];
  const out = await runPoliteTrial(
    t,
    (req, res) => {
      const [host, port] = req.headers.host.split(":");
      hits.push(host + req.url);
      if (req.url === "/robots.txt") {
        res.writeHead(host === "polite-1.localhost" ? 404 : 503, { "content-type": "text/plain" });
        res.end("");
        return;
      }
      res.writeHead(200, { "content-type": "text/html" });
      res.end(`<a href="http://polite-2.localhost:${port}/sites/5/2">next</a>`);
    },
    2,
  );
  assert.deepEqual(hits, [
    "polite-1.localhost/robots.txt",
    "polite-1.localhost/sites/5/1",
    "polite-2.localhost/robots.txt",
  ]);
  assert.equal(out.ok, false);
  assert.match(out.error, /503/);
});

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

void test("crawlee-js sustains target concurrency immediately via minConcurrency + maxConcurrency", async (t) => {
  const launch = await adapterTestEnv(t);
  const srv = await startDelayedGraphServer({ pageCount: 17, delayMs: 80 });
  try {
    const specPath = path.join(launch.cwd, "spec.json");
    const outPath = path.join(launch.cwd, "out.json");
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
      ...launch,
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
    await srv.close();
  }
});

void test("one HTTP response can enter the handled callback twice but emit one item", async (t) => {
  const launch = await adapterTestEnv(t);
  let hits = 0;
  const server = http.createServer((_req, res) => {
    hits++;
    res.setHeader("Content-Type", "text/html");
    res.end("<title>Only once</title>");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = `127.0.0.1:${server.address().port}`;
  try {
    const spec = path.join(launch.cwd, "spec.json");
    const out = path.join(launch.cwd, "out.json");
    fs.writeFileSync(
      spec,
      JSON.stringify({
        scenario: "handled",
        seed_url: `http://${address}/`,
        proving_ground_addr: address,
        expected_pages: 1,
        concurrency: 1,
      }),
    );
    // Intercept the installed crawler's dispatch only in this CLI child.
    const prelude = `
      import { CheerioCrawler } from "${import.meta.resolve("@crawlee/cheerio")}";
      const run = CheerioCrawler.prototype.run;
      CheerioCrawler.prototype.run = function (...args) {
        const handle = this.requestHandler.bind(this);
        this.requestHandler = async (context) => {
          await handle(context);
          await handle(context);
        };
        return run.apply(this, args);
      };
    `;
    await execFileAsync(
      process.execPath,
      [
        "--import",
        `data:text/javascript,${encodeURIComponent(prelude)}`,
        ADAPTER,
        "--spec",
        spec,
        "--out",
        out,
      ],
      { ...launch, timeout: 15000 },
    );
    const result = JSON.parse(fs.readFileSync(out, "utf8"));
    assert.equal(hits, 1);
    assert.equal(result.items.length, 1, result.error);
    assert.equal(result.items[0].fields.title, "Only once");
    assert.equal(result.handler_calls, 2);
    assert.equal(result.http_client.page_attempts, 1);
    assert.equal(result.http_client.settings.policy_scope, "disabled");
  } finally {
    await new Promise((done) => server.close(done));
  }
});

void test("crawlee-js handled scenario extracts all twenty structured fields", async (t) => {
  const launch = await adapterTestEnv(t);
  const html = `<!doctype html>
<html>
<head><title>  Oak Bench &amp; Co.  </title></head>
<body>
<header><p>Tidewater Supply masthead</p></header>
<nav>
<p>Catalogue index navigation</p>
<a href="/sites/1/1">Home</a>
<ul class="pages">
<li><a href="/sites/1/2">Pine Table</a></li><li><a href="/sites/1/3">Cedar Stool</a></li>
</ul>
</nav>
<main>
<article class="item" data-id="S-0000001">
<h1 class="name">Oak Bench</h1>
<p>First paragraph.</p>
<div class="ad-slot"><p>Sponsored offer</p></div>
<p>Second paragraph.</p>
<p>Third paragraph.</p>
<p>Fourth.</p><p>Fifth.</p><p>Sixth.</p><p>Seventh.</p><p>Eighth.</p>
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
  try {
    const specPath = path.join(launch.cwd, "spec.json");
    const outPath = path.join(launch.cwd, "out.json");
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
      ...launch,
      timeout: 15000,
    });
    const result = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.equal(result.ok, true, result.error);
    assert.equal(result.items.length, 1);
    const fields = result.items[0].fields;
    const paragraphs = [
      "First paragraph.",
      "Second paragraph.",
      "Third paragraph.",
      "Fourth.",
      "Fifth.",
      "Sixth.",
      "Seventh.",
      "Eighth.",
    ];
    assert.deepEqual(fields, {
      title: "Oak Bench & Co.",
      name: "Oak Bench",
      id: "S-0000001",
      home: "/sites/1/1",
      home_label: "Home",
      header: "Tidewater Supply masthead",
      nav: "Catalogue index navigation",
      footer: "Tidewater Supply imprint and terms",
      first_child: "/sites/1/2",
      first_child_name: "Pine Table",
      second_child: "/sites/1/3",
      second_child_name: "Cedar Stool",
      ...Object.fromEntries(paragraphs.map((text, i) => [`paragraph_${i + 1}`, text])),
    });

    // Extraction mode must emit `format: "text"` alongside `main_text`.
    const extSpecPath = path.join(launch.cwd, "ext-spec.json");
    const extOutPath = path.join(launch.cwd, "ext-out.json");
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
      ...launch,
      timeout: 15000,
    });
    const extResult = JSON.parse(fs.readFileSync(extOutPath, "utf8"));
    assert.equal(extResult.ok, true, extResult.error);
    assert.equal(extResult.items[0]?.format, "text");
    assert.equal(extResult.items[0]?.title, "Oak Bench & Co.");
    assert.equal(extResult.items[0]?.main_text, paragraphs.join("\n\n"));
    assert.equal(result.handler_calls, 1);
  } finally {
    await new Promise((done) => server.close(done));
  }
});
