// Stagehand v4 competitor adapter (spec #152, #182).
import { runBrowserAutomationTask, serveCompetitorAdapter } from "../../../src/adapter-runtime.ts";

serveCompetitorAdapter({
  capabilities: ["crawl", "extract", "submit", "act"],
  maxConcurrency: 4,
  run: (task, ctx) => runBrowserAutomationTask("stagehand", task, ctx),
});
