// Type-level guarantees for `run.borrow()` (ADRs 0056, 0078, 0089, 0114):
// Playwright-shaped and Puppeteer-shaped pages narrow to `Promise<Page>`,
// browsers narrow to `Promise<Session>`, and `borrow()` refuses `exclusive`
// and non-borrowable objects at compile time.
import { expectTypeOf } from "vitest";
import type { BorrowableBrowser, BorrowablePage } from "./borrow.ts";
import type { Page, Session } from "./generated/handles.ts";
import type { Run } from "./run.ts";

interface GenericProtocolSession {
  send<T extends "Browser.getVersion" | "Target.getTargetInfo">(
    method: T,
    params?: Record<string, unknown>,
  ): Promise<{ readonly method: T } & Record<string, unknown>>;
  on<T extends "Target.receivedMessageFromTarget" | "Target.detachedFromTarget">(
    event: T,
    listener: (payload: { readonly event: T } & Record<string, unknown>) => void,
  ): this;
  off<T extends "Target.receivedMessageFromTarget" | "Target.detachedFromTarget">(
    event: T,
    listener: (payload: { readonly event: T } & Record<string, unknown>) => void,
  ): this;
  detach(): Promise<void>;
}

interface PlaywrightLikeBrowser {
  newBrowserCDPSession(): Promise<GenericProtocolSession>;
  browserType(): { name(): string };
}

interface PlaywrightLikeContext {
  newCDPSession(page: PlaywrightLikePage): Promise<GenericProtocolSession>;
  browser(): PlaywrightLikeBrowser | null;
}

interface PlaywrightLikePage {
  context(): PlaywrightLikeContext;
  on(event: "close", listener: () => void): this;
}

interface PuppeteerLikeBrowser {
  target(): { createCDPSession(): Promise<GenericProtocolSession> };
  on(event: "disconnected", listener: () => void): this;
}

interface PuppeteerLikePage {
  createCDPSession(): Promise<GenericProtocolSession>;
  browser(): PuppeteerLikeBrowser;
  target(): { createCDPSession(): Promise<GenericProtocolSession> };
}

declare const run: Run;
declare const pwPage: PlaywrightLikePage;
declare const pwBrowser: PlaywrightLikeBrowser;
declare const pptrPage: PuppeteerLikePage;
declare const pptrBrowser: PuppeteerLikeBrowser;

const borrowedPwPage = run.borrow(pwPage);
const borrowedPwBrowser = run.borrow(pwBrowser);
const borrowedPptrPage = run.borrow(pptrPage);
const borrowedPptrBrowser = run.borrow(pptrBrowser);

expectTypeOf(borrowedPwPage).toEqualTypeOf<Promise<Page>>();
expectTypeOf(borrowedPwBrowser).toEqualTypeOf<Promise<Session>>();
expectTypeOf(borrowedPptrPage).toEqualTypeOf<Promise<Page>>();
expectTypeOf(borrowedPptrBrowser).toEqualTypeOf<Promise<Session>>();

expectTypeOf<PlaywrightLikePage>().toExtend<BorrowablePage>();
expectTypeOf<PuppeteerLikePage>().toExtend<BorrowablePage>();
expectTypeOf<PlaywrightLikeBrowser>().toExtend<BorrowableBrowser>();
expectTypeOf<PuppeteerLikeBrowser>().toExtend<BorrowableBrowser>();

// @ts-expect-error `borrow()` has no `exclusive` option (ADR 0114)
void run.borrow(pwPage, { exclusive: true });
// @ts-expect-error `borrow()` has no `exclusive` option on browser borrows either (ADR 0114)
void run.borrow(pwBrowser, { exclusive: true });
// @ts-expect-error an object matching neither BorrowablePage nor BorrowableBrowser is refused
void run.borrow({ notAPage: true });
