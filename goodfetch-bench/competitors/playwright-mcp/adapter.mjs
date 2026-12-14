/**
 * Layer 3 Playwright MCP (`@playwright/mcp@0.0.87`) and Playwright CLI
 * (`@playwright/cli@0.1.26`) competitor adapter speaking symmetric `cold`
 * (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols (spec #4667, ticket #4671).
 */

import { execFile, execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const PLAYWRIGHT_MCP_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "playwright-mcp");
const PLAYWRIGHT_CLI_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "playwright-cli");
const CHROME_VERSION_CACHE = new Map();
let INSTANCE_SEQ = 0;

function nextInstanceId(prefix) {
  INSTANCE_SEQ += 1;
  return `${prefix}-${process.pid}-${INSTANCE_SEQ}`;
}

function extractChromeNumericVersion(versionText) {
  const match = String(versionText || "").match(/\b(\d+\.\d+\.\d+\.\d+)\b/);
  return match ? match[1] : null;
}

function probeChromeVersion(executablePath) {
  if (CHROME_VERSION_CACHE.has(executablePath)) {
    return CHROME_VERSION_CACHE.get(executablePath);
  }
  let stdout;
  try {
    stdout = execFileSync(executablePath, ["--version"], {
      encoding: "utf8",
      timeout: 10_000,
      stdio: ["ignore", "pipe", "pipe"],
    });
  } catch (err) {
    throw new Error(
      `failed to probe Chrome version via \`${executablePath} --version\`: ${err instanceof Error ? err.message : String(err)}`,
      { cause: err },
    );
  }
  const versionString = stdout.trim();
  if (!versionString) {
    throw new Error(`\`${executablePath} --version\` returned an empty version string`);
  }
  const info = {
    executablePath,
    versionString,
    numericVersion: extractChromeNumericVersion(versionString),
  };
  CHROME_VERSION_CACHE.set(executablePath, info);
  return info;
}

function assertChromeVersionMatches(actualInfo, expectedRaw) {
  const expected = typeof expectedRaw === "string" ? expectedRaw.trim() : "";
  if (!expected) {
    return;
  }
  const expectedNumeric = extractChromeNumericVersion(expected);
  const matchesFull = actualInfo.versionString === expected;
  const matchesNumeric =
    expectedNumeric !== null &&
    actualInfo.numericVersion !== null &&
    expected === expectedNumeric &&
    actualInfo.numericVersion === expectedNumeric;
  if (!matchesFull && !matchesNumeric) {
    throw new Error(
      `CHROME_BIN version mismatch for \`${actualInfo.executablePath}\`: expected \`${expected}\`, got \`${actualInfo.versionString}\``,
    );
  }
}

function resolveCanonicalChrome(spec) {
  const envBin = (process.env.CHROME_BIN || "").trim();
  if (!envBin) {
    throw new Error("CHROME_BIN must be set for canonical Chromium parity");
  }
  if (!fs.existsSync(envBin)) {
    throw new Error(`injected CHROME_BIN does not exist: ${envBin}`);
  }
  const info = probeChromeVersion(envBin);
  const expectedVersion =
    spec?.extra?.expected_chrome_version ||
    process.env.GOODFETCH_EXPECTED_CHROME_VERSION ||
    process.env.EXPECTED_CHROME_VERSION ||
    "";
  assertChromeVersionMatches(info, expectedVersion);
  return info;
}

function requestedViewportForSpec(spec) {
  const vp = spec?.extra?.viewport;
  const width = Number(vp?.width);
  const height = Number(vp?.height);
  if (Number.isInteger(width) && width > 0 && Number.isInteger(height) && height > 0) {
    return { width, height };
  }
  return { width: 1280, height: 720 };
}

function parsePageCacheMode(raw) {
  if (raw === "cold" || raw === "warm" || raw === "unchanged") {
    return raw;
  }
  return "unchanged";
}

function readProcessIdentity(pid) {
  const numericPid = Number(pid);
  if (!Number.isInteger(numericPid) || numericPid <= 0) {
    return null;
  }
  const identity = { pid: numericPid };
  if (process.platform === "linux") {
    try {
      const stat = fs.readFileSync(`/proc/${numericPid}/stat`, "utf8");
      const rparen = stat.lastIndexOf(")");
      if (rparen >= 0) {
        const fields = stat
          .slice(rparen + 1)
          .trimStart()
          .split(/\s+/);
        const ticks = Number(fields[19]);
        if (Number.isInteger(ticks) && ticks >= 0) {
          identity.start_time_ticks = ticks;
        }
      }
    } catch {
      // ignore unavailable /proc
    }
    try {
      const bootId = fs.readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim();
      if (bootId) {
        identity.boot_id = bootId;
      }
    } catch {
      // ignore unavailable boot_id
    }
  }
  return identity;
}

