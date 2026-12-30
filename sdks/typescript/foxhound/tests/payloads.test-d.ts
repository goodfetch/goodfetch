// What a program can and cannot pass as a Payload (ADRs 0082 and 0093, G3):
// a Label's handle carries its Payload's type, from its schema's input side
// or a JSON object for a hand-written JSON Schema, so `tsc` fails on a
// misspelled handle, a Payload of the wrong shape and a Payload given to a
// Label that has none, as the package's typecheck runs it.
import {
  Crawl,
  seed,
  sitemap,
  type AbortedDiscoveryRequest,
  type CrawlContext,
  type CrawlRun,
  type DiscoveryClickRefusal,
  type EnqueuedLinksByClickingElements,
  type FetchTier,
  type Label,
  type RequestSeed,
  type Seed,
} from "@goodfetch/foxhound";
import type { Page } from "@goodfetch/collie-client";
import { z } from "zod";

const crawl = new Crawl();
const page = crawl.label("page");
const shelf = crawl.label("shelf", { payload: z.object({ number: z.number().int().min(1) }) });
const book = crawl.label("book", {
  payload: { type: "object", properties: { isbn: { type: "string" } }, required: ["isbn"] },
});

// A Label's handle types its Payload: none, the schema's input, a JSON object.
export const pageLabel: Label = page;
export const shelfLabel: Label<{ number: number }> = shelf;
export const bookLabel: Label<{ readonly [key: string]: unknown }> = book;

// A seed carries a Payload only for a Label with one, then its options.
export function seeds(): RequestSeed[] {
  // @ts-expect-error a misspelled handle names nothing
  seed("https://shop.test/", shelff, { number: 1 });
  // @ts-expect-error a Payload of another shape than its Label's
  seed("https://shop.test/shelf/1", shelf, { number: "one" });
  // @ts-expect-error a Label with a Payload needs one
  seed("https://shop.test/shelf/1", shelf);
  // @ts-expect-error a Label without a Payload takes none, only its options
  seed("https://shop.test/", page, { from: "home" }, { priority: 1 });
  // @ts-expect-error a Payload is a JSON object, never a bare JSON value
  crawl.label("isbn", { payload: z.string() });
  return [
    seed("https://shop.test/", page),
    seed("https://shop.test/", page, { priority: 1 }),
    seed("https://shop.test/shelf/1", shelf, { number: 1 }),
    seed("https://shop.test/shelf/1", shelf, { number: 1 }, { priority: 1 }),
    seed("https://shop.test/book/1", book, { isbn: "9780000000001" }),
  ];
}

// A sitemap entry carries no Payload, so a sitemap seed's rule takes only a
// Label without one, and the seed goes beside request seeds in one start.
export function sitemapSeeds(): Seed[] {
  // @ts-expect-error a Label with a Payload names no sitemap entry
  sitemap("https://shop.test/sitemap.xml", [["**/shelf/*", shelf]]);
  return [
    seed("https://shop.test/", page),
    sitemap("https://shop.test/sitemap.xml", [["**/page/*", page]]),
  ];
}

// A handler's enqueue and enqueueLinks follow the same rules.
export async function enqueued(context: CrawlContext): Promise<void> {
  await context.enqueue("/shelf/2", shelf, { number: 2 });
  await context.enqueue("/next", page, { priority: 1 });
  await context.enqueueLinks(context.page.locator("a.shelf"), shelf, { number: 3 }, { limit: 2 });
  await context.enqueueLinks(context.page.locator("a"), page, { limit: 2 });
  // @ts-expect-error a Payload of another shape than its Label's
  await context.enqueue("/shelf/2", shelf, { number: "two" });
  // @ts-expect-error a Label without a Payload takes none, only its options
  await context.enqueue("/next", page, { from: "home" }, { priority: 1 });
  // @ts-expect-error a Label with a Payload needs one
  await context.enqueueLinks(context.page.locator("a.shelf"), shelf);
}

// enqueueLinks takes a Payload function in the Payload's place: each link's
// Payload of its Label's shape, or null to leave it out, sync or async.
export async function linkPayloads(context: CrawlContext): Promise<void> {
  const links = context.page.locator("a.shelf");
  await context.enqueueLinks(links, shelf, (link) =>
    link.href === undefined ? null : { number: link.text.length },
  );
  await context.enqueueLinks(links, shelf, async () => Promise.resolve({ number: 1 }), {
    limit: 2,
  });
  // @ts-expect-error a function's Payload of another shape than its Label's
  await context.enqueueLinks(links, shelf, () => ({ number: "one" }));
  // @ts-expect-error a Label without a Payload takes no Payload function
  await context.enqueueLinks(context.page.locator("a"), page, () => null);
}

