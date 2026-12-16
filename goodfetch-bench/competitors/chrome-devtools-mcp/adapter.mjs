/**
 * Layer 3 Chrome DevTools MCP (`chrome-devtools-mcp@1.16.0`) competitor adapter
 * speaking symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm`
 * NDJSON `ready` -> `run` -> `done` -> `quit`) protocols
 * (spec #4667, ticket #4671).
 *
 * Telemetry invariant: EVERY invocation passes `--no-performance-crux` and
 * `--no-usage-statistics` so zero telemetry leaks during benchmark runs.
 */

import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  INSPECT_PAGE_FN,
  StdioMcpClient,
  buildInspectedVisit,
  buildRenderedTrialOutput,
  extractHostIp,
  extractJsonObjectFromText,
  extractMcpText,
  isMainModule,
  nextInstanceId,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
  sandboxFromRequire,
} from "../../scaffolds/node/runtime.mjs";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const CHROME_DEVTOOLS_MCP_BIN = path.join(
  ADAPTER_DIR,
  "node_modules",
  ".bin",
  "chrome-devtools-mcp",
);

/**
 * Mandatory telemetry opt-out flags passed to every `chrome-devtools-mcp`
 * process spawned by this adapter (Spec #4667, ticket #4671).
 */
export const MANDATORY_TELEMETRY_OPT_OUT_FLAGS = Object.freeze([
  "--no-performance-crux",
  "--no-usage-statistics",
]);

/**
 * Constructs the canonical `chrome-devtools-mcp` argv list, unconditionally
 * including `--no-performance-crux` and `--no-usage-statistics`.
 */
export function buildChromeDevtoolsMcpArgs({
  executablePath,
  hostIp = "127.0.0.1",
  viewport = { width: 1280, height: 720 },
  requireSandbox = true,
}) {
  const args = [
    ...MANDATORY_TELEMETRY_OPT_OUT_FLAGS,
    "--headless",
    "--isolated",
    "--accept-insecure-certs",
    "--no-page-id-routing",
    "--executable-path",
    executablePath,
    "--viewport",
    `${viewport.width}x${viewport.height}`,
    `--chrome-arg=--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`,
  ];
  if (!requireSandbox) {
    args.push("--chrome-arg=--no-sandbox");
  }
  return args;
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

  const mcpArgs = buildChromeDevtoolsMcpArgs({
    executablePath: chromeInfo.executablePath,
    hostIp,
    viewport,
    requireSandbox,
  });
  const childEnv = {
    ...process.env,
    CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS: "1",
  };
  const client = new StdioMcpClient(CHROME_DEVTOOLS_MCP_BIN, mcpArgs, childEnv, {
    serverLabel: "chrome-devtools-mcp",
  });
  const browserInstanceId = nextInstanceId("chrome-devtools-mcp-browser");
  const engineInstanceId = warmEngineInstanceId ?? nextInstanceId("chrome-devtools-mcp-cold");

  let openElapsedMs = null;
  let launched = false;
  let firstNav = true;
  let crawlResult = { items: [], firstResultMs: null, lastConsumedMs: null };

  try {
    await client.initialize(timeoutMs);
    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target: targetPages,
      concurrency: 1,
      started,
      openPage: () => ({ page: null, close: async () => {} }),
      visitPage: async (_page, current) => {
        const navStart = performance.now();
        await client.callTool(
          "navigate_page",
          { type: "url", url: current, timeout: timeoutMs },
          timeoutMs,
        );
        launched = true;
        if (firstNav) {
          openElapsedMs = performance.now() - navStart;
          firstNav = false;
        }
        const evalRes = await client.callTool(
          "evaluate_script",
          { function: INSPECT_PAGE_FN, waitForStableDom: false },
          timeoutMs,
        );
        const data = extractJsonObjectFromText(extractMcpText(evalRes));
        return buildInspectedVisit(data, { account, viewport, sandbox });
      },
    });
  } finally {
    await client.close();
  }

  return buildRenderedTrialOutput({
    label: "chrome-devtools-mcp",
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

if (isMainModule(import.meta.url)) {
  runAdapterCli({
    onWarmStart: () => {
      resolveCanonicalChrome(null);
      return nextInstanceId("chrome-devtools-mcp-warm");
    },
    runTrial: (spec, warmEngineInstanceId) => runTrial(spec, warmEngineInstanceId ?? null),
  }).catch((err) => {
    process.stderr.write(`${String(err)}\n`);
    process.exit(1);
  });
}
