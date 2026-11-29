// One crawl with Crawlee, for `just compare` (ADR 0138's matrix): from
// `--url`, at most `--concurrency` requests at once, every page of the site,
// with `--host`, when given, sent as each request's `Host` so the Proving
// ground serves its family on the loopback address. `--scenario` names the
// matrix's scenario:
//
// - `raw`: `CheerioCrawler`, nothing kept on disk (`persistStorage: false`),
//   links followed on the same hostname (`enqueueLinks`' default);
// - `polite`: the same with robots.txt obeyed and one request start a second
//   on each domain (`sameDomainDelaySecs: 1`), every link followed, since
//   the multi-domain site spans many hosts and links nothing else;
// - `extraction`: `raw` with each page's title and main text given to
//   `pushData`, its default Dataset kept on disk (`persistStorage: true`,
//   Crawlee's default);
// - `browser`: `PlaywrightCrawler` in the headless Chrome `--browser` names,
//   nothing kept on disk;
// - `auto` (#2411): `AdaptivePlaywrightCrawler` at its defaults, which
//   fetches each page over HTTP or renders it in the Chrome `--browser`
//   names as it predicts, nothing kept on disk; each page's Records, every
//   `article.item`'s `p.id` and `h1.name`, read with `parseWithCheerio()`,
//   and written, with whether a browser page handled it, as one JSON line
//   `{url, rendered, records}` a page to `pages.jsonl` in the folder it runs
//   in once the crawl ends. The crawler may run a page's handler twice, over
//   HTTP and in the browser, to learn which the page needs, and keeps the
//   data of one run alone, so a page's line is the run it kept;
// - `hostile`: the hostile pages' pass at each tool's defaults (#2439):
//   `CheerioCrawler` with no option but the `Host` it sends, at Crawlee's
//   defaults (`maxConcurrency` 200, robots.txt not obeyed, its storage on
//   disk), `--concurrency` unread;
// - `handled` (#2317): `raw` with each page's twenty fields read with
//   Cheerio, each the first element its selector matches, as its text or
//   one attribute, `null` when none matches, given with the page's URL to
//   `pushData`, its default Dataset kept on disk (`persistStorage: true`).
//
// The crawl-like scenario (#2284) runs `raw` on an `https` site, which
// `got-scraping` fetches over HTTP/2 when ALPN offers it, its default.
//
// Scenario 2's cell says why Crawlee has none. It prints one line,
// `pages=<n>`, the pages Crawlee says it handled; the comparison's same-work
// check reads the Proving ground's own observations instead.
//
//   node crawl.mjs --url http://127.0.0.1:<port>/sites/1000/1 \
//     --host scale.test:<port> --concurrency 16 --scenario raw

import { writeFile } from "node:fs/promises";
import process from "node:process";
import { parseArgs } from "node:util";

import { CheerioCrawler, Configuration } from "@crawlee/cheerio";

const SCENARIOS = [
  "raw",
  "polite",
  "extraction",
  "browser",
  "auto",
  "hostile",
  "handled",
  "bench",
  "bench-browser",
];

const { values } = parseArgs({
  options: {
    url: { type: "string" },
    host: { type: "string" },
    concurrency: { type: "string" },
    scenario: { type: "string" },
    browser: { type: "string" },
    limit: { type: "string" },
  },
  strict: true,
});
const concurrency = Number(values.concurrency);
const limit = values.limit === undefined ? undefined : Number(values.limit);
if (
  !values.url ||
  !Number.isInteger(concurrency) ||
  concurrency < 1 ||
  (limit !== undefined && (!Number.isInteger(limit) || limit < 1)) ||
  !SCENARIOS.includes(values.scenario) ||
  (["browser", "auto", "bench-browser"].includes(values.scenario) && !values.browser)
) {
  process.stderr.write(
    "usage: node crawl.mjs --url <url> [--host <host:port>] --concurrency <n> " +
      "--scenario <raw|polite|extraction|browser|auto|hostile|handled|bench|bench-browser> " +
      "[--browser <chrome>] [--limit <n>]\n",
  );
  process.exit(2);
}
const { scenario } = values;

let pages = 0;
/** `text` with its runs of white space made one space, and trimmed. */
const collapsed = (text) => text.replace(/\s+/g, " ").trim();
const ITEM = "article.item";
/** The `k`th child page's link in a page's list of children. */
const child = (k) => `ul.pages > li:nth-child(${k}) > a`;
/**
 * The handled crawl's twenty fields of a page of the article site, by name:
 * each one's selector and, for a link, the attribute it reads in place of
 * the text.
 */
