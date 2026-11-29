// Tests for `@goodfetch/foxhound-langchain` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies MCP projection parity + snapshot, zero kept-off operations, and
// starting a code-free crawl + reading Records through LangChain tools against
// a real Attached Foxhound engine.
import { Foxhound, type RawParams } from "@goodfetch/foxhound";
import { foxhoundMcpTools, KEPT_OFF_OPERATIONS } from "@goodfetch/foxhound/mcp-tools";
import { provingGroundUrl, test } from "@goodfetch/test-support";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "../src/index.ts";

const NOOP_CONNECTION = {
  call: async (_op: string, _params?: RawParams) => ({}),
};

describe("@goodfetch/foxhound-langchain MCP projection parity", () => {
  it(
    "exposes the crawl profile matching the MCP projection with no kept-off operations",
    { tags: ["adapter:langchain", "story:11-1137"] },
    () => {
      const expected = foxhoundMcpTools("crawl");
      const tools = foxhoundTools(NOOP_CONNECTION);

      expect(tools.map((t) => t.name)).toEqual(expected.map((s) => s.name));
      for (const [index, spec] of expected.entries()) {
        const entry = tools[index];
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
      ).toMatchSnapshot("foxhound-langchain-crawl-tools");

      const browserTools = foxhoundTools(NOOP_CONNECTION, { profile: "browser" });
      expect(browserTools.map((t) => t.name)).toContain("page_goto");
    },
  );
});

function parseObject(raw: unknown): Record<string, unknown> {
  const parsed: unknown = JSON.parse(String(raw));
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
    throw new Error(`expected JSON object, got ${typeof parsed}`);
  }
  return Object.fromEntries(Object.entries(parsed));
}

describe("@goodfetch/foxhound-langchain against a real Attached Foxhound engine", () => {
  test.override("provingGroundSeed", 1522);
  test.override("product", "foxhound");

  test(
    "starts a code-free crawl and reads its Records through DynamicStructuredTool",
    { tags: ["adapter:langchain", "story:11-1137"] },
    async ({ env, provingGround }) => {
      const host = "shop.test";
      const seedUrl = provingGroundUrl(provingGround, host, "/1");
      const ip = provingGround.resolve[host];
      expect(ip).toBeDefined();

      // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK's own factory.
      await using foxhound = await Foxhound.connect({ env });
      const tools = foxhoundTools(foxhound, { profile: "crawl" });
      const byName = new Map(tools.map((t) => [t.name, t]));
      const requireTool = (name: string) => {
        const entry = byName.get(name);
        if (!entry) {
          throw new Error(`missing tool ${name}`);
        }
        return entry;
      };

      const startRaw = await requireTool("crawl_start").invoke({
        run_id: "langchain-ts-crawl-1522",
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
      const started = parseObject(startRaw);
      expect(started["ok"]).toBe(true);
      const startResult =
        typeof started["result"] === "object" && started["result"] !== null
          ? Object.fromEntries(Object.entries(started["result"]))
          : {};
      const runId = typeof startResult["run_id"] === "string" ? startResult["run_id"] : "";
      expect(runId).toBe("langchain-ts-crawl-1522");

      const finishRaw = await requireTool("run_finish").invoke({ run_id: runId });
      const finished = parseObject(finishRaw);
      expect(finished["ok"]).toBe(true);

      const recordsRaw = await requireTool("run_records").invoke({
        run_id: runId,
        dataset: "pages",
      });
      const paged = parseObject(recordsRaw);
      expect(paged["ok"]).toBe(true);
      const pageResult =
        typeof paged["result"] === "object" && paged["result"] !== null
          ? Object.fromEntries(Object.entries(paged["result"]))
          : {};
      expect(Array.isArray(pageResult["records"]) ? pageResult["records"].length : 0).toBe(1);
    },
  );
});
