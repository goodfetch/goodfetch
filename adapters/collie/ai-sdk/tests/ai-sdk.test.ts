// Integration tests for `@goodfetch/collie-ai-sdk` (ADRs 0011, 0070, 0095,
// 0099; spec #608, issue 1378): scripts a read, an Effect, and a failing call
// through Vercel AI SDK's `generateText` and `ToolLoopAgent` with
// `MockLanguageModelV4` against a real Attached Collie engine serving the
// Proving ground.
import { Collie } from "@goodfetch/collie";
import { judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { generateText, stepCountIs, ToolLoopAgent } from "ai";
import { MockLanguageModelV4 } from "ai/test";
import { describe, expect } from "vitest";
import { collieTools } from "../src/index.ts";
import {
  extractLastToolResult,
  isRecord,
  requireString,
  textResponse,
  toolCallResponse,
} from "./helpers.ts";

describe(
  "@goodfetch/collie-ai-sdk against a real Attached Collie engine",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 2401);
    test.override("withBrowser", true);

    test(
      "scripts a read, an Effect, and a failing call through generateText with MockLanguageModelV4",
      { tags: ["adapter:ai-sdk", "story:11-241", "story:11-245", "story:11-246"] },
      async ({ env, provingGround }) => {
        const productUrl = await taskStartUrl(provingGround, "catalog/2");
        await using collie = await Collie.connect({ env });
        const tools = collieTools(collie, { profile: "browser" });

        let runId = "";
        let pageId = "";
        let step = 0;
        let observedErrorOutput: { type: string; value: unknown } | undefined;
        let observedRecord: Record<string, unknown> = {};

        const model = new MockLanguageModelV4({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const lastResult = extractLastToolResult(prompt);
            if (step === 1) {
              return toolCallResponse("c1", "run_start", {});
            }
            if (step === 2) {
              runId = requireString(lastResult?.value, "run_id");
              return toolCallResponse("c2", "run_new_session", { run_id: runId });
            }
            if (step === 3) {
              const sessionId = requireString(lastResult?.value, "session_id");
              return toolCallResponse("c3", "session_new_page", { session_id: sessionId });
            }
            if (step === 4) {
              pageId = requireString(lastResult?.value, "page_id");
              // Effect: navigate to the Proving ground catalog page.
              return toolCallResponse("c4", "page_goto", { page_id: pageId, url: productUrl });
            }
            if (step === 5) {
              // Read: extract structured fields for the Proving ground oracle.
              return toolCallResponse("c5", "page_read", {
                page_id: pageId,
                fields: {
                  id: { locator: { kind: "css", selector: "span.id" } },
                  name: { locator: { kind: "css", selector: "h1.name" } },
                  price: {
                    locator: { kind: "css", selector: "span.price" },
                    attribute: "data-price",
                    transform: { kind: "number", locale: "en" },
                  },
                },
              });
            }
            if (step === 6) {
              const values = isRecord(lastResult?.value) ? lastResult.value["values"] : undefined;
              if (isRecord(values)) {
                observedRecord = values;
              }
              // Failing call: machine-only setting triggers `setting_not_applicable` with `fix`
              // rendered in `tool` form (`mcp.oauth.issuer`, not camelCase).
              return toolCallResponse("c6", "run_start", {
                settings: { "mcp.oauth.issuer": "https://example.test" },
              });
            }
            if (step === 7) {
              observedErrorOutput = lastResult;
              return toolCallResponse("c7", "run_finish", { run_id: runId });
            }
            return textResponse("done");
          },
        });

        const result = await generateText({
          model,
          tools,
          prompt: "Navigate, read, handle an error, and finish the run.",
          stopWhen: stepCountIs(12),
        });

        const answer = await judgeTask(provingGround, {
          task: "catalog/2",
          records: [observedRecord],
        });
        expect(answer.outcome).toBe("verified");
        expect(result.text).toBe("done");
        expect(observedErrorOutput).toMatchObject({
          type: "error-json",
          value: {
            code: "setting_not_applicable",
            group: expect.any(String),
            message: expect.stringContaining("mcp.oauth.issuer"),
            fix: expect.stringMatching(/\S/),
          },
        });
      },
    );

    test(
      "drives a read through ToolLoopAgent with MockLanguageModelV4",
      { tags: ["adapter:ai-sdk", "story:11-241", "story:11-246"] },
      async ({ env, provingGround }) => {
        const startUrl = await taskStartUrl(provingGround, "statuses/1");
        await using collie = await Collie.connect({ env });
        const tools = collieTools(collie, { profile: "browser" });

        let runId = "";
        let pageId = "";
        let step = 0;
        let observedUrl = "";

        const model = new MockLanguageModelV4({
          doGenerate: async ({ prompt }) => {
            step += 1;
            const lastResult = extractLastToolResult(prompt);
            if (step === 1) {
              return toolCallResponse("a1", "run_start", {});
            }
            if (step === 2) {
              runId = requireString(lastResult?.value, "run_id");
              return toolCallResponse("a2", "run_new_session", { run_id: runId });
            }
            if (step === 3) {
              const sessionId = requireString(lastResult?.value, "session_id");
              return toolCallResponse("a3", "session_new_page", { session_id: sessionId });
            }
            if (step === 4) {
              pageId = requireString(lastResult?.value, "page_id");
              return toolCallResponse("a4", "page_goto", { page_id: pageId, url: startUrl });
            }
            if (step === 5) {
              return toolCallResponse("a5", "page_formats", {
                page_id: pageId,
                formats: { text: true },
              });
            }
            if (step === 6) {
              observedUrl = requireString(lastResult?.value, "url");
              return toolCallResponse("a6", "run_finish", { run_id: runId });
            }
            return textResponse("agent-done");
          },
        });

        const agent = new ToolLoopAgent({
          model,
          tools,
          stopWhen: stepCountIs(10),
        });

        const result = await agent.generate({ prompt: "Visit the start URL and finish." });
        expect(result.text).toBe("agent-done");
        expect(observedUrl).toBe(startUrl);
      },
    );
  },
);

