// Waiter type-level guarantees (ADRs 0080 and 0081): promoted optional URL and
// LoadState parameters, `URLMatcherInput` and `CountInput` ergonomics,
// `Exchange` wrapping `Response`, typed `waitForEvent`, `ElementState` staying
// options-only on `locator.waitFor`, no `off`/`once`, and the `waitForTimeout`
// `never` tombstone. `tsc` checks this file; Python's `waiters_types.py` and
// Rust's `tests/ui/waiters/` are its twins.
// Covers: story:11-44, story:11-45, story:11-46, story:11-177
import {
  type ConsoleMessage,
  type CountInput,
  type Exchange,
  type Locator,
  type Page,
  type PageRequest,
  type Response,
  type URLMatcherInput,
  type WebSocket,
} from "@goodfetch/collie";

export async function validWaiterApi(
  page: Page,
  locator: Locator,
  signal: AbortSignal,
): Promise<void> {
  const glob: URLMatcherInput = "**/api/items";
  const regex: URLMatcherInput = /\/api\/items/i;
  const exact: CountInput = 3;
  const range: CountInput = { min: 1, max: 5 };

  await page.waitForURL(glob);
  await page.waitForURL(regex, { waitUntil: "networkidle", timeout: 5_000, signal });

  const reqAny: PageRequest = await page.waitForRequest();
  const reqUrl: PageRequest = await page.waitForRequest(glob, { timeout: null, signal });

  const resAny: Exchange = await page.waitForResponse();
  const resUrl: Exchange = await page.waitForResponse(regex, { timeout: 1_000, signal });
  const response: Response = resUrl.response;
  const request: PageRequest = resUrl.request;

  const fin: Exchange = await page.waitForRequestFinished(glob, { timeout: 2_000, signal });
  const body: Uint8Array = await fin.response.body();

  await page.waitForLoadState();
  await page.waitForLoadState("networkidle", { timeout: 5_000, signal });
  await page.waitForFunction("() => true", { pollingInterval: 20, timeout: 1_000, signal });

  await locator.waitFor();
  await locator.waitFor({ state: "visible", timeout: 2_000, signal });
  const n1: number = await locator.waitForCount(exact, { timeout: 2_000, signal });
  const n2: number = await locator.waitForCount(range);
  await locator.waitForFunction("(el) => Boolean(el)", { timeout: 2_000, signal });

  const msg: ConsoleMessage = await page.waitForEvent("console", {
    predicate: (m) => m.text.length > 0,
    timeout: 2_000,
    signal,
  });
  const ws: WebSocket = await page.waitForEvent("websocket", { timeout: null });

  void reqAny;
  void reqUrl;
  void resAny;
  void response;
  void request;
  void body;
  void n1;
  void n2;
  void msg;
  void ws;
}

export async function invalidWaiterCallsFailTypecheck(page: Page, locator: Locator): Promise<void> {
  // @ts-expect-error `waitForTimeout` takes `never` (ADR 0080 tombstone)
  // oxlint-disable-next-line no-restricted-properties, typescript/no-deprecated -- compile-fail proof for the `waitForTimeout` tombstone (ADR 0080).
  await page.waitForTimeout(100);
  // @ts-expect-error `Page` exposes neither `off` nor `once` (ADR 0081)
  page.off("console", () => undefined);
  // @ts-expect-error `Page` exposes neither `off` nor `once` (ADR 0081)
  page.once("console", () => undefined);
  // @ts-expect-error `locator.waitFor` keeps `ElementState` in options, never positional (ADR 0080)
  await locator.waitFor("visible");
  // @ts-expect-error `waitForEvent` only accepts declared `PageEvents` names
  await page.waitForEvent("not_an_event");
}
