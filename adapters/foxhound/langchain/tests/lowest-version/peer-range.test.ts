// Lowest-peer-version test for `@goodfetch/foxhound-langchain` (`@langchain/core@1.1.8`, #1522).
import { foxhoundTools } from "@goodfetch/foxhound-langchain";
import { foxhoundMcpTools } from "@goodfetch/foxhound/mcp-tools";
import { describe, expect, it } from "vitest";

describe("@goodfetch/foxhound-langchain lowest peer (@langchain/core@1.1.8)", () => {
  it(
    "constructs the crawl profile tool list on @langchain/core@1.1.8",
    { tags: ["adapter:langchain", "story:11-1137"] },
    () => {
      const tools = foxhoundTools({ call: async () => ({}) });
      expect(tools.map((t) => t.name)).toEqual(foxhoundMcpTools("crawl").map((s) => s.name));
    },
  );
});
