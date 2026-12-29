// Borrowing the program's own Playwright or Puppeteer page or browser
// (`run.borrow()`, ADRs 0056, 0078, 0089, and 0114; ticket #1329), on the
// real Attached `goodfetch-collie` engine with real Chromium browsers:
// - real Playwright `Page` and a real Chromium Puppeteer-shaped `Page` are
//   borrowed into Collie `Page`s; Collie operations act on them and scoped
//   `await using` ends the borrow without closing the crawler's page/browser;
// - two browser contexts borrowed in one Run become two distinct `Session`s,
//   two pages in one context share one `Session`, `run.borrow(browser)` returns
//   a `Session`, and `Collie.close()` ends every borrow without closing the
//   caller's browser or pages;
// - closing the page on Playwright's side makes the Collie `Page` report
//   `ClosedError`;
// - a second Run borrowing the same browser raises `BrowserBorrowedError`, and
//   a Firefox or WebKit page raises `BorrowRequiresCDPError`;
// - typed Secrets raise `SecretInputRefusedError` and `saveIdentity()` raises
//   `SessionNotSavableError`.
// Python's `test_borrow.py` is its twin.
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import {
  BorrowRequiresCDPError,
  BrowserBorrowedError,
  ClosedError,
  Collie,
  secret,
  SecretInputRefusedError,
  SessionNotSavableError,
  type BorrowableBrowser,
  type BorrowableCDPSession,
  type BorrowablePage,
  type Page,
} from "@goodfetch/collie";
import { failure, taskStartUrl, test } from "@goodfetch/test-support";
import { chromium } from "playwright";
import { describe, expect } from "vitest";

const BORROW_HTML = [
  "<!doctype html>",
  "<html><head><title>Borrowed Crawler Page</title></head>",
  "<body>",
  "<main><h1>Borrowed Form</h1>",
  '<input id="name" type="text" />',
  '<input id="password" type="password" />',
  "<button id=\"submit\" type=\"button\" onclick=\"document.getElementById('status').textContent = 'saved:' + document.getElementById('name').value\">Save</button>",
  '<p id="status">idle</p>',
  "</main></body></html>",
].join("");

const BORROW_DATA_URL = `data:text/html,${encodeURIComponent(BORROW_HTML)}`;

/** Locates the pinned Chrome for Testing executable laid out in `home/browsers`. */
function findChromeExecutable(home: string): string {
  const browsersDir = path.join(home, "browsers");
  const linked = path.join(browsersDir, "installed-browser");
  if (existsSync(linked)) {
    return linked;
  }
  const candidates: string[] = [];
  const walk = (dir: string, depth: number): void => {
    if (depth > 5 || !existsSync(dir)) return;
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full, depth + 1);
      } else if (
        entry.name === "chrome" ||
        entry.name === "chrome.exe" ||
        entry.name === "Google Chrome for Testing"
      ) {
        candidates.push(full);
      }
    }
  };
  walk(browsersDir, 0);
  const found = candidates[0];
  if (found !== undefined) {
    return found;
  }
  return chromium.executablePath();
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Real Chromium WebSocket CDP client used to expose a Puppeteer-shaped page/browser. */
class RealCdpWsClient {
  readonly #ws: WebSocket;
  #nextId = 1;
  readonly #pending = new Map<
    number,
    { readonly resolve: (value: unknown) => void; readonly reject: (error: Error) => void }
  >();
  readonly #listeners = new Map<string, Set<(payload: unknown) => void>>();

