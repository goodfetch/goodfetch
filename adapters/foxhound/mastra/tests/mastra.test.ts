// Tests for `@goodfetch/foxhound-mastra` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies MCP projection parity + snapshot, zero kept-off operations, and
// starting a code-free crawl + reading Records through Mastra tools against a
// real Attached Foxhound engine.
import { Foxhound, type RawParams } from "@goodfetch/foxhound";
import { foxhoundMcpTools, KEPT_OFF_OPERATIONS } from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "../src/index.ts";

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

describe("@goodfetch/foxhound-mastra MCP projection parity", () => {
  it(
    "exposes the crawl profile matching the MCP projection with no kept-off operations",
    { tags: ["adapter:mastra", "story:11-1137"] },
    () => {
      const expected = foxhoundMcpTools("crawl");
      const tools = foxhoundTools(NOOP_CONNECTION);

      expect(Object.keys(tools)).toEqual(expected.map((s) => s.name));
      for (const spec of expected) {
        const entry = tools[spec.name];
        expect(entry).toBeDefined();
        expect(entry?.description).toBe(spec.description);
        expect(KEPT_OFF_OPERATIONS).not.toContain(spec.operation);
      }

      expect(
        expected.map((s) => ({
          name: s.name,
          operation: s.operation,
          description: s.description,
          inputSchema: s.inputSchema,
        })),
      ).toMatchSnapshot("foxhound-mastra-crawl-tools");

      const browserTools = foxhoundTools(NOOP_CONNECTION, { profile: "browser" });
      expect(Object.keys(browserTools)).toContain("page_goto");
    },
  );
});

describe("@goodfetch/foxhound-mastra against a real Attached Foxhound engine", () => {
  test.override("provingGroundSeed", 1522);
  test.override("product", "foxhound");

  test(
    "starts a code-free crawl and reads its Records through Mastra tools",
    { tags: ["adapter:mastra", "story:11-1137"] },
    async ({ env, provingGround }) => {
      const host = "shop.test";
      const seedUrl = provingGroundUrl(provingGround, host, "/1");
      const ip = provingGround.resolve[host];
      expect(ip).toBeDefined();
      if (ip === undefined) {
        throw new Error(`missing resolve entry for ${host}`);
      }

      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
      await using foxhound = await Foxhound.connect({ env });
      const tools = foxhoundTools(foxhound, { profile: "crawl" });
      const execute = async (name: string, input: RawParams) => {
        const entry = tools[name];
        if (!entry?.execute) {
          throw new Error(`missing executable tool ${name}`);
        }
        const out: unknown = await entry.execute(input, {});
        if (!isPlainObject(out)) {
          throw new Error(`unexpected output from ${name}`);
        }
        return out;
      };

      const started = await execute("crawl_start", {
        run_id: "mastra-crawl-1522",
        seeds: [{ url: seedUrl, label: "page" }],
        extraction: {
          formats: { markdown: true },
          follow: "none",
        },
        settings: {
          fetch: { tier: "http" },
          network: { resolve: { [host]: [ip] } },
          egress: { private_ranges: [host] },
          site_preferences: { respect_robots_txt: false },
        },
      });
      expect(started["ok"]).toBe(true);
      const startResult = isPlainObject(started["result"]) ? started["result"] : {};
      const runId =
        typeof startResult["run_id"] === "string" ? startResult["run_id"] : "mastra-crawl-1522";

      const finished = await execute("run_finish", { run_id: runId });
      expect(finished["ok"]).toBe(true);

      const paged = await execute("run_records", { run_id: runId, dataset: "pages" });
      expect(paged["ok"]).toBe(true);
      const pageResult = isPlainObject(paged["result"]) ? paged["result"] : {};
      expect(Array.isArray(pageResult["records"]) ? pageResult["records"].length : 0).toBe(1);
    },
  );
});
