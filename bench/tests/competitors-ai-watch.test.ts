// Integration test (spec #152, issue 183): verifies Crawl4AI, Browser Use,
// ScrapeGraphAI, Skyvern, and changedetection.io published configurations,
// real library execution on extraction, agent (`agent/2`), and watch
// (`schedule/1`) tasks against the Proving ground with the Fake model, and
// explicit refusals when runtimes or SKYVERN_BASE_URL are missing.
import { readFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { fileURLToPath } from "node:url";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { AdapterClient } from "../src/adapter.ts";
import { fetchProvingGroundPage, splitAddress } from "../src/adapter-runtime.ts";
import { loadCampaign } from "../src/campaign.ts";
import { parserOf } from "../src/schema.ts";
import { bench, written } from "./bench.ts";

interface PublishedConfig {
  readonly tool: string;
  readonly version: string;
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

const skyvernTaskRequest = parserOf<{ readonly prompt: string; readonly url?: string }>({
  type: "object",
  required: ["prompt"],
  properties: {
    prompt: { type: "string" },
    url: { type: "string" },
  },
});

const modelChatResponse = parserOf<{
  readonly choices: readonly { readonly message: { readonly content: string } }[];
}>({
  type: "object",
  required: ["choices"],
  properties: {
    choices: {
      type: "array",
      items: {
        type: "object",
        required: ["message"],
        properties: {
          message: {
            type: "object",
            required: ["content"],
            properties: { content: { type: "string" } },
          },
        },
      },
    },
  },
});

async function readConfig(name: string): Promise<PublishedConfig> {
  const path = fileURLToPath(new URL(`../adapters/${name}/configuration.json`, import.meta.url));
  return publishedConfig.parse(JSON.parse(await readFile(path, "utf8")), path);
}

async function readBody(req: IncomingMessage): Promise<string> {
  let raw = "";
  req.setEncoding("utf8");
  for await (const chunk of req) {
    raw += String(chunk);
  }
  return raw;
}

function sendJson(res: ServerResponse, status: number, payload: unknown): void {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(payload));
}

/** Local Skyvern v1 HTTP stand-in implementing `POST /v1/run/tasks` backed by the Proving ground Fake model. */
async function startSkyvernStandIn(provingGroundAddress: string): Promise<{
  readonly baseUrl: string;
  readonly counts: { runTask: number };
  close(): Promise<void>;
}> {
  const { port: pgPort } = splitAddress(provingGroundAddress);
  const counts = { runTask: 0 };
  let nextId = 1;

  const server = createServer((req, res) => {
    void (async () => {
      if (req.method === "POST" && req.url === "/v1/run/tasks") {
        counts.runTask += 1;
        const parsedReq = skyvernTaskRequest.parse(
          JSON.parse(await readBody(req)),
          "POST /v1/run/tasks",
        );
        const targetUrl = parsedReq.url ?? "";
        const page =
          targetUrl.length > 0
            ? (await fetchProvingGroundPage(new URL(targetUrl), provingGroundAddress)).body
            : "";
        const modelBody = JSON.stringify({
          model: "fake-model",
          messages: [{ role: "user", content: `${parsedReq.prompt}\n${page.slice(0, 512)}` }],
        });
        const modelResp = await fetchProvingGroundPage(
          new URL(`http://model.test:${pgPort}/v1/chat/completions`),
          provingGroundAddress,
          {
            method: "POST",
            headers: {
              "content-type": "application/json",
              "content-length": String(Buffer.byteLength(modelBody)),
            },
            body: modelBody,
          },
        );
        if (modelResp.status !== 200) {
          sendJson(res, 502, { error: `fake model status ${modelResp.status}` });
          return;
        }
        const chat = modelChatResponse.parse(JSON.parse(modelResp.body), "fake model response");
        const output: unknown = JSON.parse(chat.choices[0]?.message.content ?? "{}");
        const now = new Date().toISOString();
        const runId = `tsk_${nextId}`;
        nextId += 1;
        sendJson(res, 200, {
          run_id: runId,
          status: "completed",
          output,
          created_at: now,
          modified_at: now,
        });
        return;
      }
      sendJson(res, 404, { error: `unknown route ${req.method} ${req.url}` });
    })().catch((error: unknown) => {
      sendJson(res, 500, { error: error instanceof Error ? error.message : String(error) });
    });
  });

  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  const addr = server.address();
  if (addr === null || typeof addr === "string") {
    throw new Error("skyvern stand-in did not bind a TCP port");
  }
  return {
    baseUrl: `http://127.0.0.1:${addr.port}`,
    counts,
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
      }),
  };
}

