import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { createInterface } from "node:readline";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";

import { adapterTestEnv } from "../../tests/adapter-test-env.mjs";
import {
  StdioMcpClient,
  assertChromeVersionMatches,
  assertLaunchedBrowserParity,
  buildChromeHostResolverArgs,
  buildCollieActionabilityOutput,
  buildDeliveryTiming,
  buildInspectedVisit,
  buildRenderedLifetime,
  buildRenderedTrialOutput,
  computeSteadyRatePerSec,
  enqueueSameOriginLinks,
  execToolFile,
  extractChromeMajor,
  extractHostIp,
  extractJsonObjectFromText,
  extractMcpText,
  fetchProvingGroundTaskUrls,
  gradeChromeBuildAge,
  isDisallowed,
  isMainModule,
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
  runColliePlan,
  runW8Plan,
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

async function checkChromeProbe(t, rejectedPin = "") {
  const launch = await adapterTestEnv(t);
  const fakeBin = path.join(launch.cwd, "chrome.exe");
  if (process.platform === "win32") {
    fs.writeFileSync(fakeBin, buildSyntheticPe64(159, 0, 8154, 6));
  } else {
    fs.writeFileSync(
      fakeBin,
      "#!/bin/sh\nprintf x >> \"$0.probes\"\necho 'Google Chrome for Testing 159.0.8154.6'\n",
      { mode: 0o755 },
    );
  }

  const driver = fileURLToPath(new URL("../../tests/chrome-probe.mjs", import.meta.url));
  await execFileAsync(process.execPath, [driver, fakeBin, rejectedPin], launch);
  if (process.platform !== "win32") {
    assert.equal(fs.readFileSync(fakeBin + ".probes", "utf8"), "x");
  }
}

void test("resolveCanonicalChrome reuses one probe for full, numeric and fallback lookups", async (t) => {
  await checkChromeProbe(t);
});

void test("resolveCanonicalChrome rejects a different numeric pin after a successful probe", async (t) => {
  await checkChromeProbe(t, "155.0.0.1");
});

void test("Chrome pin validation rejects another brand with the same version", async (t) => {
  const pin = "Chromium 159.0.8154.6";
  if (process.platform === "win32") {
    // PE metadata has no brand. Exercise the full version contract directly.
    const info = {
      executablePath: "chrome.exe",
      versionString: "Google Chrome for Testing 159.0.8154.6",
      numericVersion: "159.0.8154.6",
    };
    assertChromeVersionMatches(info, "Google Chrome for Testing 159.0.8154.6");
    assert.throws(() => assertChromeVersionMatches(info, pin), {
      constructor: Error,
      code: "ERR_CHROME_VERSION_MISMATCH",
    });
  } else {
    await checkChromeProbe(t, pin);
  }
});

void test("a launched browser must match the selected Chrome version", async (t) => {
  const executable = await chromePe(t);
  const info = resolveCanonicalChrome({}, { env: { CHROME_BIN: executable } });
  assertLaunchedBrowserParity("159.0.8154.6", info, "TestArm");
  assert.throws(() => assertLaunchedBrowserParity("158.0.0.1", info, "TestArm"), {
    constructor: Error,
    code: "ERR_CHROME_LAUNCH_MISMATCH",
  });
});

void test("a missing explicit Chrome binary rules out a working fallback", async (t) => {
  const executable = await chromePe(t);
  const missing = path.join(path.dirname(executable), "missing");
  let lookups = 0;
  const fallbackExecutable = () => {
    lookups += 1;
    return executable;
  };
  const control = resolveCanonicalChrome({}, { env: {}, fallbackExecutable });
  assert.equal(control.executablePath, executable);
  assert.equal(lookups, 1);
  assert.equal(fs.existsSync(missing), false);
  assert.throws(
    () => resolveCanonicalChrome({}, { env: { CHROME_BIN: missing }, fallbackExecutable }),
    { constructor: Error, code: "ERR_CHROME_BIN_MISSING" },
  );
  assert.equal(lookups, 1);
});

void test("resolveCanonicalChrome rejects a missing fallback executable", async (t) => {
  const executable = await chromePe(t);
  const missing = path.join(path.dirname(executable), "missing");
  const control = resolveCanonicalChrome({}, { env: {}, fallbackExecutable: () => executable });
  assert.equal(control.executablePath, executable);
  assert.throws(() => resolveCanonicalChrome({}, { env: {}, fallbackExecutable: () => missing }), {
    constructor: Error,
    code: "ERR_CHROME_FALLBACK_MISSING",
  });
});

void test("resolveCanonicalChrome requires an explicit binary without a fallback", async (t) => {
  const executable = await chromePe(t);
  const control = resolveCanonicalChrome({}, { env: { CHROME_BIN: executable } });
  assert.equal(control.executablePath, executable);
  assert.throws(() => resolveCanonicalChrome({}, { env: {} }), {
    constructor: Error,
    code: "ERR_CHROME_BIN_UNSET",
  });
});

function buildSyntheticPe64(major, minor, build, patch) {
  const peOff = 0x80;
  const coffOff = peOff + 4;
  const optOff = coffOff + 20;
  const optSize = 240;
  const secOff = optOff + optSize;
  const rsrcOff = 0x400;
  const rsrcRva = 0x2000;
  const versionRel = 0xa0;
  const versionLen = 92;
  const rsrcSize = versionRel + versionLen;
  const buf = Buffer.alloc(rsrcOff + rsrcSize);

  buf.write("MZ", 0, "ascii");
  buf.writeUInt32LE(peOff, 0x3c);
  buf.write("PE\0\0", peOff, "ascii");
  buf.writeUInt16LE(0x8664, coffOff);
  buf.writeUInt16LE(1, coffOff + 2);
  buf.writeUInt16LE(optSize, coffOff + 16);

  buf.writeUInt16LE(0x020b, optOff);
  buf.writeUInt32LE(16, optOff + 108);
  buf.writeUInt32LE(rsrcRva, optOff + 128);
  buf.writeUInt32LE(rsrcSize, optOff + 132);

  buf.write(".rsrc", secOff, "ascii");
  buf.writeUInt32LE(rsrcSize, secOff + 8);
  buf.writeUInt32LE(rsrcRva, secOff + 12);
  buf.writeUInt32LE(rsrcSize, secOff + 16);
  buf.writeUInt32LE(rsrcOff, secOff + 20);

  // Level 1 (RT_VERSION=16 -> +0x40) -> Level 2 (ID=1 -> +0x60) -> Level 3 (0x0409 -> +0x80)
  buf.writeUInt16LE(1, rsrcOff + 14);
  buf.writeUInt32LE(16, rsrcOff + 16);
  buf.writeUInt32LE(0x8000_0040, rsrcOff + 20);

  buf.writeUInt16LE(1, rsrcOff + 0x40 + 14);
  buf.writeUInt32LE(1, rsrcOff + 0x40 + 16);
  buf.writeUInt32LE(0x8000_0060, rsrcOff + 0x40 + 20);

  buf.writeUInt16LE(1, rsrcOff + 0x60 + 14);
  buf.writeUInt32LE(0x0409, rsrcOff + 0x60 + 16);
  buf.writeUInt32LE(0x80, rsrcOff + 0x60 + 20);

  buf.writeUInt32LE(rsrcRva + versionRel, rsrcOff + 0x80);
  buf.writeUInt32LE(versionLen, rsrcOff + 0x84);

  const vi = rsrcOff + versionRel;
  buf.writeUInt16LE(versionLen, vi);
  buf.writeUInt16LE(52, vi + 2);
  Buffer.from("VS_VERSION_INFO\0", "utf16le").copy(buf, vi + 6);
  const ffi = vi + 40;
  buf.writeUInt32LE(0xfeef_04bd, ffi);
  buf.writeUInt32LE(0x0001_0000, ffi + 4);
  const ms = ((major & 0xffff) << 16) | (minor & 0xffff);
  const ls = ((build & 0xffff) << 16) | (patch & 0xffff);
  buf.writeUInt32LE(ms >>> 0, ffi + 8);
  buf.writeUInt32LE(ls >>> 0, ffi + 12);
  buf.writeUInt32LE(ms >>> 0, ffi + 16);
  buf.writeUInt32LE(ls >>> 0, ffi + 20);
  return buf;
}

function buildSyntheticPe64Bomb(entriesPerLevel) {
  const peOff = 0x80;
  const coffOff = peOff + 4;
  const optOff = coffOff + 20;
  const optSize = 240;
  const secOff = optOff + optSize;
  const rsrcOff = 0x400;
  const rsrcRva = 0x2000;
  const l2Rel = 0x40;
  const dirBytes = 16 + entriesPerLevel * 8;
  const l3Rel = l2Rel + dirBytes;
  const deRel = l3Rel + dirBytes;
  const viRel = deRel + 16;
  const rsrcSize = viRel + 92;
  const buf = Buffer.alloc(rsrcOff + rsrcSize);

  buf.write("MZ", 0, "ascii");
  buf.writeUInt32LE(peOff, 0x3c);
  buf.write("PE\0\0", peOff, "ascii");
  buf.writeUInt16LE(0x8664, coffOff);
  buf.writeUInt16LE(1, coffOff + 2);
  buf.writeUInt16LE(optSize, coffOff + 16);

  buf.writeUInt16LE(0x020b, optOff);
  buf.writeUInt32LE(16, optOff + 108);
  buf.writeUInt32LE(rsrcRva, optOff + 128);
  buf.writeUInt32LE(rsrcSize, optOff + 132);

  buf.write(".rsrc", secOff, "ascii");
  buf.writeUInt32LE(rsrcSize, secOff + 8);
  buf.writeUInt32LE(rsrcRva, secOff + 12);
  buf.writeUInt32LE(rsrcSize, secOff + 16);
  buf.writeUInt32LE(rsrcOff, secOff + 20);

  buf.writeUInt16LE(1, rsrcOff + 14);
  buf.writeUInt32LE(16, rsrcOff + 16);
  buf.writeUInt32LE((0x8000_0000 | l2Rel) >>> 0, rsrcOff + 20);

  const l2 = rsrcOff + l2Rel;
  const l3Ptr = (0x8000_0000 | l3Rel) >>> 0;
  buf.writeUInt16LE(entriesPerLevel, l2 + 14);
  for (let i = 0; i < entriesPerLevel; i += 1) {
    buf.writeUInt32LE(i + 1, l2 + 16 + i * 8);
    buf.writeUInt32LE(l3Ptr, l2 + 20 + i * 8);
  }

  const l3 = rsrcOff + l3Rel;
  buf.writeUInt16LE(entriesPerLevel, l3 + 14);
  for (let i = 0; i < entriesPerLevel; i += 1) {
    buf.writeUInt32LE(i + 1, l3 + 16 + i * 8);
    buf.writeUInt32LE(deRel, l3 + 20 + i * 8);
  }

  const de = rsrcOff + deRel;
  buf.writeUInt32LE(rsrcRva + viRel, de);
  buf.writeUInt32LE(92, de + 4);

  const vi = rsrcOff + viRel;
  buf.writeUInt16LE(92, vi);
  buf.writeUInt16LE(52, vi + 2);
  Buffer.from("VS_VERSION_INFO\0", "utf16le").copy(buf, vi + 6);
  buf.writeUInt32LE(0xfeef_04bd, vi + 40);
  return buf;
}

void test("warm Chrome version checks notice a replacement with the same path, size and mtime", async (t) => {
  const { cwd: tmp } = await adapterTestEnv(t);
  const executable = path.join(tmp, "chrome.exe");
  const replacement = path.join(tmp, "next.exe");
  const options = { env: { CHROME_BIN: executable } };
  const spec = { extra: { expected_chrome_version: "159.0.8154.6" } };
  fs.writeFileSync(executable, buildSyntheticPe64(159, 0, 8154, 6));
  fs.writeFileSync(replacement, buildSyntheticPe64(160, 0, 8154, 6));
  for (const file of [executable, replacement]) {
    fs.utimesSync(file, 1700000000, 1700000000);
  }
  assert.equal(resolveCanonicalChrome(spec, options).numericVersion, "159.0.8154.6");
  fs.renameSync(replacement, executable);
  assert.throws(() => resolveCanonicalChrome(spec, options), {
    constructor: Error,
    code: "ERR_CHROME_VERSION_MISMATCH",
  });
  assert.equal(resolveCanonicalChrome({}, options).numericVersion, "160.0.8154.6");
});

async function chromePe(t) {
  const { cwd: tmp } = await adapterTestEnv(t);
  const binDir = path.join(tmp, "files", "chrome-win64");
  fs.mkdirSync(binDir, { recursive: true });
  const fakeExe = path.join(binDir, "chrome.exe");
  fs.writeFileSync(fakeExe, buildSyntheticPe64(159, 0, 8154, 6));
  return fakeExe;
}

void test("resolveCanonicalChrome reads PE VS_VERSIONINFO without spawning or creating sibling files", async (t) => {
  const fakeExe = await chromePe(t);
  const info = resolveCanonicalChrome(
    { extra: { expected_chrome_version: "159.0.8154.6" } },
    { env: { CHROME_BIN: fakeExe } },
  );
  assert.equal(info.executablePath, fakeExe);
  assert.equal(info.versionString, "159.0.8154.6");
  assert.equal(info.numericVersion, "159.0.8154.6");
  assert.deepEqual(fs.readdirSync(path.dirname(fakeExe)), ["chrome.exe"]);
});

void test("resolveCanonicalChrome accepts a branded pin matching the PE version", async (t) => {
  const executable = await chromePe(t);
  const env = {
    CHROME_BIN: executable,
    GOODFETCH_EXPECTED_CHROME_VERSION: "Google Chrome for Testing 159.0.8154.6",
  };
  assert.equal(resolveCanonicalChrome({}, { env }).numericVersion, "159.0.8154.6");
  assert.deepEqual(fs.readdirSync(path.dirname(executable)), ["chrome.exe"]);
});

void test("resolveCanonicalChrome rejects a branded pin mismatching the PE version", async (t) => {
  const executable = await chromePe(t);
  const check = (pin) =>
    resolveCanonicalChrome(
      {},
      { env: { CHROME_BIN: executable, GOODFETCH_EXPECTED_CHROME_VERSION: pin } },
    );
  assert.equal(check("Google Chrome for Testing 159.0.8154.6").numericVersion, "159.0.8154.6");
  assert.throws(() => check("Google Chrome for Testing 158.0.0.1"), {
    constructor: Error,
    code: "ERR_CHROME_VERSION_MISMATCH",
  });
  assert.deepEqual(fs.readdirSync(path.dirname(executable)), ["chrome.exe"]);
});

void test("resolveCanonicalChrome fails closed quickly on a self-aliasing 4096x4096 PE resource bomb", async (t) => {
  const launch = await adapterTestEnv(t);
  const bombExe = path.join(launch.cwd, "bomb.exe");
  fs.writeFileSync(bombExe, buildSyntheticPe64Bomb(4096));
  const probe = `
    import assert from "node:assert/strict";
    import { resolveCanonicalChrome } from ${JSON.stringify(RUNTIME_URL)};
    const started = performance.now();
    assert.throws(
      () => resolveCanonicalChrome({}, { env: { CHROME_BIN: process.argv[1] } }),
      (error) => error.constructor === Error && error.cause?.path === process.argv[1],
    );
    process.stdout.write(String(performance.now() - started));
  `;
  const { stdout } = await execFileAsync(
    process.execPath,
    ["--input-type=module", "-e", probe, bombExe],
    launch,
  );
  const elapsedMs = Number(stdout);
  assert.ok(
    elapsedMs < 1000,
    `4096x4096 self-aliasing PE bomb must fail closed within 1000ms, took ${elapsedMs.toFixed(1)}ms`,
  );
});

for (const [state, args] of Object.entries({
  disabled: ["--no-sandbox"],
  full: [],
  unknown: null,
  reduced: ["--disable-seccomp-filter-sandbox"],
})) {
  void test(`sandbox evidence reports ${state} from launch arguments`, () => {
    assert.deepEqual(sandboxFromLaunchArgs(args), { state });
  });
}

void test("external browser lifetime records the browser without an engine process", () => {
  const external = buildRenderedLifetime({
    spec: { scenario: "rendered" },
    engineInstanceId: "external",
    engineProcess: null,
    browserProcess: { pid: 42, start_time_ticks: 123 },
  });
  assert.equal(external.engine_process, undefined);
  assert.equal(external.sandbox.state, "unknown");
  assert.equal(external.session_reuse, "shared_within_job");
  assert.deepEqual(external.browser_processes, [{ pid: 42, start_time_ticks: 123 }]);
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
    label: "fixture-17",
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
  assert.equal(output.pages_fetched, 1);
  assert.equal(output.items.length, 1);
  assert.match(output.error, /\bfixture-17\b/);
  assert.match(output.error, /\b1\/2\b/);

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

async function echoMcpServer(t) {
  const launch = await adapterTestEnv(t);
  const serverScript = path.join(launch.cwd, "echo-mcp.mjs");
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
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, error: { code: -32000, message: msg.params.detail } }) + "\\n");
  } else {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { echoed: msg.params } }) + "\\n");
  }
}
`,
  );

  return { launch, serverScript };
}

async function withEchoClient(t, check) {
  const { launch, serverScript } = await echoMcpServer(t);
  const client = new StdioMcpClient(process.execPath, [serverScript], launch.env, {
    serverLabel: "test-mcp",
  });
  try {
    await check(client);
  } finally {
    await client.close();
  }
}

void test("StdioMcpClient exchanges JSON-RPC over stdio", async (t) => {
  await withEchoClient(t, async (client) => {
    const okRes = await client.request("ping", { hello: "world" }, 5000);
    assert.deepEqual(okRes, { echoed: { hello: "world" } });
    client.notify("notifications/initialized");
  });
});

void test("StdioMcpClient preserves the JSON-RPC failure code", async (t) => {
  await withEchoClient(t, async (client) => {
    await assert.rejects(
      client.request("fail", { detail: "boom" }, 5000),
      (error) => error.constructor === Error && error.cause?.code === -32000,
    );
  });
});

void test("StdioMcpClient round-trips the fixture payload in the JSON-RPC error", async (t) => {
  await withEchoClient(t, async (client) => {
    await assert.rejects(
      client.request("fail", { detail: "boom" }, 5000),
      (error) => error.cause?.message === "boom",
    );
  });
});

void test("StdioMcpClient.close releases exit timers after the server exits", async (t) => {
  const { launch, serverScript } = await echoMcpServer(t);
  const closeDriver = path.join(launch.cwd, "close-fast.mjs");
  fs.writeFileSync(
    closeDriver,
    `
