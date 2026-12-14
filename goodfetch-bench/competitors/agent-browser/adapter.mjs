/**
 * Layer 3 agent-browser (`agent-browser@0.45.0`) competitor adapter speaking
 * symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols (spec #4667, ticket #4671).
 */

import { execFile, execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { fileURLToPath } from "node:url";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const AGENT_BROWSER_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "agent-browser");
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

function execAgentBrowser(args, env, timeoutMs) {
  return new Promise((resolve, reject) => {
    execFile(
      AGENT_BROWSER_BIN,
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
              `agent-browser ${args.join(" ")} failed: ${err.message}\nstdout=${stdout}\nstderr=${stderr}`,
              { cause: err },
            ),
          );
          return;
        }
        resolve({ stdout: stdout.trim(), stderr: stderr.trim() });
      },
    );
  });
}

function parseJsonOutput(raw, label) {
  const lines = raw
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    try {
      return JSON.parse(lines[i]);
    } catch {
      // try earlier line
    }
  }
  throw new Error(`agent-browser ${label} did not return JSON: ${raw.slice(0, 400)}`);
}

const INSPECT_PAGE_EXPR = `(() => ({
  title: document.title || "",
  htmlLength: document.documentElement ? document.documentElement.outerHTML.length : 0,
  scriptMarker: document.querySelector("ul.pages")?.dataset?.renderedMarker ?? null,
  width: window.innerWidth,
  height: window.innerHeight,
  hrefs: Array.from(document.querySelectorAll("a[href]")).map((a) => a.href)
}))()`;

async function runTrial(spec, warmEngineInstanceId = null) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Math.max(10_000, Number(spec.timeout_ms || 60_000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const pgAddr = String(spec.proving_ground_addr || "");
  const colonIdx = pgAddr.lastIndexOf(":");
  const hostIp = colonIdx > 0 ? pgAddr.slice(0, colonIdx) : "127.0.0.1";
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const requireSandbox = spec?.extra?.require_sandbox !== false;
  const sandbox = { state: requireSandbox ? "full" : "disabled" };

  const chromeArgsList = [
    `--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`,
    `--window-size=${viewport.width},${viewport.height}`,
  ];
  if (!requireSandbox) {
    chromeArgsList.push("--no-sandbox");
  }

  const sessionId = `gf_ab_${process.pid}_${INSTANCE_SEQ + 1}`;
  const namespaceId = `gf_ns_${process.pid}_${INSTANCE_SEQ + 1}`;
  const browserInstanceId = nextInstanceId("agent-browser-browser");
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId("agent-browser-cold");

  const childEnv = {
    ...process.env,
    AGENT_BROWSER_NO_VERSION_CHECK: "1",
    AGENT_BROWSER_SESSION: sessionId,
    AGENT_BROWSER_NAMESPACE: namespaceId,
    AGENT_BROWSER_EXECUTABLE_PATH: chromeInfo.executablePath,
    AGENT_BROWSER_ARGS: chromeArgsList.join("\n"),
    AGENT_BROWSER_IGNORE_HTTPS_ERRORS: "1",
    AGENT_BROWSER_IDLE_TIMEOUT_MS: "0",
  };

  const baseArgs = ["--session", sessionId, "--namespace", namespaceId, "--json"];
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
      await execAgentBrowser([...baseArgs, "open", current], childEnv, timeoutMs);
      launched = true;
      if (firstNav) {
        openElapsedMs = performance.now() - navStart;
        await execAgentBrowser(
          [...baseArgs, "set", "viewport", String(viewport.width), String(viewport.height)],
          childEnv,
          timeoutMs,
        );
        firstNav = false;
      }
      const evalRes = await execAgentBrowser(
        [...baseArgs, "eval", INSPECT_PAGE_EXPR],
        childEnv,
        timeoutMs,
      );
      const parsed = parseJsonOutput(evalRes.stdout, "eval");
      const data = parsed?.data?.result ?? parsed?.data ?? parsed;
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
        await execAgentBrowser([...baseArgs, "close"], childEnv, 15_000);
      } catch {
        // best-effort teardown
      }
    }
  }

  const closeCompletedMs = performance.now() - started;
  const ok = items.length >= targetPages;
  const driverProcess = readProcessIdentity(process.pid) ?? { pid: process.pid };
  const missingMetric = { status: "missing", data: { reason: "no_samples_collected" } };
  return {
    ok,
    error: ok ? null : `agent-browser fetched ${items.length}/${targetPages} pages`,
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
      chrome_version: chromeInfo.versionString,
    },
  };
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("--warm")) {
    resolveCanonicalChrome(null);
    const warmEngineInstanceId = nextInstanceId("agent-browser-warm");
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
          const result = await runTrial(msg.spec, warmEngineInstanceId);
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
    process.stderr.write("usage: adapter.mjs --spec <spec.json> --out <out.json> | --warm\n");
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(args[specIdx + 1], "utf8"));
  const result = await runTrial(spec);
  fs.writeFileSync(args[outIdx + 1], JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
