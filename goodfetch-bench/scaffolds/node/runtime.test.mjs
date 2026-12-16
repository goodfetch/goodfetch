import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

import {
  StdioMcpClient,
  assertLaunchedBrowserParity,
  buildChromeHostResolverArgs,
  buildCollieActionabilityOutput,
  buildDeliveryTiming,
  buildRenderedLifetime,
  buildRenderedTrialOutput,
  computeSteadyRatePerSec,
  enqueueSameOriginLinks,
  extractChromeMajor,
  extractHostIp,
  extractJsonObjectFromText,
  fetchProvingGroundTaskUrls,
  gradeChromeBuildAge,
  isDisallowed,
  isW8ReportPage,
  isW8Scenario,
  nextInstanceId,
  parseDisallowRules,
  parsePageCacheMode,
  parseW8HtmlRecords,
  parseW8TerminalReportBody,
  readProcessIdentity,
  reportCollieOracleAndBuildResult,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runBoundedCrawl,
  sandboxFromLaunchArgs,
  w8UrlPathname,
} from "./runtime.mjs";

const execFileAsync = promisify(execFile);
const RUNTIME_URL = pathToFileURL(
  path.join(path.dirname(fileURLToPath(import.meta.url)), "runtime.mjs"),
).href;

void test("parseDisallowRules and isDisallowed enforce wildcard and prefix rules", () => {
  const robots = [
    "# comment",
    "User-agent: Other",
    "Disallow: /other",
    "User-agent: *",
    "Disallow: /private/",
    "Disallow: /sites/*/secret # inline",
  ].join("\n");
  const rules = parseDisallowRules(robots);
  assert.deepEqual(rules, ["/private/", "/sites/*/secret"]);
  assert.equal(isDisallowed("/private/a", rules), true);
  assert.equal(isDisallowed("/sites/5/secret", rules), true);
  assert.equal(isDisallowed("/other", rules), false);
  assert.equal(isDisallowed("/public/page", rules), false);
});

