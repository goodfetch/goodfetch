// Spider (Rust) competitor adapter (spec #152, #181).
// Wraps xtask/compare-spider's pinned spider=2.53.9 binary (built via
// `just bench-build-spider`) so Spider is pinned and measured from one place
// (#2252 Q1). Fails explicitly when the binary is absent (no silent fallback).
import { execFile } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import {
  parseCatalogListingHtml,
  parseCatalogProductHtml,
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type CatalogProductRecord,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";
import { parserOf } from "../../../src/schema.ts";

const exec = promisify(execFile);
const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");

interface CrawledPage {
  readonly url: string;
  readonly html: string;
}

const crawledPage = parserOf<CrawledPage>({
  type: "object",
  required: ["url", "html"],
  properties: {
    url: { type: "string" },
    html: { type: "string" },
  },
});

function resolveSpiderBinary(): string {
  const override = process.env["GOODFETCH_BENCH_SPIDER_BIN"];
  if (override !== undefined && override !== "") {
    if (existsSync(override)) {
      return override;
    }
    throw new Error(
      `spider binary not found at GOODFETCH_BENCH_SPIDER_BIN=${override}; build it with 'just bench-build-spider'`,
    );
  }
  const buildsRoot = resolve(
    repoRoot,
    process.env["GOODFETCH_COMPARE_SPIDER_BUILDS"] ?? "target/compare-spider",
  );
  const candidates = [
    join(buildsRoot, "release", "goodfetch-compare-spider"),
    join(buildsRoot, "ci", "goodfetch-compare-spider"),
    join(buildsRoot, "debug", "goodfetch-compare-spider"),
    join(buildsRoot, "spider", "release", "goodfetch-compare-spider"),
  ];
  for (const candidate of candidates) {
    if (existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(
    `spider binary not found under ${buildsRoot}; build it with 'just bench-build-spider'`,
  );
}

async function runSpider(
  binary: string,
  task: AdapterTask,
  ctx: PreparedContext,
): Promise<readonly CrawledPage[]> {
  const parsed = new URL(task.start_url);
  const loopbackUrl = `http://${ctx.provingGroundAddress}${parsed.pathname}${parsed.search}`;
  const workDir = await mkdtemp(join(tmpdir(), "goodfetch-bench-spider-"));
  // spider=2.53.9's `crawl_raw()` with `concurrency_limit=1` stops after 2 pages;
  // floor at 2 so Spider completes multi-page crawls when campaign concurrency is 1.
  const spiderConcurrency = Math.max(2, ctx.concurrency);
  const args = [
    "--url",
    loopbackUrl,
    "--host",
    parsed.host,
    "--concurrency",
    String(spiderConcurrency),
    "--scenario",
    "bench",
    "--capacity",
    "64",
    ...(task.kind === "extract" ? ["--limit", "1"] : []),
  ];
  try {
    await exec(binary, args, { cwd: workDir, maxBuffer: 16 * 1024 * 1024 });
    const raw = await readFile(join(workDir, "pages.jsonl"), "utf8");
    return raw
      .split("\n")
      .filter((line) => line.trim() !== "")
      .map((line) => crawledPage.parse(JSON.parse(line), "spider pages.jsonl"));
  } finally {
    await rm(workDir, { recursive: true, force: true });
  }
}

let spiderBinary: string | undefined;

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl" && task.kind !== "extract") {
    return {
      status: "unsupported",
      reason: `spider does not handle task kind ${task.kind}`,
    };
  }
  const binary = spiderBinary ?? resolveSpiderBinary();
  const pages = await runSpider(binary, task, ctx);
  if (task.kind === "extract") {
    const first = pages[0];
    if (first === undefined) {
      throw new Error(`spider fetched no pages for ${task.start_url}`);
    }
    return { status: "success", records: [parseCatalogProductHtml(first.html)] };
  }
  const seen = new Set<string>();
  const records: CatalogProductRecord[] = [];
  for (const page of pages) {
    const parsed = parseCatalogListingHtml(page.html);
    for (const record of parsed.records) {
      if (!seen.has(record.id)) {
        seen.add(record.id);
        records.push(record);
      }
    }
  }
  return { status: "success", records };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "extract"],
  maxConcurrency: 8,
  prepare() {
    spiderBinary = resolveSpiderBinary();
  },
  run: runTask,
});
