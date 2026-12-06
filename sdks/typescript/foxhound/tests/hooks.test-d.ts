// Type tests for Crawl Hooks in code (ADR 0104; stories 11-1041, 11-1042):
// single-Label Hooks receive a typed Payload, multi-Label Hooks receive a
// union of their Payloads (refusing a field the union does not share),
// unscoped Hooks receive `unknown`, misspelled Label handles fail to compile,
// and `beforeRecordCommit` types its Record by its Dataset handle(s).
import { HookFailedError, type HookFailedDetails } from "@goodfetch/collie-client";
import { Crawl, type FetchTier } from "@goodfetch/foxhound";
import { z } from "zod";

const crawl = new Crawl();
const book = crawl.label("book", {
  payload: z.object({ shelf: z.number(), shared: z.string() }),
});
const author = crawl.label("author", {
  payload: z.object({ code: z.string(), shared: z.string() }),
});
const plain = crawl.label("plain");
const titles = crawl.dataset("titles", {
  schema: z.object({ title: z.string(), isbn: z.string() }),
});
const reviews = crawl.dataset("reviews", {
  schema: z.object({ rating: z.number(), isbn: z.string() }),
});

export function hookScopingTypes(): void {
  // Single Label -> typed Payload
  crawl.beforeRequest(
    (ctx) => {
      const shelf: number = ctx.request.payload.shelf;
      const tier: FetchTier | undefined = ctx.tier();
      const prev = ctx.previousError;
      void shelf;
      void tier;
      void prev;
    },
    { labels: [book], name: "book_before" },
  );

  // Several Labels -> union Payload (shared field works, unshared field fails)
  crawl.beforeRequest(
    (ctx) => {
      const shared: string = ctx.request.payload.shared;
      void shared;
      // @ts-expect-error `shelf` is only on `book`, not shared across the `book | author` union
      void ctx.request.payload.shelf;
      // @ts-expect-error `code` is only on `author`, not shared across the `book | author` union
      void ctx.request.payload.code;
    },
    { labels: [book, author], name: "union_before" },
  );

  // Unscoped Hook -> `unknown` Payload
  crawl.afterResponse((ctx) => {
    const payload: unknown = ctx.request.payload;
    const status: number = ctx.response.status();
    void payload;
    void status;
    // @ts-expect-error unscoped Hook Payload is `unknown`, not narrowed
    void ctx.request.payload.shelf;
  });

  // Undefined Label handle fails to compile
  crawl.beforeRequest(
    () => undefined,
    // @ts-expect-error undefined Label handle names nothing
    { labels: [missingLabel] },
  );

  // Label without Payload -> `undefined`
  crawl.pageReady(
    (ctx) => {
      const p: undefined = ctx.request.payload;
      const stage = ctx.stage;
      void stage;
      return p;
    },
    { labels: [plain] },
  );

  // Navigation stages carry Collie's `page` and return nothing
  crawl.beforeNavigation(
    async (ctx) => {
      const shelf: number = ctx.request.payload.shelf;
      void shelf;
      await ctx.page.content();
    },
    { labels: [book] },
  );
  crawl.afterNavigation(
    (ctx) => {
      void ctx.page;
    },
    { labels: [book] },
  );

  // `beforeRecordCommit` types Record by Dataset(s) and Payload by Label(s)
  crawl.beforeRecordCommit(
    (ctx) => {
      const title: string = ctx.record.title;
      const shelf: number = ctx.request.payload.shelf;
      void title;
      void shelf;
    },
    { datasets: [titles], labels: [book] },
  );

  crawl.beforeRecordCommit(
    (ctx) => {
      const isbn: string = ctx.record.isbn;
      void isbn;
      // @ts-expect-error `title` is not shared across the `titles | reviews` union
      void ctx.record.title;
    },
    { datasets: [titles, reviews] },
  );

  crawl.beforeRecordCommit((ctx) => {
    const rec: unknown = ctx.record;
    const pay: unknown = ctx.request.payload;
    void rec;
    void pay;
  });

  // Ending calls return `never` (story:11-1044)
  crawl.beforeRequest(
    (ctx) => {
      const neverVal: never = ctx.skip("done");
      return neverVal;
    },
    { labels: [book] },
  );
  crawl.afterResponse(
    (ctx) => {
      if (ctx.response.status() === 429) {
        const neverBlock: never = ctx.block("rate_limit", "soft");
        return neverBlock;
      }
      const neverRetry: never = ctx.retry("again");
      return neverRetry;
    },
    { labels: [book] },
  );
  crawl.beforeRecordCommit(
    (ctx) => {
      if (ctx.record.title === "") {
        const neverDrop: never = ctx.drop("empty");
        return neverDrop;
      }
      const neverReject: never = ctx.reject("invalid");
      return neverReject;
    },
    { datasets: [titles] },
  );

  // Stage return-type discipline: a stage cannot return another stage's change (story:11-1043)
  crawl.beforeRequest(
    // @ts-expect-error beforeRequest cannot return an afterResponse body change
    () => ({ body: "<html></html>" }),
    { labels: [book] },
  );
  crawl.afterResponse(
    // @ts-expect-error afterResponse cannot return a beforeRequest url/headers change
    () => ({ url: "https://catalog.test/2" }),
    { labels: [book] },
  );
  crawl.pageReady(
    // @ts-expect-error pageReady returns nothing
    () => ({ url: "https://catalog.test/2" }),
    { labels: [book] },
  );
  // @ts-expect-error beforeRecordCommit on BookRecord cannot return RequestChange
  crawl.beforeRecordCommit(() => ({ url: "https://catalog.test/2" }), { datasets: [titles] });

  // No SDK member registers a `request_ended` Hook or a failed-request handler (story:11-1048)
  // @ts-expect-error request_ended is observe-only for Plugins and Script Hooks, not code Hooks
  crawl.requestEnded(() => undefined);
  // @ts-expect-error snake_case request_ended is not a Crawl member
  crawl.request_ended(() => undefined);
  // @ts-expect-error there is no failed-request handler; use run.outcomes() / failedRequests()
  crawl.onFailedRequest(() => undefined);
  // @ts-expect-error there is no failedRequestHandler on Crawl
  crawl.failedRequestHandler(() => undefined);

  // HookFailedError and HookFailedDetails live in @goodfetch/collie-client (story:11-1046)
  const err = new HookFailedError("failed");
  const details: Readonly<HookFailedDetails> | undefined = err.typedDetails;
  if (details !== undefined) {
    const stage: string = details.stage;
    const hook: string = details.hook;
    const label: string | null | undefined = details.label;
    const wrapped: string | null | undefined = details.wrappedCode;
    void stage;
    void hook;
    void label;
    void wrapped;
  }
}
