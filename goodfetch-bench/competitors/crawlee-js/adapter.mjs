// Layer 3 Crawlee JS (`@crawlee/cheerio 3.18.2`) competitor adapter speaking
// symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON)
// protocols (spec #4144, ticket #4175).
import { CheerioCrawler, Configuration, log } from "@crawlee/cheerio";
import {
  buildDeliveryTiming,
  isDisallowed,
  parseDisallowRules,
  runAdapterCli,
} from "../../scaffolds/node/runtime.mjs";

log.setLevel(log.LEVELS.OFF);

const HANDLED_ITEM = "article.item";
const HANDLED_FIELDS = {
  title: ["title"],
  name: [`${HANDLED_ITEM} > h1.name`],
  id: [HANDLED_ITEM, "data-id"],
  home: ["nav > a", "href"],
  home_label: ["nav > a"],
  header: ["header > p"],
  nav: ["nav > p"],
  footer: ["footer > p"],
  first_child: ["ul.pages > li:nth-child(1) > a", "href"],
  first_child_name: ["ul.pages > li:nth-child(1) > a"],
  second_child: ["ul.pages > li:nth-child(2) > a", "href"],
  second_child_name: ["ul.pages > li:nth-child(2) > a"],
  ...Object.fromEntries(
    Array.from({ length: 8 }, (_, index) => [
      `paragraph_${index + 1}`,
      [`${HANDLED_ITEM} > p:nth-of-type(${index + 1})`],
    ]),
  ),
};

function collapseWhitespace(text) {
  return text.replace(/\s+/g, " ").trim();
}

function extractHandledFields($) {
  const fields = {};
  for (const [name, [selector, attribute]] of Object.entries(HANDLED_FIELDS)) {
    const el = $(selector).first();
    if (el.length === 0) {
      fields[name] = null;
    } else if (attribute !== undefined) {
      const raw = el.attr(attribute);
      fields[name] = raw === undefined ? null : collapseWhitespace(raw);
    } else {
      fields[name] = collapseWhitespace(el.text());
    }
  }
  return fields;
}

async function runTrial(spec) {
  const started = performance.now();
  const isHandled = spec.scenario === "handled";
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const respectRobots = Boolean(spec.respect_robots);
  const robotsCache = new Map();
  const items = [];
  const seen = new Set();
  let firstResultMs = null;
  let lastConsumedMs = null;

  async function allowedByRobots(rawUrl) {
    if (!respectRobots) return true;
    const parsed = new URL(rawUrl);
    if (!robotsCache.has(parsed.host)) {
      const resp = await fetch(`${parsed.protocol}//${parsed.host}/robots.txt`);
      const text = resp.ok ? await resp.text() : "";
      robotsCache.set(parsed.host, resp.ok ? parseDisallowRules(text) : []);
    }
    return !isDisallowed(parsed.pathname, robotsCache.get(parsed.host));
  }

  const config = new Configuration({ persistStorage: false });
  const crawler = new CheerioCrawler(
    {
      minConcurrency: concurrency,
      maxConcurrency: concurrency,
      autoscaledPoolOptions: { desiredConcurrency: concurrency },
      maxRequestsPerCrawl: targetPages * 3,
      useSessionPool: false,
      retryOnBlocked: false,
      maxRequestRetries: 0,
      async requestHandler({ request, $, body, enqueueLinks, response }) {
        const status = response?.statusCode ?? 200;
        const url = request.loadedUrl ?? request.url;
        if ((status === 200 || status >= 400) && items.length < targetPages) {
          seen.add(request.url);
          seen.add(url);
          const nowMs = performance.now() - started;
          if (firstResultMs === null) firstResultMs = nowMs;
          lastConsumedMs = nowMs;
          const fields = isHandled && status === 200 ? extractHandledFields($) : undefined;
          const title = isHandled
            ? typeof fields?.title === "string"
              ? fields.title
              : undefined
            : spec.extract_main_content
              ? $("title").first().text().replace(/\s+/g, " ").trim() || undefined
              : undefined;
          const mainText = spec.extract_main_content
            ? $("article, main").first().text().replace(/\s+/g, " ").trim()
            : undefined;
          items.push({
            url,
            status,
            title,
            main_text: mainText,
            ...(isHandled
              ? { format: "fields", fields }
              : spec.extract_main_content
                ? { format: "text" }
                : {}),
            bytes: Buffer.byteLength(body ?? ""),
          });
        }
        if (items.length < targetPages) {
          if (respectRobots) {
            const candidateHosts = new Set();
            $("a[href]").each((_, el) => {
              const href = $(el).attr("href");
              if (!href) return;
              try {
                const resolved = new URL(href, url);
                if (resolved.protocol === "http:" || resolved.protocol === "https:") {
                  candidateHosts.add(`${resolved.protocol}//${resolved.host}`);
                }
              } catch {
                // ignore malformed hrefs
              }
            });
            for (const origin of candidateHosts) {
              await allowedByRobots(`${origin}/`);
            }
          }
          const strategy = spec.scenario === "polite" ? "all" : "same-hostname";
          await enqueueLinks({
            strategy,
            transformRequestFunction: (req) => {
              if (seen.has(req.url)) return false;
              if (respectRobots) {
                const parsed = new URL(req.url);
                const rules = robotsCache.get(parsed.host) ?? [];
                if (isDisallowed(parsed.pathname, rules)) return false;
              }
              return req;
            },
          });
        }
      },
    },
    config,
  );

  if (await allowedByRobots(spec.seed_url)) {
    await crawler.run([spec.seed_url]);
  }
  await crawler.teardown();

  const closeCompletedMs = performance.now() - started;
  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : `Crawlee JS fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: false,
    elapsed_ms: closeCompletedMs,
    delivery_timing: buildDeliveryTiming({
      deliveredCount: items.length,
      firstResultMs,
      lastConsumedMs,
      closeCompletedMs,
    }),
  };
}

runAdapterCli({ runTrial }).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
