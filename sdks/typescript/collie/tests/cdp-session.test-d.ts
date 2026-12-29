// CDPSession type-level guarantees (ADRs 0085 and 0099; issue 1304):
// `page.newCDPSession()` returns `CDPSession`, `send(method, params?, options?)`
// takes and returns `JSONValue`, `on(event, listener)` delivers `JSONValue` and
// returns `Subscription`, `close()` returns `Promise<void>` with
// `AsyncDisposable`, and non-JSON params fail typecheck.
// Covers: story:11-88
import type { CDPSession, JSONObject, JSONValue, Page, Subscription } from "@goodfetch/collie";

export async function validCdpSessionApi(page: Page, signal: AbortSignal): Promise<void> {
  await using cdp: CDPSession = await page.newCDPSession();
  const a: JSONValue = await cdp.send("Page.getLayoutMetrics");
  const b: JSONValue = await cdp.send("Emulation.setCPUThrottlingRate", { rate: 4 });
  const args: JSONObject = { expression: "1 + 1" };
  const c: JSONValue = await cdp.send("Runtime.evaluate", args, { signal });
  const d: JSONValue = await cdp.send("Page.printToPDF", null);
  const sub: Subscription = cdp.on("Page.frameNavigated", (params: JSONValue) => {
    void params;
  });
  sub.close();
  await cdp.close();
  void a;
  void b;
  void c;
  void d;
}

export async function nonJsonParamsFailTypecheck(cdp: CDPSession): Promise<void> {
  // @ts-expect-error non-JSON values (functions, Map, Date) are refused by JSONValue
  await cdp.send("Runtime.evaluate", { fn: () => 1 });
  // @ts-expect-error non-JSON Map is refused
  await cdp.send("Runtime.evaluate", new Map());
}
