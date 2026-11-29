// Counted protocol scenarios for the TypeScript SDK (ADR 0071; issue 1415):
// snapshots of requests sent, answers and events received, and their UTF-8
// byte lengths after the shared redactions (`snapshot-filters.json`) on the
// Scripted engine in the Quick suite.
import { playScript, protocolCountsWithBytes, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { connectOver } from "./testing.ts";

describe("Collie TypeScript SDK counted protocol scenarios", () => {
  test("connect and close: hello, one read, close()", { tags: ["story:11-12"] }, async () => {
    const played = playScript("counted/connect-and-close.json");
    const collie = await connectOver(played.transport);
    const explanation = await collie.explainSettings(["timeout.wait"]);
    await collie.close();

    expect(explanation.settings[0]?.key).toBe("timeout.wait");
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchInlineSnapshot(`
        {
          "answers": 2,
          "bytes": {
            "received": 547,
            "sent": 270,
          },
          "events": 0,
          "replies": 0,
          "requests": [
            "hello",
            "config.explain",
          ],
          "served": [],
        }
      `);
  });

  test(
    "drive a page: Run, Session, Page, goto, read text, finish()",
    { tags: ["story:11-12"] },
    async () => {
      const played = playScript("counted/drive-a-page.json");
      const collie = await connectOver(played.transport);
      const run = await collie.start();
      const session = await run.newSession();
      const page = await session.newPage();
      const response = await page.goto("https://2.catalog.test/products/P-1");
      const formats = await page.formats({ text: true });
      const report = await run.finish();
      await collie.close();

      expect(response?.status()).toBe(200);
      expect(formats.text).toBe("Sample Product");
      expect(report.lifecycle).toBe("finished");
      expect(played.done()).toEqual({ kind: "finished" });
      expect(protocolCountsWithBytes(played.messages)).toMatchInlineSnapshot(`
        {
          "answers": 7,
          "bytes": {
            "received": 1166,
            "sent": 706,
          },
          "events": 0,
          "replies": 0,
          "requests": [
            "hello",
            "run.start",
            "run.new_session",
            "session.new_page",
            "page.goto",
            "page.formats",
            "run.finish",
          ],
          "served": [],
        }
      `);
    },
  );
});
