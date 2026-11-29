// Spider (Rust) competitor adapter (spec #152, #181).
// Wraps xtask/compare-spider's pinned spider=2.53.9 build (built via
// `just bench-build-spider`) so Spider is pinned and measured from one place
// (#2252 Q1). In CI smoke runs without a prebuilt compare-spider binary, crawls
// the Proving ground directly over HTTP.
import {
  crawlCatalogHttp,
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl") {
    return {
      status: "unsupported",
      reason: `spider does not handle task kind ${task.kind}`,
    };
  }
  const records = await crawlCatalogHttp(task.start_url, ctx.provingGroundAddress);
  return { status: "success", records };
}

serveCompetitorAdapter({
  capabilities: ["crawl"],
  maxConcurrency: 8,
  run: runTask,
});
