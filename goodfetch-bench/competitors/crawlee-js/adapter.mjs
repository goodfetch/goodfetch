// Layer 3 Crawlee JS (`@crawlee/cheerio 3.18.2`) competitor adapter speaking
// symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON)
// protocols (spec #4144, ticket #4175).
import { Agent } from "node:http";
import { isIP } from "node:net";
import { CheerioCrawler, Configuration, log } from "@crawlee/cheerio";
import { gotScraping, RobotsTxtFile } from "@crawlee/utils";
import { buildDeliveryTiming, runAdapterCli } from "../../scaffolds/node/runtime.mjs";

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
  const isExtraction = spec.scenario === "extraction" || spec.extract_main_content;
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const concurrency = Math.max(1, Number(spec.concurrency || 4));
  const respectRobots = Boolean(spec.respect_robots);
  const robotsCache = new Map();
  const items = [];
  const seen = new Set();
  let firstResultMs = null;
  let lastConsumedMs = null;
  let handlerCalls = 0;

  const seed = new URL(spec.seed_url);
  const peer = new URL(`http://${spec.proving_ground_addr}`);
  const address = peer.hostname.replace(/^\[|\]$/g, "");
  const family = isIP(address);
  if (!family || peer.port !== seed.port) throw new Error("Invalid Proving ground address");
  function dnsLookup(_hostname, options, callback) {
    if (options.all) callback(null, [{ address, family }]);
    else callback(null, address, family);
  }
  const timeoutMs = Math.max(1, Number(spec.timeout_ms || 30000));
  const transportRetryLimit = 0;
  // The warm driver survives a trial. Its HTTP connections must not.
  const http = new Agent({ keepAlive: true });
  let failure = null;
  let attempts = 0;
  let budgetRejections = 0;

  async function loadRules(origin) {
    const url = `${origin}/robots.txt`;
    const response = await gotScraping({
      url,
      agent: { http },
      dnsLookup,
      retry: { limit: transportRetryLimit },
      throwHttpErrors: false,
      timeout: { request: timeoutMs },
    });
    const { statusCode } = response;
    if (statusCode === 429 || statusCode >= 500) {
      throw new Error(`${url} returned HTTP ${statusCode}`);
    }
    return RobotsTxtFile.from(url, statusCode < 400 ? response.body : "");
  }

  class TrialCrawler extends CheerioCrawler {
    // Crawlee calls this hook in the bounded worker before navigation.
    // Share the in-flight read as well as the parsed per-origin policy.
    async getRobotsTxtFileForUrl(url) {
      if (!respectRobots) return undefined;
      const { origin } = new URL(url);
      if (!robotsCache.has(origin)) robotsCache.set(origin, loadRules(origin));
      return robotsCache.get(origin);
    }
  }

  const config = new Configuration({ persistStorage: false });
  const crawler = new TrialCrawler(
    {
      minConcurrency: concurrency,
      maxConcurrency: concurrency,
      autoscaledPoolOptions: { desiredConcurrency: concurrency },
      respectRobotsTxtFile: respectRobots,
      navigationTimeoutSecs: timeoutMs / 1000,
      requestHandlerTimeoutSecs: timeoutMs / 1000,
      additionalHttpErrorStatusCodes: [429],
      preNavigationHooks: [
        async (_context, options) => {
          options.agent = { http };
          options.dnsLookup = dnsLookup;
          options.retry = { limit: transportRetryLimit };
          options.cache = false;
          // A queue limit would count blocked URLs against the page budget.
          // This hook runs after robots and once per navigation, before redirects.
          if (attempts >= targetPages) {
            budgetRejections++;
            throw new Error("Page request budget exceeded");
          }
          attempts++;
        },
      ],
      useSessionPool: false,
      retryOnBlocked: false,
      maxRequestRetries: 0,
      // Crawlee retries connection resets separately, even with the session pool off.
      maxSessionRotations: 0,
      async failedRequestHandler({ request }, error) {
        failure ??= `${request.url}: ${error.message}`;
      },
      async requestHandler({ request, $, body, enqueueLinks, response }) {
        if (isHandled) handlerCalls++;
        const status = response?.statusCode ?? 200;
        const url = request.loadedUrl ?? request.url;
        if (
          (status === 200 || (status >= 400 && status < 500 && status !== 429)) &&
          !seen.has(url)
        ) {
          seen.add(request.url);
          seen.add(url);
          const fields = isHandled && status === 200 ? extractHandledFields($) : undefined;
          const item = {
            url,
            status,
            bytes: Buffer.byteLength(body ?? ""),
          };
          if (fields) {
            item.format = "fields";
            item.fields = fields;
            item.title = fields.title;
          } else if (isExtraction && status === 200) {
            item.format = "text";
            item.title = collapseWhitespace($("title").first().text());
            item.main_text = $("article.item > p")
              .toArray()
              .map((el) => collapseWhitespace($(el).text()))
              .filter(Boolean)
              .join("\n\n");
          }
          items.push(item);
          const nowMs = performance.now() - started;
          if (firstResultMs === null) firstResultMs = nowMs;
          lastConsumedMs = nowMs;
        }
        if (status === 200 && items.length < targetPages) {
          await enqueueLinks({
            strategy: spec.scenario === "polite" ? "all" : "same-hostname",
            // At enqueue time Crawlee would apply the referring page's
            // policy to every link. Its worker checks each destination.
            respectRobotsTxtFile: false,
            transformRequestFunction: (req) => {
              if (seen.has(req.url)) return false;
              const next = new URL(req.url);
              if (next.protocol !== seed.protocol || next.port !== seed.port) return false;
              if (spec.scenario === "polite" && !next.hostname.endsWith(".localhost")) return false;
              return req;
            },
          });
        }
      },
    },
    config,
  );

  try {
    await crawler.run([spec.seed_url]);
  } catch (error) {
    failure ??= String(error);
  } finally {
    try {
      await crawler.teardown();
    } finally {
      http.destroy();
    }
  }

  const closeCompletedMs = performance.now() - started;
  const ok = !failure && items.length === targetPages;
  return {
    ok,
    error: ok ? null : (failure ?? `Crawlee JS fetched ${items.length}/${targetPages} pages`),
    pages_fetched: items.length,
    items,
    http_client: {
      page_attempts: attempts,
      budget_rejections: budgetRejections,
      settings: {
        worker_limit: concurrency,
        page_budget: targetPages,
        request_timeout_ms: timeoutMs,
        retry_limit: crawler.maxRequestRetries,
        transport_retry_limit: transportRetryLimit,
        client_scope: "job",
        policy_scope: respectRobots ? "job" : "disabled",
        document_cache: "bypassed",
      },
    },
    ...(isHandled ? { handler_calls: handlerCalls } : {}),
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
