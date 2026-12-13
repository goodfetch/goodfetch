// Layer 3 Crawlee JS (`@crawlee/cheerio 3.18.2`) competitor adapter speaking
// symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON)
// protocols (spec #4144, ticket #4175).
import fs from "node:fs";
import readline from "node:readline";
import { CheerioCrawler, Configuration, log } from "@crawlee/cheerio";

log.setLevel(log.LEVELS.OFF);

function parseDisallow(robotsTxt) {
  const rules = [];
  let applies = false;
  for (const raw of robotsTxt.split(/\r?\n/)) {
    const line = raw.split("#")[0].trim();
    if (!line) continue;
    const low = line.toLowerCase();
    if (low.startsWith("user-agent:")) {
      applies = line.slice("user-agent:".length).trim() === "*";
    } else if (applies && low.startsWith("disallow:")) {
      const pat = line.slice("disallow:".length).trim();
      if (pat) rules.push(pat);
    }
  }
  return rules;
}

function isDisallowed(pathname, rules) {
  for (const rule of rules) {
    if (rule.includes("*")) {
      const escaped = rule.replace(/[.+?^${}()|[\]\\]/g, "\\$&").replaceAll("*", ".*");
      if (new RegExp(`^${escaped}`).test(pathname)) return true;
    } else if (pathname.startsWith(rule)) {
      return true;
    }
  }
  return false;
}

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
      robotsCache.set(parsed.host, resp.ok ? parseDisallow(text) : []);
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
  const steadyRatePerSec =
    items.length >= 2 &&
    firstResultMs !== null &&
    lastConsumedMs !== null &&
    lastConsumedMs > firstResultMs
      ? (items.length - 1) / ((lastConsumedMs - firstResultMs) / 1000)
      : null;
  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : `Crawlee JS fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: false,
    elapsed_ms: closeCompletedMs,
    delivery_timing: {
      first_result_ms: firstResultMs,
      last_consumed_ms: lastConsumedMs,
      close_completed_ms: closeCompletedMs,
      steady_rate_per_sec: steadyRatePerSec,
    },
  };
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes("--warm")) {
    process.stdout.write(`${JSON.stringify({ type: "ready", protocol: 1, pid: process.pid })}\n`);
    const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
    for await (const line of rl) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const msg = JSON.parse(trimmed);
      if (msg.type === "quit") {
        rl.close();
        process.exit(0);
      }
      if (msg.type === "run") {
        try {
          const result = await runTrial(msg.spec);
          process.stdout.write(`${JSON.stringify({ type: "done", id: msg.id, result })}\n`);
        } catch (err) {
          process.stdout.write(
            `${JSON.stringify({ type: "error", id: msg.id, message: String(err) })}\n`,
          );
        }
      }
    }
    return;
  }
  const specIdx = args.indexOf("--spec");
  const outIdx = args.indexOf("--out");
  if (specIdx === -1 || outIdx === -1) {
    process.stderr.write("usage: adapter.mjs --spec <spec.json> --out <out.json> | --warm\n");
    process.exit(2);
  }
  const spec = JSON.parse(fs.readFileSync(args[specIdx + 1], "utf8"));
  const result = await runTrial(spec);
  fs.writeFileSync(args[outIdx + 1], JSON.stringify(result, null, 2));
}

main().catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
