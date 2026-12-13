// Goodfetch's docs site at goodfetch.dev/docs (ADRs 0030 and 0097). It
// builds the source tree `xtask docs-site render` writes: one docs instance
// whose root holds the chooser, the release notes and the benchmark results,
// and whose `collie/` and `foxhound/` hold each Product's section. The build
// fails on what Docusaurus would only warn about (TESTING.md, Docs site).
import { existsSync, realpathSync } from "node:fs";
import { fileURLToPath } from "node:url";
import type { Options as DocsOptions } from "@docusaurus/plugin-content-docs";
import type { Options as ClassicThemeOptions } from "@docusaurus/theme-classic";
import type { Config, ThemeConfig } from "@docusaurus/types";
import { codeThemes } from "./src/code-themes.ts";
import { createLanguageCheck } from "./src/language-check.ts";
import llmsPlugin from "./src/llms-plugin.ts";
import { searchOptions } from "./src/search.ts";
import { directivesUsed } from "./src/strict-markdown.ts";
import { createTwoslashCheckController } from "./src/twoslash-check.ts";
import { readVersions, versionsConfig } from "./src/versions.ts";

// The rendered tree, by its real path: webpack hands the Markdown loader each
// page's real path, and the docs plugin finds a page's metadata by the path
// it was given, so a `target/` that is a link would leave every page without
// its metadata.
const rendered = fileURLToPath(new URL("../target/docs-site/source", import.meta.url));
if (!existsSync(rendered)) {
  throw new Error(`${rendered} is missing; run \`pnpm run render\` first`);
}
const source = realpathSync(rendered);
const repoRoot = realpathSync(fileURLToPath(new URL("..", import.meta.url)));
const docsDir = `${source}/docs`;
const languageCheck = createLanguageCheck({
  docsDir,
  repoRoot,
  outputPath: fileURLToPath(new URL("../target/docs-site/language-check.json", import.meta.url)),
});
const twoslashCheck = createTwoslashCheckController({
  docsDir,
  repoRoot,
  cachePath: fileURLToPath(new URL("../target/docs-site/twoslash-cache.json", import.meta.url)),
  timingsPath: fileURLToPath(new URL("../target/docs-site/twoslash-timings.json", import.meta.url)),
});

function languageCheckWritePlugin() {
  return {
    name: "goodfetch-language-check",
    postBuild(): void {
      languageCheck.write();
      twoslashCheck.write();
    },
  };
}

const config: Config = {
  title: "Goodfetch",
  tagline: "Browser automation and crawling that run on your machine",
  url: "https://goodfetch.dev",
  baseUrl: "/docs/",
  trailingSlash: false,
  onBrokenLinks: "throw",
  onBrokenAnchors: "throw",
  onDuplicateRoutes: "throw",
  markdown: {
    format: "detect",
    hooks: { onBrokenMarkdownLinks: "throw", onBrokenMarkdownImages: "throw" },
  },
  i18n: { defaultLocale: "en", locales: ["en"] },
  plugins: [
    llmsPlugin,
    languageCheckWritePlugin,
    [
      "@docusaurus/plugin-content-docs",
      {
        path: docsDir,
        sidebarPath: `${source}/sidebars.json`,
        routeBasePath: "/",
        ...versionsConfig(readVersions(fileURLToPath(new URL("versions.json", import.meta.url)))),
        beforeDefaultRemarkPlugins: [languageCheck.remarkPlugin, twoslashCheck.remarkPlugin],
        remarkPlugins: [directivesUsed],
      } satisfies DocsOptions,
    ],
    "@docusaurus/plugin-content-pages",
    "@docusaurus/plugin-sitemap",
  ],
  themes: [
    [
      "@docusaurus/theme-classic",
      { customCss: "./src/css/custom.css" } satisfies ClassicThemeOptions,
    ],
    ["@easyops-cn/docusaurus-search-local", { ...searchOptions }],
  ],
  themeConfig: {
    colorMode: { respectPrefersColorScheme: true },
    navbar: {
      title: "Goodfetch",
      items: [
        { type: "custom-productSwitcher", position: "left" },
        { type: "docsVersionDropdown", position: "right" },
        {
          href: "https://github.com/goodfetch/goodfetch",
          label: "GitHub",
          position: "right",
        },
      ],
    },
    footer: {
      links: [
        {
          title: "Docs",
          items: [
            { label: "Choose a Product", to: "/" },
            { label: "Accessibility statement", to: "/accessibility" },
          ],
        },
      ],
    },
    prism: { ...codeThemes },
  } satisfies ThemeConfig,
};

export default config;