describe(
  "AI and change-tracking competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations and runs all 5 adapters verified by the oracle on extraction, agent/2, and schedule/1", async ({
      provingGround,
    }) => {
      for (const name of [
        "crawl4ai",
        "browser-use",
        "scrapegraphai",
        "skyvern",
        "changedetection",
      ]) {
        const config = await readConfig(name);
        expect(config.version.length).toBeGreaterThan(0);
        expect(config.defaults).toEqual({
          filter_list_blocking: false,
          consent_prompt_handling: false,
        });
      }

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-ai-watch.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual([
        "crawl4ai",
        "browser-use",
        "scrapegraphai",
        "skyvern",
        "changedetection",
      ]);

      const skyvernStandIn = await startSkyvernStandIn(provingGround.address);
      try {
        const ran = await bench("competitors-ai-watch.json", provingGround.address, {
          SKYVERN_BASE_URL: skyvernStandIn.baseUrl,
        });
        expect(ran.stderr).toBe("");
        expect(ran.code).toBe(0);

        const { record, attempts } = await written(ran.out);
        expect(record.status).toBe("complete");

        for (const adapterId of ["crawl4ai", "browser-use", "scrapegraphai", "skyvern"]) {
          for (const taskId of ["catalog/2", "agent/2"]) {
            const cellId = `${adapterId}:${taskId}:b0`;
            const statuses = attempts
              .filter((attempt) => attempt.cell_id === cellId)
              .map((attempt) => attempt.status);
            expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
          }
        }

        const watchStatuses = attempts
          .filter((attempt) => attempt.cell_id === "changedetection:schedule/1:b0")
          .map((attempt) => attempt.status);
        expect(watchStatuses).toEqual(["verified", "verified"]);
        expect(skyvernStandIn.counts.runTask).toBeGreaterThanOrEqual(10);

        // Confirm all 4 AI adapters actually called the Proving ground's Fake model
        // across both catalog/2 (2 calls each) and agent/2 (4 time steps x 2 attempts = 8 calls each).
        const callsRes = await fetch(`http://${provingGround.address}/model-calls`);
        expect(callsRes.ok).toBe(true);
        const callsPayload = parserOf<{ readonly calls: readonly unknown[] }>({
          type: "object",
          required: ["calls"],
          properties: { calls: { type: "array" } },
        }).parse(await callsRes.json(), "/model-calls");
        expect(callsPayload.calls.length).toBeGreaterThanOrEqual(40);
      } finally {
        await skyvernStandIn.close();
      }
    });

    test("refuses explicitly when any AI/watch runtime or SKYVERN_BASE_URL is missing", async ({
      provingGround,
    }) => {
      const missing = "/nonexistent/goodfetch-bench-missing";
      const cases = [
        {
          mod: "goodfetch_bench_crawl4ai.adapter",
          envVar: "GOODFETCH_BENCH_CRAWL4AI_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          mod: "goodfetch_bench_browser_use.adapter",
          envVar: "GOODFETCH_BENCH_BROWSER_USE_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          mod: "goodfetch_bench_scrapegraphai.adapter",
          envVar: "GOODFETCH_BENCH_SCRAPEGRAPHAI_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          mod: "goodfetch_bench_skyvern.adapter",
          envVar: "SKYVERN_BASE_URL",
          value: "",
          pattern: /SKYVERN_BASE_URL is not set/,
        },
        {
          mod: "goodfetch_bench_changedetection.adapter",
          envVar: "GOODFETCH_BENCH_CHANGEDETECTION_PYTHON",
          value: missing,
          pattern: /not found/,
        },
      ] as const;

      for (const item of cases) {
        const previous = process.env[item.envVar];
        process.env[item.envVar] = item.value;
        const client = new AdapterClient({
          command: ["uv", "run", "--no-sync", "python", "-B", "-m", item.mod],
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
          ).rejects.toThrow(item.pattern);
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
