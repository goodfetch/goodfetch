// Cross-platform Node.js competitor adapter scaffold (spec #4144, ticket #4172).
// Speaks both `--spec <in> --out <out>` (cold) and `--warm` NDJSON (ready -> run -> done -> quit).
import fs from "node:fs";
import http from "node:http";
import readline from "node:readline";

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
        timeout: timeoutMs,
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          const buf = Buffer.concat(chunks);
          resolve({ status: res.statusCode ?? 0, body: buf.toString("utf8"), bytes: buf.length });
        });
      },
    );
    req.on("timeout", () => req.destroy(new Error("request timeout")));
    req.on("error", reject);
    req.end();
  });
}

function parseDisallowRules(robotsTxt) {
  const rules = [];
  let applies = false;
  for (const rawLine of robotsTxt.split(/\r?\n/)) {
    const line = rawLine.split("#")[0].trim();
    if (!line) continue;
    const lower = line.toLowerCase();
    if (lower.startsWith("user-agent:")) {
      const agent = line.slice("user-agent:".length).trim();
      applies = agent === "*";
    } else if (applies && lower.startsWith("disallow:")) {
      const pattern = line.slice("disallow:".length).trim();
      if (pattern) rules.push(pattern);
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
  const timeoutMs = Math.max(1000, Number(spec.timeout_ms || 30000));
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const queue = [spec.seed_url];
  const visited = new Set();
  const robotsCache = new Map();
  const items = [];

  while (queue.length > 0 && items.length < targetPages) {
    const currentUrl = queue.shift();
    if (visited.has(currentUrl)) continue;
    visited.add(currentUrl);

    const parsed = new URL(currentUrl);
    if (spec.respect_robots) {
      if (!robotsCache.has(parsed.host)) {
        const robotsUrl = `${parsed.protocol}//${parsed.host}/robots.txt`;
        const robotsResp = await httpGet(spec.proving_ground_addr, robotsUrl, timeoutMs);
        robotsCache.set(
          parsed.host,
          robotsResp.status === 200 ? parseDisallowRules(robotsResp.body) : [],
        );
      }
      if (isDisallowed(parsed.pathname, robotsCache.get(parsed.host))) {
        continue;
      }
    }

    const resp = await httpGet(spec.proving_ground_addr, currentUrl, timeoutMs);
    if (resp.status === 200) {
      items.push({ url: currentUrl, status: resp.status, bytes: resp.bytes });
      for (const nextUrl of extractLinks(resp.body, currentUrl)) {
        if (!visited.has(nextUrl)) queue.push(nextUrl);
      }
    }
  }

  return {
    ok: items.length >= targetPages,
    error: items.length >= targetPages ? null : `fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: false,
    elapsed_ms: performance.now() - started,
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
