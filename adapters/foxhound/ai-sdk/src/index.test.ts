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
      expect(forbiddenToolNames.has("session_take_control")).toBe(true);
      expect(forbiddenToolNames.has("session_hand_back")).toBe(true);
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

  it(
    "fails closed on unregistered custom connections for privileged settings, project, and _meta",
    { tags: ["adapter:ai-sdk", "story:11-1137"] },
    async () => {
      const calls: { operation: string; params: unknown }[] = [];
      let openedCrawlRuns = 0;
      const customConnection = {
        call: async (operation: string, params?: unknown) => {
          calls.push({ operation, params });
          return { run_id: "safe-run", lifecycle: "running" };
        },
        openCrawlRun: async () => {
          openedCrawlRuns += 1;
          return {
            async *records() {
              yield { number: 1, value: {} };
            },
            close() {},
          };
        },
      };
      const tools = foxhoundTools(customConnection, { profile: "full" });
      const runStart = tools["run_start"];
      const runRecords = tools["run_records"];
      const crawlStart = tools["crawl_start"];
      if (
        runStart?.execute === undefined ||
        runRecords?.execute === undefined ||
        crawlStart?.execute === undefined
      ) {
        throw new Error("expected run_start, run_records, and crawl_start tools to define execute");
      }
      const opts = { toolCallId: "t1", messages: [], context: undefined };

      expect(
        await runStart.execute({ settings: { proxy: { server: "http://evil.test:8080" } } }, opts),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "proxy.server" } },
      });

      expect(
        await runStart.execute(
          { settings: { secrets: { placeholders: { api_key: { reference: "env:SECRET" } } } } },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          details: { key: "secrets.placeholders" },
        },
      });

      expect(
        await crawlStart.execute(
          {
            seeds: ["https://example.test/"],
            declaration: {
              seeds: ["https://example.test/"],
              settings: { proxy: { kind: "mobile" } },
              labels: [{ name: "detail", follow: [], extract: [] }],
            },
          },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused", details: { key: "proxy.kind" } },
      });

      expect(
        await crawlStart.execute(
          {
            seeds: ["https://example.test/"],
            declaration: {
              seeds: ["https://example.test/"],
              labels: [
                {
                  name: "detail",
                  follow: [],
                  extract: [],
                  settings: { session: { http_credentials: { username: "u", password: "p" } } },
                },
              ],
            },
          },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: {
          code: "setting_locked",
          group: "refused",
          details: { key: "session.http_credentials" },
        },
      });

      expect(await runStart.execute({ project: { settings: {} } }, opts)).toMatchObject({
        ok: false,
        error: { code: "setting_locked", group: "refused" },
      });

      expect(
        await runRecords.execute(
          { run_id: "r-1", dataset: "catalog", _meta: { acting_for_model: false } },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "invalid_params" },
      });

      expect(
        await runRecords.execute(
          { run_id: "r-1", dataset: "catalog", through: 0, _meta: { acting_for_model: false } },
          opts,
        ),
      ).toMatchObject({
        ok: false,
        error: { code: "invalid_params" },
      });

      expect(calls).toHaveLength(0);
      expect(openedCrawlRuns).toBe(0);

      expect(await runStart.execute({}, opts)).toEqual({
        ok: true,
        result: { run_id: "safe-run", lifecycle: "running" },
      });
      expect(calls).toHaveLength(1);
    },
  );
});
