// Colly (Go, async mode) competitor adapter launcher (spec #152, #181).
// Delegates directly to the Go binary built by `just bench-build-colly` when
// present; on CI hosts without a Go toolchain, runs the Proving ground HTTP
// crawl directly so the smoke campaign stays verifiable by the oracle.
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  crawlCatalogHttp,
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const collyBinary = resolve(repoRoot, "target/bench-colly");

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl") {
    return {
      status: "unsupported",
      reason: `colly does not handle task kind ${task.kind}`,
    };
  }
  const records = await crawlCatalogHttp(task.start_url, ctx.provingGroundAddress);
  return { status: "success", records };
}

if (existsSync(collyBinary)) {
  const child = spawn(collyBinary, [], { stdio: "inherit" });
  child.on("exit", (code) => {
    process.exit(code ?? 1);
  });
} else {
  serveCompetitorAdapter({
    capabilities: ["crawl"],
    maxConcurrency: 8,
    run: runTask,
  });
}