import { StdioMcpClient } from ${JSON.stringify(RUNTIME_URL)};
const client = new StdioMcpClient(process.execPath, [${JSON.stringify(serverScript)}], process.env);
try {
  await client.request("ping", {}, 5000);
} finally {
  await client.close();
}
`,
  );
  const closeStart = performance.now();
  await execFileAsync(process.execPath, [closeDriver], { ...launch, timeout: 5000 });
  assert.ok(
    performance.now() - closeStart < 2000,
    "StdioMcpClient.close() must clear exit timers so Node exits immediately",
  );
});

void test("extractJsonObjectFromText reads a fenced result section", () => {
  assert.deepEqual(
    extractJsonObjectFromText('### Result\n```json\n{"ok":true,"n":3}\n```\n### Tail'),
    { ok: true, n: 3 },
  );
});

void test("extractJsonObjectFromText reads nested objects surrounded by prose", () => {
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
      return { item: { url, status: 200, bytes: 0 }, hrefs: graph.get(url) ?? [] };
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

void test("runAdapterCli drives cold --spec/--out and warm NDJSON lifecycles", async (t) => {
  const launch = await adapterTestEnv(t);
  const tmp = launch.cwd;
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
  await execFileAsync(
    process.execPath,
    [driver, "--tag", "cold-tag", "--spec", specPath, "--out", outPath],
    launch,
  );
  const coldOut = JSON.parse(fs.readFileSync(outPath, "utf8"));
  assert.deepEqual(coldOut, { ok: true, pages_fetched: 7, tag: "cold-tag", warm: null });

  // Missing flags -> exit 2
  await assert.rejects(execFileAsync(process.execPath, [driver], launch), {
    code: 2,
    killed: false,
    stdout: "",
  });

  // Warm mode
  const run = execFileAsync(process.execPath, [driver, "--tag", "warm-tag", "--warm"], {
    ...launch,
    timeout: 5000,
  });
  const replies = createInterface({ input: run.child.stdout });
  replies.once("line", () => {
    const commands = [
      { type: "run", id: "r1", spec: { expected_pages: 3 } },
      { type: "run", id: "r2", spec: { fail: true } },
      { type: "quit" },
    ];
    run.child.stdin.end(commands.map((msg) => JSON.stringify(msg)).join("\n") + "\n");
  });
  const { stdout } = await run;
  assert.equal(run.child.exitCode, 0);
  const lines = stdout
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line));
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
});

function loadedPage(changes = {}) {
  return {
    url: "http://site.test/plain",
    readyState: "complete",
    status: 0,
    bytes: 156,
    width: 800,
    height: 600,
    mainText: "Café\n\npage-load-ready-plain",
    scriptMarker: "page-load-ready-plain",
    hrefs: [],
    ...changes,
  };
}

for (const [reason, page] of Object.entries({
  "missing document": {},
  "incomplete load": loadedPage({ readyState: "interactive" }),
  "missing text": loadedPage({ mainText: null }),
  "missing marker": loadedPage({ scriptMarker: null }),
  "zero width": loadedPage({ width: 0 }),
  "empty URL": loadedPage({ url: "" }),
  "local file URL": loadedPage({ url: "file://local/plain" }),
  "negative bytes": loadedPage({ bytes: -1 }),
  "HTTP 404": loadedPage({ status: 404 }),
})) {
  void test(`loaded browser results reject ${reason}`, () => {
    const options = { scenario: "browser", sandbox: { state: "unknown" } };
    assert.throws(() => buildInspectedVisit(page, options), { constructor: Error });
  });
}

void test("rendered visits reject an unknown status", () => {
  const options = { scenario: "rendered", sandbox: { state: "unknown" } };
  assert.throws(() => buildInspectedVisit(loadedPage(), options), { constructor: Error });
});

void test("loaded browser results reject a failed navigation despite unknown page status", () => {
  const options = { scenario: "browser", sandbox: { state: "unknown" }, status: 502 };
  assert.throws(() => buildInspectedVisit(loadedPage(), options), { constructor: Error });
});

function crawlLoadedPage(seedUrl, events) {
  return runBoundedCrawl({
    seedUrl,
    target: 1,
    concurrency: 1,
    started: performance.now(),
    openPage: () => ({ page: null, close: async () => events.push("closed") }),
    visitPage: (_page, url) => {
      events.push(url);
      return buildInspectedVisit(loadedPage(), {
        scenario: "browser",
        sandbox: { state: "unknown" },
      });
    },
  });
}

void test("an unexpected document URL aborts the crawl and closes the page", async () => {
  const events = [];
  await assert.rejects(crawlLoadedPage("http://site.test/redirect", events), {
    constructor: Error,
  });
  assert.deepEqual(events, ["http://site.test/redirect", "closed"]);
});

void test("a loaded browser page with unknown status preserves visible text", async () => {
  const events = [];
  const result = await crawlLoadedPage("http://site.test/plain", events);
  assert.deepEqual(events, ["http://site.test/plain", "closed"]);
  assert.deepEqual(result.items, [
    {
      url: "http://site.test/plain",
      status: 0,
      main_text: "Café\n\npage-load-ready-plain",
      format: "text",
      script_marker: "page-load-ready-plain",
      bytes: 156,
      rendered_page: {
        account: "public",
        viewport: { width: 800, height: 600 },
        sandbox: { state: "unknown" },
      },
    },
  ]);
  assert.ok(Number.isFinite(result.firstResultMs));
  assert.equal(result.firstResultMs, result.lastConsumedMs);
});

void test("rendered visits preserve the observed marker, context, viewport and links", () => {
  const visit = buildInspectedVisit(
    {
      url: "http://site.test/page",
      readyState: "complete",
      status: 200,
      scriptMarker: "v1",
      publicContextMarker: "fixture-origin",
      width: 800,
      height: 600,
      hrefs: ["/a"],
    },
    { scenario: "rendered", sandbox: { state: "full" } },
  );
  assert.deepEqual(visit, {
    item: {
      status: 200,
      url: "http://site.test/page",
      script_marker: "v1",
      rendered_page: {
        account: "public",
        public_context_marker: "fixture-origin",
        viewport: { width: 800, height: 600 },
        sandbox: { state: "full" },
      },
      bytes: 0,
    },
    hrefs: ["/a"],
  });
});

void test("a failed navigation stops the Collie plan before the effects tracker runs", async () => {
  const events = [];
  await assert.rejects(
    runColliePlan({
      taskUrls: new Map([["actionability/1", "http://127.0.0.1/t1"]]),
      plan: [{ task: "actionability/1", steps: [] }],
      page: {
        goto: async (url) => {
          events.push(url);
          return { status: () => 404, url: () => url };
        },
        evaluate: async () => events.push("evaluated"),
      },
    }),
    { constructor: Error },
  );
  assert.deepEqual(events, ["http://127.0.0.1/t1"]);
});

void test("an imported runtime is not the main module", () => {
  assert.equal(isMainModule(RUNTIME_URL), false);
});

void test("adapter tools run with isolated homes and no parent startup options", async (t) => {
  const { cwd, env } = await adapterTestEnv(t);
  const probe = `
    const inherited = ["NODE_OPTIONS", "PYTHONPATH", "CRAWLEE_STORAGE_DIR", "GOODFETCH_TEST_TOOLS"];
    const { HOME, USERPROFILE, GOODFETCH_HOME, XDG_CACHE_HOME, LANG, TZ } = process.env;
    process.stdout.write(JSON.stringify({
      inherited: inherited.filter((key) => key in process.env),
      homes: [HOME, USERPROFILE, GOODFETCH_HOME, XDG_CACHE_HOME],
      LANG, TZ,
    }));
  `;
  const { stdout } = await execToolFile(process.execPath, "node-env", ["-e", probe], env, 5000);
  const observed = JSON.parse(stdout);
  assert.deepEqual(observed.inherited, []);
  assert.equal(observed.LANG, "C.UTF-8");
  assert.equal(observed.TZ, "UTC");
  assert.match(path.basename(cwd), / /);
  assert.match(path.basename(cwd), /[^\p{ASCII}]/u);
  for (const home of observed.homes) assert.ok(home.startsWith(cwd + path.sep));
});

void test("execToolFile trims successful output on request", async (t) => {
  const { env } = await adapterTestEnv(t);
  const okExec = await execToolFile(
    process.execPath,
    "node-echo",
    ["-e", "process.stdout.write('  hi\\n')"],
    env,
    5000,
    { trimOutput: true },
  );
  assert.equal(okExec.stdout, "hi");
});

void test("execToolFile preserves a failing tool's exit status", async (t) => {
  const { env } = await adapterTestEnv(t);
  await assert.rejects(
    () => execToolFile(process.execPath, "node-fail", ["-e", "process.exit(3)"], env, 5000),
    (error) => error instanceof Error && error.cause?.code === 3,
  );
});

void test("an initialized MCP client delivers tool text and rejects tool errors", async (t) => {
  const launch = await adapterTestEnv(t);
  const tmp = launch.cwd;
  const serverScript = path.join(tmp, "tool-mcp.mjs");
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
  if (msg.method === "initialize") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { ok: true } }) + "\\n");
  } else if (msg.method === "tools/call" && msg.params.name === "bad_tool") {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { isError: true, content: [{ type: "text", text: "nope" }] } }) + "\\n");
  } else {
    process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: msg.id, result: { content: [{ type: "text", text: "alpha" }, { type: "image", data: "x" }, { type: "text", text: "beta" }] } }) + "\\n");
  }
}
`,
  );
  const client = new StdioMcpClient(process.execPath, [serverScript], launch.env, {
    serverLabel: "tool-mcp",
  });
  try {
    await client.initialize(5000);
    const res = await client.callTool("good_tool", { x: 1 }, 5000);
    assert.equal(extractMcpText(res), "alpha\nbeta");
    await assert.rejects(() => client.callTool("bad_tool", {}, 5000), { constructor: Error });
    const afterFailure = await client.callTool("good_tool", { x: 2 }, 5000);
    assert.equal(extractMcpText(afterFailure), "alpha\nbeta");
  } finally {
    await client.close();
  }
});

