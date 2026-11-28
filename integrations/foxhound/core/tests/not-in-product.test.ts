// A Foxhound Integration pointed at a Collie engine (ADRs 0087, 0095; spec
// #611, issue 1524): each call announces Product `foxhound` in `hello` (the
// `Goodfetch-Product` header), so a Collie Daemon's HTTP listener refuses it
// with `not_in_product` before any action runs.
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { IntegrationHttpClient, IntegrationToolError } from "../src/index.ts";

describe("a Foxhound Integration on a Collie Daemon", () => {
  test.override({ product: "collie", withDaemon: true, withHttpListener: true });

  test(
    "fails with not_in_product before any action",
    { tags: ["story:11-1145", "error:not_in_product"] },
    async ({ daemon }) => {
      if (daemon.http === undefined || daemon.http_token === undefined) {
        throw new Error("expected Daemon HTTP listener URL and token from goodfetch-test-env");
      }
      const client = new IntegrationHttpClient({ baseUrl: daemon.http, token: daemon.http_token });
      for (const action of [
        () => client.startCrawl({ recipe: "shop-crawl" }),
        () => client.getRecords({ runId: "r_1", dataset: "products", range: { from: 1, to: 10 } }),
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
    },
  );
});
