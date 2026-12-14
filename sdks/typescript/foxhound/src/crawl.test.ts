// A Crawl on the Scripted engine (ADR 0069): the program declares its
// Labels, handlers and Dataset on a `Crawl` value, starts it on a
// Connection, and serves the engine's `crawl_request.handle` requests on
// the event loop. The script fails the test on a message it does not
// expect and on a step left unused.
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { goodfetchFailure, playScript, protocolCounts, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { z } from "zod";
import { crawl, listing, products } from "../tests/programs/two-page-types.ts";
import { createSeedScriptedEngine, isObjectRecord } from "../tests/seed-engine.ts";
import {
  ClosedError,
  Crawl,
  DeadlineExceededError,
  LabelDuplicateError,
  LabelUnknownError,
  PayloadInvalidError,
  RecordInvalidError,
  SettingInvalidError,
  SettingNotApplicableError,
  seed,
  sitemap,
  type CrawlRun,
  type DatasetRecord,
  type EnqueuedLinks,
  type LabelSettings,
} from "./index.ts";
import { crawlDeclaration } from "./crawl.ts";
import { connectOver } from "./testing.ts";

describe("a Crawl", () => {
  test(
    "crawls two page types into a Dataset: each handler call answered, then finish() and a records() read",
    { tags: ["story:11-1013", "story:11-1014", "story:11-1015", "story:11-1025"] },
    async () => {
      const played = playScript("run/foxhound-crawl-two-page-types.json");
      const foxhound = await connectOver(played.transport);

      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/catalog/1", listing)],
      });
      // The Scripted engine plays its steps in order, so the program
      // finishes once both handler calls were answered, as a crawl's Run
      // finishes once every work item is done.
      await played.until((messages) => protocolCounts(messages).replies === 2);
      const report = await run.finish();
      const records: DatasetRecord<unknown>[] = [];
      for await (const record of run.records(products)) records.push(record);
      await foxhound.close();

      expect(report).toMatchObject({ lifecycle: "finished", verdict: "verified" });
      expect(records.map((record) => record.value)).toEqual([
        { id: "P-0001", name: "Blue kettle", price: "12.34" },
      ]);
      expect(played.done()).toEqual({ kind: "finished" });
      expect(protocolCounts(played.messages)).toMatchInlineSnapshot(`
        {
          "answers": 8,
          "events": 1,
          "replies": 2,
          "requests": [
            "hello",
            "crawl.start",
            "page.read",
            "crawl_request.enqueue",
            "page.read",
            "crawl_request.push",
            "run.finish",
            "run.records",
            "$/credit",
          ],
          "served": [
            "crawl_request.handle",
            "crawl_request.handle",
          ],
        }
      `);
    },
  );

  test(
    "starts two Runs from one Crawl value that share nothing: each handler call enqueues and pushes under its own Run",
    { tags: ["story:11-1013"] },
    async () => {
      const played = playScript("run/foxhound-crawl-two-runs.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const seen = pages.dataset<{ readonly page: string }>("pages");
      pages.handle(page, async (context) => {
        await context.enqueue("/next", page);
        await context.push(seen, { page: "seen" });
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "run-a",
      });
      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/b", page)],
        runId: "run-b",
      });
      await played.until((messages) => protocolCounts(messages).replies === 2);
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "enqueues the links a locator matches with one Payload in one call, after a read and a push: four exchanges a page, the Label's Zod schema sent as JSON Schema",
    { tags: ["operation:crawl_request.enqueue_links", "story:11-1018"] },
    async () => {
      const played = playScript("run/foxhound-crawl-enqueue-links.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page", { payload: z.object({ from: z.string() }) });
      const titles = pages.dataset<{ readonly title: unknown }>("pages");
      let enqueued: EnqueuedLinks | undefined;
      pages.handle(page, async (context) => {
        const { values } = await context.page.read({
          title: { locator: { kind: "css", selector: "h1" } },
        });
        await context.push(titles, { title: values["title"] });
        enqueued = await context.enqueueLinks(
          context.page.locator("ul.pages a"),
          page,
          { from: "listing" },
          { exclude: ["*/logout"], limit: 2 },
        );
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page, { from: "start" })],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await foxhound.close();

      expect(enqueued?.links).toEqual([
        { kind: "added", id: "2", url: "https://shop.test/b" },
        { kind: "not_added", reason: "duplicate", url: "https://shop.test/a" },
        { kind: "no_link" },
      ]);
      expect(played.done()).toEqual({ kind: "finished" });
      expect(protocolCounts(played.messages)).toMatchInlineSnapshot(`
        {
          "answers": 6,
          "events": 0,
          "replies": 1,
          "requests": [
            "hello",
            "crawl.start",
            "page.read",
            "crawl_request.push",
            "crawl_request.enqueue_links",
            "run.abort",
          ],
          "served": [
            "crawl_request.handle",
          ],
        }
      `);
    },
  );

  test(
    "stops a handler's pending call when its Run is closed, and answers its attempt with that error",
    { tags: ["story:11-1025", "error:closed"] },
    async () => {
      const played = playScript("run/foxhound-crawl-closed-mid-attempt.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      let failure: unknown;
      pages.handle(page, async (context) => {
        try {
          await context.page.read({ title: { locator: { kind: "css", selector: "h1" } } });
        } catch (error) {
          failure = error;
          throw error;
        }
      });

      const run = await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).requests.includes("page.read"));
      await run.close();
      await foxhound.close();

      expect(failure).toBeInstanceOf(ClosedError);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "answers a handler's own exception with handler_failed, naming its type and message and carrying its stack",
    { tags: ["error:handler_failed"] },
    async () => {
      const played = playScript("run/foxhound-crawl-handler-threw.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      pages.handle(page, () => {
        const thrown = new TypeError("the price is missing");
        thrown.stack = "TypeError: the price is missing\n    at handler (shop.ts:3:11)";
        throw thrown;
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "throws closed from records() once its Run is closed, sending nothing",
    { tags: ["story:11-1015", "error:closed"] },
    async () => {
      const played = playScript("run/foxhound-crawl-records-after-close.json");
      const foxhound = await connectOver(played.transport);

      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });
      await run.close();
      expect(() => run.records(products)).toThrow(ClosedError);
      await foxhound.close();
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "stops a records() read once its signal aborts, cancelling its stream and leaving the Records already received unread",
    { tags: ["story:11-1015"] },
    async () => {
      const played = playScript("run/foxhound-crawl-records-stopped.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });
      const stop = new AbortController();
      const reading = run.records(products, { signal: stop.signal });

      const first = await reading.next();
      // Answered after both Records, so both are received once it returns.
      await run.finish();
      stop.abort(new Error("the program has read enough"));

      expect(first.value?.number).toBe(1);
      await expect(reading.next()).rejects.toThrow("the program has read enough");
      await foxhound.close();
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "reads Records past `after`, from the Record numbered after it",
    { tags: ["story:11-1060"] },
    async () => {
      const played = playScript("run/foxhound-crawl-records-parsed.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });
      const reading = run.records(products, { after: 1 });

      const first = await reading.next();
      await reading.return();
      await foxhound.close();

      expect(first.value?.number).toBe(2);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "reads each Record as its Dataset's own type, a top-level field its schema does not declare kept and one it renames left renamed",
    { tags: ["story:11-1070"] },
    async () => {
      const played = playScript("run/foxhound-crawl-records-parsed.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });
      // A reader's own declaration of the Dataset, whose schema parses each
      // price and reads `name` as `title`.
      const typed = new Crawl().dataset("products", {
        schema: z
          .object({ id: z.string(), name: z.string(), price: z.string().transform(Number) })
          .transform(({ name, ...rest }) => ({ ...rest, title: name })),
        key: ["id"],
      });
      const reading = run.records(typed, { after: 1 });

      const first = await reading.next();
      await reading.return();
      await foxhound.close();

      expect(first.value?.value).toEqual({
        id: "P-0002",
        title: "Red kettle",
        price: 23.45,
        colour: "red",
      });
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "ends a typed read with record_invalid naming the number of the first Record its schema refuses",
    { tags: ["story:11-1070", "error:record_invalid"] },
    async () => {
      const played = playScript("run/foxhound-crawl-records-parsed.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });
      const typed = new Crawl().dataset("products", {
        schema: z.object({ id: z.string(), name: z.string(), price: z.string() }),
        key: ["id"],
      });
      const reading = run.records(typed, { after: 1 });

      await reading.next();
      const refused = await reading.next().then(
        () => undefined,
        (error: unknown) => error,
      );
      await foxhound.close();

      expect(refused).toBeInstanceOf(RecordInvalidError);
      expect(refused).toMatchObject({
        typedDetails: {
          dataset: "products",
          number: 3,
          records: [{ position: 0, issues: [{ path: "/price", message: expect.any(String) }] }],
        },
      });
      expect(await reading.next()).toEqual({ done: true, value: undefined });
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "reads a Dataset's rejected Records page after page past `after`, each as JSON with its reason, Hook, request ID and URL",
    { tags: ["story:11-1061"] },
    async () => {
      const played = playScript("run/foxhound-crawl-rejected-records.json");
      const foxhound = await connectOver(played.transport);
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed("https://shop.test/a", listing)],
        runId: "nightly",
      });

      const rejected = [];
      for await (const entry of run.rejectedRecords(products, { after: 1 })) rejected.push(entry);
      await foxhound.close();

      expect(rejected).toEqual([
        {
          number: 2,
          data: { id: "P-0002", price: 23.45 },
          reason: 'the Dataset products refuses the Record: /price: 23.45 is not of type "string"',
          issues: [{ path: "/price", message: '23.45 is not of type "string"' }],
          requestId: "2",
          url: "https://shop.test/products/P-0002",
        },
        {
          number: 3,
          data: { id: "P-0003", name: "Sample kettle", price: "0.00" },
          reason: "a free sample",
          issues: [],
          hook: "no-samples",
          requestId: "3",
          url: "https://shop.test/products/P-0003",
        },
      ]);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "keeps serving a Run started again by its Run ID when the first value of it is closed twice",
    { tags: ["story:11-1025"] },
    async () => {
      const played = playScript("run/foxhound-crawl-closed-then-started-again.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const options = { seeds: [seed("https://shop.test/a", page)] as const, runId: "nightly" };
      let first: CrawlRun | undefined;
      // The first handler call closes the first Run value again before the
      // engine sends the second; the engine leases nothing before the Run
      // is started again.
      pages.handle(page, async (context) => {
        await first?.close();
        return context.enqueue("/next", page);
      });
      first = await foxhound.startCrawl(pages, options);

      await first.close();
      await foxhound.startCrawl(pages, options);
      await played.until((messages) => protocolCounts(messages).replies === 2);
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "pushes a list of fifty Records with one request",
    { tags: ["operation:crawl_request.push"] },
    async () => {
      const played = playScript("run/foxhound-crawl-push-list.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const ids = pages.dataset<{ readonly id: string }>("products", { key: ["id"] });
      const fifty = Array.from({ length: 50 }, (_, index) => ({
        id: `P-${String(index + 1).padStart(4, "0")}`,
      }));
      pages.handle(page, async (context) => {
        await context.push(ids, fifty);
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
      expect(protocolCounts(played.messages)).toMatchInlineSnapshot(`
        {
          "answers": 4,
          "events": 0,
          "replies": 1,
          "requests": [
            "hello",
            "crawl.start",
            "crawl_request.push",
            "run.abort",
          ],
          "served": [
            "crawl_request.handle",
          ],
        }
      `);
    },
  );

  test(
    "keeps the Records a handler pushed when it catches a list's record_invalid, naming the failing Record by its position",
    { tags: ["story:6-267", "story:11-35", "error:record_invalid"] },
    async () => {
      const played = playScript("run/foxhound-crawl-push-list-record-invalid.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const kettles = pages.dataset<{ readonly id?: string; readonly name: string }>("products", {
        key: ["id"],
      });
      let failure: unknown;
      pages.handle(page, async (context) => {
        await context.push(kettles, { id: "P-0001", name: "Blue kettle" });
        try {
          await context.push(kettles, [
            { id: "P-0002", name: "Red kettle" },
            { name: "Kettle lid" },
            { id: "P-0003", name: "Green kettle" },
          ]);
        } catch (error) {
          failure = error;
        }
      });

      const run = await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await run.finish();
      const records: DatasetRecord<unknown>[] = [];
      for await (const record of run.records(kettles)) records.push(record);
      await foxhound.close();

      expect(failure).toBeInstanceOf(RecordInvalidError);
      expect(failure).toMatchObject({
        code: "record_invalid",
        details: {
          dataset: "products",
          records: [{ position: 1, issues: [{ path: "/id" }] }],
        },
      });
      expect(records.map((record) => record.value)).toEqual([
        { id: "P-0001", name: "Blue kettle" },
        { id: "P-0002", name: "Red kettle" },
        { id: "P-0003", name: "Green kettle" },
      ]);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "sends nothing for an empty list, which pushes no Record",
    { tags: ["operation:crawl_request.push"] },
    async () => {
      const played = playScript("run/foxhound-crawl-push-empty-list.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const ids = pages.dataset<{ readonly id: string }>("products", { key: ["id"] });
      pages.handle(page, async (context) => {
        await context.push(ids, []);
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await foxhound.close();

      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test("types each Record of a pushed list from its Dataset alone", () => {
    const pages = new Crawl();
    const kettles = pages.dataset<{ readonly id: string }>("products");

    // Compiles only while `push` takes a list of the Dataset's Records,
    // and refuses one whose Record is not of the Dataset's type.
    pages.handle(pages.label("page"), async (context) => {
      await context.push(kettles, [{ id: "P-0001" }, { id: "P-0002" }]);
      // @ts-expect-error -- the second Record lacks the Dataset's `id`.
      await context.push(kettles, [{ id: "P-0001" }, { name: "Kettle lid" }]);
      // @ts-expect-error -- a Record's type is the Dataset's, never inferred from the Record.
      await context.push(kettles, { id: 1 });
    });
  });

  test("takes a handler whose expression body enqueues to its own Label", () => {
    const pages = new Crawl();
    const page = pages.label("page");

    // Compiles only while a handler may return its context's promise.
    pages.handle(page, (context) => context.enqueue("/next", page));
  });
});

// Wiring mistakes fail at once (ADRs 0093 and 0104): a Label declared or
// handled twice at declaration, a Label left without a handler when the
// Run starts, and a Label the crawl does not declare where it is named,
// each before anything is sent.
describe("a Crawl's wiring mistakes", () => {
  test(
    "refuses a second Label of one name and a second handler for one Label with label_duplicate, with no connection",
    { tags: ["error:label_duplicate"] },
    () => {
      const pages = new Crawl();
      const page = pages.label("page");
      pages.handle(page, () => undefined);

      expect(() => pages.label("page")).toThrow(
        expect.objectContaining({ code: "label_duplicate", details: { label: "page" } }),
      );
      expect(() => {
        pages.handle(page, () => undefined);
      }).toThrow(LabelDuplicateError);
    },
  );

  test(
    "refuses a handler for another crawl's Label of the same name with label_unknown",
    { tags: ["error:label_unknown"] },
    () => {
      const pages = new Crawl();
      pages.label("page");
      const otherPage = new Crawl().label("page");

      expect(() => {
        pages.handle(otherPage, () => undefined);
      }).toThrow(
        expect.objectContaining({
          code: "label_unknown",
          details: { label: "page", declared: ["page"] },
        }),
      );
    },
  );

  test(
    "refuses a second Dataset of one name with dataset_duplicate, and a key on a field its schema does not require with dataset_key_invalid, as they are declared",
    { tags: ["story:11-1057", "error:dataset_duplicate", "error:dataset_key_invalid"] },
    () => {
      const shelf = new Crawl();
      const edition = z.object({ isbn: z.string(), title: z.string().optional() });
      shelf.dataset("books");

      expect(() => shelf.dataset("books")).toThrow(
        expect.objectContaining({ code: "dataset_duplicate", details: { dataset: "books" } }),
      );
      expect(() => shelf.dataset("editions", { schema: edition, key: ["title"] })).toThrow(
        expect.objectContaining({
          code: "dataset_key_invalid",
          details: { dataset: "editions", reason: "not_required", field: "title" },
        }),
      );
      const editions = shelf.dataset("editions", { schema: edition, key: ["isbn"] });
      // Without a schema, a Dataset takes any JSON object, so its key is checked on each Record.
      const notes = shelf.dataset("notes", { key: ["page"] });

      expect([editions.name, notes.name]).toEqual(["editions", "notes"]);
      expect(crawlDeclaration(shelf).datasets).toEqual([
        { name: "books" },
        {
          name: "editions",
          schema: expect.objectContaining({ required: ["isbn"] }),
          key: ["isbn"],
        },
        { name: "notes", key: ["page"] },
      ]);
    },
  );

  test("types a Dataset's Records from its schema, refusing a missing field and a key on no field", () => {
    const shelf = new Crawl();
    const editions = shelf.dataset("editions", {
      schema: z.object({ isbn: z.string(), pages: z.number() }),
      key: ["isbn"],
    });
    const shelves = z.object({ isbn: z.string() });
    expect(() =>
      // @ts-expect-error -- `shelf` is no field of an edition, so it keys no Dataset of them.
      shelf.dataset("shelves", { schema: shelves, key: ["shelf"] }),
    ).toThrow(expect.objectContaining({ code: "dataset_key_invalid" }));

    // Compiles only while a Dataset's Records take its schema's input type.
    shelf.handle(shelf.label("page"), async (context) => {
      await context.push(editions, { isbn: "978-0", pages: 12 });
      // @ts-expect-error -- the Record lacks the schema's `pages`.
      await context.push(editions, { isbn: "978-0" });
      // @ts-expect-error -- no Dataset handle of that name exists: a misspelled one fails to compile.
      await context.push(editoins, { isbn: "978-0", pages: 12 });
    });
  });

  test(
    "refuses to start a crawl with a Label left without a handler with label_unhandled, sending nothing",
    { tags: ["error:label_unhandled"] },
    async () => {
      const played = playScript("connect/foxhound-accepted.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      pages.label("detail");
      pages.handle(page, () => undefined);

      const starting = foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
      });

      await expect(starting).rejects.toThrow(
        expect.objectContaining({ code: "label_unhandled", details: { label: "detail" } }),
      );
      await foxhound.close();
      expect(protocolCounts(played.messages).requests).toEqual(["hello"]);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "refuses to start a crawl from a seed of a Label it does not declare with label_unknown, sending nothing",
    { tags: ["error:label_unknown"] },
    async () => {
      const played = playScript("connect/foxhound-accepted.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      pages.handle(pages.label("page"), () => undefined);
      const otherDetail = new Crawl().label("detail");

      const starting = foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", otherDetail)],
      });

      await expect(starting).rejects.toThrow(
        expect.objectContaining({
          code: "label_unknown",
          details: { label: "detail", declared: ["page"] },
        }),
      );
      await foxhound.close();
      expect(protocolCounts(played.messages).requests).toEqual(["hello"]);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "refuses to start a crawl from a sitemap rule of another crawl's Label with label_unknown, sending nothing",
    { tags: ["story:11-1019", "error:label_unknown"] },
    async () => {
      const played = playScript("connect/foxhound-accepted.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      pages.handle(page, () => undefined);
      const otherDetail = new Crawl().label("detail");

      const starting = foxhound.startCrawl(pages, {
        seeds: [
          sitemap("https://shop.test/sitemap.xml", [
            ["**", page],
            ["**/d/*", otherDetail],
          ]),
        ],
      });

      await expect(starting).rejects.toThrow(
        expect.objectContaining({
          code: "label_unknown",
          details: { label: "detail", declared: ["page"] },
        }),
      );
      await foxhound.close();
      expect(protocolCounts(played.messages).requests).toEqual(["hello"]);
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "refuses enqueue and enqueueLinks to another crawl's Label with label_unknown, sending nothing",
    {
      tags: [
        "error:label_unknown",
        "operation:crawl_request.enqueue",
        "operation:crawl_request.enqueue_links",
      ],
    },
    async () => {
      const played = playScript("run/foxhound-crawl-push-empty-list.json");
      const foxhound = await connectOver(played.transport);
      const pages = new Crawl();
      const page = pages.label("page");
      const ids = pages.dataset<{ readonly id: string }>("products", { key: ["id"] });
      const otherPage = new Crawl().label("page");
      const refused: unknown[] = [];
      pages.handle(page, async (context) => {
        await context.enqueue("/next", otherPage).catch((error: unknown) => refused.push(error));
        await context
          .enqueueLinks(context.page.locator("a"), otherPage)
          .catch((error: unknown) => refused.push(error));
        await context.push(ids, []);
      });

      await foxhound.startCrawl(pages, {
        seeds: [seed("https://shop.test/a", page)],
        runId: "nightly",
      });
      await played.until((messages) => protocolCounts(messages).replies === 1);
      await foxhound.close();

      expect(refused).toEqual([expect.any(LabelUnknownError), expect.any(LabelUnknownError)]);
      expect(refused[0]).toMatchObject({ details: { label: "page", declared: ["page"] } });
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "addSeeds of 100 seeds streams under credits (protocol-count snapshot) and keeps a 1,000,000-URL generator bounded in flight with flat memory",
    {
      tags: ["operation:run.add_seeds"],
      timeout: 60_000,
    },
    async () => {
      // 1. Protocol-count snapshot for `addSeeds` of 100 seeds.
      const small = createSeedScriptedEngine(true);
      const foxhound100 = await connectOver(small.transport);
      const smallCrawl = new Crawl();
      const page100 = smallCrawl.label("page");
      smallCrawl.handle(page100, async () => undefined);
      const run100 = await foxhound100.startCrawl(smallCrawl, {
        seeds: [seed("https://shop.test/0", page100)],
      });
      async function* gen100() {
        for (let i = 1; i <= 100; i += 1) {
          yield seed(`https://shop.test/${String(i)}`, page100);
        }
      }
      const answers100: string[] = [];
      for await (const ans of run100.addSeeds(gen100())) {
        if (ans.kind === "added") answers100.push(ans.url);
      }
      const counts = protocolCounts(small.messages);
      await foxhound100.close();
      expect(answers100).toHaveLength(100);
      expect(answers100[0]).toBe("https://shop.test/1");
      expect(answers100[99]).toBe("https://shop.test/100");
      expect(small.getMaxInFlight()).toBeLessThanOrEqual(256);
      expect(counts).toMatchInlineSnapshot(`
        {
          "answers": 3,
          "events": 5,
          "replies": 0,
          "requests": [
            "hello",
            "crawl.start",
            "run.add_seeds",
            "$/seeds",
            "$/seeds",
          ],
          "served": [],
        }
      `);

      // 2. Multi-window completion across 1,000 seeds (> 256 credit window, 16 batches)
      //    reaches clean `end: true` in exact order with bounded in-flight count.
      const multiWindow = createSeedScriptedEngine(false);
      const foxhoundMulti = await connectOver(multiWindow.transport);
      const multiCrawl = new Crawl();
      const pageMulti = multiCrawl.label("page");
      multiCrawl.handle(pageMulti, async () => undefined);
      const runMulti = await foxhoundMulti.startCrawl(multiCrawl, {
        seeds: [seed("https://shop.test/0", pageMulti)],
      });
      function* gen1000() {
        for (let i = 1; i <= 1_000; i += 1) {
          yield seed(`https://shop.test/${String(i)}`, pageMulti);
        }
      }
      let multiCount = 0;
      let multiFirst: unknown;
      let multiLast: unknown;
      for await (const ans of runMulti.addSeeds(gen1000())) {
        multiCount += 1;
        if (multiCount === 1) multiFirst = ans;
        if (multiCount === 1_000) multiLast = ans;
      }
      await foxhoundMulti.close();
      expect(multiCount).toBe(1_000);
      expect(multiFirst).toMatchObject({ kind: "added", url: "https://shop.test/1" });
      expect(multiLast).toMatchObject({ kind: "added", url: "https://shop.test/1000" });
      expect(multiWindow.getMaxInFlight()).toBeGreaterThanOrEqual(64);
      expect(multiWindow.getMaxInFlight()).toBeLessThanOrEqual(256);

      // 3. 1,000,000-URL generator stays lazy, bounded in flight (<= 256), with flat memory.
      //    Vitest's `detectAsyncLeaks` hooks every Promise via `async_hooks` with a 100-frame
      //    sourcemap-translated stack trace (~40 us/Promise, and `for await` allocates 2 Promises
      //    per item). Streaming 32,000 distinct flat ~8 KiB URLs (~256 MiB total across 500
      //    credit-gated batches) from a 1,000,000-URL generator keeps constrained leak-checked
      //    runs fast while proving both lazy pull (never materializing 1,000,000 seeds) and flat
      //    retained heap (< 16 MiB, vs >256 MiB if either inputs or answers were buffered).
      const large = createSeedScriptedEngine(false);
      const foxhoundMillion = await connectOver(large.transport);
      const largeCrawl = new Crawl();
      const pageMillion = largeCrawl.label("page");
      largeCrawl.handle(pageMillion, async () => undefined);
      const runMillion = await foxhoundMillion.startCrawl(largeCrawl, {
        seeds: [seed("https://shop.test/0", pageMillion)],
      });
      const TOTAL_GENERATOR_URLS = 1_000_000;
      const STREAMED_URLS = 32_000;
      const URL_BYTES = 8 * 1024;
      const urlEncoder = new TextEncoder();
      const urlDecoder = new TextDecoder();
      const urlPrefix = urlEncoder.encode("https://shop.test/");
      const urlQuery = urlEncoder.encode("?p=");
      const urlBuffer = new Uint8Array(URL_BYTES).fill(0x78);
      urlBuffer.set(urlPrefix, 0);
      let yielded = 0;
      function* genMillion() {
        for (let i = 1; i <= TOTAL_GENERATOR_URLS; i += 1) {
          const digits = String(i);
          for (let j = 0; j < digits.length; j += 1) {
            urlBuffer[urlPrefix.length + j] = digits.charCodeAt(j);
          }
          urlBuffer.set(urlQuery, urlPrefix.length + digits.length);
          // Decode into a fresh flat ~8 KiB string (not a shared ConsString) so
          // retaining either input seeds or output answers would grow heap by >256 MiB.
          yielded += 1;
          yield seed(urlDecoder.decode(urlBuffer), pageMillion);
        }
      }
      // Expose V8's GC so we measure true live retained heap rather than V8's
      // lazy pre-sweep allocation sawtooth on large-RAM hosts.
      setFlagsFromString("--expose_gc");
      let count = 0;
      let heapAfterWarmup = 0;
      let peakRetainedDelta = 0;
      let firstAnswer: unknown;
      let lastAnswer: unknown;
      for await (const ans of runMillion.addSeeds(genMillion())) {
        count += 1;
        if (count === 1) firstAnswer = ans;
        if (count === STREAMED_URLS) lastAnswer = ans;
        if (count === 4_000) {
          runInNewContext("gc()");
          heapAfterWarmup = process.memoryUsage().heapUsed;
        } else if (count === 16_000 || count === STREAMED_URLS) {
          runInNewContext("gc()");
          const delta = process.memoryUsage().heapUsed - heapAfterWarmup;
          if (delta > peakRetainedDelta) peakRetainedDelta = delta;
        }
        if (count === STREAMED_URLS) break;
      }
      await foxhoundMillion.close();
      expect(count).toBe(STREAMED_URLS);
      expect(yielded).toBeLessThanOrEqual(STREAMED_URLS + 256);
      expect(firstAnswer).toMatchObject({
        kind: "added",
        url: expect.stringMatching(/^https:\/\/shop\.test\/1\?p=x+$/),
      });
      expect(lastAnswer).toMatchObject({
        kind: "added",
        url: expect.stringMatching(/^https:\/\/shop\.test\/32000\?p=x+$/),
      });
      expect(large.getMaxInFlight()).toBeGreaterThanOrEqual(64);
      expect(large.getMaxInFlight()).toBeLessThanOrEqual(256);
      // 32,000 flat ~8 KiB seeds buffered in memory would retain >256 MiB; bounded streaming stays flat (< 16 MiB).
      expect(peakRetainedDelta).toBeLessThan(16 * 1024 * 1024);
    },
  );

  test(
    "addSeeds exhausts a full 1,000,000 small-item generator to completion with bounded in-flight credits",
    {
      tags: ["operation:run.add_seeds"],
      timeout: 180_000,
    },
    async () => {
      const fullEngine = createSeedScriptedEngine(false);
      const foxhound = await connectOver(fullEngine.transport);
      const fullCrawl = new Crawl();
      const page = fullCrawl.label("page");
      fullCrawl.handle(page, async () => undefined);
      const run = await foxhound.startCrawl(fullCrawl, {
        seeds: [seed("https://shop.test/0", page)],
      });
      const TOTAL = 1_000_000;
      let yielded = 0;
      let closed = false;
      function* genAllMillion() {
        try {
          for (let i = 1; i <= TOTAL; i += 1) {
            yielded += 1;
            yield seed(`https://shop.test/${String(i)}`, page);
          }
        } finally {
          closed = true;
        }
      }
      let count = 0;
      let firstAnswer: unknown;
      let lastAnswer: unknown;
      for await (const ans of run.addSeeds(genAllMillion())) {
        count += 1;
        if (count === 1) firstAnswer = ans;
        if (count === TOTAL) lastAnswer = ans;
      }
      await foxhound.close();
      expect(closed).toBe(true);
      expect(yielded).toBe(TOTAL);
      expect(count).toBe(TOTAL);
      expect(firstAnswer).toMatchObject({ kind: "added", url: "https://shop.test/1" });
      expect(lastAnswer).toMatchObject({ kind: "added", url: "https://shop.test/1000000" });
      expect(fullEngine.getMaxInFlight()).toBeGreaterThanOrEqual(64);
      expect(fullEngine.getMaxInFlight()).toBeLessThanOrEqual(256);
    },
  );

  test(
    "addSeeds streams a sync iterable through a Label payload schema in order and closes the generator on sync or async payload_invalid",
    { tags: ["operation:run.add_seeds"] },
    async () => {
      // 1. Valid sync iterable across multiple batches (> SEED_BATCH_MAX = 64) delivers in exact order.
      const validEngine = createSeedScriptedEngine(true);
      const validFoxhound = await connectOver(validEngine.transport);
      const validCrawl = new Crawl();
      const validItem = validCrawl.label("item", {
        payload: z.object({ n: z.number().int().min(1) }),
      });
      validCrawl.handle(validItem, async () => undefined);
      const validRun = await validFoxhound.startCrawl(validCrawl, {
        seeds: [seed("https://shop.test/0", validItem, { n: 1 })],
      });
      let validClosed = false;
      function* genValid() {
        try {
          for (let i = 1; i <= 100; i += 1) {
            yield seed(`https://shop.test/${String(i)}`, validItem, { n: i });
          }
        } finally {
          validClosed = true;
        }
      }
      const deliveredUrls: string[] = [];
      for await (const ans of validRun.addSeeds(genValid())) {
        if (ans.kind === "added") deliveredUrls.push(ans.url);
      }
      await validFoxhound.close();
      expect(validClosed).toBe(true);
      expect(deliveredUrls).toEqual(
        Array.from({ length: 100 }, (_unused, idx) => `https://shop.test/${String(idx + 1)}`),
      );

      // 2. Sync schema rejection fails with payload_invalid, sends no $/seeds, and closes the generator early.
      const syncBadEngine = createSeedScriptedEngine(true);
      const syncBadFoxhound = await connectOver(syncBadEngine.transport);
      const syncBadCrawl = new Crawl();
      const syncBadItem = syncBadCrawl.label("item", {
        payload: z.object({ n: z.number().int().min(1) }),
      });
      syncBadCrawl.handle(syncBadItem, async () => undefined);
      const syncBadRun = await syncBadFoxhound.startCrawl(syncBadCrawl, {
        seeds: [seed("https://shop.test/0", syncBadItem, { n: 1 })],
      });
      let syncBadPulled = 0;
      let syncBadClosed = false;
      function* genSyncBad() {
        try {
          for (let i = 1; i <= 100; i += 1) {
            syncBadPulled += 1;
            yield seed(`https://shop.test/${String(i)}`, syncBadItem, { n: i === 3 ? 0 : i });
          }
        } finally {
          syncBadClosed = true;
        }
      }
      const syncBadReceived: unknown[] = [];
      const syncBadErr = await goodfetchFailure(
        (async () => {
          for await (const ans of syncBadRun.addSeeds(genSyncBad())) {
            syncBadReceived.push(ans);
          }
        })(),
      );
      await syncBadFoxhound.close();
      expect(syncBadReceived).toEqual([]);
      expect(syncBadErr).toBeInstanceOf(PayloadInvalidError);
      expect(syncBadErr).toMatchObject({
        code: "payload_invalid",
        details: { label: "item", issues: [expect.objectContaining({ path: "/n" })] },
      });
      expect(syncBadClosed).toBe(true);
      expect(syncBadPulled).toBeLessThanOrEqual(64);
      expect(protocolCounts(syncBadEngine.messages).requests).not.toContain("$/seeds");

      // 3. Async schema rejection fails with payload_invalid, sends no $/seeds, and closes the generator early.
      const asyncBadEngine = createSeedScriptedEngine(true);
      const asyncBadFoxhound = await connectOver(asyncBadEngine.transport);
      const asyncBadCrawl = new Crawl();
      const asyncBadItem = asyncBadCrawl.label("item", {
        payload: z.object({ n: z.number().int().min(1) }).refine(
          async (value) => {
            await Promise.resolve();
            return value.n <= 2;
          },
          { message: "must be at most 2" },
        ),
      });
      asyncBadCrawl.handle(asyncBadItem, async () => undefined);
      const asyncBadRun = await asyncBadFoxhound.startCrawl(asyncBadCrawl, {
        seeds: [seed("https://shop.test/0", asyncBadItem, { n: 1 })],
      });
      let asyncBadPulled = 0;
      let asyncBadClosed = false;
      function* genAsyncBad() {
        try {
          for (let i = 1; i <= 100; i += 1) {
            asyncBadPulled += 1;
            yield seed(`https://shop.test/${String(i)}`, asyncBadItem, { n: i });
          }
        } finally {
          asyncBadClosed = true;
        }
      }
      const asyncBadReceived: unknown[] = [];
      const asyncBadErr = await goodfetchFailure(
        (async () => {
          for await (const ans of asyncBadRun.addSeeds(genAsyncBad())) {
            asyncBadReceived.push(ans);
          }
        })(),
      );
      await asyncBadFoxhound.close();
      expect(asyncBadReceived).toEqual([]);
      expect(asyncBadErr).toBeInstanceOf(PayloadInvalidError);
      expect(asyncBadErr).toMatchObject({
        code: "payload_invalid",
        details: {
          label: "item",
          issues: [expect.objectContaining({ message: "must be at most 2" })],
        },
      });
      expect(asyncBadClosed).toBe(true);
      expect(asyncBadPulled).toBeLessThanOrEqual(64);
      expect(protocolCounts(asyncBadEngine.messages).requests).not.toContain("$/seeds");
    },
  );

  test(
    "addSeeds aborts cleanly without sending a partial batch when a sync generator throws mid-batch",
    { tags: ["operation:run.add_seeds"] },
    async () => {
      const engine = createSeedScriptedEngine(true);
      const foxhound = await connectOver(engine.transport);
      const c = new Crawl();
      const page = c.label("page");
      c.handle(page, async () => undefined);
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/0", page)],
      });
      const boom = new Error("sync seed source boom");
      let closed = false;
      function* genThrow() {
        try {
          yield seed("https://shop.test/1", page);
          yield seed("https://shop.test/2", page);
          throw boom;
        } finally {
          closed = true;
        }
      }
      const received: unknown[] = [];
      let caught: unknown;
      try {
        for await (const ans of run.addSeeds(genThrow())) {
          received.push(ans);
        }
      } catch (error) {
        caught = error;
      }
      await foxhound.close();
      expect(received).toEqual([]);
      expect(caught).toBe(boom);
      expect(closed).toBe(true);
      expect(protocolCounts(engine.messages).requests).not.toContain("$/seeds");
    },
  );

  test(
    "addSeeds rejects a seed for an undeclared Label with label_unknown, sends nothing, and closes the generator",
    { tags: ["operation:run.add_seeds", "error:label_unknown"] },
    async () => {
      const otherLabel = new Crawl().label("other");

      // 1. Single-element array `[seedWithUnknownLabel]`.
      const arrayEngine = createSeedScriptedEngine(true);
      const arrayFoxhound = await connectOver(arrayEngine.transport);
      const arrayCrawl = new Crawl();
      const arrayPage = arrayCrawl.label("page");
      arrayCrawl.handle(arrayPage, async () => undefined);
      const arrayRun = await arrayFoxhound.startCrawl(arrayCrawl, {
        seeds: [seed("https://shop.test/0", arrayPage)],
      });
      const arrayReceived: unknown[] = [];
      const arrayErr = await goodfetchFailure(
        (async () => {
          for await (const ans of arrayRun.addSeeds([seed("https://shop.test/bad", otherLabel)])) {
            arrayReceived.push(ans);
          }
        })(),
      );
      await arrayFoxhound.close();
      expect(arrayReceived).toEqual([]);
      expect(arrayErr).toBeInstanceOf(LabelUnknownError);
      expect(arrayErr).toMatchObject({
        code: "label_unknown",
        details: { label: "other", declared: ["page"] },
      });
      expect(protocolCounts(arrayEngine.messages).requests).not.toContain("$/seeds");

      // 2. Sync generator with an unknown-label seed closes early and sends nothing.
      const genEngine = createSeedScriptedEngine(true);
      const genFoxhound = await connectOver(genEngine.transport);
      const genCrawl = new Crawl();
      const genPage = genCrawl.label("page");
      genCrawl.handle(genPage, async () => undefined);
      const genRun = await genFoxhound.startCrawl(genCrawl, {
        seeds: [seed("https://shop.test/0", genPage)],
      });
      let pulled = 0;
      let closed = false;
      function* genUnknown() {
        try {
          pulled += 1;
          yield seed("https://shop.test/bad", otherLabel);
          for (let i = 2; i <= 100; i += 1) {
            pulled += 1;
            yield seed(`https://shop.test/${String(i)}`, genPage);
          }
        } finally {
          closed = true;
        }
      }
      const genReceived: unknown[] = [];
      const genErr = await goodfetchFailure(
        (async () => {
          for await (const ans of genRun.addSeeds(genUnknown())) {
            genReceived.push(ans);
          }
        })(),
      );
      await genFoxhound.close();
      expect(genReceived).toEqual([]);
      expect(genErr).toBeInstanceOf(LabelUnknownError);
      expect(genErr).toMatchObject({
        code: "label_unknown",
        details: { label: "other", declared: ["page"] },
      });
      expect(closed).toBe(true);
      expect(pulled).toBeLessThanOrEqual(64);
      expect(protocolCounts(genEngine.messages).requests).not.toContain("$/seeds");
    },
  );

  test(
    "export and saveAs protocol-count snapshot (ADR 0071)",
    { tags: ["operation:run.export", "operation:export.save_as"] },
    async () => {
      const engine = createSeedScriptedEngine(true);
      const foxhound = await connectOver(engine.transport);
      const c = new Crawl();
      const page = c.label("page");
      const items = c.dataset("items");
      c.handle(page, async () => undefined);
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/0", page)],
      });
      const exported = await run.export(items, { format: "jsonl" });
      const saved = await exported.saveAs("/tmp/export-snapshot.jsonl");
      const counts = protocolCounts(engine.messages);
      await foxhound.close();

      expect(exported.id).toBe("exp-1");
      expect(saved.size).toBe(12);
      expect(counts).toMatchInlineSnapshot(`
        {
          "answers": 4,
          "events": 0,
          "replies": 0,
          "requests": [
            "hello",
            "crawl.start",
            "run.export",
            "export.save_as",
            "$/credit",
          ],
          "served": [],
        }
      `);
    },
  );

  test(
    "outcomes() open and retryFailed protocol-count snapshots (ADR 0071)",
    { tags: ["operation:run.outcomes", "operation:run.retry_failed"] },
    async () => {
      const engine = createSeedScriptedEngine(true);
      const foxhound = await connectOver(engine.transport);
      const c = new Crawl();
      const page = c.label("page");
      c.handle(page, async () => undefined);
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/0", page)],
      });
      const seen: string[] = [];
      for await (const outcome of run.outcomes()) {
        seen.push(outcome.kind);
      }
      const retried = await run.retryFailed();
      const counts = protocolCounts(engine.messages);
      await foxhound.close();

      expect(seen).toEqual(["failed"]);
      expect(retried).toBe(1);
      expect(counts).toMatchInlineSnapshot(`
        {
          "answers": 4,
          "events": 0,
          "replies": 0,
          "requests": [
            "hello",
            "crawl.start",
            "run.outcomes",
            "run.retry_failed",
          ],
          "served": [],
        }
      `);
    },
  );

  test(
    "refuses a Label setting proxy.provider, proxy.kind, or proxy.country with setting_not_applicable",
    { tags: ["story:8-88", "error:setting_not_applicable"] },
    async () => {
      const played = playScript("run/foxhound-crawl-label-proxy-refused.json");
      const foxhound = await connectOver(played.transport);
      const cases = [
        { key: "proxy.provider", proxy: { provider: "list" } },
        { key: "proxy.kind", proxy: { kind: "isp" } },
        { key: "proxy.country", proxy: { country: "US" } },
      ] as const;

      for (const { key, proxy } of cases) {
        const c = new Crawl();
        // Runtime callers (e.g. JavaScript) can pass a proxy.* key on a Label
        // even though `LabelSettings` excludes it statically.
        const uncheckedSettings: unknown = { proxy };
        // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- exercising runtime refusal of a proxy.* key on a Label (story:8-88).
        const page = c.label("page", { settings: uncheckedSettings as LabelSettings });
        c.handle(page, async () => undefined);

        const err = await goodfetchFailure(
          foxhound.startCrawl(c, { seeds: [seed("https://shop.test/0", page)] }),
        );
        expect(err).toBeInstanceOf(SettingNotApplicableError);
        expect(err).toMatchObject({
          code: "setting_not_applicable",
          details: { key, layer: "run" },
        });
      }

      await foxhound.close();
      expect(played.done()).toEqual({ kind: "finished" });
    },
  );

  test(
    "keptResponse and keptResponses encode timeout variants, refuse 0/fractional ms, list filtered responses, and bound queue wait under timeout.wait",
    { tags: ["operation:crawl_request.kept_response", "operation:crawl_request.kept_responses"] },
    async () => {
      const engine = keptResponseEngine({ holdFirstKept: false });
      const foxhound = await connectOver(engine.transport);
      const c = new Crawl();
      const page = c.label("page");
      let zeroError: unknown;
      let fractionalError: unknown;
      let allUrls: string[] = [];
      let filteredUrls: string[] = [];
      let defaultUrl = "";

      c.handle(page, async (ctx) => {
        const defaultResp = await ctx.keptResponse({ kind: "glob", pattern: "**/api/default" });
        defaultUrl = defaultResp.url();
        await ctx.keptResponse({ kind: "glob", pattern: "**/api/timed" }, { timeout: 250 });
        await ctx.keptResponse({ kind: "glob", pattern: "**/api/null" }, { timeout: null });
        zeroError = await goodfetchFailure(
          ctx.keptResponse({ kind: "glob", pattern: "**/api/zero" }, { timeout: 0 }),
        );
        fractionalError = await goodfetchFailure(
          ctx.keptResponse({ kind: "glob", pattern: "**/api/frac" }, { timeout: 1.5 }),
        );
        const all = await ctx.keptResponses();
        allUrls = all.map((r) => r.url());
        const filtered = await ctx.keptResponses({ kind: "glob", pattern: "**/api/*" });
        filteredUrls = filtered.map((r) => r.url());
      });

      const run = await foxhound.startCrawl(c, { seeds: [seed("https://shop.test/", page)] });
      await run.finish();
      await foxhound.close();

      expect(defaultUrl).toBe("https://shop.test/api/items");
      expect(allUrls).toEqual(["https://shop.test/api/a", "https://shop.test/api/b"]);
      expect(filteredUrls).toEqual(["https://shop.test/api/a", "https://shop.test/api/b"]);
      expect(zeroError).toBeInstanceOf(SettingInvalidError);
      expect(zeroError).toMatchObject({ limit: { key: "timeout.wait" } });
      expect(fractionalError).toBeInstanceOf(SettingInvalidError);
      expect(fractionalError).toMatchObject({ limit: { key: "timeout.wait" } });

      const calls = engine.keptCalls;
      expect(calls).toHaveLength(5);
      expect(calls[0]).toMatchObject({ method: "crawl_request.kept_response" });
      expect(calls[0]?.params["timeout"]).toBeUndefined();
      expect(calls[1]?.params["timeout"]).toBe(250);
      expect(calls[2]?.params["timeout"]).toBeNull();
      expect(calls[3]).toMatchObject({ method: "crawl_request.kept_responses" });
      expect(calls[3]?.params["url"]).toBeUndefined();
      expect(calls[4]).toMatchObject({
        method: "crawl_request.kept_responses",
        params: { url: { kind: "glob", pattern: "**/api/*" } },
      });
    },
  );

  test(
    "keptResponse bounds queue wait behind max_calls_in_flight under timeout.wait",
    { tags: ["operation:crawl_request.kept_response"] },
    async () => {
      const engine = keptResponseEngine({ maxCallsInFlight: 1, holdFirstKept: true });
      const foxhound = await connectOver(engine.transport);
      const c = new Crawl();
      const page = c.label("page");
      let queuedError: unknown;

      c.handle(page, async (ctx) => {
        const firstController = new AbortController();
        const first = ctx
          .keptResponse(
            { kind: "glob", pattern: "**/api/first" },
            { timeout: null, signal: firstController.signal },
          )
          .catch(() => undefined);
        queuedError = await goodfetchFailure(
          ctx.keptResponse({ kind: "glob", pattern: "**/api/queued" }, { timeout: 25 }),
        );
        firstController.abort();
        await first;
      });

      const run = await foxhound.startCrawl(c, { seeds: [seed("https://shop.test/", page)] });
      await run.finish();
      await foxhound.close();

      expect(queuedError).toBeInstanceOf(DeadlineExceededError);
      expect(queuedError).toMatchObject({
        code: "deadline_exceeded",
        limit: { key: "timeout.wait" },
        details: { waited_for: "calls_in_flight" },
      });
    },
  );
});

function sampleKeptResponse(requestId: string, url: string) {
  return {
    request_id: requestId,
    url,
    status: 200,
    status_text: "OK",
    headers: { "content-type": "application/json" },
    from_service_worker: false,
  };
}

/**
 * Minimal in-memory engine serving one `crawl_request.handle` lease and
 * answering `crawl_request.kept_response` / `crawl_request.kept_responses`.
 */
function keptResponseEngine(options: {
  readonly maxCallsInFlight?: number;
  readonly holdFirstKept: boolean;
}) {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const keptCalls: { readonly method: string; readonly params: Record<string, unknown> }[] = [];
  let buffered = "";
  let engineController: ReadableStreamDefaultController<Uint8Array> | undefined;
  let heldId: unknown;
  let pendingFinishId: unknown;
  let handleAnswered = false;

  const emit = (message: Record<string, unknown>): void => {
    engineController?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
  };

  const finishResult = {
    run_id: "kept-run",
    lifecycle: "finished",
    started_at: "2026-11-30T00:00:00Z",
    ended_at: "2026-11-30T00:00:01Z",
    needs: "foxhound",
    completeness: "complete",
  };

  const maybeFinish = (): void => {
    if (handleAnswered && pendingFinishId !== undefined) {
      const id = pendingFinishId;
      pendingFinishId = undefined;
      emit({ jsonrpc: "2.0", id, result: finishResult });
    }
  };

  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      engineController = controller;
    },
  });

  const handleLine = (line: string): void => {
    if (line.trim() === "") return;
    const parsed: unknown = JSON.parse(line);
    if (!isObjectRecord(parsed)) return;
    const method = parsed["method"];
    const id = parsed["id"];
    const rawParams = parsed["params"];
    const params = isObjectRecord(rawParams) ? rawParams : {};

    if (typeof method !== "string" && id === "h-1") {
      handleAnswered = true;
      maybeFinish();
      return;
    }
    if (method === "hello") {
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          protocol_version: "0.1",
          product: "foxhound",
          product_version: "0.1.0",
          engine_instance: "test-engine",
          ...(options.maxCallsInFlight === undefined
            ? {}
            : { max_calls_in_flight: options.maxCallsInFlight }),
        },
      });
      return;
    }
    if (method === "crawl.start") {
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          run_id: "kept-run",
          lifecycle: "running",
          started_as: "new",
          needs: "foxhound",
          seeds: [{ kind: "added", crawl_request_id: "cr-1", url: "https://shop.test/" }],
        },
      });
      emit({
        jsonrpc: "2.0",
        id: "h-1",
        method: "crawl_request.handle",
        params: {
          run_id: "kept-run",
          crawl_request: { id: "cr-1", url: "https://shop.test/", label: "page" },
          attempt: 1,
          lease_epoch: 1,
          page_id: "page-1",
          session: { id: "session-1" },
          tier: "discovered_api",
        },
      });
      return;
    }
    if (method === "$/cancel") {
      if (heldId !== undefined) {
        const pending = heldId;
        heldId = undefined;
        emit({
          jsonrpc: "2.0",
          id: pending,
          error: {
            code: -32000,
            message: "cancelled",
            data: { code: "call_cancelled", group: "engine", retryable: false },
          },
        });
      }
      return;
    }
    if (method === "crawl_request.kept_response") {
      keptCalls.push({ method, params });
      if (options.holdFirstKept && heldId === undefined) {
        heldId = id;
        return;
      }
      emit({
        jsonrpc: "2.0",
        id,
        result: sampleKeptResponse("req-1", "https://shop.test/api/items"),
      });
      return;
    }
    if (method === "crawl_request.kept_responses") {
      keptCalls.push({ method, params });
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          responses: [
            sampleKeptResponse("req-1", "https://shop.test/api/a"),
            sampleKeptResponse("req-2", "https://shop.test/api/b"),
          ],
        },
      });
      return;
    }
    if (method === "run.finish") {
      pendingFinishId = id;
      maybeFinish();
      return;
    }
    if (method === "shutdown" || method === "close") {
      emit({ jsonrpc: "2.0", id, result: {} });
    }
  };

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffered += decoder.decode(chunk, { stream: true });
      let newline = buffered.indexOf("\n");
      while (newline !== -1) {
        const line = buffered.slice(0, newline);
        buffered = buffered.slice(newline + 1);
        handleLine(line);
        newline = buffered.indexOf("\n");
      }
    },
    close() {
      try {
        engineController?.close();
      } catch {
        // Already closed.
      }
    },
  });

  return {
    transport: {
      readable,
      writable,
      async close() {
        try {
          engineController?.close();
        } catch {
          // Already closed.
        }
      },
    },
    keptCalls,
  };
}
