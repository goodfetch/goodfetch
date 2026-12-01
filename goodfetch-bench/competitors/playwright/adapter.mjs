// Layer 3 Playwright (`playwright 1.64.1`) competitor adapter speaking symmetric
// `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON) protocols
// (spec #4144, ticket #4175).
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import { chromium } from "playwright";

function findChromiumExecutable() {
  const envBin = process.env.CHROME_BIN || process.env.GOODFETCH_CHROME_BIN;
  if (envBin && fs.existsSync(envBin)) {
    return envBin;
  }
  const home = os.homedir();
  const roots = [
    path.join(home, ".cache", "goodfetch", "chrome-for-testing"),
    path.join(home, ".cache", "puppeteer", "chrome-headless-shell"),
    path.join(home, ".cache", "puppeteer", "chrome"),
  ];
  const candidateNames =
    process.platform === "win32"
      ? ["chrome.exe", "chrome-headless-shell.exe"]
      : ["chrome", "chrome-headless-shell", "Chromium"];
  for (const root of roots) {
    if (!fs.existsSync(root)) continue;
    const queue = [root];
    while (queue.length > 0) {
      const current = queue.shift();
      let entries;
      try {
        entries = fs.readdirSync(current, { withFileTypes: true });
      } catch {
        continue;
      }
      for (const entry of entries) {
        const full = path.join(current, entry.name);
        if (entry.isDirectory()) {
          queue.push(full);
        } else if (candidateNames.includes(entry.name)) {
          return full;
        }
      }
    }
  }
  return undefined;
}

async function runTrial(spec) {
  const started = performance.now();
  const targetPages = Math.max(1, Number(spec.expected_pages || 1));
  const executablePath = findChromiumExecutable();
  const pgAddr = spec.proving_ground_addr;
  const hostIp = pgAddr.slice(0, pgAddr.lastIndexOf(":"));
  const browser = await chromium.launch({
    headless: true,
    executablePath,
    args: [`--host-resolver-rules=MAP *.test ${hostIp},MAP *.localhost ${hostIp}`],
  });

  const items = [];
  const seen = new Set();
  const queue = [spec.seed_url];

  try {
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    const page = await context.newPage();
    while (queue.length > 0 && items.length < targetPages) {
      const url = queue.shift();
      if (seen.has(url)) continue;
      seen.add(url);
      const resp = await page.goto(url, { waitUntil: "load", timeout: spec.timeout_ms || 30000 });
      const status = resp?.status() ?? 0;
      if (status === 200) {
        const html = await page.content();
        items.push({ url, status, bytes: Buffer.byteLength(html) });
        if (items.length < targetPages) {
          const hrefs = await page.evaluate(() =>
            Array.from(document.querySelectorAll("a[href]")).map((a) => a.href),
          );
          for (const href of hrefs) {
            if (!seen.has(href)) queue.push(href);
          }
        }
      }
    }
    await context.close();
  } finally {
    await browser.close();
  }

  const ok = items.length >= targetPages;
  return {
    ok,
    error: ok ? null : `Playwright fetched ${items.length}/${targetPages} pages`,
    pages_fetched: items.length,
    items,
    browser_launched: true,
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
