// Lowest-peer-version test for `@goodfetch/foxhound-mastra` (`@mastra/core@1.0.0`, #1522).
import { foxhoundTools } from "@goodfetch/foxhound-mastra";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { describe, expect, it } from "vitest";

describe("@goodfetch/foxhound-mastra lowest peer (@mastra/core@1.0.0)", () => {
  it(
    "constructs the crawl profile tool map on @mastra/core@1.0.0",
    { tags: ["adapter:mastra", "story:11-1137"] },
    () => {
      const tools = foxhoundTools({ call: async () => ({}) });
      expect(Object.keys(tools)).toEqual(foxhoundMcpTools("crawl").map((s) => s.name));
    },
  );
});