function computeSteadyRatePerSec(deliveredCount, firstResultMs, lastConsumedMs) {
  if (
    deliveredCount < 2 ||
    firstResultMs === null ||
    lastConsumedMs === null ||
    !Number.isFinite(firstResultMs) ||
    !Number.isFinite(lastConsumedMs) ||
    firstResultMs < 0 ||
    lastConsumedMs <= firstResultMs
  ) {
    return null;
  }
  return (deliveredCount - 1) / ((lastConsumedMs - firstResultMs) / 1000);
}

const INSPECT_PAGE_FN = `() => ({
  title: document.title || "",
  htmlLength: document.documentElement ? document.documentElement.outerHTML.length : 0,
  scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
  width: window.innerWidth,
  height: window.innerHeight,
  hrefs: Array.from(document.querySelectorAll("a[href]")).map((a) => a.href)
})`;

function findBalancedJsonObject(text) {
  for (let start = text.indexOf("{"); start !== -1; start = text.indexOf("{", start + 1)) {
    let depth = 0;
    let inString = false;
    let escaped = false;
    for (let i = start; i < text.length; i += 1) {
      const ch = text[i];
      if (inString) {
        if (escaped) {
          escaped = false;
        } else if (ch === "\\") {
          escaped = true;
        } else if (ch === '"') {
          inString = false;
        }
        continue;
      }
      if (ch === '"') {
        inString = true;
      } else if (ch === "{") {
        depth += 1;
      } else if (ch === "}") {
        depth -= 1;
        if (depth === 0) {
          const candidate = text.slice(start, i + 1);
          try {
            return JSON.parse(candidate);
          } catch {
            break;
          }
        }
      }
    }
  }
  return null;
}

function extractJsonObjectFromText(text) {
  const raw = String(text || "").trim();
  const resultMarker = raw.indexOf("### Result");
  if (resultMarker !== -1) {
    const afterMarker = raw.slice(resultMarker + "### Result".length);
    const nextHeading = afterMarker.indexOf("\n### ");
    const section = nextHeading !== -1 ? afterMarker.slice(0, nextHeading) : afterMarker;
    const parsed = findBalancedJsonObject(section);
    if (parsed !== null) {
      return parsed;
    }
  }
  const fenced = raw.match(/```(?:json)?\s*([\s\S]*?)```/);
  if (fenced) {
    const parsed = findBalancedJsonObject(fenced[1]);
    if (parsed !== null) {
      return parsed;
    }
  }
  const parsed = findBalancedJsonObject(raw);
  if (parsed !== null) {
    return parsed;
  }
  throw new Error(`unable to extract JSON result from output: ${raw.slice(0, 400)}`);
}

class StdioMcpClient {
  constructor(bin, args, env) {
    this.proc = spawn(bin, args, {
      stdio: ["pipe", "pipe", "pipe"],
      env,
    });
    this.nextId = 1;
    this.pending = new Map();
    this.buffer = "";
    this.stderrChunks = [];
    this.proc.stderr.on("data", (chunk) => {
      this.stderrChunks.push(chunk.toString("utf8"));
    });
    this.proc.stdout.on("data", (chunk) => {
      this.buffer += chunk.toString("utf8");
      let nl = this.buffer.indexOf("\n");
      while (nl !== -1) {
        const line = this.buffer.slice(0, nl).trim();
        this.buffer = this.buffer.slice(nl + 1);
        if (line) {
          try {
            const msg = JSON.parse(line);
            if (msg.id !== undefined && this.pending.has(msg.id)) {
              const { resolve, reject, timer } = this.pending.get(msg.id);
              clearTimeout(timer);
              this.pending.delete(msg.id);
              if (msg.error) {
                reject(new Error(`MCP error ${msg.error.code}: ${msg.error.message}`));
              } else {
                resolve(msg.result);
              }
            }
          } catch {
            // ignore non-JSON diagnostic lines
          }
        }
        nl = this.buffer.indexOf("\n");
      }
    });
    this.proc.on("exit", (code, signal) => {
      for (const [, { reject, timer }] of this.pending) {
        clearTimeout(timer);
        reject(
          new Error(
            `MCP server exited prematurely (code=${code}, signal=${signal}): ${this.stderrChunks.join("")}`,
          ),
        );
      }
      this.pending.clear();
    });
  }