const FIELDS = {
  title: ["title"],
  name: [`${ITEM} > h1.name`],
  id: [ITEM, "data-id"],
  home: ["nav > a", "href"],
  home_label: ["nav > a"],
  header: ["header > p"],
  nav: ["nav > p"],
  footer: ["footer > p"],
  first_child: [child(1), "href"],
  first_child_name: [child(1)],
  second_child: [child(2), "href"],
  second_child_name: [child(2)],
  ...Object.fromEntries(
    Array.from({ length: 8 }, (_, index) => [
      `paragraph_${index + 1}`,
      [`${ITEM} > p:nth-of-type(${index + 1})`],
    ]),
  ),
};
/** The handled crawl's fields of the page `$` holds, `null` where none matches. */
const fields = ($) =>
  Object.fromEntries(
    Object.entries(FIELDS).map(([name, [selector, attribute]]) => {
      const element = $(selector).first();
      if (element.length === 0) return [name, null];
      return [name, attribute === undefined ? element.text() : (element.attr(attribute) ?? null)];
    }),
  );
// At most 16 in flight, as the other tools. Its autoscaled pool starts at
// the crawler's desired concurrency and grows toward the limit as the system
// allows: Crawlee's own behaviour, kept. At its defaults, no limit is set.
// Outside the hostile pass, an `https` site's certificate is verified, which
// Crawlee skips by default, against Node.js's roots and the Proving ground's
// authority `NODE_EXTRA_CA_CERTS` names.
const options = {
  ...(scenario === "hostile" ? {} : { maxConcurrency: concurrency, ignoreSslErrors: false }),
  preNavigationHooks: values.host
    ? [
        (_context, gotOptions) => {
          gotOptions.headers = { ...gotOptions.headers, host: values.host };
        },
      ]
    : [],
};
// Every link of the multi-domain site is on another host; it links nothing
// but its own pages.
const enqueued = scenario === "polite" ? { strategy: "all" } : {};

