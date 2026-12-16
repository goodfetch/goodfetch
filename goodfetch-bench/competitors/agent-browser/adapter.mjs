/**
 * Layer 3 agent-browser (`agent-browser@0.45.0`) competitor adapter speaking
 * symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols (spec #4667, ticket #4671).
 */

import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  INSPECT_PAGE_EXPR,
  buildChromeHostResolverArgs,
  buildInspectedVisit,
  buildRenderedTrialOutput,
  execToolFile,
  extractHostIp,
  nextInstanceId,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
  sandboxFromRequire,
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

async function runTrial(spec, warmEngineInstanceId = null) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Math.max(10_000, Number(spec.timeout_ms || 60_000));
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const hostIp = extractHostIp(spec.proving_ground_addr);
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const requireSandbox = spec?.extra?.require_sandbox !== false;
  const sandbox = sandboxFromRequire(requireSandbox);

  const chromeArgsList = buildChromeHostResolverArgs(hostIp, {
    extraArgs: [`--window-size=${viewport.width},${viewport.height}`],
    requireSandbox,
  });

  SESSION_SEQ += 1;
  const sessionId = `gf_ab_${process.pid}_${SESSION_SEQ}`;
  const namespaceId = `gf_ns_${process.pid}_${SESSION_SEQ}`;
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
  let openElapsedMs = null;
  let launched = false;
  let firstNav = true;
  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };

  try {
    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target: targetPages,
      concurrency: 1,
      started,
      openPage: () => ({ page: null, close: async () => {} }),
      visitPage: async (_page, current) => {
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
        return buildInspectedVisit(data, { account, viewport, sandbox });
      },
    });
  } finally {
    if (launched) {
      try {
        await execAgentBrowser([...baseArgs, "close"], childEnv, 15_000);
      } catch {
        // best-effort teardown
      }
    }
  }

  return buildRenderedTrialOutput({
    label: "agent-browser",
    targetPages,
    items: crawlResult.items,
    launched,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    openElapsedMs,
    engineInstanceId,
    browserInstanceId,
    spec,
    sandbox,
    chromeVersion: chromeInfo.versionString,
  });
}

runAdapterCli({
  onWarmStart: () => {
    resolveCanonicalChrome(null);
    return nextInstanceId("agent-browser-warm");
  },
  runTrial: (spec, warmEngineInstanceId) => runTrial(spec, warmEngineInstanceId ?? null),
}).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
