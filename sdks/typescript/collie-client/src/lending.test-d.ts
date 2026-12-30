// Type-level tests for `lendToPlaywright` and `lendToPuppeteer` (ADRs 0089,
// 0099; issue #1325): verifies return-type inference from structural Playwright
// and Puppeteer shapes (both `wsOptions.headers` and legacy top-level `headers`)
// and rejection of mismatched library objects.
import { describe, expectTypeOf, test } from "vitest";
import type { Page } from "./generated/handles.ts";
import {
  lendToPlaywright,
  lendToPuppeteer,
  type PlaywrightChromium,
  type PuppeteerLauncher,
} from "./lending.ts";

interface StubPlaywrightPage {
  readonly brand: "playwright-page";
  goto(url: string): Promise<void>;
  close(): Promise<void>;
}

interface StubPuppeteerPage {
  readonly brand: "puppeteer-page";
  goto(url: string): Promise<void>;
  close(): Promise<void>;
}

async function checkPlaywright(
  page: Page,
  chromium: {
    connectOverCDP(
      endpointURL: string,
      options?: { headers?: Record<string, string>; noDefaults?: boolean },
    ): Promise<{
      contexts(): { pages(): StubPlaywrightPage[] }[];
      close(options?: { reason?: string }): Promise<void>;
      on(event: "disconnected", listener: (browser: unknown) => void): unknown;
    }>;
  },
): Promise<void> {
  const pwPage = await lendToPlaywright(page, chromium);
  expectTypeOf(pwPage).toEqualTypeOf<StubPlaywrightPage>();
  expectTypeOf(chromium).toExtend<PlaywrightChromium<StubPlaywrightPage>>();
}

async function checkModernPuppeteer(
  page: Page,
  puppeteer: {
    connect(options: {
      browserWSEndpoint?: string;
      defaultViewport?: { width: number; height: number } | null;
      wsOptions?: { headers?: Record<string, string>; keepAlive?: boolean };
    }): Promise<{
      pages(): Promise<StubPuppeteerPage[]>;
      close(): Promise<void>;
      disconnect(): Promise<void>;
    }>;
  },
): Promise<void> {
  const pptrPage = await lendToPuppeteer(page, puppeteer);
  expectTypeOf(pptrPage).toEqualTypeOf<StubPuppeteerPage>();
  expectTypeOf(puppeteer).toExtend<PuppeteerLauncher<StubPuppeteerPage>>();
}

async function checkLegacyPuppeteer(
  page: Page,
  puppeteer: {
    connect(options: {
      browserWSEndpoint?: string;
      defaultViewport?: { width: number; height: number } | null;
      headers?: Record<string, string>;
    }): Promise<{
      pages(): Promise<StubPuppeteerPage[]>;
      close(): Promise<void>;
      disconnect(): Promise<void>;
    }>;
  },
): Promise<void> {
  const pptrPage = await lendToPuppeteer(page, puppeteer);
  expectTypeOf(pptrPage).toEqualTypeOf<StubPuppeteerPage>();
  expectTypeOf(puppeteer).toExtend<PuppeteerLauncher<StubPuppeteerPage>>();
}

async function checkMismatchedLibraries(
  page: Page,
  puppeteerLike: PuppeteerLauncher<StubPuppeteerPage>,
  playwrightLike: PlaywrightChromium<StubPlaywrightPage>,
): Promise<void> {
  // @ts-expect-error -- a Puppeteer-shaped object is not a Playwright chromium BrowserType
  await lendToPlaywright(page, puppeteerLike);
  // @ts-expect-error -- a Playwright-shaped object is not a Puppeteer launcher
  await lendToPuppeteer(page, playwrightLike);
}

describe("lending helper types", () => {
  test("lendToPlaywright infers the Playwright page type from chromium", () => {
    expectTypeOf(checkPlaywright).toBeFunction();
  });

  test("lendToPuppeteer accepts both wsOptions.headers and legacy top-level headers launchers", () => {
    expectTypeOf(checkModernPuppeteer).toBeFunction();
    expectTypeOf(checkLegacyPuppeteer).toBeFunction();
  });

  test("rejects mismatched library objects", () => {
    expectTypeOf(checkMismatchedLibraries).toBeFunction();
  });
});
