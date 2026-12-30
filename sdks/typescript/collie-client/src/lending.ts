// Lending helpers for third-party CDP automation libraries (ADRs 0077, 0089,
// 0095 and 0099; issue #1325): free functions of `@goodfetch/collie-client`
// (re-exported by `@goodfetch/collie` and `@goodfetch/foxhound`) that take the
// `Page` and then the program's own library object (`chromium` or `puppeteer`),
// matched by structural shape so no Goodfetch SDK depends on Playwright or
// Puppeteer (G7).
//
// Each helper opens a scoped `CDPEndpoint` via `page.lend()`, connects the
// library with its safe options (`noDefaults: true` for Playwright;
// `defaultViewport: null` for Puppeteer), and returns the library's page object
// for the lent page. Closing the returned object (or the library's connected
// browser) ends the attach cleanly and never closes the browser or Collie's
// page.
import type { CDPEndpoint } from "./cdp-endpoint.ts";
import { AttachEndedError, UnavailableError } from "./generated/errors.ts";
import type { Page } from "./generated/handles.ts";
import { isGoodfetchError } from "./goodfetch-error.ts";

/**
 * Options for {@link lendToPlaywright} and {@link lendToPuppeteer}.
 *
 * @experimental
 */
export interface LendHelperOptions {
  /** Cancels the `page.lend()` request before the endpoint opens. */
  readonly signal?: AbortSignal | undefined;
}

/**
 * The subset of a Playwright `BrowserContext` used by {@link lendToPlaywright}, matched by shape (G7).
 *
 * @experimental
 */
export interface PlaywrightBrowserContext<P> {
  pages(): readonly P[];
}

/**
 * The subset of a Playwright `Browser` used by {@link lendToPlaywright}, matched by shape (G7).
 *
 * @experimental
 */
export interface PlaywrightBrowser<P> {
  contexts(): readonly PlaywrightBrowserContext<P>[];
  close(): Promise<void>;
  on?(event: "disconnected", listener: () => void): unknown;
}

/**
 * The subset of Playwright's `chromium` `BrowserType` used by {@link lendToPlaywright}, matched by shape (G7).
 *
 * @experimental
 */
export interface PlaywrightChromium<P> {
  connectOverCDP(
    endpointURL: string,
    options: {
      readonly headers: Record<string, string>;
      readonly noDefaults: boolean;
    },
  ): Promise<PlaywrightBrowser<P>>;
}

/**
 * Puppeteer `connect` options for versions that accept `wsOptions.headers` (Puppeteer 25.10+).
 *
 * @experimental
 */
export interface PuppeteerWsConnectOptions {
  readonly browserWSEndpoint: string;
  readonly defaultViewport: null;
  readonly wsOptions: {
    readonly headers: Record<string, string>;
  };
}

/**
 * Puppeteer `connect` options for versions that accept top-level `headers` (Puppeteer before 25.10).
 *
 * @experimental
 */
export interface PuppeteerLegacyConnectOptions {
  readonly browserWSEndpoint: string;
  readonly defaultViewport: null;
  readonly headers: Record<string, string>;
}

/**
 * The subset of a Puppeteer `Browser` used by {@link lendToPuppeteer}, matched by shape (G7).
 *
 * @experimental
 */
export interface PuppeteerBrowser<P> {
  pages(): Promise<readonly P[]>;
  close(): Promise<void>;
  disconnect?(): Promise<void> | void;
  on?(event: "disconnected", listener: () => void): unknown;
}

/**
 * Connect options accepted by {@link PuppeteerLauncher.connect}.
 *
 * @experimental
 */
export type PuppeteerConnectOptions = PuppeteerWsConnectOptions | PuppeteerLegacyConnectOptions;

/**
 * The subset of Puppeteer's launcher used by {@link lendToPuppeteer}, matched by shape (G7).
 * Accepts both versions that take `wsOptions.headers` and earlier versions that take top-level `headers`.
 *
 * @experimental
 */
export interface PuppeteerLauncher<P> {
  connect(options: PuppeteerConnectOptions): Promise<PuppeteerBrowser<P>>;
}

type PuppeteerHeaderMode = "wsOptions" | "headers";

/**
 * Per-launcher cache of whether a Puppeteer instance reads `wsOptions.headers`
 * or requires legacy top-level `headers`, keyed weakly by the launcher object.
 */