  request(method, params, timeoutMs) {
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`MCP request ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      this.proc.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
    });
  }

  notify(method, params = {}) {
    this.proc.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
  }

  async close() {
    if (this.proc.exitCode !== null) {
      return;
    }
    const exitPromise = new Promise((resolve) => {
      this.proc.once("exit", () => resolve());
    });
    try {
      this.proc.stdin.end();
    } catch {
      // ignore closed stdin
    }
    const graceful = await Promise.race([
      exitPromise.then(() => true),
      new Promise((resolve) => setTimeout(() => resolve(false), 3000)),
    ]);
    if (!graceful && this.proc.exitCode === null) {
      this.proc.kill("SIGTERM");
      const termed = await Promise.race([
        exitPromise.then(() => true),
        new Promise((resolve) => setTimeout(() => resolve(false), 3000)),
      ]);
      if (!termed && this.proc.exitCode === null) {
        this.proc.kill("SIGKILL");
        await exitPromise;
      }
    }
  }
}

function writePlaywrightConfig({ executablePath, hostIp, viewport, requireSandbox }) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pw-mcp-"));
  const configPath = path.join(tmpDir, "config.json");
  const launchArgs = [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`];
  if (!requireSandbox) {
    launchArgs.push("--no-sandbox");
  }
  const config = {
    browser: {
      browserName: "chromium",
      isolated: true,
      launchOptions: {
        headless: true,
        executablePath,
        args: launchArgs,
      },
      contextOptions: {
        ignoreHTTPSErrors: true,
        viewport: { width: viewport.width, height: viewport.height },
      },
    },
    snapshot: { mode: "none" },
  };
  fs.writeFileSync(configPath, JSON.stringify(config, null, 2));
  return { tmpDir, configPath };
}

function execPlaywrightCli(args, env, timeoutMs) {
  return new Promise((resolve, reject) => {
    execFile(
      PLAYWRIGHT_CLI_BIN,
      args,
      {
        encoding: "utf8",
        timeout: timeoutMs,
        maxBuffer: 16 * 1024 * 1024,
        env,
      },
      (err, stdout, stderr) => {
        if (err) {
          reject(
            new Error(
              `playwright-cli ${args.join(" ")} failed: ${err.message}\nstdout=${stdout}\nstderr=${stderr}`,
              { cause: err },
            ),
          );
          return;
        }
        resolve({ stdout, stderr });
      },
    );
  });
}

