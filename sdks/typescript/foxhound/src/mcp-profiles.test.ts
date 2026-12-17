// Foxhound MCP profiles `crawl` and `data` projection, invariants, and
// Scripted-engine tool-result snapshots (ADRs 0065, 0070, 0095, 0099; spec #611, issue 1516).
import { COLLIE_MCP_PROFILES, collieMcpTools } from "@goodfetch/collie-client/mcp-tools";
import { playScript, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { Dataset } from "./crawl.ts";
import {
  FOXHOUND_MCP_PROFILES,
  FOXHOUND_MCP_TOOLS,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
  foxhoundMcpTools,
} from "./generated/mcp-tools.ts";
import { connectOver } from "./testing.ts";

const MAX_TOOL_NAME_CHARS = 39;
const MAX_DESCRIPTION_CHARS = 2048;

const FORBIDDEN_TOOLS = [
  "run_erase",
  "dataset_erase",
  "run_add_seeds",
  "export_save_as",
  "export_stream",
  "static_export_save_as",
  "crawl_serve",
  "crawl_request_push",
  "plugin_add",
  "plugin_update",
  "plugin_remove",
  "usage_raise",
  "page_lend",
] as const;

const ALL_FOXHOUND_PROFILES: readonly FoxhoundMcpProfile[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

describe("Foxhound MCP profiles `crawl` and `data` (#1516)", () => {
  test(
    "every profile's tools/list projection, annotations, and wire bytes match snapshot and Collie parity",
    { tags: ["story:11-1134", "mcp-profile:crawl", "mcp-profile:data"] },
    () => {
      // Default profile for Foxhound is `crawl`.
      expect(foxhoundMcpTools()).toEqual(foxhoundMcpTools("crawl"));

      // Collie's four non-full profiles are byte-identical in Foxhound.
      for (const collieProfile of ["browser", "agent", "run", "code"] as const) {
        expect(FOXHOUND_MCP_PROFILES[collieProfile]).toEqual(COLLIE_MCP_PROFILES[collieProfile]);
        expect(JSON.stringify(foxhoundMcpTools(collieProfile))).toBe(
          JSON.stringify(collieMcpTools(collieProfile)),
        );
      }

      const summary: Record<
        string,
        { count: number; tools: readonly string[]; wireBytes: number }
      > = {};
      for (const profile of ALL_FOXHOUND_PROFILES) {
        const tools = foxhoundMcpTools(profile);
        const wireBytes = Buffer.byteLength(
          JSON.stringify({
            tools: tools.map((t) => ({
              name: t.name,
              description: t.description,
              inputSchema: t.inputSchema,
              annotations: {
                readOnlyHint: t.readOnly,
                destructiveHint: t.destructive,
                idempotentHint: t.idempotent,
                openWorldHint: t.openWorld,
              },
            })),
          }),
          "utf8",
        );
        summary[profile] = {
          count: tools.length,
          tools: tools.map((t) => t.name),
          wireBytes,
        };

        for (const tool of tools) {
          expect(tool.name.length).toBeGreaterThan(0);
          expect(tool.name.length).toBeLessThanOrEqual(MAX_TOOL_NAME_CHARS);
          expect(tool.name).toMatch(/^[a-z0-9_]+$/);
          expect(tool.description.length).toBeGreaterThan(0);
          expect(tool.description.length).toBeLessThanOrEqual(MAX_DESCRIPTION_CHARS);
          expect(KEPT_OFF_OPERATIONS).not.toContain(tool.operation);
          expect(FORBIDDEN_TOOLS).not.toContain(tool.name);
        }
      }

      // `crawl` includes Collie's `browser` plus Foxhound crawl tools and omits handler params.
      for (const name of [
        "crawl_start",
        "run_outcomes",
        "run_failed_requests",
        "run_retry_failed",
        "run_records",
        "run_rejected_records",
        "run_export",
        "run_add_seed",
        "run_report",
        "page_goto",
      ]) {
        expect(FOXHOUND_MCP_PROFILES.crawl).toContain(name);
      }
      const crawlStartSchema = FOXHOUND_MCP_TOOLS["crawl_start"]?.inputSchema;
      const rawProps = crawlStartSchema?.["properties"];
      expect(typeof rawProps === "object" && rawProps !== null).toBe(true);
      expect(rawProps).not.toHaveProperty("hooks");
      expect(rawProps).not.toHaveProperty("labels");
      expect(rawProps).not.toHaveProperty("datasets");

      // `data` is read-only data/Run index reads + `dataset_query` + `run_export`.
      for (const name of [
        "run_records",
        "run_rejected_records",
        "run_export",
        "dataset_query",
        "run_list",
        "run_report",
        "dataset_list",
      ]) {
        expect(FOXHOUND_MCP_PROFILES.data).toContain(name);
      }
      expect(FOXHOUND_MCP_PROFILES.data).not.toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.data).not.toContain("page_goto");
      expect(FOXHOUND_MCP_PROFILES.data).not.toContain("sink_deliver");

      // `full` adds Sink tools and `dataset_query`.
      for (const name of ["sink_list", "sink_probe", "sink_deliver", "dataset_query"]) {
        expect(FOXHOUND_MCP_PROFILES.full).toContain(name);
      }

      expect(summary).toMatchSnapshot("foxhound-mcp-profiles-tools-list");
    },
  );

  test(
    "crawl_start, run_records, and run_outcomes result payloads on the Scripted engine match snapshots",
    { tags: ["story:11-1134", "mcp-profile:crawl", "mcp-profile:data"] },
    async () => {
      const startedScript = playScript("run/foxhound-mcp-results.json");
      const foxhound = await connectOver(startedScript.transport);
      const run = await foxhound.startCrawl(
        {
          labels: [
            {
              name: "listing",
              follow: [{ links: "a.next", label: "listing", limit: 10 }],
              extract: [
                {
                  dataset: "products",
                  fields: { id: { locator: { kind: "css", selector: "article.product .id" } } },
                },
              ],
            },
          ],
          datasets: [{ name: "products", key: ["id"] }],
        },
        {
          seeds: [{ url: "https://shop.test/catalog/1", label: "listing" }],
          runId: "catalog",
          detached: true,
        },
      );
      const streamedRecords = [];
      for await (const rec of run.records(new Dataset("products", undefined))) {
        streamedRecords.push(rec);
      }
      const outcomes = await foxhound.call("run.outcomes", { run_id: "catalog" });
      await run.close();
      await foxhound.close();
      expect(startedScript.done()).toEqual({ kind: "finished" });

      const crawlStartPayload = JSON.stringify({ run_id: run.id() });
      const recordsResult = { count: streamedRecords.length, records: streamedRecords };
      const recordsPayload = JSON.stringify(recordsResult);
      const outcomesPayload = JSON.stringify(outcomes);
      expect({
        crawl_start: { bytes: Buffer.byteLength(crawlStartPayload, "utf8"), run_id: run.id() },
        run_records: { bytes: Buffer.byteLength(recordsPayload, "utf8"), payload: recordsResult },
        run_outcomes: { bytes: Buffer.byteLength(outcomesPayload, "utf8"), payload: outcomes },
      }).toMatchSnapshot("foxhound-mcp-scripted-results");
    },
  );
});
