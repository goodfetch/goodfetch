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
  requestedViewportForSpec,
  resolveCanonicalChrome,
  runAdapterCli,
  runBoundedCrawl,
  sandboxFromRequire,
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
        await client.callTool("browser_navigate", { url: current }, timeoutMs);
        launched = true;
        if (firstNav) {
          openElapsedMs = performance.now() - navStart;
          firstNav = false;
        }
        const evalRes = await client.callTool(
          "browser_evaluate",
          { function: INSPECT_PAGE_FN, format: "json" },
          timeoutMs,
        );
        const data = extractJsonObjectFromText(extractMcpText(evalRes));
        return buildInspectedVisit(data, { account, viewport, sandbox });
      },
    });
    if (launched) {
      try {
        await client.callTool("browser_close", {}, 10_000);
      } catch {
        // best-effort close before shutdown
      }
    }
  } finally {
    await client.close();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }

  return buildRenderedTrialOutput({
    label: "playwright-mcp",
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

  const sessionFlag = `-s=${nextInstanceId("gf-pwcli")}`;
  const browserInstanceId = nextInstanceId("playwright-cli-browser");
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
        return buildInspectedVisit(data, { account, viewport, sandbox });
      },
    });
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

  return buildRenderedTrialOutput({
    label: "playwright-cli",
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

async function runTrial(mode, spec, warmEngineInstanceId = null) {
  const started = performance.now();
  const chromeInfo = resolveCanonicalChrome(spec);
  const hostIp = extractHostIp(spec.proving_ground_addr);
  const viewport = requestedViewportForSpec(spec);
  const account = typeof spec?.extra?.account === "string" ? spec.extra.account : "public";
  const requireSandbox = spec?.extra?.require_sandbox !== false;
  const sandbox = sandboxFromRequire(requireSandbox);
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
  onWarmStart: ({ mode }) => {
    resolveCanonicalChrome(null);
    return nextInstanceId(`playwright-${mode}-warm`);
  },
  runTrial: (spec, warmEngineInstanceId, { mode }) =>
    runTrial(mode, spec, warmEngineInstanceId ?? null),
  usage: "usage: adapter.mjs [--mode mcp|cli] --spec <spec.json> --out <out.json> | --warm\n",
}).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
