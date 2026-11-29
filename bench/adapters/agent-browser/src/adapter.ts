// Vercel agent-browser competitor adapter (spec #152, #182).
// Wraps xtask/compare-collie-arms's pinned agent-browser@0.43.0 native CLI
// attached over CDP to headless Chromium. Fails explicitly when the pinned
// native binary is absent (no HTTP fallback).
import { execFile, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";
import { launchCdpBrowser, type CdpBrowser } from "../../../src/browser-launch.ts";
import { parserOf } from "../../../src/schema.ts";

interface NativeHelperModule {
  findNativeBinary(root: string, target: string): string | null;
  nativeTarget(): string | null;
}

interface AgentBrowserAnswer {
  readonly success: boolean;
  readonly data?: Readonly<Record<string, unknown>> | null;
  readonly error?: string | null;
}

const agentBrowserAnswer = parserOf<AgentBrowserAnswer>({
  type: "object",
  required: ["success"],
  properties: {
    success: { type: "boolean" },
    data: { type: ["object", "null"] },
    error: { type: ["string", "null"] },
  },
});

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");

function isNativeHelper(value: unknown): value is NativeHelperModule {
  return (
    typeof value === "object" &&
    value !== null &&
    "findNativeBinary" in value &&
    typeof value.findNativeBinary === "function" &&
    "nativeTarget" in value &&
    typeof value.nativeTarget === "function"
  );
}

function parseAnswer(stdout: string, stderr: string): Readonly<Record<string, unknown>> {
  let parsed: unknown;
  try {
    parsed = JSON.parse(stdout);
  } catch {
    throw new Error(`agent-browser returned non-JSON: ${stderr.trim() || stdout.trim()}`);
  }
  const answer = agentBrowserAnswer.parse(parsed, "agent-browser output");
  if (!answer.success) {
    throw new Error(answer.error ?? "agent-browser command failed");
  }
  return answer.data ?? {};
}

async function resolveAgentBrowserBinary(): Promise<string> {
  const override = process.env["GOODFETCH_BENCH_AGENT_BROWSER_BIN"];
  if (override !== undefined && override.length > 0) {
    if (existsSync(override)) {
      return override;
    }
    throw new Error(
      `agent-browser binary not found at GOODFETCH_BENCH_AGENT_BROWSER_BIN=${override}`,
    );
  }
  const comparePkg = resolve(repoRoot, "xtask/compare-collie-arms/package.json");
  if (!existsSync(comparePkg)) {
    throw new Error(
      `agent-browser compare side not found at ${comparePkg}; run 'pnpm install --dir xtask/compare-collie-arms --frozen-lockfile'`,
    );
  }
  const resolvedRoot = dirname(createRequire(comparePkg).resolve("agent-browser/package.json"));
  const helperPath = join(resolvedRoot, "scripts", "native.js");
  if (!existsSync(helperPath)) {
    throw new Error(
      `agent-browser not installed at ${resolvedRoot}; run 'pnpm install --dir xtask/compare-collie-arms --frozen-lockfile'`,
    );
  }
  const mod: unknown = await import(pathToFileURL(helperPath).href);
  if (!isNativeHelper(mod)) {
    throw new Error(`invalid agent-browser native helper at ${helperPath}`);
  }
  const target = mod.nativeTarget();
  const binary = target === null ? null : mod.findNativeBinary(resolvedRoot, target);
  if (binary === null || !existsSync(binary)) {
    throw new Error("agent-browser native binary not found for this host");
  }
  return binary;
}

interface SessionState {
  readonly binary: string;
  readonly folder: string;
  readonly env: NodeJS.ProcessEnv;
  readonly cdpBrowser: CdpBrowser;
  readonly sessionId: string;
}

let state: SessionState | undefined;

function runCmd(
  s: SessionState,
  args: readonly string[],
): Promise<Readonly<Record<string, unknown>>> {
  const argv = ["--session", s.sessionId, "--cdp", s.cdpBrowser.wsUrl, "--json", ...args];
  return new Promise((resolvePromise, reject) => {
    execFile(s.binary, argv, { env: s.env, maxBuffer: 8 * 1024 * 1024 }, (_err, stdout, stderr) => {
      try {
        resolvePromise(parseAnswer(stdout, stderr));
      } catch (error) {
        reject(error);
      }
    });
  });
}

async function waitForEval(
  s: SessionState,
  expression: string,
  timeoutMs: number,
): Promise<unknown> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const data = await runCmd(s, ["eval", expression]);
    const result = data["result"];
    if (result !== null && result !== undefined && result !== false) {
      return result;
    }
    await new Promise((resolvePromise) => setTimeout(resolvePromise, 50));
  }
  throw new Error(`agent-browser timed out waiting for page condition after ${timeoutMs}ms`);
}

function cleanupState(): void {
  if (state === undefined) {
    return;
  }
  const s = state;
  state = undefined;
  spawnSync(s.binary, ["--session", s.sessionId, "--cdp", s.cdpBrowser.wsUrl, "--json", "close"], {
    env: s.env,
    stdio: "ignore",
  });
  rmSync(s.folder, { recursive: true, force: true });
}

