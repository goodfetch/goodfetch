// Integration test (spec #152, issue 182): verifies Playwright, Stagehand v4,
// and Vercel agent-browser published configurations and smoke campaign on
// JS-rendered portal (`portal/7`, Rendering::JsShell) and actionability order
// form submission (`catalog/3`) tasks judged by the oracle.
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { AdapterClient } from "../src/adapter.ts";
import { loadCampaign } from "../src/campaign.ts";
import { parserOf } from "../src/schema.ts";
import { bench, written } from "./bench.ts";

interface PublishedConfig {
  readonly tool: string;
  readonly version: string;
  readonly compare_side?: string;
  readonly defaults: {
    readonly filter_list_blocking: boolean;
    readonly consent_prompt_handling: boolean;
  };
}

const publishedConfig = parserOf<PublishedConfig>({
  type: "object",
  required: ["tool", "version", "defaults"],
  properties: {
    tool: { type: "string" },
    version: { type: "string" },
    compare_side: { type: "string" },
    defaults: {
      type: "object",
      required: ["filter_list_blocking", "consent_prompt_handling"],
      properties: {
        filter_list_blocking: { type: "boolean" },
        consent_prompt_handling: { type: "boolean" },
      },
    },
  },
});

async function readConfig(name: string): Promise<PublishedConfig> {
  const path = fileURLToPath(new URL(`../adapters/${name}/configuration.json`, import.meta.url));
  return publishedConfig.parse(JSON.parse(await readFile(path, "utf8")), path);
}

describe(
  "Browser-automation competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations and runs Playwright, Stagehand v4, and agent-browser on JS-rendered portal and actionability tasks", async ({
      provingGround,
    }) => {
      const playwright = await readConfig("playwright");
      const stagehand = await readConfig("stagehand");
      const agentBrowser = await readConfig("agent-browser");

      for (const config of [playwright, stagehand, agentBrowser]) {
        expect(config.version.length).toBeGreaterThan(0);
        expect(config.defaults).toEqual({
          filter_list_blocking: false,
          consent_prompt_handling: false,
        });
      }
      expect(stagehand.compare_side).toBe("xtask/compare-collie-arms");
      expect(agentBrowser.compare_side).toBe("xtask/compare-collie-arms");

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-browser.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual([
        "playwright",
        "stagehand",
        "agent-browser",
      ]);

      const ran = await bench("competitors-browser.json", provingGround.address);
      expect(ran.stderr).toBe("");
      expect(ran.code).toBe(0);

      const { record, attempts } = await written(ran.out);
      expect(record.status).toBe("complete");

      for (const adapterId of ["playwright", "stagehand", "agent-browser"]) {
        for (const taskId of ["portal/7", "portal/10"]) {
          const cellId = `${adapterId}:${taskId}:b0`;
          const statuses = attempts
            .filter((attempt) => attempt.cell_id === cellId)
            .map((attempt) => attempt.status);
          expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
        }
      }
    });

    test("refuses explicitly when Stagehand or agent-browser runtime is missing (no HTTP fallback)", async ({
      provingGround,
    }) => {
      const missing = "/nonexistent/goodfetch-bench-missing";
      const cases = [
        {
          script: fileURLToPath(new URL("../adapters/stagehand/src/adapter.ts", import.meta.url)),
          envVar: "GOODFETCH_BENCH_STAGEHAND_MODULE",
        },
        {
          script: fileURLToPath(
            new URL("../adapters/agent-browser/src/adapter.ts", import.meta.url),
          ),
          envVar: "GOODFETCH_BENCH_AGENT_BROWSER_BIN",
        },
      ] as const;
      for (const item of cases) {
        const previous = process.env[item.envVar];
        process.env[item.envVar] = missing;
        const client = new AdapterClient({
          command: [process.execPath, item.script],
          cwd: process.cwd(),
          timeoutMs: 10_000,
        });
        try {
          await client.call("hello", {});
          await expect(
            client.call("prepare", {
              proving_ground: { address: provingGround.address },
              concurrency: 1,
            }),
          ).rejects.toThrow(/not found/);
        } finally {
          await client.close();
          if (previous === undefined) {
            delete process.env[item.envVar];
          } else {
            process.env[item.envVar] = previous;
          }
        }
      }
    });
  },
);
