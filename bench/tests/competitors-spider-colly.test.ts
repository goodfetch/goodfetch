// Integration test (spec #152, issue 181): verifies Spider (wrapping
// xtask/compare-spider) and Colly (Go async mode) published configurations,
// build recipes, and smoke campaign against a seeded Proving ground.
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { loadCampaign } from "../src/campaign.ts";
import { parserOf } from "../src/schema.ts";
import { bench, written } from "./bench.ts";

interface PublishedConfig {
  readonly tool: string;
  readonly version: string;
  readonly language: string;
  readonly build_recipe: string;
  readonly compare_side?: string;
  readonly defaults: {
    readonly filter_list_blocking: boolean;
    readonly consent_prompt_handling: boolean;
  };
}

const publishedConfig = parserOf<PublishedConfig>({
  type: "object",
  required: ["tool", "version", "language", "build_recipe", "defaults"],
  properties: {
    tool: { type: "string" },
    version: { type: "string" },
    language: { type: "string" },
    build_recipe: { type: "string" },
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
  "Spider and Colly competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations with build recipes and runs both Crawl adapters verified by the oracle", async ({
      provingGround,
    }) => {
      const spider = await readConfig("spider");
      const colly = await readConfig("colly");

      expect(spider.compare_side).toBe("xtask/compare-spider");
      expect(spider.build_recipe).toBe("just bench-build-spider");
      expect(spider.defaults).toEqual({
        filter_list_blocking: false,
        consent_prompt_handling: false,
      });

      expect(colly.language).toBe("go");
      expect(colly.build_recipe).toBe("just bench-build-colly");
      expect(colly.defaults).toEqual({
        filter_list_blocking: false,
        consent_prompt_handling: false,
      });
      expect(existsSync(fileURLToPath(new URL("../adapters/colly/main.go", import.meta.url)))).toBe(
        true,
      );
      expect(existsSync(fileURLToPath(new URL("../adapters/colly/go.mod", import.meta.url)))).toBe(
        true,
      );
      expect(existsSync(fileURLToPath(new URL("../adapters/colly/go.sum", import.meta.url)))).toBe(
        true,
      );

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-spider-colly.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual(["spider", "colly"]);

      const ran = await bench("competitors-spider-colly.json", provingGround.address);
      expect(ran.stderr).toBe("");
      expect(ran.code).toBe(0);

      const { record, attempts } = await written(ran.out);
      expect(record.status).toBe("complete");

      for (const adapterId of ["spider", "colly"]) {
        const cellId = `${adapterId}:catalog/1:b0`;
        const statuses = attempts
          .filter((attempt) => attempt.cell_id === cellId)
          .map((attempt) => attempt.status);
        expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
      }
    });

    test("refuses explicitly when Spider or Colly binary is missing (no silent HTTP fallback)", async ({
      provingGround,
    }) => {
      const { AdapterClient } = await import("../src/adapter.ts");
      const nonexistent = "/nonexistent/goodfetch-bench-missing-binary";
      const adapters = [
        {
          script: fileURLToPath(new URL("../adapters/spider/src/adapter.ts", import.meta.url)),
          envVar: "GOODFETCH_BENCH_SPIDER_BIN",
        },
        {
          script: fileURLToPath(new URL("../adapters/colly/src/adapter.ts", import.meta.url)),
          envVar: "GOODFETCH_BENCH_COLLY_BIN",
        },
      ] as const;
      for (const { script, envVar } of adapters) {
        const previous = process.env[envVar];
        process.env[envVar] = nonexistent;
        const client = new AdapterClient({
          command: [process.execPath, script],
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
            delete process.env[envVar];
          } else {
            process.env[envVar] = previous;
          }
        }
      }
    });
  },
);
