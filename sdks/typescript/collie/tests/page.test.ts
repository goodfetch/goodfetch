// A program's pages on an Attached engine of Collie's executable of the same
// commit (ADR 0069), which launches the browser of the test's own Browser
// cache and reaches the Proving ground's pages through the test's home
// (`withBrowser`). The form program is the one the unit tests run on the
// Scripted engine. `goto`, `goBack`, `goForward` and `request` answer a
// `Response`, whose body reads, decodes and fails as ADRs 0085, 0118 and 0119
// say; Rust's `tests/it/sdk/page.rs` and Python's `test_page_attached.py` are
// their twins.
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import {
  BlockedError,
  ChallengeUnsolvedError,
  Collie,
  SelectorInvalidError,
  TargetNotUniqueError,
  TargetUnsupportedError,
} from "@goodfetch/collie";
import {
  failure,
  goodfetchFailure,
  judgeTask,
  provingGroundObservations,
  provingGroundUrl,
  taskStartUrl,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { fillTheForm } from "./programs/form.ts";

describe("a program's pages on an Attached engine", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 2400);
  test.override("withBrowser", true);

  test(
    "runs the form program on the Proving ground's form page and reads its Markdown",
    { tags: ["client_case/page-form-program", "attached", "story:11-77"] },
    async ({ env, provingGround, clientCase }) => {
      const form = await taskStartUrl(provingGround, "actionability/20");
      const collie = await Collie.connect({ env });

      const filled = await fillTheForm(collie, form);

      await clientCase.check("goto answers the form page's document", () =>
        expect(filled.status).toBe(200),
      );
      await clientCase.check("the page reached its end state: the form was sent", () =>
        expect(filled.markdown).toContain("done"),
      );
      await clientCase.check("the Run finished", () => expect(filled.lifecycle).toBe("finished"));
    },
  );

  test(
    "returns the Response of a 404 from goto",
    { tags: ["client_case/goto-404-returns-the-response", "attached", "story:11-84"] },
    async ({ env, provingGround, clientCase }) => {
      const missing = new URL("/errors/404", await taskStartUrl(provingGround, "statuses/1")).href;
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const navigated = await page.goto(missing);

      await clientCase.check("a 404 is a value: the document's Response", () =>
        expect([navigated?.status(), navigated?.url(), navigated?.ok()]).toEqual([
          404,
          missing,
          false,
        ]),
      );
    },
  );

  test(
    "opens a second page of a Run in the same Session, and a new Session's page in another",
    { tags: ["client_case/second-new-page-in-the-default-session", "attached", "story:11-77"] },
    async ({ env, provingGround, clientCase }) => {
      const form = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const first = await run.newPage();
      const second = await run.newPage();
      const session = await run.newSession();
      const other = await session.newPage();
      await Promise.all([first.goto(form), second.goto(form), other.goto(form)]);

      await first.evaluate("localStorage.setItem('kept', 'by the first page')");
      const shared = await second.evaluate("localStorage.getItem('kept')");
      const apart = await other.evaluate("localStorage.getItem('kept')");

      await clientCase.check("the second page reads what the first stored: one Session", () =>
        expect(shared).toBe("by the first page"),
      );
      await clientCase.check("a page of another Session reads nothing of it", () =>
        expect(apart).toBeNull(),
      );
    },
  );

  test(
    "reads a product page's fields in one call, typed by their declaration",
    { tags: ["client_case/page-read-fields", "attached", "story:11-77", "operation:page.read"] },
    async ({ env, provingGround, clientCase }) => {
      const product = await taskStartUrl(provingGround, "catalog/2");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      await page.goto(product);

      const read = await page.read({
        id: { locator: { kind: "css", selector: "span.id" } },
        name: { locator: { kind: "css", selector: "h1.name" } },
        price: {
          locator: { kind: "css", selector: "span.price" },
          attribute: "data-price",
          transform: { kind: "number", locale: "en" },
        },
        missing: { locator: { kind: "css", selector: ".no-such-element" } },
      });
      const { missing, ...record } = read.values;
      const answer = await judgeTask(provingGround, { task: "catalog/2", records: [record] });
      clientCase.oracleAnswer(answer);

      await clientCase.check("the oracle verifies the Record the fields answer", () =>
        expect(answer.outcome).toBe("verified"),
      );
      await clientCase.check("the number field answers a number", () =>
        expect(typeof record.price).toBe("number"),
      );
      await clientCase.check("a field with no element is null, with its reason", () => {
        expect(missing).toBeNull();
        expect(read.unread).toEqual([{ field: "/missing", reason: "no_element" }]);
      });
    },
  );

  test(
    "refuses a call on a closed page, and on a Locator built on it, with closed",
    { tags: ["client_case/closed-page-raises-closed", "attached", "error:closed"] },
    async ({ env, provingGround, clientCase }) => {
      const form = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      await page.goto(form);

      const button = page.locator("#submit");
      await page.close();

      const [navigation, click] = await Promise.all([
        failure(page.goto(form)),
        failure(button.click()),
      ]);

      await clientCase.check("goto on the closed page fails with closed", () =>
        expect(navigation).toMatchObject({ code: "closed", group: "program" }),
      );
      await clientCase.check("a locator of the closed page fails with closed", () =>
        expect(click).toMatchObject({ code: "closed", group: "program" }),
      );
    },
  );

  test(
    "exercises semantic locators, instant queries, and locator errors across Proving ground pages",
    {
      tags: [
        "client_case/locators-on-proving-ground-pages",
        "attached",
        "story:11-78",
        "story:11-79",
        "story:11-80",
        "operation:locator.select_option",
        "operation:locator.fill",
        "operation:locator.click",
        "operation:locator.count",
        "operation:locator.is_visible",
        "operation:locator.is_hidden",
        "error:target_not_unique",
        "error:target_unsupported",
        "error:selector_invalid",
      ],
    },
    async ({ env, provingGround, clientCase }) => {
      const search = await taskStartUrl(provingGround, "quotes/1");
      const action8 = await taskStartUrl(provingGround, "actionability/8");
      const action9 = await taskStartUrl(provingGround, "actionability/9");
      const action34 = await taskStartUrl(provingGround, "actionability/34");
      const action35 = await taskStartUrl(provingGround, "actionability/35");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      await page.goto(search);

      await page.getByLabel("Author").selectOption([{ value: "Cleo Marsh" }]);
      await page.getByLabel("Tag", { exact: true }).selectOption([{ value: "inspirational" }]);
      await page.getByLabel("Confirm the tag").fill("inspirational");
      await page.getByRole("button", { name: "Search" }).click();

      const alert = page.getByRole("alert");
      await alert.waitFor();
      const alertText = await alert.evaluateAll("(els) => els[0]?.textContent?.trim() ?? ''");
      const match =
        typeof alertText === "string" ? /^Type (.+) to confirm the tag\.$/.exec(alertText) : null;
      const code = match?.[1];
      if (!code) {
        throw new Error(`unexpected alert text: ${JSON.stringify(alertText)}`);
      }

      await page.getByLabel("Confirm the tag").fill(code);
      await page.getByRole("button", { name: "Search" }).click();

      await page.getByRole("heading", { name: /Quotes by Cleo Marsh/ }).waitFor();

      const quotes = page.locator("ul.quotes li.quote");
      const quoteCount = await quotes.count();
      const quoteItems = await quotes.all();

      const evaluated: unknown = await quotes.evaluateAll(
        "(els) => els.map((el) => ({ id: el.dataset.id, text: el.querySelector('.text')?.textContent ?? '', author: el.querySelector('.author')?.textContent ?? '', tag: el.querySelector('.tag')?.textContent ?? '' }))",
      );
      if (!Array.isArray(evaluated)) {
        throw new Error(`expected quote records array, got: ${JSON.stringify(evaluated)}`);
      }
      const records: Record<string, unknown>[] = evaluated.map((entry: unknown) => {
        if (typeof entry !== "object" || entry === null) {
          throw new Error(`expected quote record object, got: ${JSON.stringify(entry)}`);
        }
        return Object.fromEntries(Object.entries(entry));
      });

      // actionability/34: instant queries and immediate target_not_unique
      await page.goto(action34);
      const items = page.locator("#items li");
      const itemsCount = await items.count();
      const itemsAll = await items.all();
      const firstVisible = await items.first().isVisible();
      const firstHidden = await items.first().isHidden();
      const lastVisible = await items.last().isVisible();
      const lastHidden = await items.last().isHidden();
      const absent = page.locator("#does-not-exist");
      const absentVisible = await absent.isVisible();
      const absentCount = await absent.count();
      const itemsNotUnique = await failure(items.isVisible());

      // actionability/35: semantic target_not_unique, target_unsupported, selector_invalid
      await page.goto(action35);
      const roleNotUnique = await failure(page.getByRole("button", { name: "save" }).isVisible());
      const unsupported = await failure(page.locator("#text-wrap").fill("hi"));
      const invalidTextEngine = await failure(page.locator("text=Save Draft").click());
      const invalidHasText = await failure(page.locator("button:has-text('Save')").click());

      await run.finish();

      // Short-timeout Run on the same Collie: deadline target_not_unique (actionability/9)
      // and force clicking through a cover with Provenance unguarded (actionability/8).
      const shortRun = await collie.start({ settings: { timeout: { action: 300 } } });
      const shortPage = await shortRun.newPage();
      await shortPage.goto(action9);
      const deadlineNotUnique = await failure(shortPage.locator("#target").click());
      await shortPage.goto(action8);
      await shortPage.locator("#target").click({ force: true });
      await shortRun.finish();

      const answer = await judgeTask(provingGround, {
        task: "quotes/1",
        records,
      });

      await clientCase.check(
        "quotes/1 dependent-fields form is filled without sleep and verified by the oracle",
        () => {
          expect(quoteCount).toBeGreaterThanOrEqual(1);
          expect(quoteItems).toHaveLength(quoteCount);
          expect(answer.outcome).toBe("verified");
        },
      );
      await clientCase.check(
        "instant count, all, isVisible and isHidden answer immediately on actionability/34",
        () => {
          expect(itemsCount).toBe(4);
          expect(itemsAll).toHaveLength(4);
          expect([firstVisible, firstHidden, lastVisible, lastHidden]).toEqual([
            true,
            false,
            false,
            true,
          ]);
          expect([absentVisible, absentCount]).toEqual([false, 0]);
        },
      );
      await clientCase.check(
        "target_not_unique carries matches in TypeScript spelling with elapsed 0",
        () => {
          expect(itemsNotUnique).toBeInstanceOf(TargetNotUniqueError);
          if (!(itemsNotUnique instanceof TargetNotUniqueError)) {
            throw new Error("expected TargetNotUniqueError");
          }
          expect(itemsNotUnique.typedDetails?.elapsed).toBe(0);
          expect(itemsNotUnique.limit).toBeUndefined();
          expect(itemsNotUnique.typedDetails?.matches).toHaveLength(4);
          expect(itemsNotUnique.typedDetails?.matches[0]?.locator).toBe(
            "page.locator('#items li').nth(0)",
          );

          expect(roleNotUnique).toBeInstanceOf(TargetNotUniqueError);
          if (!(roleNotUnique instanceof TargetNotUniqueError)) {
            throw new Error("expected TargetNotUniqueError");
          }
          expect(roleNotUnique.typedDetails?.elapsed).toBe(0);
          expect(roleNotUnique.typedDetails?.matches).toHaveLength(3);
          expect(roleNotUnique.typedDetails?.matches[0]?.locator).toBe(
            "page.getByRole('button', { name: 'save' }).nth(0)",
          );
        },
      );
      await clientCase.check(
        "waiting click hitting timeout.action on two matches raises target_not_unique with limit and TypeScript spelling",
        () => {
          expect(deadlineNotUnique).toBeInstanceOf(TargetNotUniqueError);
          if (!(deadlineNotUnique instanceof TargetNotUniqueError)) {
            throw new Error("expected TargetNotUniqueError");
          }
          expect(deadlineNotUnique.typedDetails?.elapsed).toBeGreaterThan(0);
          expect(deadlineNotUnique.limit?.key).toBe("timeout.action");
          expect(deadlineNotUnique.typedDetails?.matches).toHaveLength(2);
          expect(deadlineNotUnique.typedDetails?.matches[0]?.locator).toBe(
            "page.locator('#target').nth(0)",
          );
        },
      );
      await clientCase.check(
        "force click acts through cover on actionability/8 and marks Provenance unguarded",
        () => {
          const home = env["GOODFETCH_HOME"];
          if (!home) {
            throw new Error("expected GOODFETCH_HOME in test env");
          }
          const provenancePath = findRunProvenance(home, shortRun.id());
          const entries: unknown[] = readFileSync(provenancePath, "utf8")
            .split("\n")
            .filter((line) => line.trim().length > 0)
            .map((line) => JSON.parse(line));
          expect(entries).toContainEqual(
            expect.objectContaining({
              action: "forced_action",
              operation: "locator.click",
              unguarded: true,
            }),
          );
        },
      );
      await clientCase.check(
        "target_unsupported names action, accepts and found on actionability/35",
        () => {
          expect(unsupported).toBeInstanceOf(TargetUnsupportedError);
          if (!(unsupported instanceof TargetUnsupportedError)) {
            throw new Error("expected TargetUnsupportedError");
          }
          expect(unsupported.typedDetails?.action).toBe("locator.fill");
          expect(unsupported.typedDetails?.accepts.length).toBeGreaterThan(0);
          expect(unsupported.typedDetails?.found).toMatch(/^<div/);
        },
      );
      await clientCase.check(
        "selector_invalid rejects text= and :has-text() naming the locator method",
        () => {
          expect(invalidTextEngine).toBeInstanceOf(SelectorInvalidError);
          if (!(invalidTextEngine instanceof SelectorInvalidError)) {
            throw new Error("expected SelectorInvalidError");
          }
          expect(invalidTextEngine.typedDetails?.selector).toBe("text=Save Draft");
          expect(invalidTextEngine.fix).toContain("getByText");

          expect(invalidHasText).toBeInstanceOf(SelectorInvalidError);
          if (!(invalidHasText instanceof SelectorInvalidError)) {
            throw new Error("expected SelectorInvalidError");
          }
          expect(invalidHasText.typedDetails?.selector).toBe("button:has-text('Save')");
          expect(invalidHasText.fix).toContain("hasText");
        },
      );
    },
  );

  test(
    "exercises app-state waiters across live Proving ground pages",
    {
      tags: [
        "client_case/waiters-on-proving-ground-pages",
        "attached",
        "story:11-44",
        "story:11-45",
        "story:11-46",
      ],
    },
    async ({ env, provingGround, clientCase }) => {
      const navigation1 = await taskStartUrl(provingGround, "navigation/1");
      const action27 = await taskStartUrl(provingGround, "actionability/27");
      const action34 = await taskStartUrl(provingGround, "actionability/34");
      const live1 = await taskStartUrl(provingGround, "live/1");

      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      // navigation/1: arm waitForResponse across #go click, then waitForURL on SPA pushState.
      await page.goto(navigation1);
      const effectsWait = page.waitForResponse("**/effects");
      await page.locator("#go").click();
      const effectsExchange = await effectsWait;
      await page.waitForURL("**/detail");
      const doneText = await page
        .locator("#done")
        .waitForFunction("(el) => (el.textContent === 'done' ? el.textContent : false)");

      // actionability/27: 2x #target narrows to 1x after rerender.
      await page.goto(action27);
      const exactCount = await page.locator("#target").waitForCount(1);

      // actionability/34: 4x #items li matches { min: 2, max: 5 }.
      await page.goto(action34);
      const rangeCount = await page.locator("#items li").waitForCount({ min: 2, max: 5 });

      // live/1: arm waitForRequestFinished across goto to read JSON body, then networkidle settles with WS + SSE open.
      const update1Wait = page.waitForRequestFinished("**/updates/1");
      await page.goto(live1);
      const update1 = await update1Wait;
      const update1Bytes = await update1.response.body();
      const update1Json = await update1.response.json();
      await page.waitForLoadState("networkidle");
      const boardState = await page.evaluate(
        "() => ({ state: document.getElementById('state')?.textContent, updates: document.getElementById('updates')?.textContent, socket: document.getElementById('socket')?.textContent, events: document.getElementById('events')?.textContent })",
      );

      await run.finish();

      await clientCase.check(
        "navigation/1 catches POST /effects (204) via armed waitForResponse and resolves SPA waitForURL",
        () => {
          expect(effectsExchange.request.method).toBe("POST");
          expect(effectsExchange.response.status()).toBe(204);
          expect(doneText).toBe("done");
        },
      );
      await clientCase.check(
        "actionability/27 and actionability/34 resolve locator.waitForCount for exact and range counts",
        () => {
          expect(exactCount).toBe(1);
          expect(rangeCount).toBe(4);
        },
      );
      await clientCase.check(
        "live/1 reads waitForRequestFinished body/json and resolves networkidle while WS and SSE stay open",
        () => {
          expect(update1.response.status()).toBe(200);
          expect(update1Bytes.byteLength).toBeGreaterThan(0);
          if (
            typeof update1Json !== "object" ||
            update1Json === null ||
            Array.isArray(update1Json) ||
            !("update" in update1Json) ||
            !("reading" in update1Json)
          ) {
            throw new Error("expected update1 JSON object");
          }
          expect(update1Json.update).toBe(1);
          expect(update1Json.reading).toMatch(/^R-/);
          expect(boardState).toMatchObject({
            state: "settled",
            updates: "6",
          });
          if (typeof boardState !== "object" || boardState === null) {
            throw new Error("expected board state object");
          }
          expect(boardState["socket"]).not.toBe("0");
          expect(boardState["events"]).not.toBe("0");
        },
      );
    },
  );
});