const benchPages = [];
let crawler;
if (scenario === "browser") {
  const { PlaywrightCrawler } = await import("@crawlee/playwright");
  crawler = new PlaywrightCrawler(
    {
      maxConcurrency: concurrency,
      launchContext: {
        launchOptions: {
          executablePath: values.browser,
          headless: true,
          args: ["--use-mock-keychain", "--password-store=basic", "--no-first-run"],
        },
      },
      async requestHandler({ enqueueLinks }) {
        pages += 1;
        await enqueueLinks();
      },
    },
    new Configuration({ persistStorage: false }),
  );
} else if (scenario === "bench-browser") {
  const { PlaywrightCrawler } = await import("@crawlee/playwright");
  const hostName = values.host ? values.host.replace(/:\d+$/, "") : undefined;
  const launchArgs = [
    "--use-mock-keychain",
    "--password-store=basic",
    "--no-first-run",
    "--no-sandbox",
    "--no-proxy-server",
    ...(hostName ? [`--host-resolver-rules=MAP ${hostName} 127.0.0.1`] : []),
  ];
  crawler = new PlaywrightCrawler(
    {
      maxConcurrency: concurrency,
      maxRequestRetries: 0,
      launchContext: {
        launchOptions: {
          executablePath: values.browser,
          headless: true,
          args: launchArgs,
        },
      },
      async requestHandler({ page, request, enqueueLinks, crawler: activeCrawler }) {
        pages += 1;
        const isFeed = (await page.locator("ul.items[data-source]").count()) > 0;
        if (isFeed) {
          for (let scroll = 0; scroll < 30; scroll += 1) {
            const done = await page.evaluate(() => {
              const end = document.querySelector(".end");
              if (end) end.scrollIntoView();
              window.scrollTo(0, document.body.scrollHeight);
              return end?.textContent?.includes("End of the feed") ?? false;
            });
            if (done) break;
            await page.waitForTimeout(100);
          }
          const hrefs = await page.evaluate(() =>
            Array.from(document.querySelectorAll("ul.items li.item a"), (a) => a.href),
          );
          if (hrefs.length > 0 && (limit === undefined || pages < limit)) {
            await activeCrawler.addRequests(hrefs);
          }
          return;
        }
        const isItem = (await page.locator("item-card").count()) > 0;
        if (isItem) {
          await page.waitForFunction(() => {
            const card = document.querySelector("item-card");
            const name = card?.shadowRoot?.querySelector("h1.name")?.textContent?.trim();
            const price = document.querySelector(".price")?.getAttribute("data-price");
            const frame = document.querySelector("iframe.details");
            const desc = frame?.contentDocument
              ?.querySelector("p.description")
              ?.textContent?.trim();
            return Boolean(name && price && desc);
          });
          const record = await page.evaluate(() => {
            const card = document.querySelector("item-card");
            const id = card?.getAttribute("data-id") ?? "";
            const name = card?.shadowRoot?.querySelector("h1.name")?.textContent?.trim() ?? "";
            const price = document.querySelector(".price")?.getAttribute("data-price") ?? "";
            const frame = document.querySelector("iframe.details");
            const description =
              frame?.contentDocument?.querySelector("p.description")?.textContent?.trim() ?? "";
            return { id, name, price, description };
          });
          benchPages.push({ url: request.url, record });
          return;
        }
        benchPages.push({ url: request.url, html: await page.content() });
        if (limit === undefined || pages < limit) {
          await enqueueLinks();
        }
      },
    },
    new Configuration({ persistStorage: false }),
  );
} else if (scenario === "auto") {
  const { AdaptivePlaywrightCrawler } = await import("@crawlee/playwright");
  crawler = new AdaptivePlaywrightCrawler(
    {
      maxConcurrency: concurrency,
      launchContext: {
        launchOptions: {
          executablePath: values.browser,
          headless: true,
          // Its HTTP fetches skip certificate checks, Crawlee's default
          // there; its Chrome does likewise.
          args: [
            "--use-mock-keychain",
            "--password-store=basic",
            "--no-first-run",
            "--ignore-certificate-errors",
          ],
        },
      },
      async requestHandler(context) {
        const $ = await context.parseWithCheerio();
        const records = $("article.item")
          .toArray()
          .map((item) => ({
            id: collapsed($(item).find("p.id").text()),
            name: collapsed($(item).find("h1.name").text()),
          }))
          .filter(({ id, name }) => id !== "" || name !== "");
        // A browser run hands the handler its page; an HTTP run a getter
        // that throws.
        const rendered = "value" in (Object.getOwnPropertyDescriptor(context, "page") ?? {});
        await context.pushData({
          url: context.request.loadedUrl ?? context.request.url,
          rendered,
          records,
        });
        // In a browser run, `enqueueLinks()` waits up to 5 seconds for a
        // link and fails the request when none comes: a page without one
        // enqueues nothing.
        if ($("a").length > 0) {
          await context.enqueueLinks();
        }
      },
    },
    new Configuration({ persistStorage: false }),
  );
} else {
  crawler = new CheerioCrawler(
    {
      ...options,
      ...(scenario === "polite" ? { sameDomainDelaySecs: 1, respectRobotsTxtFile: true } : {}),
      async requestHandler({ $, body, request, enqueueLinks, pushData }) {
        pages += 1;
        if (scenario === "bench") {
          const html = typeof body === "string" ? body : body.toString("utf8");
          benchPages.push({ url: request.url, html });
          if (limit === undefined || pages < limit) {
            await enqueueLinks({ selector: "a[rel=next]" });
          }
          return;
        }
        if (scenario === "extraction") {
          await pushData({
            url: request.url,
            title: $("title").text(),
            text: $("main").text().trim(),
          });
        } else if (scenario === "handled") {
          await pushData({ url: request.url, ...fields($) });
        }
        await enqueueLinks(enqueued);
      },
    },
    scenario === "hostile"
      ? new Configuration()
      : new Configuration({ persistStorage: ["extraction", "handled"].includes(scenario) }),
  );
}

await crawler.run([values.url]);
if (scenario === "auto") {
  const { items } = await crawler.getData();
  // A page whose handler ran twice counts once.
  pages = items.length;
  await writeFile("pages.jsonl", items.map((item) => `${JSON.stringify(item)}\n`).join(""));
} else if (scenario === "bench" || scenario === "bench-browser") {
  await writeFile("pages.jsonl", benchPages.map((item) => `${JSON.stringify(item)}\n`).join(""));
}
process.stdout.write(`pages=${pages}\n`);
