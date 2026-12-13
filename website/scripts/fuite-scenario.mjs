// Upstream `fuite --scenario website/scripts/fuite-scenario.mjs <url>` adapter
// for operators running the external `fuite` CLI against a locally served docs
// site (`pnpm dlx fuite --iterations 100 --scenario website/scripts/fuite-scenario.mjs http://127.0.0.1:3000/docs/collie`).
import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const websiteDir = resolve(fileURLToPath(new URL("..", import.meta.url)));
const buildDir = join(websiteDir, "../target/docs-site/build");
const sitemapPath = join(buildDir, "sitemap.xml");

function decodeHtmlEntities(input) {
  return input
    .replaceAll("&amp;", "&")
    .replaceAll("&lt;", "<")
    .replaceAll("&gt;", ">")
    .replaceAll("&quot;", '"')
    .replaceAll("&#39;", "'")
    .replaceAll("&#x27;", "'");
}

function loadRouteExpectation(route) {
  const htmlPath = route === "" ? join(buildDir, "index.html") : join(buildDir, `${route}.html`);
  const actualPath = existsSync(htmlPath) ? htmlPath : join(buildDir, route, "index.html");
  if (!existsSync(actualPath)) {
    throw new Error(`Built HTML missing for fuite route "${route}" under ${buildDir}`);
  }
  const html = readFileSync(actualPath, "utf8");
  const titleMatch = html.match(/<title[^>]*>([^<]+)<\/title>/);
  const mainMatch = html.match(/<main[\s\S]*?<\/main>/);
  const h1Source = mainMatch?.[0] ?? html;
  const h1Match = h1Source.match(/<h1[^>]*>([\s\S]*?)<\/h1>/);
  const docIdMatch = html.match(/docs-doc-id-[^\s"]+/);
  if (!titleMatch?.[1] || !h1Match?.[1]) {
    throw new Error(`Built HTML for "${route}" missing <title> or <h1>`);
  }
  return {
    pathname: route === "" ? "/docs/" : `/docs/${route}`,
    expectedTitle: decodeHtmlEntities(titleMatch[1]).replace(/\s+/g, " ").trim(),
    expectedH1: decodeHtmlEntities(h1Match[1].replace(/<[^>]+>/g, ""))
      .replace(/\s+/g, " ")
      .trim(),
    expectedDocIdClass: docIdMatch?.[0] ?? null,
  };
}

function loadRoutes() {
  const xml = readFileSync(sitemapPath, "utf8");
  const all = [...xml.matchAll(/<loc>https:\/\/goodfetch\.dev\/docs\/([^<]*)<\/loc>/g)]
    .map(([, path = ""]) => path)
    .toSorted((a, b) => a.localeCompare(b));
  const unique = [...new Set(all)];
  const count = Math.min(100, unique.length);
  const selected = [];
  for (let i = 0; i < count; i += 1) {
    selected.push(loadRouteExpectation(unique[Math.floor((i * unique.length) / count)]));
  }
  return selected;
}

const routes = loadRoutes();
const startTarget = loadRouteExpectation("collie");
let cursor = 0;

async function navigateAndWait(page, target) {
  await page.evaluate((pathname) => {
    window.history.pushState(null, "", pathname);
    window.dispatchEvent(new PopStateEvent("popstate"));
  }, target.pathname);
  await page.waitForFunction(
    (expected) => {
      if (window.location.pathname !== expected.pathname) {
        return false;
      }
      const canonical = document.querySelector('link[rel="canonical"]');
      if (!(canonical instanceof HTMLLinkElement)) {
        return false;
      }
      try {
        if (new URL(canonical.href, window.location.origin).pathname !== expected.pathname) {
          return false;
        }
      } catch {
        return false;
      }
      if (document.title.replace(/\s+/g, " ").trim() !== expected.expectedTitle) {
        return false;
      }
      if (
        expected.expectedDocIdClass !== null &&
        !document.documentElement.classList.contains(expected.expectedDocIdClass)
      ) {
        return false;
      }
      const h1 = document.querySelector("main h1");
      if (h1 === null) {
        return false;
      }
      const heading = (h1.textContent ?? "").replace(/\s+/g, " ").trim();
      return heading === expected.expectedH1 && !/page not found/i.test(heading);
    },
    { timeout: 15_000 },
    target,
  );
}

export async function setup(page) {
  await page.waitForSelector('html[data-has-hydrated="true"]');
}

export async function iteration(page) {
  const target = routes[cursor % routes.length];
  cursor += 1;
  await navigateAndWait(page, target);
  await navigateAndWait(page, startTarget);
}
