// Crawlee JavaScript competitor adapter (spec #152, #180).
// Wraps xtask/compare-crawlee/crawl.mjs (pinned @crawlee/cheerio and
// @crawlee/playwright 3.18.2) so Crawlee JS is pinned and measured from one
// place (#2252 Q1). Fails explicitly when xtask/compare-crawlee is absent
// (no silent HTTP fallback).
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { promisify } from "node:util";
import {
  parseCatalogListingHtml,
  parseExtractPageHtml,
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";
import { parserOf } from "../../../src/schema.ts";

const exec = promisify(execFile);
const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const defaultCompareDir = resolve(repoRoot, "xtask/compare-crawlee");

interface CrawleeBenchLine {
  readonly url: string;
  readonly html?: string;
  readonly record?: Readonly<Record<string, unknown>>;
}

const crawleeBenchLine = parserOf<CrawleeBenchLine>({
  type: "object",
  required: ["url"],
  properties: {
    url: { type: "string" },
    html: { type: "string" },
    record: { type: "object" },
  },
});

function resolveCompareScript(): string {
  const override = process.env["GOODFETCH_BENCH_CRAWLEE_JS_SCRIPT"];
  const script = override && override.length > 0 ? override : join(defaultCompareDir, "crawl.mjs");
  if (!existsSync(script)) {
    throw new Error(`compare-crawlee script not found at ${script}; install xtask/compare-crawlee`);
  }
  const modules = join(dirname(script), "node_modules", "@crawlee", "cheerio");
  if (!existsSync(modules)) {
    throw new Error(
      `compare-crawlee dependencies not installed at ${modules}; run 'pnpm install --dir xtask/compare-crawlee --frozen-lockfile'`,
    );
  }
  return script;
}

async function resolveBrowserBinary(script: string): Promise<string> {
  if (process.env["CHROME_BIN"] && existsSync(process.env["CHROME_BIN"])) {
    return process.env["CHROME_BIN"];
  }
  const pwEntry = join(dirname(script), "node_modules", "playwright", "index.mjs");
  if (existsSync(pwEntry)) {
    const mod: unknown = await import(pathToFileURL(pwEntry).href);
    if (
      typeof mod === "object" &&
      mod !== null &&
      "chromium" in mod &&
      typeof mod.chromium === "object" &&
      mod.chromium !== null &&
      "executablePath" in mod.chromium &&
      typeof mod.chromium.executablePath === "function"
    ) {
      const path = String(mod.chromium.executablePath());
      if (existsSync(path)) {
        return path;
      }
    }
  }
  throw new Error("no Chromium binary found for Crawlee PlaywrightCrawler (set CHROME_BIN)");
}

let compareScript: string | undefined;

async function runViaCompareCrawlee(
  script: string,
  task: AdapterTask,
  ctx: PreparedContext,
): Promise<readonly CrawleeBenchLine[]> {
  const target = new URL(task.start_url);
  const useBrowser = task.id.startsWith("rendered/");
  const workDir = await mkdtemp(join(tmpdir(), "goodfetch-bench-crawlee-js-"));
  const args = useBrowser
    ? [
        script,
        "--url",
        task.start_url,
        "--host",
        target.host,
        "--concurrency",
        String(ctx.concurrency),
        "--scenario",
        "bench-browser",
        "--browser",
        await resolveBrowserBinary(script),
        ...(task.kind === "extract" ? ["--limit", "1"] : []),
      ]
    : [
        script,
        "--url",
        `http://${ctx.provingGroundAddress}${target.pathname}${target.search}`,
        "--host",
        target.host,
        "--concurrency",
        String(ctx.concurrency),
        "--scenario",
        "bench",
        ...(task.kind === "extract" ? ["--limit", "1"] : []),
      ];
  try {
    await exec(process.execPath, args, {
      cwd: workDir,
      maxBuffer: 32 * 1024 * 1024,
      env: { ...process.env, CRAWLEE_LOG_LEVEL: "OFF" },
    });
    const raw = await readFile(join(workDir, "pages.jsonl"), "utf8");
    return raw
      .split("\n")
      .filter((line) => line.trim() !== "")
      .map((line) => crawleeBenchLine.parse(JSON.parse(line), "crawlee pages.jsonl"));
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
}

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl" && task.kind !== "extract") {
    return {
      status: "unsupported",
      reason: `crawlee-js does not handle task kind ${task.kind}`,
    };
  }
  const script = compareScript ?? resolveCompareScript();
  const pages = await runViaCompareCrawlee(script, task, ctx);
  if (task.id.startsWith("rendered/")) {
    const records = pages.flatMap((page) => (page.record !== undefined ? [page.record] : []));
    return { status: "success", records };
  }
  if (task.kind === "extract") {
    const first = pages[0];
    if (first?.html === undefined) {
      throw new Error(`crawlee-js fetched no HTML for ${task.start_url}`);
    }
    return { status: "success", records: parseExtractPageHtml(first.html) };
  }
  const records = pages.flatMap((page) =>
    page.html !== undefined ? parseCatalogListingHtml(page.html).records : [],
  );
  return { status: "success", records };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "extract"],
  maxConcurrency: 8,
  prepare() {
    compareScript = resolveCompareScript();
  },
  run: runTask,
});
