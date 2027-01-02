/**
 * Layer 3 agent-browser (`agent-browser@0.45.0`) competitor adapter speaking
 * symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols (spec #4667, ticket #4671).
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  INSPECT_PAGE_EXPR,
  buildChromeHostResolverArgs,
  buildInspectedVisit,
  buildRenderedTrialOutput,
  execToolFile,
  extractHostIp,
  observeToolBrowser,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
} from "../../scaffolds/node/runtime.mjs";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const AGENT_BROWSER_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "agent-browser");
let SESSION_SEQ = 0;

function execAgentBrowser(args, env, timeoutMs) {
  return execToolFile(AGENT_BROWSER_BIN, "agent-browser", args, env, timeoutMs, {
    trimOutput: true,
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

function daemonPid(namespace, session) {
  if (!process.env.XDG_RUNTIME_DIR) return null;
  const file = path.join(
    process.env.XDG_RUNTIME_DIR,
    "agent-browser",
    "namespaces",
    namespace,
    "run",
    `${session}.pid`,
  );
  try {
    return Number(fs.readFileSync(file, "utf8"));
  } catch {
    return null;
  }
}

async function runTrial(spec) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Number(spec.timeout_ms || 30000);
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const hostIp = extractHostIp(spec.proving_ground_addr);
  const viewport = requestedViewportForSpec(spec);
  const requireSandbox = spec?.extra?.require_sandbox !== false;

  const chromeArgsList = buildChromeHostResolverArgs(hostIp, {
    extraArgs: [`--window-size=${viewport.width},${viewport.height}`],
    requireSandbox,
  });

  SESSION_SEQ += 1;
  const sessionId = `gf_ab_${process.pid}_${SESSION_SEQ}`;
  const namespaceId = `gf_ns_${process.pid}_${SESSION_SEQ}`;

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
  // The CLI injects --no-sandbox under CI. Keep isolation under the trial's
  // control and verify the actual Chrome command line after launch.
  delete childEnv.CI;

  const baseArgs = ["--session", sessionId, "--namespace", namespaceId, "--json"];
  let observed;
  let openElapsedMs;
  let crawlResult;

  try {
    // The first command starts the daemon. Configure the viewport before
    // the site can branch on its dimensions during the initial navigation.
    await execAgentBrowser(
      [...baseArgs, "set", "viewport", String(viewport.width), String(viewport.height)],
      childEnv,
      timeoutMs,
    );
    observed = observeToolBrowser(chromeInfo, daemonPid(namespaceId, sessionId));
    openElapsedMs = performance.now() - started;
    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target: targetPages,
      concurrency: 1,
      started,
      openPage: () => ({ page: null, close: async () => {} }),
      visitPage: async (_page, current) => {
        await execAgentBrowser([...baseArgs, "open", current], childEnv, timeoutMs);
        const evalRes = await execAgentBrowser(
          [...baseArgs, "eval", INSPECT_PAGE_EXPR],
          childEnv,
          timeoutMs,
        );
        const parsed = parseJsonOutput(evalRes.stdout, "eval");
        const data = parsed?.data?.result ?? parsed?.data ?? parsed;
        return buildInspectedVisit(data, { scenario: spec.scenario, sandbox: observed.sandbox });
      },
    });
  } finally {
    await execAgentBrowser([...baseArgs, "close"], childEnv, 15_000);
  }

  return buildRenderedTrialOutput({
    label: "agent-browser",
    targetPages,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId: sessionId,
    spec,
    ...observed,
  });
}

runAdapterCli({
  onWarmStart: () => {
    resolveCanonicalChrome(null);
  },
  runTrial,
}).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
