// Integration test (spec #152, issue 180): runs the Crawl & Extraction
// competitor adapters (Crawlee JS wrapping xtask/compare-crawlee, Crawlee
// Python, Scrapy wrapping xtask/compare-scrapy, Scrapling, Firecrawl
// self-hosted) against a seeded Proving ground and verifies their published
// configurations and oracle-judged attempts.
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
  readonly compare_side?: string;
  readonly cloud_only_anti_bot_engine?: string;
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
    cloud_only_anti_bot_engine: { type: "string" },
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
  "Crawl and Extraction competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations with ad/tracker and consent defaults and runs all 5 adapters verified by the oracle", async ({
      provingGround,
    }) => {
      const crawleeJs = await readConfig("crawlee-js");
      const crawleePy = await readConfig("crawlee-py");
      const scrapy = await readConfig("scrapy");
      const scrapling = await readConfig("scrapling");
      const firecrawl = await readConfig("firecrawl");

      for (const config of [crawleeJs, crawleePy, scrapy, scrapling, firecrawl]) {
        expect(config.version.length).toBeGreaterThan(0);
        expect(config.defaults).toEqual({
          filter_list_blocking: false,
          consent_prompt_handling: false,
        });
      }
      expect(crawleeJs.compare_side).toBe("xtask/compare-crawlee");
      expect(scrapy.compare_side).toBe("xtask/compare-scrapy");
      expect(firecrawl.cloud_only_anti_bot_engine).toBe("absent");

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-crawl-extract.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual([
        "crawlee-js",
        "crawlee-py",
        "scrapy",
        "scrapling",
        "firecrawl",
      ]);

      const ran = await bench("competitors-crawl-extract.json", provingGround.address);
      expect(ran.stderr).toBe("");
      expect(ran.code).toBe(0);

      const { record, attempts } = await written(ran.out);
      expect(record.status).toBe("complete");

      for (const adapterId of ["crawlee-js", "crawlee-py", "scrapy", "scrapling", "firecrawl"]) {
        for (const taskId of ["catalog/1", "catalog/2"]) {
          const cellId = `${adapterId}:${taskId}:b0`;
          const statuses = attempts
            .filter((attempt) => attempt.cell_id === cellId)
            .map((attempt) => attempt.status);
          expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
        }
      }
    });
  },
);