void test("the W8 plan reports version and HTML records with browser dimensions", async () => {
  const w8 = await runW8Plan({
    spec: {
      proving_ground_addr: "127.0.0.1:18080",
      expected_pages: 2,
      extra: {
        w8_plan: [
          { task_id: "access/2", host: "2.access.test", path: "/probe" },
          { task_id: "access/4", host: "4.access.test", path: "/version" },
        ],
      },
    },
    started: performance.now(),
    fallbackMajor: 158,
    control: "stock_headless",
    visitTask: ({ taskPath, readUserAgent }) => {
      if (taskPath === "/version") {
        assert.equal(readUserAgent, true);
        return {
          status: 200,
          html: '<time datetime="2026-12-08">today</time>',
          title: "Version",
          userAgent: "Mozilla/5.0 Chrome/159.0.0.0",
        };
      }
      assert.equal(readUserAgent, false);
      return {
        status: 200,
        html: '<article class="record" data-id="r1"><span class="code">OK</span></article>',
        title: "Probe",
        userAgent: null,
      };
    },
  });
  assert.equal(w8.items.length, 2);
  assert.deepEqual(w8.items[0].fields.records, [{ id: "r1", code: "OK" }]);
  assert.deepEqual(w8.items[1].fields.records, [
    { id: "version-check", major: "159", level: "current" },
  ]);
  assert.equal(w8.items[0].fields.access_dimensions.browser_major, 159);
  assert.equal(w8.items[0].fields.user_agent, "Mozilla/5.0 Chrome/159.0.0.0");
});