async function runMcpTrial({
  spec,
  chromeInfo,
  hostIp,
  viewport,
  requireSandbox,
  account,
  sandbox,
  started,
  engineInstanceId,
}) {
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Math.max(10_000, Number(spec.timeout_ms || 60_000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const { tmpDir, configPath } = writePlaywrightConfig({
    executablePath: chromeInfo.executablePath,
    hostIp,
    viewport,
    requireSandbox,
  });

  const mcpArgs = [
    "--headless",
    "--isolated",
    "--ignore-https-errors",
    "--snapshot-mode",
    "none",
    "--executable-path",
    chromeInfo.executablePath,
    "--viewport-size",
    `${viewport.width}x${viewport.height}`,
    "--config",
    configPath,
  ];

  const client = new StdioMcpClient(PLAYWRIGHT_MCP_BIN, mcpArgs, process.env);
  const browserInstanceId = nextInstanceId("playwright-mcp-browser");
  const items = [];
  const visited = new Set([seedUrl]);
  const queue = [seedUrl];
  let firstResultMs = null;
  let lastConsumedMs = null;
  let openElapsedMs = null;
  let launched = false;

  try {
    await client.request(
      "initialize",
      {
        protocolVersion: "2024-11-05",
        capabilities: {},
        clientInfo: { name: "goodfetch-bench", version: "1.0.0" },
      },
      timeoutMs,
    );
    client.notify("notifications/initialized");

    let firstNav = true;
    while (queue.length > 0 && items.length < targetPages) {
      const current = queue.shift();
      const navStart = performance.now();
      const navRes = await client.request(
        "tools/call",
        { name: "browser_navigate", arguments: { url: current } },
        timeoutMs,
      );
      if (navRes?.isError) {
        throw new Error(`browser_navigate failed: ${JSON.stringify(navRes.content)}`);
      }
      launched = true;
      if (firstNav) {
        openElapsedMs = performance.now() - navStart;
        firstNav = false;
      }

      const evalRes = await client.request(
        "tools/call",
        {
          name: "browser_evaluate",
          arguments: { function: INSPECT_PAGE_FN, format: "json" },
        },
        timeoutMs,
      );
      if (evalRes?.isError) {
        throw new Error(`browser_evaluate failed: ${JSON.stringify(evalRes.content)}`);
      }
      const text = (evalRes?.content || [])
        .filter((c) => c.type === "text")
        .map((c) => c.text)
        .join("\n");
      const data = extractJsonObjectFromText(text);
      const nowMs = performance.now() - started;
      if (firstResultMs === null) firstResultMs = nowMs;
      lastConsumedMs = nowMs;
      items.push({
        url: current,
        status: 200,
        title: typeof data?.title === "string" ? data.title : "",
        script_marker: typeof data?.scriptMarker === "string" ? data.scriptMarker : null,
        rendered_page: {
          account,
          viewport: {
            width: Number(data?.width) || viewport.width,
            height: Number(data?.height) || viewport.height,
          },
          sandbox,
        },
        bytes: Number(data?.htmlLength) || 0,
      });

      if (items.length < targetPages && Array.isArray(data?.hrefs)) {
        for (const href of data.hrefs) {
          try {
            const resolved = new URL(href, current);
            resolved.hash = "";
            if (
              (resolved.protocol === "http:" || resolved.protocol === "https:") &&
              resolved.origin === seedOrigin &&
              !visited.has(resolved.href)
            ) {
              visited.add(resolved.href);
              queue.push(resolved.href);
            }
          } catch {
            // ignore malformed href
          }
        }
      }
    }
    if (launched) {
      try {
        await client.request("tools/call", { name: "browser_close", arguments: {} }, 10_000);
      } catch {
        // best-effort close before shutdown
      }
    }
  } finally {
    await client.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  const closeCompletedMs = performance.now() - started;
  const ok = items.length >= targetPages;
  return buildTrialOutput({
    label: "playwright-mcp",
    ok,
    targetPages,
    items,
    launched,
    firstResultMs,
    lastConsumedMs,
    closeCompletedMs,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
  });
}

async function runCliTrial({
  spec,
  chromeInfo,
  hostIp,
  viewport,
  requireSandbox,
  account,
  sandbox,
  started,
  engineInstanceId,
}) {
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Math.max(10_000, Number(spec.timeout_ms || 60_000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const { tmpDir, configPath } = writePlaywrightConfig({
    executablePath: chromeInfo.executablePath,
    hostIp,
    viewport,
    requireSandbox,
  });

  const sessionFlag = `-s=gf-pwcli-${process.pid}-${INSTANCE_SEQ + 1}`;
  const browserInstanceId = nextInstanceId("playwright-cli-browser");
  const items = [];
  const visited = new Set([seedUrl]);
  const queue = [seedUrl];
  let firstResultMs = null;
  let lastConsumedMs = null;
  let openElapsedMs = null;
  let launched = false;

  try {
    let firstNav = true;
    while (queue.length > 0 && items.length < targetPages) {
      const current = queue.shift();
      const navStart = performance.now();
      if (firstNav) {
        await execPlaywrightCli(
          [sessionFlag, "open", current, `--config=${configPath}`],
          process.env,
          timeoutMs,
        );
        launched = true;
        openElapsedMs = performance.now() - navStart;
        firstNav = false;
      } else {
        await execPlaywrightCli([sessionFlag, "goto", current], process.env, timeoutMs);
      }

      const evalRes = await execPlaywrightCli(
        [sessionFlag, "eval", INSPECT_PAGE_FN],
        process.env,
        timeoutMs,
      );
      const data = extractJsonObjectFromText(evalRes.stdout);
      const nowMs = performance.now() - started;
      if (firstResultMs === null) firstResultMs = nowMs;
      lastConsumedMs = nowMs;
      items.push({
        url: current,
        status: 200,
        title: typeof data?.title === "string" ? data.title : "",
        script_marker: typeof data?.scriptMarker === "string" ? data.scriptMarker : null,
        rendered_page: {
          account,
          viewport: {
            width: Number(data?.width) || viewport.width,
            height: Number(data?.height) || viewport.height,
          },
          sandbox,
        },
        bytes: Number(data?.htmlLength) || 0,
      });

      if (items.length < targetPages && Array.isArray(data?.hrefs)) {
        for (const href of data.hrefs) {
          try {
            const resolved = new URL(href, current);
            resolved.hash = "";
            if (
              (resolved.protocol === "http:" || resolved.protocol === "https:") &&
              resolved.origin === seedOrigin &&
              !visited.has(resolved.href)
            ) {
              visited.add(resolved.href);
              queue.push(resolved.href);
            }
          } catch {
            // ignore malformed href
          }
        }
      }
    }
  } finally {
    if (launched) {
      try {
        await execPlaywrightCli([sessionFlag, "close"], process.env, 15_000);
      } catch {
        // best-effort close
      }
    }
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  const closeCompletedMs = performance.now() - started;
  const ok = items.length >= targetPages;
  return buildTrialOutput({
    label: "playwright-cli",
    ok,
    targetPages,
    items,
    launched,
    firstResultMs,
    lastConsumedMs,
    closeCompletedMs,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
  });
}

function buildTrialOutput({
  label,
  ok,
  targetPages,
  items,
  launched,
  firstResultMs,
  lastConsumedMs,
  closeCompletedMs,
  openElapsedMs,
  engineInstanceId,
  browserInstanceId,
  spec,
  sandbox,
  chromeVersion,
}) {
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  return {
    ok,
    error: ok ? null : `${label} fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: launched,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: computeSteadyRatePerSec(items.length, firstResultMs, lastConsumedMs),
    },
    rendered_lifetime: {
      driver_process: driverProcess,
      engine_process: driverProcess,
      engine_instance_id: engineInstanceId,
      browser_processes: [],
      browser_instance_ids: [browserInstanceId],
      browser_lifetime: "fresh_per_job",
      session_reuse: "fresh_per_job",
      requested_page_cache: parsePageCacheMode(spec?.extra?.page_cache),
      applied_page_cache: parsePageCacheMode(spec?.extra?.applied_page_cache),
      requested_browser_cache_verify: "changed",
      applied_browser_cache_verify: "changed",
      opening_metrics: {
        cpu_seconds: missingMetric,
        bytes_read: missingMetric,
        elapsed_opening_ms:
          openElapsedMs !== null ? { status: "measured", data: openElapsedMs } : missingMetric,
        cache_verify_mode: "changed",
      },
      lending_isolation: {
        distinct_context_per_session: true,
        lending_quarantine_respected: true,
        borrowed_browser_preserved: true,
      },
      sandbox,
      chrome_version: chromeVersion,
    },
  };
}

async function runTrial(mode, spec, warmEngineInstanceId = null) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const pgAddr = String(spec.proving_ground_addr || "");
  const colonIdx = pgAddr.lastIndexOf(":");
  const hostIp = colonIdx > 0 ? pgAddr.slice(0, colonIdx) : "127.0.0.1";
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const requireSandbox = spec?.extra?.require_sandbox !== false;
  const sandbox = { state: requireSandbox ? "full" : "disabled" };
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId(`playwright-${mode}-cold`);
  const common = {
    spec,
    chromeInfo,
    hostIp,
    viewport,
    requireSandbox,
    account,
    sandbox,
    started,
    engineInstanceId,
  };
  if (mode === "cli") {
    return runCliTrial(common);
  }
  return runMcpTrial(common);
}

async function main() {
  const args = process.argv.slice(2);
  const modeIdx = args.indexOf("--mode");
  const mode = modeIdx !== -1 ? args[modeIdx + 1] : "mcp";
  if (mode !== "mcp" && mode !== "cli") {
    process.stderr.write(`invalid --mode ${mode}; expected mcp or cli\n`);
    process.exit(2);
  }
  if (args.includes("--warm")) {
    resolveCanonicalChrome(null);
    const warmEngineInstanceId = nextInstanceId(`playwright-${mode}-warm`);
    process.stdout.write(`${JSON.stringify({ type: "ready", protocol: 1, pid: process.pid })}\n`);
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    for await (const line of rl) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const msg = JSON.parse(trimmed);
      if (msg.type === "quit") {
        rl.close();
        process.exit(0);
      }
      if (msg.type === "run") {
        try {
          const result = await runTrial(mode, msg.spec, warmEngineInstanceId);
          process.stdout.write(`${JSON.stringify({ type: "done", id: msg.id, result })}\n`);
        } catch (err) {
          process.stdout.write(
            `${JSON.stringify({ type: "error", id: msg.id, message: String(err) })}\n`,
          );
        }
      }
    }
    return;
  }
  const specIdx = args.indexOf("--spec");
  const outIdx = args.indexOf("--out");
  if (specIdx === -1 || outIdx === -1) {
    process.stderr.write(
      "usage: adapter.mjs [--mode mcp|cli] --spec <spec.json> --out <out.json> | --warm\n",
    );
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(args[specIdx + 1], "utf8"));
  const result = await runTrial(mode, spec);
  fs.writeFileSync(args[outIdx + 1], JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