void test("resolveCanonicalChrome validates existence, version parity, and fallback", () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-node-rt-chrome-"));
  try {
    const fakeBin = path.join(tmp, "chrome");
    fs.writeFileSync(fakeBin, "#!/bin/sh\necho 'Google Chrome for Testing 159.0.8154.6'\n");
    fs.chmodSync(fakeBin, 0o755);

    const infoFull = resolveCanonicalChrome(
      {},
      {
        env: {
          CHROME_BIN: fakeBin,
          GOODFETCH_EXPECTED_CHROME_VERSION: "Google Chrome for Testing 159.0.8154.6",
        },
      },
    );
    assert.equal(infoFull.executablePath, fakeBin);
    assert.equal(infoFull.numericVersion, "159.0.8154.6");

    const infoNum = resolveCanonicalChrome(
      { extra: { expected_chrome_version: "159.0.8154.6" } },
      { env: { CHROME_BIN: fakeBin } },
    );
    assert.equal(infoNum.versionString, "Google Chrome for Testing 159.0.8154.6");

    const infoFallback = resolveCanonicalChrome({}, { env: {}, fallbackExecutable: () => fakeBin });
    assert.equal(infoFallback.executablePath, fakeBin);

    assertLaunchedBrowserParity("159.0.8154.6", infoFull, "TestArm");
    assert.throws(
      () => assertLaunchedBrowserParity("158.0.0.1", infoFull, "TestArm"),
      /does not match CHROME_BIN/,
    );

    assert.throws(
      () =>
        resolveCanonicalChrome(
          {},
          {
            env: {
              CHROME_BIN: fakeBin,
              GOODFETCH_EXPECTED_CHROME_VERSION: "155.0.0.1",
            },
          },
        ),
      /CHROME_BIN version mismatch/,
    );

    assert.throws(
      () => resolveCanonicalChrome({}, { env: { CHROME_BIN: path.join(tmp, "missing") } }),
      /injected CHROME_BIN does not exist/,
    );

    assert.throws(() => resolveCanonicalChrome({}, { env: {} }), /CHROME_BIN must be set/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});

void test("timing, viewport, lifetime, W8, and link helpers produce canonical shapes", () => {
  assert.equal(computeSteadyRatePerSec(1, 10, 20), null);
  assert.equal(computeSteadyRatePerSec(5, 100, 1100), 4);
  const timing = buildDeliveryTiming({
    deliveredCount: 5,
    firstResultMs: 100,
    lastConsumedMs: 1100,
    closeCompletedMs: 1200,
  });
  assert.equal(timing.close_completed_ms, 1200);
  assert.equal(timing.steady_rate_per_sec, 4);

  assert.deepEqual(requestedViewportForSpec({}), { width: 1280, height: 720 });
  assert.deepEqual(
    requestedViewportForSpec({ extra: { viewport: { width: 1024, height: 768 } } }),
    {
      width: 1024,
      height: 768,
    },
  );
  assert.equal(parsePageCacheMode("cold"), "cold");
  assert.equal(parsePageCacheMode("bogus"), "unchanged");
  assert.deepEqual(sandboxFromLaunchArgs(["--no-sandbox"]), { state: "disabled" });
  assert.deepEqual(sandboxFromLaunchArgs([]), { state: "full" });
  assert.equal(extractHostIp("127.0.0.1:41234"), "127.0.0.1");
  assert.deepEqual(buildChromeHostResolverArgs("127.0.0.1", { requireSandbox: false }), [
    "--host-resolver-rules=MAP *.test 127.0.0.1,MAP *.localhost 127.0.0.1",
    "--no-sandbox",
  ]);

  const id1 = nextInstanceId("demo");
  const id2 = nextInstanceId("demo");
  assert.notEqual(id1, id2);

  const procId = readProcessIdentity(process.pid);
  assert.equal(procId?.pid, process.pid);

  const lifetime = buildRenderedLifetime({
    spec: { extra: { page_cache: "warm", applied_page_cache: "warm" } },
    engineInstanceId: "eng-1",
    browserInstanceId: "br-1",
    browserLifetime: "fresh_per_job",
    sandbox: { state: "full" },
    chromeVersion: "Chrome 159.0.0.0",
    openElapsedMs: 12.5,
  });
  assert.equal(lifetime.engine_instance_id, "eng-1");
  assert.deepEqual(lifetime.browser_instance_ids, ["br-1"]);
  assert.equal(lifetime.requested_page_cache, "warm");
  assert.deepEqual(lifetime.opening_metrics.elapsed_opening_ms, {
    status: "measured",
    data: 12.5,
  });
  assert.equal(lifetime.chrome_version, "Chrome 159.0.0.0");

  const output = buildRenderedTrialOutput({
    label: "Demo",
    targetPages: 2,
    items: [{ url: "http://example.test/1", status: 200, bytes: 10 }],
    launched: true,
    firstResultMs: 5,
    lastConsumedMs: 5,
    closeCompletedMs: 10,
    openElapsedMs: 3,
    engineInstanceId: "eng-1",
    browserInstanceId: "br-1",
    spec: {},
    sandbox: { state: "full" },
    chromeVersion: "Chrome 159.0.0.0",
  });
  assert.equal(output.ok, false);
  assert.equal(output.error, "Demo fetched 1/2 pages");

  const visited = new Set(["http://site.test/a"]);
  const queue = [];
  enqueueSameOriginLinks(
    ["/b#frag", "http://other.test/x", "mailto:hi@example.com", "/a"],
    "http://site.test/a",
    "http://site.test",
    visited,
    queue,
  );
  assert.deepEqual(queue, ["http://site.test/b"]);

  assert.equal(isW8Scenario("w8-antibot"), true);
  assert.equal(isW8Scenario("rendered"), false);
  assert.equal(gradeChromeBuildAge(159, "2026-12-08").level, "current");
  assert.equal(gradeChromeBuildAge(157, "2026-12-08").level, "notice");
  assert.equal(extractChromeMajor("Mozilla/5.0 Chrome/159.0.0.0", 140), 159);
  assert.deepEqual(
    parseW8HtmlRecords(
      '<article class="record" data-id="a1"><span class="code">PASS</span></article>',
    ),
    [{ id: "a1", code: "PASS" }],
  );
  assert.equal(w8UrlPathname("http://2.access.test:8080/probe?x=1", "/fallback"), "/probe");
  assert.equal(isW8ReportPage("/detectors/cdp"), true);
  assert.equal(isW8ReportPage("/version"), false);
  assert.equal(parseW8TerminalReportBody('{"check":"ran","page":"/probe"}', "/probe"), true);
  assert.equal(parseW8TerminalReportBody('{"check":"ran","page":"/other"}', "/probe"), false);
});

void test("StdioMcpClient and extractJsonObjectFromText exchange JSON-RPC over stdio", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-node-rt-mcp-"));
  try {
    const serverScript = path.join(tmp, "echo-mcp.mjs");
    fs.writeFileSync(
      serverScript,
      `
import readline from "node:readline";
const rl = readline.createInterface({ input: process.stdin });
for await (const line of rl) {
  const trimmed = line.trim();
  if (!trimmed) continue;
  const msg = JSON.parse(trimmed);
  if (msg.id === undefined) continue;
  if (msg.method === "fail") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, error: { code: -32000, message: "boom" } }) + "\\n");
  } else {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { echoed: msg.params } }) + "\\n");
  }
}
`,
    );

    const client = new StdioMcpClient(process.execPath, [serverScript], process.env, {
      serverLabel: "test-mcp",
    });
    try {
      const okRes = await client.request("ping", { hello: "world" }, 5000);
      assert.deepEqual(okRes, { echoed: { hello: "world" } });
      client.notify("notifications/initialized");
      await assert.rejects(() => client.request("fail", {}, 5000), /MCP error -32000: boom/);
    } finally {
      await client.close();
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }

  assert.deepEqual(
    extractJsonObjectFromText('### Result\n```json\n{"ok":true,"n":3}\n```\n### Tail'),
    { ok: true, n: 3 },
  );
  assert.deepEqual(extractJsonObjectFromText('prefix {"a":{"b":2}} suffix'), { a: { b: 2 } });
});

void test("runBoundedCrawl respects concurrency, deduplication, and origin scoping", async () => {
  const graph = new Map([
    ["http://a.test/1", ["http://a.test/2", "http://a.test/3#sec", "http://b.test/ext"]],
    ["http://a.test/2", ["http://a.test/1"]],
    ["http://a.test/3", []],
  ]);
  let inFlight = 0;
  let maxInFlight = 0;

  const res = await runBoundedCrawl({
    seedUrl: "http://a.test/1",
    seedOrigin: "http://a.test",
    target: 3,
    concurrency: 2,
    started: performance.now(),
    openPage: async () => ({ page: {}, close: async () => {} }),
    visitPage: async (_page, url) => {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      await new Promise((resolve) => setTimeout(resolve, 20));
      inFlight -= 1;
      return {
        status: 200,
        title: url,
        bytes: url.length,
        hrefs: graph.get(url) ?? [],
      };
    },
  });

  assert.equal(res.items.length, 3);
  assert.deepEqual(
    res.items.map((i) => i.url).toSorted((a, b) => a.localeCompare(b)),
    ["http://a.test/1", "http://a.test/2", "http://a.test/3"],
  );
  assert.ok(maxInFlight >= 2, `expected concurrent pool execution, got maxInFlight=${maxInFlight}`);
});

void test("Collie proving-ground task fetch and oracle helpers work against HTTP server", async () => {
  const server = http.createServer((req, res) => {
    if (req.url === "/tasks") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          tasks: [{ id: "actionability/1", start_url: "http://127.0.0.1/task1" }],
        }),
      );
      return;
    }
    if (req.url === "/oracle" && req.method === "POST") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          outcome: "verified",
          missing_effects: [],
          extra_effects: [],
          findings: [],
        }),
      );
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  try {
    const pgAddr = `127.0.0.1:${port}`;
    const taskUrls = await fetchProvingGroundTaskUrls(pgAddr);
    assert.equal(taskUrls.get("actionability/1"), "http://127.0.0.1/task1");

    const record = await reportCollieOracleAndBuildResult({
      pgAddr,
      entry: { task: "actionability/1" },
      toolSucceeded: true,
      toolErrorCode: null,
      attempted: 2,
      succeeded: 2,
    });
    assert.equal(record.verified, true);
    assert.equal(record.oracle_observation_valid, true);

    const out = buildCollieActionabilityOutput({
      guardMode: "guard-on",
      force: false,
      totalAttempted: 2,
      totalSucceeded: 2,
      results: [record],
      items: [{ url: "http://127.0.0.1/task1", status: 200, bytes: 0 }],
      started: performance.now(),
    });
    assert.equal(out.collie_actions.actionability_pages_right, 1);
    assert.equal(out.collie_actions.guard_mode, "guard-on");
  } finally {
    await new Promise((done) => server.close(done));
  }
});

