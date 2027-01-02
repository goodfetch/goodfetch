/**
 * Layer 3 Playwright MCP (`@playwright/mcp@0.0.87`) and Playwright CLI
 * (`@playwright/cli@0.1.26`) competitor adapter speaking symmetric `cold`
 * (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
 * `ready` -> `run` -> `done` -> `quit`) protocols (spec #4667, ticket #4671).
 */

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import {
  INSPECT_PAGE_FN,
  StdioMcpClient,
  buildChromeHostResolverArgs,
  buildInspectedVisit,
  buildRenderedTrialOutput,
  execToolFile,
  extractHostIp,
  extractJsonObjectFromText,
  extractMcpText,
  nextInstanceId,
  observeToolBrowser,
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
} from "../../scaffolds/node/runtime.mjs";

const ADAPTER_DIR = path.dirname(fileURLToPath(import.meta.url));
const PLAYWRIGHT_MCP_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "playwright-mcp");
const PLAYWRIGHT_CLI_BIN = path.join(ADAPTER_DIR, "node_modules", ".bin", "playwright-cli");

function writePlaywrightConfig({ executablePath, hostIp, viewport, requireSandbox }) {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "gf-pw-mcp-"));
  const configPath = path.join(tmpDir, "config.json");
  const launchArgs = buildChromeHostResolverArgs(hostIp, { requireSandbox });
  const config = {
    browser: {
      browserName: "chromium",
      isolated: true,
      launchOptions: {
        headless: true,
        chromiumSandbox: requireSandbox,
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
  return execToolFile(PLAYWRIGHT_CLI_BIN, "playwright-cli", args, env, timeoutMs);
}

async function runMcpTrial({
  spec,
  chromeInfo,
  hostIp,
  viewport,
  requireSandbox,
  started,
  engineInstanceId,
}) {
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Number(spec.timeout_ms || 30000);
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
  let observed;
  let crawlResult;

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
        await client.callTool("browser_navigate", { url: current }, timeoutMs);
        observed ??= observeToolBrowser(chromeInfo, client.proc.pid);
        const evalRes = await client.callTool(
          "browser_evaluate",
          { function: INSPECT_PAGE_FN, format: "json" },
          timeoutMs,
        );
        const data = extractJsonObjectFromText(extractMcpText(evalRes));
        return buildInspectedVisit(data, { scenario: spec.scenario, sandbox: observed.sandbox });
      },
    });
  } finally {
    try {
      if (observed) await client.callTool("browser_close", {}, 10_000);
    } finally {
      await client.close();
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }

  return buildRenderedTrialOutput({
    label: "playwright-mcp",
    targetPages,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    // The server launches its browser inside the first navigation.
    openElapsedMs: null,
    engineInstanceId,
    spec,
    ...observed,
  });
}

async function runCliTrial({
  spec,
  chromeInfo,
  hostIp,
  viewport,
  requireSandbox,
  started,
  engineInstanceId,
}) {
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const timeoutMs = Number(spec.timeout_ms || 30000);
  const seedUrl = String(spec.seed_url);
  const seedOrigin = new URL(seedUrl).origin;
  const { tmpDir, configPath } = writePlaywrightConfig({
    executablePath: chromeInfo.executablePath,
    hostIp,
    viewport,
    requireSandbox,
  });

  const sessionFlag = `-s=${nextInstanceId("gf-pwcli")}`;
  let observed;
  let crawlResult;

  try {
    crawlResult = await runBoundedCrawl({
      seedUrl,
      seedOrigin,
      target: targetPages,
      concurrency: 1,
      started,
      openPage: () => ({ page: null, close: async () => {} }),
      visitPage: async (_page, current) => {
        if (!observed) {
          const opened = await execPlaywrightCli(
            [sessionFlag, "open", current, `--config=${configPath}`, "--json"],
            process.env,
            timeoutMs,
          );
          observed = observeToolBrowser(chromeInfo, JSON.parse(opened.stdout).pid);
        } else {
          await execPlaywrightCli([sessionFlag, "goto", current], process.env, timeoutMs);
        }
        const evalRes = await execPlaywrightCli(
          [sessionFlag, "eval", INSPECT_PAGE_FN],
          process.env,
          timeoutMs,
        );
        const data = extractJsonObjectFromText(evalRes.stdout);
        return buildInspectedVisit(data, { scenario: spec.scenario, sandbox: observed.sandbox });
      },
    });
  } finally {
    try {
      await execPlaywrightCli([sessionFlag, "close"], process.env, 15_000);
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    }
  }

  return buildRenderedTrialOutput({
    label: "playwright-cli",
    targetPages,
    items: crawlResult.items,
    launched: true,
    firstResultMs: crawlResult.firstResultMs,
    lastConsumedMs: crawlResult.lastConsumedMs,
    closeCompletedMs: performance.now() - started,
    // The CLI launches its browser inside the first navigation.
    openElapsedMs: null,
    engineInstanceId,
    spec,
    ...observed,
  });
}

async function runTrial(mode, spec) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const hostIp = extractHostIp(spec.proving_ground_addr);
  const viewport = requestedViewportForSpec(spec);
  const requireSandbox = spec?.extra?.require_sandbox !== false;
  const engineInstanceId = nextInstanceId(`playwright-${mode}`);
  const common = {
    spec,
    chromeInfo,
    hostIp,
    viewport,
    requireSandbox,
    started,
    engineInstanceId,
  };
  if (mode === "cli") {
    return runCliTrial(common);
  }
  return runMcpTrial(common);
}

runAdapterCli({
  parseExtraArgs: (args) => {
    const modeIdx = args.indexOf("--mode");
    const mode = modeIdx !== -1 ? args[modeIdx + 1] : "mcp";
    if (mode !== "mcp" && mode !== "cli") {
      process.stderr.write(`invalid --mode ${mode}; expected mcp or cli\n`);
      process.exit(2);
    }
    return { mode };
  },
  onWarmStart: () => {
    resolveCanonicalChrome(null);
  },
  runTrial: (spec, _warm, { mode }) => runTrial(mode, spec),
  usage: "usage: adapter.mjs [--mode mcp|cli] --spec <spec.json> --out <out.json> | --warm\n",
}).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
