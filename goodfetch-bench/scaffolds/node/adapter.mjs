// Cross-platform Node.js competitor adapter scaffold (spec #4144, ticket #4172).
// Speaks both `--spec <in> --out <out>` (cold) and `--warm` NDJSON (ready -> run -> done -> quit).
import http from "node:http";
import { isDisallowed, parseDisallowRules, runAdapterCli } from "./runtime.mjs";

function parseHostPort(addr) {
  const idx = addr.lastIndexOf(":");
  return { host: addr.slice(0, idx), port: Number(addr.slice(idx + 1)) };
}

function httpGet(pgAddr, rawUrl, timeoutMs) {
  return new Promise((resolve, reject) => {
    const parsed = new URL(rawUrl);
    const { host, port } = parseHostPort(pgAddr);
    const req = http.request(
      {
        host,
        port,
        method: "GET",
        path: `${parsed.pathname}${parsed.search}`,
        headers: { Host: parsed.host, Connection: "close" },
        agent: false,
        signal: AbortSignal.timeout(timeoutMs),
      },
      (res) => {
        const chunks = [];
        res.on("error", reject);
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          const status = res.statusCode ?? 0;
          if (status === 429 || status >= 500) {
            reject(new Error(`${rawUrl} returned HTTP ${status}`));
            return;
          }
          const buf = Buffer.concat(chunks);
          resolve({
            status,
            location: res.headers.location,
            body: buf.toString("utf8"),
            bytes: buf.length,
          });
        });
      },
    );
    req.on("error", reject);
    req.end();
  });
}

function extractLinks(html, baseUrl) {
  const links = [];
  const regex = /<a\s[^>]*href=["']([^"']+)["']/gi;
  let match;
  while ((match = regex.exec(html)) !== null) {
    try {
      links.push(new URL(match[1], baseUrl).toString());
    } catch {
      // Ignore malformed hrefs.
    }
  }
  return links;
}

async function runTrial(spec) {
  const started = performance.now();
  const timeoutMs = Math.max(1, Number(spec.timeout_ms ?? 30000));
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const queue = [spec.seed_url];
  const visited = new Set();
  const robotsCache = new Map();
  const items = [];
  let pageAttempts = 0;
  let error;

  while (queue.length > 0 && items.length < targetPages) {
    const currentUrl = queue.shift();
    if (visited.has(currentUrl)) continue;
    visited.add(currentUrl);

    const parsed = new URL(currentUrl);
    let resp;
    try {
      if (spec.respect_robots) {
        if (!robotsCache.has(parsed.host)) {
          const robotsUrl = `${parsed.origin}/robots.txt`;
          const robotsResp = await httpGet(spec.proving_ground_addr, robotsUrl, timeoutMs);
          robotsCache.set(
            parsed.host,
            robotsResp.status === 200 ? parseDisallowRules(robotsResp.body) : [],
          );
        }
        if (isDisallowed(parsed.pathname, robotsCache.get(parsed.host))) continue;
      }

      pageAttempts += 1;
      resp = await httpGet(spec.proving_ground_addr, currentUrl, timeoutMs);
      // The raw graph can move a page once within the same origin.
      if (resp.status === 301 && resp.location && !spec.respect_robots) {
        const moved = new URL(resp.location, currentUrl);
        if (moved.origin !== parsed.origin) throw new Error("unexpected redirect origin");
        resp = await httpGet(spec.proving_ground_addr, moved.href, timeoutMs);
      }
    } catch (err) {
      error = String(err);
      break;
    }
    if (resp.status === 200) {
      items.push({ url: currentUrl, status: resp.status, bytes: resp.bytes });
      for (const nextUrl of extractLinks(resp.body, currentUrl)) {
        if (!visited.has(nextUrl)) queue.push(nextUrl);
      }
    }
  }

  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : (error ?? `fetched ${items.length}/${targetPages} pages`),
    pages_fetched: items.length,
    items,
    http_client: {
      page_attempts: pageAttempts,
      budget_rejections: null,
      settings: {
        worker_limit: 1,
        page_budget: null,
        request_timeout_ms: timeoutMs,
        retry_limit: 0,
        transport_retry_limit: 0,
        client_scope: "request",
        policy_scope: spec.respect_robots ? "job" : "disabled",
        document_cache: "bypassed",
      },
    },
    browser_launched: false,
    elapsed_ms: performance.now() - started,
  };
}

runAdapterCli({ runTrial }).catch((err) => {
  process.stderr.write(`${String(err)}\n`);
  process.exit(1);
});