void test("runAdapterCli drives cold --spec/--out and warm NDJSON lifecycles", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gf-node-rt-cli-"));
  try {
    const driver = path.join(tmp, "driver.mjs");
    fs.writeFileSync(
      driver,
      `
import { runAdapterCli } from ${JSON.stringify(RUNTIME_URL)};
await runAdapterCli({
  parseExtraArgs: (args) => {
    const idx = args.indexOf("--tag");
    return idx !== -1 ? { tag: args[idx + 1] } : { tag: "default" };
  },
  onWarmStart: (extra) => ({ warmTag: extra.tag }),
  runTrial: async (spec, ctx, extra) => {
    if (spec.fail) throw new Error("boom-warm");
    return {
      ok: true,
      pages_fetched: spec.expected_pages ?? 1,
      tag: extra.tag,
      warm: ctx?.warmTag ?? null,
    };
  },
});
`,
    );

    // Cold mode
    const specPath = path.join(tmp, "spec.json");
    const outPath = path.join(tmp, "out.json");
    fs.writeFileSync(specPath, JSON.stringify({ expected_pages: 7 }));
    await execFileAsync(process.execPath, [
      driver,
      "--tag",
      "cold-tag",
      "--spec",
      specPath,
      "--out",
      outPath,
    ]);
    const coldOut = JSON.parse(fs.readFileSync(outPath, "utf8"));
    assert.deepEqual(coldOut, { ok: true, pages_fetched: 7, tag: "cold-tag", warm: null });

    // Missing flags -> exit 2
    await assert.rejects(
      () => execFileAsync(process.execPath, [driver]),
      (err) => err.code === 2 && /usage:/.test(err.stderr),
    );

    // Warm mode
    const child = spawn(process.execPath, [driver, "--tag", "warm-tag", "--warm"], {
      stdio: ["pipe", "pipe", "pipe"],
    });
    const lines = [];
    const donePromise = new Promise((resolve, reject) => {
      let buf = "";
      child.stdout.on("data", (chunk) => {
        buf += chunk.toString("utf8");
        let nl = buf.indexOf("\n");
        while (nl !== -1) {
          const line = buf.slice(0, nl).trim();
          buf = buf.slice(nl + 1);
          if (line) {
            const msg = JSON.parse(line);
            lines.push(msg);
            if (msg.type === "ready") {
              child.stdin.write(
                `${JSON.stringify({ type: "run", id: "r1", spec: { expected_pages: 3 } })}\n`,
              );
              child.stdin.write(
                `${JSON.stringify({ type: "run", id: "r2", spec: { fail: true } })}\n`,
              );
              child.stdin.write(`${JSON.stringify({ type: "quit" })}\n`);
            }
          }
          nl = buf.indexOf("\n");
        }
      });
      child.on("error", reject);
      child.on("close", (code) => resolve(code));
    });
    const exitCode = await donePromise;
    assert.equal(exitCode, 0);
    assert.equal(lines[0].type, "ready");
    assert.equal(lines[0].protocol, 1);
    assert.deepEqual(lines[1], {
      type: "done",
      id: "r1",
      result: { ok: true, pages_fetched: 3, tag: "warm-tag", warm: "warm-tag" },
    });
    assert.equal(lines[2].type, "error");
    assert.equal(lines[2].id, "r2");
    assert.match(lines[2].message, /boom-warm/);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
});
