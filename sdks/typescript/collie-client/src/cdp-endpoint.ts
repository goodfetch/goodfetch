// A scoped WebSocket CDP endpoint for a Lent page (`page.lend()`, ADRs 0067,
// 0078, 0089 and 0099): presents a browser holding only the lent page's
// Session, checked by `Host`, `Origin` and a per-attach header token (never
// in the URL). Its `close()` is idempotent, participates in the Run/Session/Page
// closing tree, and is wired to `[Symbol.asyncDispose]()` for `await using`.
// String and inspect renderings omit `headers` so the attach token never leaks.
import type { CollieOperationTypes } from "./generated/operations.ts";
import { collieOperations } from "./generated/operations.ts";
import type * as types from "./generated/types.ts";
import type { HandleHost } from "./handle.ts";
import { warnEntry } from "./markers.ts";

const CLOSE = "cdp_endpoint.close";

/**
 * A scoped WebSocket CDP endpoint opened by `page.lend()` (ADR 0089).
 *
 * Pass `url()` and `headers()` to a third-party CDP library (Playwright,
 * Puppeteer, Browser Use) or a raw WebSocket client. The per-attach token
 * lives only in `headers()`, never in `url()`, and is omitted from string
 * and inspect representations.
 *
 * @experimental
 */
export class CDPEndpoint implements AsyncDisposable {
  readonly #host: HandleHost<types.CdpEndpointId, CollieOperationTypes>;
  readonly #url: string;
  readonly #headers: Readonly<Record<string, string>>;

  /** @internal `page.lend()` makes one; a program never constructs one. */
  constructor(
    host: HandleHost<types.CdpEndpointId, CollieOperationTypes>,
    opened: types.CdpEndpointOpened,
  ) {
    this.#host = host;
    this.#url = opened.url;
    this.#headers = Object.freeze({ ...opened.headers });
  }

  /** The WebSocket CDP address the library connects to (loopback by default; never contains the attach token). */
  url(): string {
    return this.#url;
  }

  /** The HTTP headers carrying the per-attach token that the library must send on its WebSocket handshake. */
  headers(): Readonly<Record<string, string>> {
    return { ...this.#headers };
  }

  /**
   * Ends a Lent page's attach, revokes its token, closes pages the library created, re-applies the Session's state, and returns the Session to `Open`; closing an already-closed endpoint succeeds (ADR 0089).
   *
   * @experimental
   */
  async close(): Promise<void> {
    warnEntry(collieOperations, CLOSE);
    await this.#host.close(CLOSE, { cdpEndpointId: this.#host.id });
  }

  /** Closes the lent endpoint at the end of an `await using` block. */
  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  /** Renders the endpoint without its authentication headers so the attach token never leaks (ADR 0067). */
  toString(): string {
    return `CDPEndpoint { url: ${JSON.stringify(this.#url)} }`;
  }
}

// Redacts authentication headers in Node's `util.inspect` output without
// importing `node:util` (keeps edge runtime portability) or emitting a computed
// property under `--isolatedDeclarations` (ADR 0067).
Object.defineProperty(CDPEndpoint.prototype, Symbol.for("nodejs.util.inspect.custom"), {
  value(this: CDPEndpoint): string {
    return this.toString();
  },
  configurable: true,
});
