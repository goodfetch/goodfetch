// Strictly on-demand Playwright lab configuration for the documentation website
// (ADR 0071, owner decision D7): runs paired PerformanceObserver CWV/LoAF checks
// and the 100-route fuite-style SPA memory-leak soak against the built site.
// Files use `*.lab.ts` so the root `playwright.config.ts` (`**/*.spec.ts`) never
// discovers or runs them during fast PR merge gates.
import { defineConfig, type PlaywrightTestConfig } from "@playwright/test";

const config: PlaywrightTestConfig = defineConfig({
  testDir: "./tests/lab",
  testMatch: "**/*.lab.ts",
  outputDir: "../target/junit/playwright-lab",
  retries: 0,
  forbidOnly: true,
  fullyParallel: false,
  workers: 1,
  timeout: 300_000,
  reporter: [["list"]],
  use: {
    browserName: "chromium",
    headless: true,
    trace: "retain-on-failure",
  },
});

export default config;