const puppeteerHeaderModes = new WeakMap<object, PuppeteerHeaderMode>();

const ATTACH_ENDED_RE = /\battach_ended:\s*([a-z0-9_]+)\b/i;

function isObjectValue(value: unknown): value is object {
  return typeof value === "object" && value !== null;
}

function translateAttachEnded(error: unknown, operation: string): unknown {
  if (isGoodfetchError(error) || !(error instanceof Error)) {
    return error;
  }
  const match = ATTACH_ENDED_RE.exec(error.message);
  const reason = match?.[1];
  if (reason === undefined) {
    return error;
  }
  return new AttachEndedError(error.message, {
    operation,
    details: { reason },
    cause: error,
  });
}

async function safeCloseEndpoint(endpoint: CDPEndpoint): Promise<void> {
  try {
    await endpoint.close();
  } catch {
    // Best-effort cleanup while unwinding a failed connect or external disconnect.
  }
}

function defineCloser(target: unknown, endAttach: () => Promise<void>): void {
  if (!isObjectValue(target)) {
    return;
  }
  Object.defineProperty(target, "close", {
    value: endAttach,
    configurable: true,
    writable: true,
  });
  Object.defineProperty(target, Symbol.asyncDispose, {
    value: endAttach,
    configurable: true,
    writable: true,
  });
}

async function connectPuppeteer<P>(
  puppeteer: PuppeteerLauncher<P>,
  url: string,
  headers: Record<string, string>,
): Promise<PuppeteerBrowser<P>> {
  const known = puppeteerHeaderModes.get(puppeteer);
  if (known === "wsOptions") {
    return await puppeteer.connect({
      browserWSEndpoint: url,
      defaultViewport: null,
      wsOptions: { headers: { ...headers } },
    });
  }
  if (known === "headers") {
    return await puppeteer.connect({
      browserWSEndpoint: url,
      defaultViewport: null,
      headers: { ...headers },
    });
  }

  let wsOptionsHeadersRead = false;
  const wsOptions: { readonly headers: Record<string, string> } = {
    get headers(): Record<string, string> {
      wsOptionsHeadersRead = true;
      return { ...headers };
    },
  };

  try {
    const browser = await puppeteer.connect({
      browserWSEndpoint: url,
      defaultViewport: null,
      wsOptions,
    });
    puppeteerHeaderModes.set(puppeteer, "wsOptions");
    return browser;
  } catch (firstError) {
    if (wsOptionsHeadersRead) {
      puppeteerHeaderModes.set(puppeteer, "wsOptions");
      throw firstError;
    }
    puppeteerHeaderModes.set(puppeteer, "headers");
    return await puppeteer.connect({
      browserWSEndpoint: url,
      defaultViewport: null,
      headers: { ...headers },
    });
  }
}

/**
 * Lends `page` and connects the program's Playwright `chromium` browser type to
 * its scoped CDP endpoint with `noDefaults: true` and the per-attach token in
 * `headers`, returning Playwright's page object for the lent page (ADRs 0089,
 * 0099).
 *
 * Closing the returned page object (via `close()` or `await using`) or closing
 * Playwright's connected browser ends the attach cleanly, re-applies the
 * Session's state, and never closes the browser or Collie's page. Requires
 * Playwright 1.60 or later for `noDefaults`.
 *
 * @experimental
 */
export async function lendToPlaywright<P>(
  page: Page,
  chromium: PlaywrightChromium<P>,
  options?: LendHelperOptions,
): Promise<P> {
  const endpoint = await page.lend(
    options?.signal === undefined ? undefined : { signal: options.signal },
  );
  let browser: PlaywrightBrowser<P> | undefined;
  try {
    browser = await chromium.connectOverCDP(endpoint.url(), {
      headers: { ...endpoint.headers() },
      noDefaults: true,
    });
    const lentPage = browser.contexts()[0]?.pages()[0];
    if (lentPage === undefined) {
      throw new UnavailableError("Playwright connected to the lent endpoint but found no page.", {
        code: "unavailable",
        group: "unavailable",
        operation: "lendToPlaywright",
        retryable: false,
      });
    }

    const closeBrowser = browser.close.bind(browser);
    let ending: Promise<void> | undefined;
    const endAttach = (): Promise<void> => {
      if (ending !== undefined) {
        return ending;
      }
      ending = (async () => {
        let libraryError: unknown;
        let hasLibraryError = false;
        try {
          await closeBrowser();
        } catch (error) {
          libraryError = error;
          hasLibraryError = true;
        } finally {
          await endpoint.close();
        }
        if (hasLibraryError) {
          throw libraryError;
        }
      })();
      return ending;
    };

    defineCloser(lentPage, endAttach);
    defineCloser(browser, endAttach);
    browser.on?.("disconnected", () => {
      void safeCloseEndpoint(endpoint);
    });

    return lentPage;
  } catch (error) {
    if (browser !== undefined) {
      try {
        await browser.close();
      } catch {
        // Ignore cleanup failure while propagating the connect error.
      }
    }
    await safeCloseEndpoint(endpoint);
    throw translateAttachEnded(error, "lendToPlaywright");
  }
}

