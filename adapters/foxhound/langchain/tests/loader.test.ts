// Unit tests for `FoxhoundDatasetLoader` in `@goodfetch/foxhound-langchain`
// (ADRs 0069, 0070 and 0095; spec #611, issue 1523, story:11-1138):
// proves 2-record laziness (sending `$/cancel` immediately after 2 Documents
// over the Scripted engine without hand-written SDK fakes) and authoritative
// provenance non-clobbering when `metadataFields` overlaps provenance keys.
import { connectOver } from "@goodfetch/foxhound/testing";
import { playScript } from "@goodfetch/test-support";
import { describe, expect, it } from "vitest";
import { FoxhoundDatasetLoader } from "../src/index.ts";

describe(
  "FoxhoundDatasetLoader lazy streaming contract (Scripted engine)",
  { tags: ["hermetic"] },
  () => {
    it.for([10, 11])(
      "stops after dataset.page when the reader is caught up at %i",
      { tags: ["adapter:langchain", "story:11-1138"] },
      async (after) => {
        const played = playScript("run/foxhound-loader-caught-up.json");
        await using foxhound = await connectOver(played.transport);
        const loader = new FoxhoundDatasetLoader({
          foxhound,
          runId: "lazy-run",
          dataset: "catalog",
          after,
        });

        expect(await loader.load()).toEqual([]);
        await foxhound.close();
        expect(played.done()).toEqual({ kind: "finished" });
      },
    );

    it(
      "stops at an empty Dataset even without a starting cursor",
      { tags: ["adapter:langchain", "story:11-1138"] },
      async () => {
        const played = playScript("run/foxhound-loader-empty.json");
        await using foxhound = await connectOver(played.transport);
        const loader = new FoxhoundDatasetLoader({
          foxhound,
          runId: "lazy-run",
          dataset: "catalog",
        });

        expect(await loader.load()).toEqual([]);
        await foxhound.close();
        expect(played.done()).toEqual({ kind: "finished" });
      },
    );

    it(
      "follows the Run past the cursor without a page probe or ceiling",
      { tags: ["adapter:langchain", "story:11-1138"] },
      async () => {
        const played = playScript("run/foxhound-loader-follow.json");
        await using foxhound = await connectOver(played.transport);
        const loader = new FoxhoundDatasetLoader({
          foxhound,
          runId: "read-run",
          dataset: "catalog",
          after: 2,
          follow: true,
        });

        expect(await loader.load()).toMatchObject([
          {
            pageContent: "Item 3",
            metadata: { number: 3, committed_at: "2026-03-04T05:06:07.123Z" },
          },
        ]);
        await foxhound.close();
        expect(played.done()).toEqual({ kind: "finished" });
      },
    );

    it(
      "cancels run.records after two Documents and preserves authoritative provenance",
      { tags: ["adapter:langchain", "story:11-1138"] },
      async () => {
        const played = playScript("run/foxhound-loader-lazy.json");
        await using foxhound = await connectOver(played.transport);

        const loader = new FoxhoundDatasetLoader({
          foxhound,
          runId: "lazy-run",
          dataset: "catalog",
          contentField: "body",
          // Deliberately request conflicting provenance keys (`url`, `number`) to prove
          // authoritative Record metadata is never overwritten by `record.value`.
          metadataFields: ["category", "url", "number"],
          follow: false,
        });

        const collected = [];
        for await (const doc of loader.lazyLoad()) {
          collected.push(doc);
          if (collected.length === 2) {
            break;
          }
        }

        await foxhound.close();
        expect(played.done()).toEqual({ kind: "finished" });
        expect(collected).toHaveLength(2);
        expect(collected[0]?.pageContent).toBe("Item 1 body");
        expect(collected[0]?.metadata).toEqual({
          run_id: "lazy-run",
          dataset: "catalog",
          number: 1,
          url: "https://shop.test/item/1",
          request_id: "req-1",
          committed_at: "2026-11-29T00:00:01.000Z",
          category: "cat-1",
        });
        expect(collected[1]?.pageContent).toBe("Item 2 body");
        expect(collected[1]?.metadata["number"]).toBe(2);
        expect(collected[1]?.metadata["category"]).toBe("cat-2");
      },
    );
  },
);
