// Upstream `fuite --scenario website/scripts/fuite-scenario.mjs <url>` adapter
// for operators running the external `fuite` CLI against a locally served docs
// site (`pnpm dlx fuite --iterations 100 --scenario website/scripts/fuite-scenario.mjs http://127.0.0.1:3000/docs/collie`).
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const websiteDir = resolve(fileURLToPath(new URL("..", import.meta.url)));
const sitemapPath = join(websiteDir, "../target/docs-site/build/sitemap.xml");

function loadRoutes() {
  const xml = readFileSync(sitemapPath, "utf8");
  const all = [...xml.matchAll(/<loc>https:\/\/goodfetch\.dev\/docs\/([^<]*)<\/loc>/g)]
    .map(([, path = ""]) => path)
    .toSorted((a, b) => a.localeCompare(b));
  const unique = [...new Set(all)];
  const count = Math.min(100, unique.length);
  const selected = [];
  for (let i = 0; i < count; i += 1) {
    selected.push(unique[Math.floor((i * unique.length) / count)]);
  }
  return selected;
}

const routes = loadRoutes();
let cursor = 0;

export async function setup(page) {
  await page.waitForSelector('html[data-has-hydrated="true"]');
}

export async function iteration(page) {
  const route = routes[cursor % routes.length];
  cursor += 1;
  const pathname = route === "" ? "/docs/" : `/docs/${route}`;
  await page.evaluate((target) => {
    window.history.pushState(null, "", target);
    window.dispatchEvent(new PopStateEvent("popstate"));
  }, pathname);
  await page.waitForSelector("main");
  await page.evaluate(() => {
    window.history.pushState(null, "", "/docs/collie");
    window.dispatchEvent(new PopStateEvent("popstate"));
  });
  await page.waitForSelector("main");
}