// `run.addSeed` and `ctx.run.addSeed` type their Payload by their Label just like `seed` and `enqueue` (#1494).
export async function addedSeeds(run: CrawlRun, context: CrawlContext): Promise<void> {
  await run.addSeed("https://shop.test/", page);
  await run.addSeed("https://shop.test/", page, { priority: 1 });
  await run.addSeed("https://shop.test/shelf/1", shelf, { number: 1 });
  await run.addSeed("https://shop.test/book/1", book, { isbn: "9780000000001" });
  await run.addSeed(seed("https://shop.test/shelf/2", shelf, { number: 2 }));
  await context.run.addSeed("https://shop.test/shelf/3", shelf, { number: 3 });
  await context.run.addSeed("https://shop.test/", page);
  // @ts-expect-error a Payload of another shape than its Label's
  await run.addSeed("https://shop.test/shelf/1", shelf, { number: "one" });
  // @ts-expect-error a Label with a Payload needs one
  await run.addSeed("https://shop.test/shelf/1", shelf);
  // @ts-expect-error a Label without a Payload takes none, only its options
  await run.addSeed("https://shop.test/", page, { from: "home" }, { priority: 1 });
  // @ts-expect-error a Payload of another shape than its Label's on ctx.run.addSeed
  await context.run.addSeed("https://shop.test/shelf/1", shelf, { number: "one" });
  // @ts-expect-error a Label with a Payload needs one on ctx.run.addSeed
  await context.run.addSeed("https://shop.test/shelf/1", shelf);
  // @ts-expect-error a Label without a Payload takes none on ctx.run.addSeed
  await context.run.addSeed("https://shop.test/", page, { from: "home" }, { priority: 1 });
}

// `crawl.handle` infers `CrawlContext<P>` from its Label, exposing typed `payload`, `depth`, `attempt`, `tier()`, `response`, `skip()` and `retry()`.
export function typedHandlers(): void {
  const local = new Crawl();
  const item = local.label("item", { payload: z.object({ sku: z.string() }) });
  const plain = local.label("plain");
  local.handle(item, (ctx) => {
    const sku: string = ctx.request.payload.sku;
    const depth: number = ctx.request.depth;
    const attempt: number = ctx.request.attempt;
    const tier: FetchTier = ctx.tier();
    const status: number = ctx.response.status();
    if (sku === "" && depth === 0 && attempt === 1 && tier === "http" && status === 200) {
      ctx.skip("empty");
    }
    if (status === 503) ctx.retry("try again");
  });
  local.handle(plain, (ctx) => {
    const payload: undefined = ctx.request.payload;
    return payload;
  });
}

function readColliePage(colliePage: Page): Promise<string> {
  return colliePage.content();
}

// `ctx.page` is Collie's `Page` type, and `CrawlContext` excludes `log`, `session`, `sendRequest`, selector APIs and `extendTimeout` (ADR 0093; stories 11-1027, 11-1032).
export function contextPageAndExclusions(ctx: CrawlContext): Promise<string> {
  // @ts-expect-error CrawlContext has no log (use the program's own logger)
  void ctx.log;
  // @ts-expect-error CrawlContext has no session (use ctx.page.session())
  void ctx.session;
  // @ts-expect-error CrawlContext has no sendRequest (use ctx.page.request)
  void ctx.sendRequest;
  // @ts-expect-error CrawlContext has no selector API (use ctx.page.locator)
  void ctx.locator;
  // @ts-expect-error CrawlContext has no $ selector helper (use ctx.page.locator)
  void ctx.$;
  // @ts-expect-error CrawlContext has no extendTimeout (use Label timeout.handler)
  void ctx.extendTimeout;
  return readColliePage(ctx.page);
}

// `enqueueLinksByClickingElements` types its single Payload by its Label and returns `EnqueuedLinksByClickingElements` (#1475; story:11-1028).
export async function clickDiscoveryPayloads(
  context: CrawlContext,
): Promise<EnqueuedLinksByClickingElements> {
  const buttons = context.page.locator("button.nav");
  const plain = await context.enqueueLinksByClickingElements(buttons, page);
  const withOptions = await context.enqueueLinksByClickingElements(buttons, page, {
    include: ["/item/*"],
    exclude: [/\/logout/],
    limit: 5,
    priority: 1,
  });
  const withPayload = await context.enqueueLinksByClickingElements(
    buttons,
    shelf,
    { number: 1 },
    { limit: 2 },
  );
  const withJson = await context.enqueueLinksByClickingElements(buttons, book, {
    isbn: "9780000000001",
  });
  const aborted: readonly AbortedDiscoveryRequest[] | undefined = withPayload.aborted;
  const refused: readonly DiscoveryClickRefusal[] | undefined = withJson.refused;
  void plain;
  void aborted;
  void refused;
  // @ts-expect-error a Label with a Payload needs one
  await context.enqueueLinksByClickingElements(buttons, shelf);
  // @ts-expect-error a Payload of another shape than its Label's
  await context.enqueueLinksByClickingElements(buttons, shelf, { number: "one" });
  // @ts-expect-error a Label without a Payload takes none
  await context.enqueueLinksByClickingElements(buttons, page, { number: 1 });
  // @ts-expect-error click discovery takes one Payload, not a per-link function
  await context.enqueueLinksByClickingElements(buttons, shelf, () => ({ number: 1 }));
  return withOptions;
}