  private constructor(ws: WebSocket) {
    this.#ws = ws;
    ws.addEventListener("message", (event) => {
      const parsed: unknown = JSON.parse(String(event.data));
      if (!isRecord(parsed)) return;
      const id = parsed["id"];
      if (typeof id === "number") {
        const waiter = this.#pending.get(id);
        if (waiter !== undefined) {
          this.#pending.delete(id);
          if (isRecord(parsed["error"])) {
            const errMessage = parsed["error"]["message"];
            waiter.reject(new Error(typeof errMessage === "string" ? errMessage : "CDP error"));
          } else {
            waiter.resolve(parsed["result"] ?? {});
          }
        }
        return;
      }
      const method = parsed["method"];
      if (typeof method === "string") {
        for (const listener of Array.from(this.#listeners.get(method) ?? [])) {
          listener(parsed["params"] ?? {});
        }
      }
    });
  }

  static async connect(wsUrl: string): Promise<RealCdpWsClient> {
    return await new Promise<RealCdpWsClient>((resolve, reject) => {
      const ws = new WebSocket(wsUrl);
      const onOpen = (): void => {
        ws.removeEventListener("error", onError);
        resolve(new RealCdpWsClient(ws));
      };
      const onError = (): void => {
        ws.removeEventListener("open", onOpen);
        reject(new Error(`failed to connect to Chromium CDP at ${wsUrl}`));
      };
      ws.addEventListener("open", onOpen, { once: true });
      ws.addEventListener("error", onError, { once: true });
    });
  }

  send(method: string, params?: Record<string, unknown>): Promise<unknown> {
    const id = this.#nextId++;
    return new Promise((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
      this.#ws.send(JSON.stringify({ id, method, params: params ?? {} }));
    });
  }

  on(event: string, listener: (payload: unknown) => void): this {
    let bucket = this.#listeners.get(event);
    if (bucket === undefined) {
      bucket = new Set();
      this.#listeners.set(event, bucket);
    }
    bucket.add(listener);
    return this;
  }

  off(event: string, listener: (payload: unknown) => void): this {
    this.#listeners.get(event)?.delete(listener);
    return this;
  }

  async detach(): Promise<void> {
    if (this.#ws.readyState === WebSocket.OPEN || this.#ws.readyState === WebSocket.CONNECTING) {
      this.#ws.close();
    }
  }
}

interface DebuggedChromium {
  readonly wsUrl: string;
  close(): Promise<void>;
}

/** Starts a real headless Chromium with `--remote-debugging-port=0` for the Puppeteer-shaped test. */
async function launchDebuggedChromium(executablePath: string): Promise<DebuggedChromium> {
  const userDataDir = mkdtempSync(path.join(os.tmpdir(), "gf-borrow-pup-"));
  const child = spawn(
    executablePath,
    [
      "--headless=new",
      "--no-sandbox",
      "--disable-gpu",
      "--no-first-run",
      "--no-default-browser-check",
      "--remote-debugging-port=0",
      `--user-data-dir=${userDataDir}`,
      "about:blank",
    ],
    { stdio: "ignore" },
  );

  const portFile = path.join(userDataDir, "DevToolsActivePort");
  const deadline = Date.now() + 15_000;
  let wsUrl: string | undefined;
  while (Date.now() < deadline) {
    if (existsSync(portFile)) {
      const lines = readFileSync(portFile, "utf-8").trim().split(/\r?\n/);
      if (lines.length >= 2 && lines[0] && lines[1]) {
        wsUrl = `ws://127.0.0.1:${lines[0]}${lines[1]}`;
        break;
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  if (wsUrl === undefined) {
    child.kill("SIGKILL");
    rmSync(userDataDir, { recursive: true, force: true });
    throw new Error("Chromium did not write DevToolsActivePort within 15s");
  }

  return {
    wsUrl,
    close: async () => {
      if (child.exitCode === null) {
        child.kill("SIGTERM");
        await new Promise<void>((resolve) => {
          const timer = setTimeout(() => {
            child.kill("SIGKILL");
            resolve();
          }, 5_000);
          child.once("exit", () => {
            clearTimeout(timer);
            resolve();
          });
        });
      }
      rmSync(userDataDir, { recursive: true, force: true });
    },
  };
}

/** Builds a Puppeteer-shaped page and browser backed by a real Chromium CDP WebSocket. */
async function openPuppeteerShapedPage(browserWsUrl: string): Promise<{
  readonly targetId: string;
  readonly page: BorrowablePage;
  readonly browser: BorrowableBrowser;
  readonly control: RealCdpWsClient;
}> {
  const control = await RealCdpWsClient.connect(browserWsUrl);
  const created = await control.send("Target.createTarget", { url: BORROW_DATA_URL });
  if (!isRecord(created) || typeof created["targetId"] !== "string") {
    throw new Error("Target.createTarget did not return targetId");
  }
  const targetId = created["targetId"];

  // Wait for document title to load on the target.
  const pageWsUrl = browserWsUrl.replace(/\/devtools\/browser\/.*$/, `/devtools/page/${targetId}`);
  const initSession = await RealCdpWsClient.connect(pageWsUrl);
  const deadline = Date.now() + 5_000;
  while (Date.now() < deadline) {
    const evalRes = await initSession.send("Runtime.evaluate", {
      expression: "document.title",
      returnByValue: true,
    });
    if (
      isRecord(evalRes) &&
      isRecord(evalRes["result"]) &&
      evalRes["result"]["value"] === "Borrowed Crawler Page"
    ) {
      break;
    }
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  await initSession.detach();

  const browser: BorrowableBrowser = {
    target: () => ({
      createCDPSession: async (): Promise<BorrowableCDPSession> =>
        await RealCdpWsClient.connect(browserWsUrl),
    }),
  };

  const page: BorrowablePage = {
    createCDPSession: async (): Promise<BorrowableCDPSession> =>
      await RealCdpWsClient.connect(pageWsUrl),
    browser: () => browser,
  };

  return { targetId, page, browser, control };
}

function nonChromiumPlaywrightPage(browserName: "firefox" | "webkit"): BorrowablePage {
  const fakeBrowser: BorrowableBrowser = {
    browserType: () => ({ name: () => browserName }),
    newBrowserCDPSession: async () => {
      throw new Error("CDP session is only available in Chromium");
    },
  };
  return {
    context: () => ({
      browser: () => fakeBrowser,
      newCDPSession: async () => {
        throw new Error("CDP session is only available in Chromium");
      },
    }),
  };
}

describe("run.borrow() on an Attached engine", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 2401);
  test.override("withBrowser", true);

  test(
    "borrows Playwright and Puppeteer-shaped pages and browsers, enforces context/session mapping, browser_borrowed, and borrow_requires_cdp",
    {
      tags: [
        "client_case/borrowed-page-and-browser",
        "attached",
        "story:11-148",
        "story:11-149",
        "story:11-150",
        "operation:run.borrow",
        "error:browser_borrowed",
        "error:borrow_requires_cdp",
      ],
    },
    async ({ env, testEnv, provingGround, clientCase }) => {
      const executablePath = findChromeExecutable(testEnv.home);
      const formUrl = await taskStartUrl(provingGround, "actionability/20");
      const hostRules = Object.entries(provingGround.resolve)
        .map(([host, ip]) => `MAP ${host} ${ip}`)
        .join(", ");

      // oxlint-disable-next-line eslint/no-restricted-properties -- run.borrow() test launches a caller-owned Playwright browser (ADR 0089; #1329).
      const pwBrowser = await chromium.launch({
        executablePath,
        headless: true,
        args: [
          "--no-sandbox",
          "--disable-gpu",
          ...(hostRules.length > 0 ? [`--host-resolver-rules=${hostRules}`] : []),
        ],
      });
      const pupChrome = await launchDebuggedChromium(executablePath);

      try {
        // 1. Real Playwright page borrow + Collie operations + scoped exit without closing page.
        // oxlint-disable-next-line eslint/no-restricted-properties -- run.borrow() test creates two caller-owned Playwright contexts to verify Session isolation (#1329).
        const ctxA = await pwBrowser.newContext({ ignoreHTTPSErrors: true });
        const pwPage = await ctxA.newPage();
        await pwPage.goto(formUrl);

        const collie = await Collie.connect({ env });
        try {
          const run = await collie.start({
            settings: {
              secrets: {
                placeholders: {
                  demo: { reference: "env:BORROW_TEST_SECRET", domains: ["*"] },
                },
              },
            },
          });
          let borrowedPageRef: Page | undefined;
          let formMarkdown = "";
          let evaluatedHeading: unknown;
          let secretError: unknown;
          let saveIdentityError: unknown;

          {
            await using colliePage = await run.borrow(pwPage);
            borrowedPageRef = colliePage;

            await colliePage.locator("#name").fill("Goodfetch");
            await colliePage.locator("#consent").click();
            await colliePage.locator("#submit").press("Enter");
            await colliePage.locator("#done:not(:empty)").waitFor();
            const formatted = await colliePage.formats({ markdown: { content: "full" } });
            formMarkdown = formatted.markdown ?? "";
            evaluatedHeading = await colliePage.evaluate("() => document.body.innerText");

            // Typed Secrets and saving identity are refused on borrowed pages/sessions.
            secretError = await failure(colliePage.locator("#name").fill(secret("demo")));
            saveIdentityError = await failure(
              colliePage.session().saveIdentity("borrowed-not-allowed"),
            );
          }

          const pwStillAlive = !pwPage.isClosed();
          const pwSeesState = await pwPage.evaluate(() => document.body.innerText);
          const afterScopedClose =
            borrowedPageRef === undefined ? undefined : await failure(borrowedPageRef.content());

          await clientCase.check(
            "borrowing a Playwright page runs Collie operations, refuses typed secrets and save_identity, and ends cleanly on await using without closing the Playwright page",
            () => {
              expect(formMarkdown).toContain("done");
              expect(String(evaluatedHeading)).toContain("done");
              expect(secretError).toBeInstanceOf(SecretInputRefusedError);
              expect(saveIdentityError).toBeInstanceOf(SessionNotSavableError);
              expect(pwStillAlive).toBe(true);
              expect(pwSeesState).toContain("done");
              expect(afterScopedClose).toBeInstanceOf(ClosedError);
            },
          );

          // 2. Real Chromium Puppeteer-shaped page borrow + scoped exit without closing target.
          const pup = await openPuppeteerShapedPage(pupChrome.wsUrl);
          try {
            let pupTitle: unknown;
            let pupStatus = "";
            let pupBorrowedRef: Page | undefined;
            {
              await using pupColliePage = await run.borrow(pup.page);
              pupBorrowedRef = pupColliePage;
              pupTitle = await pupColliePage.evaluate("() => document.title");
              await pupColliePage.locator("#name").fill("PuppeteerUser");
              await pupColliePage.locator("#submit").click();
              const read = await pupColliePage.read({
                status: { locator: { kind: "css", selector: "#status" } },
              });
              pupStatus = read.values.status ?? "";
            }
            const targetsAfter = await pup.control.send("Target.getTargets");
            const stillPresent =
              isRecord(targetsAfter) &&
              Array.isArray(targetsAfter["targetInfos"]) &&
              targetsAfter["targetInfos"].some(
                (info) => isRecord(info) && info["targetId"] === pup.targetId,
              );
            const pupAfterClose =
              pupBorrowedRef === undefined ? undefined : await failure(pupBorrowedRef.content());

            await clientCase.check(
              "borrowing a Puppeteer-shaped page runs Collie operations and ends cleanly without closing the Chromium tab",
              () => {
                expect(pupTitle).toBe("Borrowed Crawler Page");
                expect(pupStatus).toBe("saved:PuppeteerUser");
                expect(stillPresent).toBe(true);
                expect(pupAfterClose).toBeInstanceOf(ClosedError);
              },
            );
          } finally {
            await pup.control.detach();
          }

          // 3. Two browser contexts -> two Sessions; same context -> same Session;
          //    run.borrow(browser) -> Session; crawler closing page -> ClosedError;
          //    second Run borrowing same browser -> BrowserBorrowedError;
          //    Firefox/WebKit -> BorrowRequiresCDPError; Collie.close() ends every borrow.
          const pwPageA2 = await ctxA.newPage();
          await pwPageA2.goto(BORROW_DATA_URL);
          // oxlint-disable-next-line eslint/no-restricted-properties -- run.borrow() test creates a second caller-owned Playwright context to verify Session mapping (#1329).
          const ctxB = await pwBrowser.newContext();
          const pwPageB = await ctxB.newPage();
          await pwPageB.goto(BORROW_DATA_URL);

          const borrowedA1 = await run.borrow(pwPage);
          const borrowedA2 = await run.borrow(pwPageA2);
          const borrowedB = await run.borrow(pwPageB);
          const borrowedBrowserSession = await run.borrow(pwBrowser);

          const sameContextSameSession = borrowedA1.session() === borrowedA2.session();
          const twoContextsTwoSessions = borrowedA1.session() !== borrowedB.session();

          // Second Run borrowing the same browser raises BrowserBorrowedError.
          const run2 = await collie.start();
          const secondRunPageErr = await failure(run2.borrow(pwPageB));
          const secondRunBrowserErr = await failure(run2.borrow(pwBrowser));

          // Non-Chromium (Firefox / WebKit) raises BorrowRequiresCDPError on the real engine.
          const firefoxErr = await failure(run2.borrow(nonChromiumPlaywrightPage("firefox")));
          const webkitErr = await failure(run2.borrow(nonChromiumPlaywrightPage("webkit")));

          // Crawler closing its page makes Collie Page report ClosedError.
          const closingPwPage = await ctxB.newPage();
          await closingPwPage.goto(BORROW_DATA_URL);
          const borrowedClosing = await run.borrow(closingPwPage);
          await closingPwPage.close();
          const closedDeadline = Date.now() + 5_000;
          let crawlerClosedErr: unknown;
          while (Date.now() < closedDeadline) {
            const probe = await failure(borrowedClosing.content()).catch(() => undefined);
            if (probe instanceof ClosedError) {
              crawlerClosedErr = probe;
              break;
            }
            await new Promise((resolve) => setTimeout(resolve, 50));
          }

          await clientCase.check(
            "two contexts become two Sessions, same context shares a Session, second Run raises browser_borrowed, Firefox/WebKit raise borrow_requires_cdp, and crawler page close marks Collie Page closed",
            () => {
              expect(sameContextSameSession).toBe(true);
              expect(twoContextsTwoSessions).toBe(true);
              expect(borrowedBrowserSession).toBeDefined();
              expect(secondRunPageErr).toBeInstanceOf(BrowserBorrowedError);
              expect(secondRunBrowserErr).toBeInstanceOf(BrowserBorrowedError);
              expect(firefoxErr).toBeInstanceOf(BorrowRequiresCDPError);
              expect(webkitErr).toBeInstanceOf(BorrowRequiresCDPError);
              expect(crawlerClosedErr).toBeInstanceOf(ClosedError);
            },
          );

          // Collie.close() ends every active borrow without closing the Playwright browser/pages.
          await collie.close();

          const afterCollieClose = await Promise.all([
            failure(borrowedA1.content()),
            failure(borrowedB.content()),
            failure(borrowedBrowserSession.newPage()),
          ]);
          const pwBrowserAliveAfterClose =
            pwBrowser.isConnected() && !pwPage.isClosed() && !pwPageB.isClosed();

          await clientCase.check(
            "Collie.close() ends every active borrow without closing the Playwright browser or its pages",
            () => {
              for (const err of afterCollieClose) {
                expect(err).toBeInstanceOf(ClosedError);
              }
              expect(pwBrowserAliveAfterClose).toBe(true);
            },
          );

          // Once the first Run ended, a fresh Connection/Run can borrow the same browser again.
          await using collieAfter = await Collie.connect({ env });
          const runAfter = await collieAfter.start();
          await using reborrowed = await runAfter.borrow(pwPageB);
          const reborrowedTitle = await reborrowed.evaluate("() => document.title");
          await clientCase.check(
            "a second Run can borrow the browser once the first Run's borrows have ended",
            () => {
              expect(reborrowedTitle).toBe("Borrowed Crawler Page");
            },
          );
        } finally {
          await collie.close().catch(() => undefined);
        }
      } finally {
        await pwBrowser.close().catch(() => undefined);
        await pupChrome.close().catch(() => undefined);
      }
    },
  );
});
