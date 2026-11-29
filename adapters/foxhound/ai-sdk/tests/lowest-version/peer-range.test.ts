// Lowest-peer-version test for `@goodfetch/foxhound-ai-sdk` (`ai@7.0.0`, #1522).
import { foxhoundTools } from "@goodfetch/foxhound-ai-sdk";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { describe, expect, it } from "vitest";

describe("@goodfetch/foxhound-ai-sdk lowest peer (ai@7.0.0)", () => {
  it(
    "constructs the crawl profile tool set on ai@7.0.0",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    () => {
      const tools = foxhoundTools({ call: async () => ({}) });
      expect(Object.keys(tools)).toEqual(foxhoundMcpTools("crawl").map((s) => s.name));
    },
  );
});