async function crawlPortal(s: SessionState, startUrl: string): Promise<readonly unknown[]> {
  const all: unknown[] = [];
  const seen = new Set<string>();
  let current: string | null = startUrl;
  while (current !== null && !seen.has(current)) {
    seen.add(current);
    await runCmd(s, ["open", current]);
    await waitForEval(s, `document.querySelectorAll("article[data-id]").length > 0`, 10_000);
    for (let step = 0; step < 20; step += 1) {
      const moreData = await runCmd(s, [
        "eval",
        `(() => { const b = document.querySelector("button.more"); return Boolean(b && !b.hidden); })()`,
      ]);
      if (moreData["result"] !== true) {
        break;
      }
      const countData = await runCmd(s, [
        "eval",
        `document.querySelectorAll("article[data-id]").length`,
      ]);
      const beforeCount = Number(countData["result"] ?? 0);
      await runCmd(s, ["click", "button.more"]);
      await waitForEval(
        s,
        `document.querySelectorAll("article[data-id]").length > ${beforeCount} || Boolean(document.querySelector("button.more")?.hidden)`,
        10_000,
      );
    }
    const batchData = await runCmd(s, [
      "eval",
      `(() => {
        const els = document.querySelectorAll("article[data-id]");
        const next = document.querySelector("a.next, a[rel=next]");
        return {
          items: Array.from(els, (el) => ({
            id: el.getAttribute("data-id") ?? "",
            price: el.getAttribute("data-price") ?? "",
          })),
          next: next ? next.href : null,
        };
      })()`,
    ]);
    const batch = batchData["result"];
    if (
      typeof batch !== "object" ||
      batch === null ||
      !("items" in batch) ||
      !Array.isArray(batch.items)
    ) {
      throw new Error("agent-browser portal eval returned unexpected payload");
    }
    all.push(...batch.items);
    current = "next" in batch && typeof batch.next === "string" ? batch.next : null;
  }
  return all;
}

async function submitCatalogOrder(s: SessionState, startUrl: string): Promise<readonly []> {
  await runCmd(s, ["open", startUrl]);
  await runCmd(s, ["click", 'button[type="submit"]']);
  await waitForEval(
    s,
    `document.querySelector("h1")?.textContent?.trim() === "Order placed"`,
    10_000,
  );
  return [];
}

async function extractCatalogProduct(
  s: SessionState,
  startUrl: string,
): Promise<readonly unknown[]> {
  await runCmd(s, ["open", startUrl]);
  const data = await runCmd(s, [
    "eval",
    `(() => {
      const article = document.querySelector("article.product");
      return {
        id: article?.getAttribute("data-id") ?? "",
        name: document.querySelector("h1.name")?.textContent?.trim() ?? "",
        price: document.querySelector("span.price")?.getAttribute("data-price") ?? "",
      };
    })()`,
  ]);
  return [data["result"]];
}

async function runTask(task: AdapterTask, _ctx: PreparedContext): Promise<AdapterRunResult> {
  if (state === undefined) {
    throw new Error("agent-browser not prepared");
  }
  if (task.kind === "crawl" && task.id.startsWith("portal/")) {
    return { status: "success", records: await crawlPortal(state, task.start_url) };
  }
  if (task.kind === "submit" && task.id.startsWith("catalog/")) {
    return { status: "success", records: await submitCatalogOrder(state, task.start_url) };
  }
  if (task.kind === "extract" && task.id.startsWith("catalog/")) {
    return { status: "success", records: await extractCatalogProduct(state, task.start_url) };
  }
  return {
    status: "unsupported",
    reason: `agent-browser does not handle task ${task.id} (${task.kind})`,
  };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "submit", "extract"],
  maxConcurrency: 1,
  async prepare(ctx) {
    const binary = await resolveAgentBrowserBinary();
    const cdpBrowser = await launchCdpBrowser(ctx.provingGroundAddress);
    const folder = mkdtempSync("/tmp/ab-");
    const config = join(folder, "config.json");
    writeFileSync(config, "{}");
    const env: NodeJS.ProcessEnv = {
      ...process.env,
      AGENT_BROWSER_SOCKET_DIR: folder,
      AGENT_BROWSER_CONFIG: config,
      AGENT_BROWSER_NO_VERSION_CHECK: "1",
      AGENT_BROWSER_DEFAULT_TIMEOUT: "10000",
      AGENT_BROWSER_IDLE_TIMEOUT_MS: "60000",
    };
    state = { binary, folder, env, cdpBrowser, sessionId: `b${process.pid}` };
    process.once("exit", cleanupState);
    await runCmd(state, ["connect", cdpBrowser.wsUrl]);
  },
  run: runTask,
  async close() {
    process.removeListener("exit", cleanupState);
    const browserToClose = state?.cdpBrowser;
    cleanupState();
    if (browserToClose !== undefined) {
      await browserToClose.close().catch(() => undefined);
    }
  },
});