void test("the Collie plan reports each action outcome to the oracle", async () => {
  const oracleCalls = [];
  const server = http.createServer((req, res) => {
    if (req.url === "/oracle" && req.method === "POST") {
      let body = "";
      req.on("data", (c) => {
        body += c.toString("utf8");
      });
      req.on("end", () => {
        oracleCalls.push(JSON.parse(body));
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            outcome: "verified",
            missing_effects: [],
            extra_effects: [],
            findings: [],
          }),
        );
      });
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  try {
    const fakePage = {
      goto: async (url) => ({ status: () => 200, url: () => url }),
      evaluate: async () => {},
    };
    const timeout = new Error();
    const out = await runColliePlan({
      pgAddr: `127.0.0.1:${port}`,
      taskUrls: new Map([
        ["actionability/1", "http://127.0.0.1/t1"],
        ["actionability/2", "http://127.0.0.1/t2"],
      ]),
      plan: [
        { task: "actionability/1", steps: [{ action: "click", selector: "#ok" }] },
        { task: "actionability/2", steps: [{ action: "click", selector: "#fail" }] },
      ],
      page: fakePage,
      timeoutMs: 5000,
      executeStep: (_page, step) => {
        if (step.selector === "#fail") throw timeout;
      },
      classifyError: (err) => (err === timeout ? "timeout" : "other"),
    });
    assert.equal(out.totalAttempted, 2);
    assert.equal(out.totalSucceeded, 1);
    assert.equal(out.results[0].tool_succeeded, true);
    assert.equal(out.results[1].tool_succeeded, false);
    assert.equal(out.results[1].tool_error_code, "timeout");
    assert.equal(oracleCalls.length, 2);
  } finally {
    await new Promise((done) => server.close(done));
  }
});