/** Locates `trace/provenance.jsonl` for `runId` under a Goodfetch home's per-major folder. */
function findRunProvenance(home: string, runId: string): string {
  for (const entry of readdirSync(home)) {
    const candidate = path.join(home, entry, "runs", runId, "trace", "provenance.jsonl");
    if (existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(`provenance.jsonl not found for run ${runId} under ${home}`);
}

/** The Proving ground's host of edge cases of the HTTP layer. */
const FETCH_EDGE = "fetch-edge.test";

describe("a page's responses on an Attached engine", { tags: ["browser"] }, () => {
  test.override("provingGroundSeed", 3394);
  test.override("withBrowser", true);

  test(
    "reads a navigation's head and its document's text",
    { tags: ["attached", "story:11-84", "story:11-85", "operation:response.body"] },
    async ({ env, provingGround }) => {
      const product = await taskStartUrl(provingGround, "catalog/2");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const response = await page.goto(product);
      const [text, body] = await Promise.all([response?.text(), response?.body()]);

      expect([response?.status(), response?.url(), response?.ok()]).toEqual([200, product, true]);
      expect(response?.headers()["content-type"]).toMatch(/^text\/html/);
      expect(response?.encoding()).toBe("UTF-8");
      expect(text).toContain('<h1 class="name">');
      expect(text).toBe(new TextDecoder().decode(body));
    },
  );

  // A program's own `goto` is outside Politeness (ADR 0086): the redirect's
  // `Retry-After` asks for an hour, far past `timeout.navigation`, so its
  // target answering is the proof, with no measured time (ADR 0118). A file
  // the browser downloads answers no response and the page keeps its
  // document, which a reload loads again (ADR 0119).
  test(
    "follows a redirect at once past its Retry-After and answers null for a file",
    {
      tags: [
        "client_case/goto-skips-a-redirects-retry-after-and-answers-none-for-a-file",
        "attached",
        "story:11-84",
        "operation:page.goto",
      ],
    },
    async ({ env, provingGround, clientCase }) => {
      const redirect = provingGroundUrl(provingGround, FETCH_EDGE, "/retry-after/302/seconds/long");
      const target = provingGroundUrl(provingGround, FETCH_EDGE, "/target");
      const document = await taskStartUrl(provingGround, "catalog/2");
      const file = new URL("/files/report.pdf", await taskStartUrl(provingGround, "files/2")).href;
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const followed = await page.goto(redirect);
      await page.goto(document);
      const downloaded = await page.goto(file);
      const reloaded = await page.reload();

      await clientCase.check("a 302 whose Retry-After asks for an hour is followed at once", () =>
        expect([followed?.status(), followed?.url()]).toEqual([200, target]),
      );
      await clientCase.check("a goto to a file the browser downloads answers null", () =>
        expect(downloaded).toBeNull(),
      );
      await clientCase.check("the page keeps its document, which a reload loads again", () =>
        expect([reloaded?.status(), reloaded?.url()]).toEqual([200, document]),
      );
    },
  );

  test(
    "decodes text with a legacy charset and JSON past a BOM, and names the URL of no JSON",
    {
      tags: [
        "attached",
        "story:11-85",
        "operation:page.request",
        "operation:response.body",
        "error:response_not_json",
      ],
    },
    async ({ env, provingGround }) => {
      const shiftJis = provingGroundUrl(provingGround, FETCH_EDGE, "/text/shift-jis");
      const bom = provingGroundUrl(provingGround, FETCH_EDGE, "/json/bom");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const textResponse = await page.request(shiftJis);
      const japanese = await textResponse.text();
      const notJson = await failure(textResponse.json());
      const parsed = await (await page.request(bom)).json();

      expect([japanese, parsed]).toEqual(["日本語", { bom: true }]);
      expect(notJson).toMatchObject({ code: "response_not_json", url: shiftJis });
    },
  );

  test(
    "decodes a browser-detected document charset through goto and waitForRequestFinished",
    {
      tags: [
        "attached",
        "story:11-85",
        "operation:page.goto",
        "operation:page.wait_for_request_finished",
        "operation:response.body",
      ],
    },
    async ({ env, provingGround }) => {
      const undeclared = provingGroundUrl(
        provingGround,
        "1.encodings.test",
        "/pages/undeclared-legacy",
      );
      const then = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const plain = await page.goto(undeclared);
      if (plain === null) {
        throw new Error("a document has a response");
      }
      const plainEncoding = plain.encoding();
      const plainText = await plain.text();
      await page.goto(then);

      const [finished, went] = await Promise.all([
        page.waitForRequestFinished("**/pages/undeclared-legacy"),
        page.goto(undeclared),
      ]);
      if (went === null) {
        throw new Error("a document has a response");
      }
      const wentEncoding = went.encoding();
      await page.goto(then);
      const keptText = await went.text();

      expect(plainEncoding).toBe("Shift_JIS");
      expect(plainText).toContain("日本語");
      expect(wentEncoding).toBe("Shift_JIS");
      expect([
        finished.request.url,
        finished.response.status(),
        finished.response.requestId(),
      ]).toEqual([undeclared, 200, went.requestId()]);
      expect(keptText).toContain("日本語");
      expect(keptText).toBe(plainText);
    },
  );

  test(
    "decodes HTML meta prescan and XML declarations on page.request through the engine",
    {
      tags: ["attached", "story:11-85", "operation:page.request", "operation:response.body"],
    },
    async ({ env, provingGround }) => {
      const lateMeta = provingGroundUrl(
        provingGround,
        "1.encodings.test",
        "/pages/late-meta-in-head",
      );
      const xhtml = provingGroundUrl(provingGround, "1.encodings.test", "/xhtml/declared");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const metaResponse = await page.request(lateMeta);
      const metaEncoding = metaResponse.encoding();
      const metaText = await metaResponse.text();

      const xmlResponse = await page.request(xhtml);
      const xmlEncoding = xmlResponse.encoding();
      const xmlText = await xmlResponse.text();

      expect(metaEncoding).toBeNull();
      expect(metaText).toContain("Русский язык");
      expect(xmlEncoding).toBeNull();
      expect(xmlText).toContain("Русский язык");
      expect(xmlText).toContain("Москва — столица России.");
    },
  );

  test(
    "raises response_truncated for a cut body from body, text and json",
    { tags: ["attached", "story:11-85", "operation:response.body", "error:response_truncated"] },
    async ({ env, provingGround }) => {
      const cut = provingGroundUrl(provingGround, FETCH_EDGE, "/cut/content-length");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const response = await page.request(cut);
      const failures = [
        await goodfetchFailure(response.body()),
        await goodfetchFailure(response.text()),
        await goodfetchFailure(response.json()),
      ];

      expect(failures.map((failed) => failed.code)).toEqual(
        Array.from({ length: 3 }, () => "response_truncated"),
      );
    },
  );

  test(
    "raises body_unavailable naming the waiter for a body the browser dropped",
    { tags: ["attached", "story:11-85", "operation:response.body", "error:body_unavailable"] },
    async ({ env, provingGround }) => {
      const first = await taskStartUrl(provingGround, "catalog/2");
      const then = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();

      const left = await page.goto(first);
      if (left === null) {
        throw new Error("a document has a response");
      }
      await page.goto(then);
      const dropped = await failure(left.text());

      expect(dropped).toMatchObject({
        code: "body_unavailable",
        fix: expect.stringContaining("page.waitForRequestFinished"),
      });
    },
  );

  test(
    "answers the document's Response going back and forward, and null past the history",
    { tags: ["attached", "story:11-84", "operation:page.go_back", "operation:page.go_forward"] },
    async ({ env, provingGround }) => {
      const first = await taskStartUrl(provingGround, "catalog/2");
      const then = await taskStartUrl(provingGround, "actionability/20");
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      await page.goto(first);
      await page.goto(then);

      const back = await page.goBack();
      const forward = await page.goForward();
      const past = await page.goForward();

      expect([back?.url(), forward?.url(), past]).toEqual([first, then, null]);
    },
  );
});

describe(
  "page.request through the page's Session on an Attached engine",
  { tags: ["browser"] },
  () => {
    test.override("provingGroundSeed", 1303);
    test.override("withBrowser", true);

    test(
      "sends the cookie a page of its Session got, through the Run's proxy",
      {
        tags: [
          "client_case/page-request-sends-the-sessions-cookie-through-its-proxy",
          "attached",
          "story:11-87",
          "operation:page.request",
        ],
      },
      async ({ env, provingGround, clientCase }) => {
        const openProxy = provingGround.fixtures.proxies["open"];
        const storage = provingGroundUrl(provingGround, "scope.test", "/storage?mark=page-request");
        const about = provingGroundUrl(provingGround, "scope.test", "/about?by=page-request");
        await using collie = await Collie.connect({ env });
        const run = await collie.start({ settings: { proxy: { server: `http://${openProxy}` } } });
        const page = await run.newPage();
        await page.goto(storage);

        const response = await page.request(about);
        await run.finish();
        const observations = await provingGroundObservations(provingGround);
        const sent = observations.requests
          .filter(
            ({ host, target }) => host === "scope.test" && target === "/about?by=page-request",
          )
          .map(({ cookies }) => cookies);

        await clientCase.check("`page.request` from the Session answers 200", () =>
          expect(response.status()).toBe(200),
        );
        await clientCase.check("it sends the cookie a page of its Session got", () =>
          expect(sent).toEqual([[["mark", "page-request"]]]),
        );
        await clientCase.check("it leaves through the Run's proxy", () =>
          expect(observations).toMatchObject({
            relays: expect.arrayContaining([
              expect.objectContaining({
                proxy: "open",
                outcome: "relayed",
                target: expect.stringMatching(/\/about\?by=page-request$/),
              }),
            ]),
          }),
        );
      },
    );

    test(
      "follows its maxRedirects, answering the 3xx at 0, and refuses a count above 19",
      {
        tags: [
          "client_case/page-request-follows-its-max-redirects-and-refuses-a-count-above-19",
          "attached",
          "story:11-87",
          "operation:page.request",
          "error:too_many_redirects",
          "error:setting_invalid",
        ],
      },
      async ({ env, provingGround, clientCase }) => {
        const chain = provingGroundUrl(provingGround, FETCH_EDGE, "/redirect/hops/5");
        await using collie = await Collie.connect({ env });
        const run = await collie.start();
        const page = await run.newPage();

        const refused = await goodfetchFailure(page.request(chain, { maxRedirects: 20 }));
        const unfollowed = await page.request(chain, { maxRedirects: 0 });
        const within = await page.request(chain, { maxRedirects: 5 });
        const past = await goodfetchFailure(page.request(chain, { maxRedirects: 3 }));

        await clientCase.check("`maxRedirects` 20 is refused, naming the option", () =>
          expect(refused).toMatchObject({
            code: "setting_invalid",
            details: { key: "max_redirects" },
          }),
        );
        await clientCase.check("`maxRedirects` 0 answers the 3xx itself", () => {
          expect(unfollowed.status()).toBe(302);
          expect(unfollowed.url()).toMatch(/\/redirect\/hops\/5$/);
          expect(unfollowed.headers()["location"]).toBe("/redirect/hops/4");
        });
        await clientCase.check("a chain within its count answers its last response", () => {
          expect(within.status()).toBe(200);
          expect(within.url()).toMatch(/\/redirect\/hops\/0$/);
        });
        await clientCase.check(
          "past its count, `too_many_redirects` names the chain, its hops and the option",
          () =>
            expect(past).toMatchObject({
              code: "too_many_redirects",
              url: chain,
              details: {
                hops: [expect.any(String), expect.any(String), expect.any(String)],
                limit: { kind: "option", name: "max_redirects", count: 3 },
              },
            }),
        );
      },
    );

    test(
      "raises ChallengeUnsolvedError on a challenge page and BlockedError with retryAfter on a 429 without retiring the Session or Page",
      { tags: ["story:8-63", "error:blocked", "operation:page.goto"] },
      async ({ env, provingGround }) => {
        const corpusBase = await taskStartUrl(provingGround, "access/5");
        const interstitial = new URL("/corpus/interstitial", corpusBase).href;
        const rateLimit = new URL("/corpus/rate-limit", corpusBase).href;
        const article = new URL("/corpus/article", corpusBase).href;
        await using collie = await Collie.connect({ env });
        const run = await collie.start({
          settings: {
            timeout: { challengeWait: 100 },
            session: { recovery: { humanPause: false } },
          },
        });
        const session = await run.newSession();
        const page = await session.newPage();
        const pagesBefore = await session.pages();
        expect(pagesBefore).toHaveLength(1);

        const challenge = await goodfetchFailure(page.goto(interstitial));
        expect(challenge).toBeInstanceOf(ChallengeUnsolvedError);
        expect(challenge).toMatchObject({
          code: "challenge_unsolved",
          url: interstitial,
          typedDetails: { blockCause: "challenge", status: 403 },
        });
        if (!(challenge instanceof ChallengeUnsolvedError)) {
          throw new Error("expected ChallengeUnsolvedError on /corpus/interstitial");
        }
        expect(challenge.typedDetails?.steps?.length).toBeGreaterThan(0);
        expect(page.session()).toBe(session);
        expect(await session.pages()).toEqual(pagesBefore);

        const before = Date.now();
        const limited = await goodfetchFailure(page.goto(rateLimit));
        expect(limited).toBeInstanceOf(BlockedError);
        expect(limited).toMatchObject({
          code: "blocked",
          url: rateLimit,
          details: { cause: "rate_limit", status: 429 },
        });
        if (!(limited instanceof BlockedError) || limited.retryAfter === null) {
          throw new Error("expected BlockedError with retryAfter on /corpus/rate-limit");
        }
        const waitMs = limited.retryAfter.getTime() - before;
        expect(waitMs).toBeGreaterThanOrEqual(110_000);
        expect(waitMs).toBeLessThanOrEqual(150_000);
        expect(page.session()).toBe(session);
        expect(await session.pages()).toEqual(pagesBefore);

        const recovered = await page.goto(article);
        expect(recovered?.status()).toBe(200);
        expect(await session.pages()).toEqual(pagesBefore);
      },
    );
  },
);
