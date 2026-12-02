// A Foxhound Integration pointed at a Collie engine (ADRs 0087, 0095; spec
// #611, issue 1524): each call announces Product `foxhound` in `hello` (the
// `Goodfetch-Product` header), so a Collie Daemon's HTTP listener refuses it
// with `not_in_product` before any action runs — proven for both
// `@goodfetch/foxhound-integrations-core` and standalone `@goodfetch/n8n-nodes-foxhound`.
import { GoodfetchFoxhound, readFoxhoundErrorMetadata } from "@goodfetch/n8n-nodes-foxhound";
import { test } from "@goodfetch/test-support";
import {
  NodeOperationError,
  type IExecuteFunctions,
  type IHttpRequestOptions,
  type INode,
} from "n8n-workflow";
import { describe, expect } from "vitest";
import { IntegrationHttpClient, IntegrationToolError } from "../src/index.ts";

const N8N_NODE: INode = {
  id: "foxhound-collie-check",
  name: "Goodfetch Foxhound",
  type: "CUSTOM.goodfetchFoxhound",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

async function n8nHttpHelper(req: IHttpRequestOptions): Promise<unknown> {
  const headers: Record<string, string> = {};
  if (req.headers !== undefined) {
    for (const [k, v] of Object.entries(req.headers)) {
      if (typeof v === "string") {
        headers[k] = v;
      }
    }
  }
  const res = await fetch(req.url, {
    method: req.method ?? "POST",
    headers,
    body: JSON.stringify(req.body),
  });
  const text = await res.text();
  let body: unknown = text;
  try {
    body = JSON.parse(text);
  } catch {
    // Keep raw text when not JSON.
  }
  return { statusCode: res.status, body };
}

function makeN8nCtx(
  baseUrl: string,
  token: string,
  params: Record<string, unknown>,
): IExecuteFunctions {
  // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- partial n8n IExecuteFunctions test harness.
  return {
    getInputData: () => [{ json: {} }],
    getNodeParameter: (name: string, _idx: number, fallback?: unknown) =>
      name in params ? params[name] : fallback,
    getCredentials: async () => ({ baseUrl, token, protocolVersion: "0.1" }),
    getNode: () => N8N_NODE,
    continueOnFail: () => false,
    helpers: { httpRequest: n8nHttpHelper },
  } as unknown as IExecuteFunctions;
}

describe("a Foxhound Integration on a Collie Daemon", { tags: ["hermetic"] }, () => {
  test.override({ product: "collie", withDaemon: true, withHttpListener: true });

  test(
    "fails with not_in_product before any action on core client and standalone n8n node",
    { tags: ["story:11-1145", "error:not_in_product"] },
    async ({ daemon }) => {
      if (daemon.http === undefined || daemon.http_token === undefined) {
        throw new Error("expected Daemon HTTP listener URL and token from goodfetch-test-env");
      }
      const client = new IntegrationHttpClient({ baseUrl: daemon.http, token: daemon.http_token });
      for (const action of [
        () => client.startCrawl({ recipe: "shop-crawl" }),
        () => client.getRecords({ runId: "r_1", dataset: "products", range: { from: 1, to: 10 } }),
        () => client.exportDataset({ runId: "r_1", dataset: "products", format: "jsonl" }),
        () => client.getRunProgress("r_1"),
      ]) {
        let caught: unknown;
        try {
          await action();
        } catch (error) {
          caught = error;
        }
        expect(caught).toBeInstanceOf(IntegrationToolError);
        expect(caught instanceof IntegrationToolError ? caught.code : undefined).toBe(
          "not_in_product",
        );
      }

      // Standalone zero-dependency n8n node (`GoodfetchFoxhound`) uses its own HTTP RPC client.
      const n8nNode = new GoodfetchFoxhound();
      for (const params of [
        { resource: "run", operation: "startCrawl", recipe: "shop-crawl" },
        {
          resource: "dataset",
          operation: "getRecords",
          runId: "r_1",
          dataset: "products",
          from: 1,
          to: 10,
        },
        {
          resource: "dataset",
          operation: "exportDataset",
          runId: "r_1",
          dataset: "products",
          format: "jsonl",
        },
        { resource: "run", operation: "getRunProgress", runId: "r_1" },
      ]) {
        let caught: unknown;
        try {
          await n8nNode.execute.call(makeN8nCtx(daemon.http, daemon.http_token, params));
        } catch (error) {
          caught = error;
        }
        expect(caught).toBeInstanceOf(NodeOperationError);
        expect(readFoxhoundErrorMetadata(caught)?.code).toBe("not_in_product");
      }
    },
  );
});
