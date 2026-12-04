// Verifies the merged single-pass sitemap sweep (Spec #4301 / #4310):
// - clean pages pass in one traversal (one request per page),
// - a planted console error on any page fails the sweep,
// - a planted missing or wrong footer accessibility-statement link fails the sweep.
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test as base } from "@playwright/test";
import { expect, test, watchPageErrors } from "@goodfetch/test-support/playwright";
import { serveStatic, type StaticServer } from "@goodfetch/test-support/serve-static";
import { shardSitemapPages, sweepSitemapPages, type SiteUrls } from "../sitemap-sweep.ts";

interface FixtureSite {
  readonly dir: string;
  readonly server: StaticServer;
  readonly site: SiteUrls;
  close(): Promise<void>;
}

async function createFixtureSite(files: Readonly<Record<string, string>>): Promise<FixtureSite> {
  const dir = mkdtempSync(join(tmpdir(), "goodfetch-sitemap-sweep-"));
  for (const [name, content] of Object.entries(files)) {
    writeFileSync(join(dir, name), content, "utf8");
  }
  const server = await serveStatic(dir, "/docs/");
  return {
    dir,
    server,
    site: { at: (path) => new URL(path, server.url).href },
    async close(): Promise<void> {
      await server.close();
      rmSync(dir, { recursive: true, force: true });
    },
  };
}

const VALID_PAGE = `<!doctype html>
<html lang="en" data-has-hydrated="true">
  <head><meta charset="utf-8"><title>Doc</title></head>
  <body>
    <main><h1>Doc</h1></main>
    <footer><a href="/docs/accessibility">Accessibility statement</a></footer>
  </body>
</html>`;

test.describe("single-pass sitemap sweep", () => {
  test("passes when every page hydrates cleanly and links the accessibility statement", async ({
    context,
  }) => {
    const fixture = await createFixtureSite({
      "a.html": VALID_PAGE,
      "b.html": VALID_PAGE,
    });
    try {
      const requested = new Map<string, number>();
      context.on("request", (request) => {
        if (request.resourceType() === "document") {
          const pathname = new URL(request.url()).pathname;
          requested.set(pathname, (requested.get(pathname) ?? 0) + 1);
        }
      });
      await sweepSitemapPages(context, fixture.site, ["a.html", "b.html"], 2);
      expect(requested.get("/docs/a.html")).toBe(1);
      expect(requested.get("/docs/b.html")).toBe(1);
    } finally {
      await fixture.close();
    }
  });

  base("fails when a sitemap page emits a planted console error", async ({ context }) => {
    const fixture = await createFixtureSite({
      "a.html": VALID_PAGE,
      "boom.js": 'console.error("planted-sitemap-console-error");\n',
      "bad.html": `<!doctype html>
<html lang="en" data-has-hydrated="true">
  <head><meta charset="utf-8"><title>Bad</title><script src="/docs/boom.js"></script></head>
  <body>
    <main><h1>Bad</h1></main>
    <footer><a href="/docs/accessibility">Accessibility statement</a></footer>
  </body>
</html>`,
    });
    try {
      const watch = await watchPageErrors(context);
      await sweepSitemapPages(context, fixture.site, ["a.html", "bad.html"], 1);
      await expect(watch.check()).rejects.toMatchObject({ code: "page_errors" });
      expect(watch.errors.some((error) => error.kind === "console")).toBe(true);
    } finally {
      await fixture.close();
    }
  });

  test("fails when a sitemap page is missing the footer accessibility statement link", async ({
    context,
  }) => {
    const fixture = await createFixtureSite({
      "a.html": VALID_PAGE,
      "missing-footer.html": `<!doctype html>
<html lang="en" data-has-hydrated="true">
  <head><meta charset="utf-8"><title>No footer link</title></head>
  <body>
    <main><h1>No footer link</h1></main>
    <footer><a href="/docs/other">Other</a></footer>
  </body>
</html>`,
    });
    try {
      await expect(
        sweepSitemapPages(context, fixture.site, ["a.html", "missing-footer.html"], 1),
      ).rejects.toThrow();
    } finally {
      await fixture.close();
    }
  });

  test("shards sitemap pages disjointly with complete coverage", () => {
    const pages = Array.from({ length: 25 }, (_, i) => `page-${i}.html`);
    const shardCount = 8;
    const seen: string[] = [];
    for (let shard = 0; shard < shardCount; shard++) {
      seen.push(...shardSitemapPages(pages, shard, shardCount));
    }
    expect(seen).toHaveLength(pages.length);
    expect(new Set(seen)).toEqual(new Set(pages));
    expect(() => shardSitemapPages(pages, 0, 0)).toThrow(RangeError);
    expect(() => shardSitemapPages(pages, -1, 8)).toThrow(RangeError);
    expect(() => shardSitemapPages(pages, 8, 8)).toThrow(RangeError);
  });
});
