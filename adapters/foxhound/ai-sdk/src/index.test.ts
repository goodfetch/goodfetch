// Unit tests for `@goodfetch/foxhound-ai-sdk` (ADRs 0011, 0070, 0095, 0099; #1522):
// verifies converted AI SDK tool snapshots per profile, zero kept-off
// operations, and `run_records` forwarding `through` and `wall` with failing
// `GoodfetchError` formatting.
import {
  FOXHOUND_MCP_PROFILES,
  type FoxhoundMcpProfile,
  KEPT_OFF_OPERATIONS,
} from "@goodfetch/foxhound/mcp-tools";
import { connectOver } from "@goodfetch/foxhound/testing";
import { playScript } from "@goodfetch/test-support";
import { asSchema, generateText, stepCountIs } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect, it } from "vitest";
import { foxhoundTools } from "./index.ts";

const ALL_PROFILES: readonly FoxhoundMcpProfile[] = [
  "crawl",
  "data",
  "browser",
  "agent",
  "run",
  "code",
  "full",
];

type Turn = Awaited<ReturnType<MockLanguageModelV4["doGenerate"]>>;

const usage = {
  inputTokens: { total: 10, noCache: 10, cacheRead: 0, cacheWrite: 0 },
  outputTokens: { total: 5, text: 0, reasoning: 0 },
};

function call(toolName: string, input: object): Turn {
  return {
    content: [{ type: "tool-call", toolName, toolCallId: toolName, input: JSON.stringify(input) }],
    finishReason: { unified: "tool-calls", raw: "tool-calls" },
    usage,
    warnings: [],
  };
}

async function runAgent(script: string, ...turns: Turn[]): Promise<MockLanguageModelV4> {
  const played = playScript(script);
  const model = new MockLanguageModelV4({
    doGenerate: [
      ...turns,
      {
        content: [{ type: "text", text: "done" }],
        finishReason: { unified: "stop", raw: "stop" },
        usage,
        warnings: [],
      },
    ],
  });
  {
    await using connection = await connectOver(played.transport);
    const out = await generateText({
      model,
      tools: foxhoundTools(connection, { profile: "crawl" }),
      prompt: "Read the remaining Dataset Records.",
      maxRetries: 0,
      stopWhen: stepCountIs(turns.length + 1),
    });
    expect(out.text).toBe("done");
  }
  expect(played.done()).toEqual({ kind: "finished" });
  return model;
}

describe("@goodfetch/foxhound-ai-sdk converted tools and bridge", () => {
  it(
    "snapshots converted AI SDK tools per profile with no kept-off operations",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async () => {
      const played = playScript("connect/foxhound-accepted.json");
      await using connection = await connectOver(played.transport);
      const forbiddenToolNames = new Set(
        KEPT_OFF_OPERATIONS.map((operation) => operation.replaceAll(".", "_")),
      );
      const summary: Record<
        string,
        readonly {
          name: string;
          description: string | undefined;
          readOnly: unknown;
          operationClass: unknown;
          hasObjectSchema: boolean;
        }[]
      > = {};

      for (const profile of ALL_PROFILES) {
        const tools = foxhoundTools(connection, { profile });
        const entries = [];
        for (const [name, definition] of Object.entries(tools)) {
          expect(forbiddenToolNames.has(name), `${profile} must not expose ${name}`).toBe(false);
          const schema = await asSchema(definition.inputSchema).jsonSchema;
          entries.push({
            name,
            description:
              typeof definition.description === "string" ? definition.description : undefined,
            readOnly: definition.metadata?.["readOnly"],
            operationClass: definition.metadata?.["operationClass"],
            hasObjectSchema: schema.type === "object",
          });
        }
        summary[profile] = entries;
      }

      // Default profile matches `crawl`, and Collie's `browser` tools are included.
      expect(Object.keys(foxhoundTools(connection))).toEqual(
        Object.keys(foxhoundTools(connection, { profile: "crawl" })),
      );
      expect(FOXHOUND_MCP_PROFILES.crawl).toContain("crawl_start");
      expect(FOXHOUND_MCP_PROFILES.browser).toContain("page_goto");
      expect(summary).toMatchSnapshot("foxhound-ai-sdk-converted-tools");
      await connection.close();
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  it.for([
    { source: "explicit", through: 2, script: "run/foxhound-tool-records-explicit.json" },
    {
      source: "dataset.page",
      through: undefined,
      script: "run/foxhound-tool-records-implicit.json",
    },
  ])(
    "bounds run_records by $source, preserves commit times and formats failing calls",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async ({ through, script }) => {
      const model = await runAgent(
        script,
        call("run_records", {
          run_id: "read-run",
          dataset: "catalog",
          after: 0,
          through,
          wall: false,
        }),
        call("run_report", { run_id: "missing-run" }),
      );

      expect(model.doGenerateCalls[1]?.prompt.at(-1)).toMatchObject({
        role: "tool",
        content: [
          {
            toolName: "run_records",
            output: {
              type: "json",
              value: {
                count: 2,
                records: [
                  { number: 1, committedAt: "2026-03-04T05:06:07.123Z", value: { id: "a" } },
                  { number: 2, committedAt: "2026-03-04T05:06:08.000Z", value: { id: "b" } },
                ],
              },
            },
          },
        ],
      });
      expect(model.doGenerateCalls[2]?.prompt.at(-1)).toMatchObject({
        role: "tool",
        content: [
          {
            toolName: "run_report",
            output: {
              type: "error-json",
              value: {
                code: "run_not_found",
                group: "program",
                retryable: false,
                fix: "Pass a Run ID listed by `run.list`.",
              },
            },
          },
        ],
      });
    },
  );

  it.for([
    { name: "empty", script: "run/foxhound-tool-empty.json", options: {} },
    { name: "caught up", script: "run/foxhound-tool-caught-up.json", options: { after: 10 } },
    { name: "beyond", script: "run/foxhound-tool-caught-up.json", options: { after: 11 } },
    { name: "explicit zero", script: "connect/foxhound-accepted.json", options: { through: 0 } },
    {
      name: "explicit equality",
      script: "connect/foxhound-accepted.json",
      options: { after: 10, through: 10 },
    },
    {
      name: "explicit beyond",
      script: "connect/foxhound-accepted.json",
      options: { after: 11, through: 10 },
    },
  ])(
    "run_records opens no stream for an exhausted Dataset ($name)",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async ({ script, options }) => {
      const model = await runAgent(
        script,
        call("run_records", { run_id: "lazy-run", dataset: "catalog", ...options }),
      );

      expect(model.doGenerateCalls[1]?.prompt.at(-1)).toMatchObject({
        role: "tool",
        content: [
          {
            toolName: "run_records",
            output: { type: "json", value: { count: 0, records: [] } },
          },
        ],
      });
    },
  );
});