describe(
  "@goodfetch/collie-ai-sdk shared-Connection caller isolation",
  { tags: ["hermetic"] },
  () => {
    test.override("withBrowser", false);

    test(
      "interleaves direct SDK overrides with refused and permitted public adapter tool calls on one Connection",
      {
        tags: [
          "adapter:ai-sdk",
          "story:4-15",
          "error:setting_locked",
          "setting:proxy.server",
          "setting:proxy.kind",
          "setting:secrets.placeholders",
        ],
      },
      async ({ env }) => {
        await using collie = await Collie.connect({
          env,
          settings: {
            proxy: { server: "http://trusted-conn.test:8080" },
            secrets: {
              placeholders: {
                api_key: { reference: "env:TRUSTED_API_KEY", domains: ["trusted.test"] },
              },
            },
          },
        });
        const tools = collieTools(collie, { profile: "full" });
        const runStart = tools["run_start"];
        if (runStart?.execute === undefined) {
          throw new Error("expected run_start tool to define execute");
        }
        const opts = { toolCallId: "iso-1", messages: [], context: undefined };

        // 1. Direct SDK call overrides proxy and secret binding on the shared Connection.
        const directFirst = await collie.call("run.start", {
          run_id: "direct-first",
          settings: {
            proxy: { server: "http://direct-override.test:8080" },
            secrets: {
              placeholders: {
                api_key: { reference: "env:DIRECT_KEY", domains: ["direct.test"] },
              },
            },
          },
        });
        expect(directFirst).toMatchObject({ run_id: "direct-first" });

        // 2. Interleaved public adapter tool calls attempting proxy, secret, or inline-recipe
        //    escalation fail closed with `setting_locked` (`group: "refused"`).
        const refusedProxy = await runStart.execute(
          {
            run_id: "tool-refused-proxy",
            settings: { proxy: { server: "http://attacker.test:8080" } },
          },
          opts,
        );
        expect(refusedProxy).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "proxy.server" },
          },
        });

        const refusedSecret = await runStart.execute(
          {
            run_id: "tool-refused-secret",
            settings: {
              secrets: {
                placeholders: {
                  api_key: { reference: "env:ATTACKER_KEY", domains: ["evil.test"] },
                },
              },
            },
          },
          opts,
        );
        expect(refusedSecret).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "secrets.placeholders" },
          },
        });

        const refusedInlineRecipe = await runStart.execute(
          {
            run_id: "tool-refused-recipe",
            recipe: {
              version: "0.1",
              name: "inline-escalation",
              product: "collie",
              entry: { steps: "s.steps.json" },
              settings: { proxy: { kind: "mobile" } },
            },
          },
          opts,
        );
        expect(refusedInlineRecipe).toMatchObject({
          ok: false,
          error: {
            code: "setting_locked",
            group: "refused",
            details: { key: "proxy.kind" },
          },
        });

        // 3. Permitted public adapter tool call succeeds and inherits trusted Connection settings.
        const permittedTool = await runStart.execute({ run_id: "tool-permitted" }, opts);
        expect(permittedTool).toMatchObject({
          ok: true,
          result: { run_id: "tool-permitted" },
        });

        const explained = await collie.call("config.explain", {
          run_id: "tool-permitted",
          keys: ["proxy.server", "secrets.placeholders"],
        });
        const entries =
          isRecord(explained) && Array.isArray(explained["settings"]) ? explained["settings"] : [];
        const explainedByKey = Object.fromEntries(
          entries
            .filter((entry): entry is Record<string, unknown> => isRecord(entry))
            .map((entry) => [String(entry["key"]), entry["value"]]),
        );
        expect(explainedByKey["proxy.server"]).toBe("http://trusted-conn.test:8080");
        expect(explainedByKey["secrets.placeholders"]).toMatchObject({
          api_key: { reference: "env:TRUSTED_API_KEY", domains: ["trusted.test"] },
        });

        // 4. Subsequent direct SDK override still succeeds on the same Connection.
        const directSecond = await collie.call("run.start", {
          run_id: "direct-second",
          settings: { proxy: { server: "http://direct-after.test:8080" } },
        });
        expect(directSecond).toMatchObject({ run_id: "direct-second" });

        await collie.call("run.finish", { run_id: "direct-first" });
        await collie.call("run.finish", { run_id: "tool-permitted" });
        await collie.call("run.finish", { run_id: "direct-second" });
      },
    );
  },
);