/**
 * Lends `page` and connects the program's `puppeteer` (or `puppeteer-core`)
 * launcher to its scoped CDP endpoint with `defaultViewport: null`, returning
 * Puppeteer's page object for the lent page (ADRs 0089, 0099).
 *
 * The per-attach token is sent via `wsOptions.headers` when the installed
 * Puppeteer accepts it (Puppeteer 25.10+) and falls back to top-level `headers`
 * on earlier versions, chosen by runtime shape. Closing the returned page
 * object (via `close()` or `await using`), calling `browser.close()`, or
 * calling `browser.disconnect()` ends the attach cleanly, re-applies the
 * Session's state, and never closes the browser or Collie's page.
 *
 * @experimental
 */
export async function lendToPuppeteer<P>(
  page: Page,
  puppeteer: PuppeteerLauncher<P>,
  options?: LendHelperOptions,
): Promise<P> {
  const endpoint = await page.lend(
    options?.signal === undefined ? undefined : { signal: options.signal },
  );
  let browser: PuppeteerBrowser<P> | undefined;
  try {
    browser = await connectPuppeteer(puppeteer, endpoint.url(), { ...endpoint.headers() });
    const pages = await browser.pages();
    const lentPage = pages[0];
    if (lentPage === undefined) {
      throw new UnavailableError("Puppeteer connected to the lent endpoint but found no page.", {
        code: "unavailable",
        group: "unavailable",
        operation: "lendToPuppeteer",
        retryable: false,
      });
    }

    const closeBrowser = browser.close.bind(browser);
    const disconnectBrowser = browser.disconnect?.bind(browser);
    let closingViaBrowserClose = false;
    let ending: Promise<void> | undefined;

    const endAttach = (): Promise<void> => {
      if (ending !== undefined) {
        return ending;
      }
      ending = (async () => {
        let libraryError: unknown;
        let hasLibraryError = false;
        closingViaBrowserClose = true;
        try {
          await closeBrowser();
        } catch (error) {
          libraryError = error;
          hasLibraryError = true;
        } finally {
          closingViaBrowserClose = false;
          await endpoint.close();
        }
        if (hasLibraryError) {
          throw libraryError;
        }
      })();
      return ending;
    };

    const endViaDisconnect = async (): Promise<void> => {
      if (closingViaBrowserClose) {
        await disconnectBrowser?.();
        return;
      }
      if (ending !== undefined) {
        await ending;
        return;
      }
      ending = (async () => {
        let libraryError: unknown;
        let hasLibraryError = false;
        try {
          await disconnectBrowser?.();
        } catch (error) {
          libraryError = error;
          hasLibraryError = true;
        } finally {
          await endpoint.close();
        }
        if (hasLibraryError) {
          throw libraryError;
        }
      })();
      await ending;
    };

    defineCloser(lentPage, endAttach);
    defineCloser(browser, endAttach);
    if (disconnectBrowser !== undefined && isObjectValue(browser)) {
      Object.defineProperty(browser, "disconnect", {
        value: endViaDisconnect,
        configurable: true,
        writable: true,
      });
    }
    browser.on?.("disconnected", () => {
      void safeCloseEndpoint(endpoint);
    });

    return lentPage;
  } catch (error) {
    if (browser !== undefined) {
      try {
        await browser.close();
      } catch {
        // Ignore cleanup failure while propagating the connect error.
      }
    }
    await safeCloseEndpoint(endpoint);
    throw translateAttachEnded(error, "lendToPuppeteer");
  }
}
