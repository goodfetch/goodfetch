// What a program can and cannot write in a scope's `settings` (ADR 0083):
// `tsc` fails on a wrong one, as the package's typecheck runs it.
import {
  Collie,
  type PageSettings,
  type Run,
  type RunSettings,
  type SessionSettings,
  type Settings,
} from "@goodfetch/collie";

declare const run: Run;

// Each segment in camelCase, nested as the wire nests the dotted key.
export const runSettings: RunSettings = {
  timeout: { navigation: 30_000 },
  filterLists: { firstPartyScripts: true },
};
export const sessionSettings: SessionSettings = { browser: { accessMode: "stealth" } };
export const pageSettings: PageSettings = { content: { extractor: "trafilatura" } };
// The connection's settings hold a Run's own timeout, as its Runs' default.
export const connectionSettings: Settings = { timeout: { run: 60_000 } };
// `null` clears a setting that can be cleared.
export const cleared: SessionSettings = { proxy: { server: null } };

// @ts-expect-error a Run's own timeout is its start's `timeout`, never its settings
export const runTimeout: RunSettings = { timeout: { run: 60_000 } };
// @ts-expect-error a Session's Access mode is chosen as it opens, never on its page
export const pageAccessMode: PageSettings = { browser: { accessMode: "stealth" } };
// @ts-expect-error a key the catalog does not have
export const unknownKey: RunSettings = { timeout: { navigationDelay: 1 } };
// @ts-expect-error the wire's snake_case is not the TypeScript spelling
export const snake: RunSettings = { filterLists: { first_party_scripts: true } };
// @ts-expect-error a value outside the setting's own
export const wrongValue: SessionSettings = { browser: { accessMode: "fast" } };
// @ts-expect-error `undefined` is never a value: leave the key out
export const notAValue: RunSettings = { timeout: { navigation: undefined } };
// @ts-expect-error `null` clears only a setting that can be cleared
export const notClearable: RunSettings = { timeout: { navigation: null } };
// @ts-expect-error configuration alone sets the proxy providers
export const configurationOnly: RunSettings = { proxy: { providers: {} } };

// A setting only Foxhound carries is no Collie key (ADR 0095): Collie's
// `politeness` has no `domain`, and Collie has no `crawl`.
// @ts-expect-error `politeness.domain.concurrency` is Foxhound's
export const foxhoundKey: RunSettings = { politeness: { domain: { concurrency: 2 } } };
// @ts-expect-error `crawl.max_requests` is Foxhound's
export const crawlKey: Settings = { crawl: { maxRequests: 10 } };
export async function startedWithAFoxhoundKey(collie: Collie): Promise<void> {
  // @ts-expect-error a Collie Run's start takes no Foxhound key
  await collie.start({ settings: { politeness: { domain: { concurrency: 2 } } } });
}

export async function startRefusesDetached(collie: Collie): Promise<void> {
  // @ts-expect-error `detached` is taken only by `startRecipe` and `startCatalogRun`, never `start`
  await collie.start({ detached: true });
  await collie.startRecipe("shop-prices", { detached: true });
  await collie.startCatalogRun(
    { kind: "plan_replay", plan: "plans/checkout.json" },
    { detached: true },
  );
}

// Opening a Session or a page takes its own scope's settings.
export const browserSetupSessionSettings: SessionSettings = {
  browser: {
    viewport: { width: 800, height: 600 },
    deviceScaleFactor: 1.5,
    locale: "fr-FR",
    timezoneId: "Europe/Paris",
    colorScheme: "dark",
    javaScriptEnabled: false,
    geolocation: { latitude: 48.8566, longitude: 2.3522, accuracy: 10.5 },
    permissions: ["geolocation"],
    headless: true,
    blockResources: ["image"],
    serviceWorkers: "block",
  },
  network: {
    throttle: {
      offline: false,
      latency: 40,
      downloadBytesPerSecond: 500_000,
      uploadBytesPerSecond: 250_000,
    },
  },
};
// @ts-expect-error a Run-scope timeout is never set where a Session opens
export const runScopeAtSession: SessionSettings = { timeout: { navigation: 30_000 } };
// @ts-expect-error `session.source` is the call's own `source` argument, never `SessionSettings`
export const sessionSourceAtSession: SessionSettings = { session: { source: null } };
// @ts-expect-error browser setup settings are fixed per Session, never per page
export const viewportOnPage: PageSettings = { browser: { viewport: { width: 800, height: 600 } } };
// @ts-expect-error `network.throttle` is a Session setting, never per page
export const throttleOnPage: PageSettings = { network: { throttle: { offline: true } } };

export async function opened(): Promise<void> {
  const session = await run.newSession({ settings: browserSetupSessionSettings });
  await session.newPage({ settings: { content: { extractor: "dom_smoothie" } } });
  // @ts-expect-error a Run-scope key is refused where a Session opens
  await run.newSession({ settings: { timeout: { navigation: 30_000 } } });
  // @ts-expect-error a Session's page takes no Access mode
  await session.newPage({ settings: { browser: { accessMode: "standard" } } });
  // @ts-expect-error a Session's page takes no viewport
  await session.newPage({ settings: { browser: { viewport: { width: 800, height: 600 } } } });
}

// `connect()` takes the connection's settings, and refuses a key no
// program's code sets.
export async function connected(): Promise<void> {
  // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
  await Collie.connect({ settings: { timeout: { run: 60_000 } } });
  // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
  await Collie.connect({
    // @ts-expect-error configuration alone sets the proxy providers
    settings: { proxy: { providers: {} } },
  });
}

// The Client's own bounds are the connection's settings (issue 2518), never
// options of `connect()`, and never a Run's settings.
export const connectionBounds: Settings = {
  connection: { maxPendingCalls: 100, maxQueuedWriteBytes: 1_048_576, maxListenerQueue: 64 },
};
// @ts-expect-error a Client's bound is set in `connect()`'s settings alone
export const runBound: RunSettings = { connection: { maxPendingCalls: 100 } };
export async function bounded(): Promise<void> {
  // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
  await Collie.connect({
    // @ts-expect-error `maxPendingCalls` is `connection.maxPendingCalls` in `settings`
    maxPendingCalls: 100,
  });
  // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
  await Collie.connect({
    // @ts-expect-error `maxQueuedWriteBytes` is `connection.maxQueuedWriteBytes` in `settings`
    maxQueuedWriteBytes: 1_048_576,
  });
  // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078), not a browser's.
  await Collie.connect({
    // @ts-expect-error `maxListenerQueue` is `connection.maxListenerQueue` in `settings`
    maxListenerQueue: 64,
  });
}
