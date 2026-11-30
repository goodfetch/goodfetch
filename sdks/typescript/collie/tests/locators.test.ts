// Locators by what a user sees, actions that wait for one actionable element,
// and one obvious way per task (ADRs 0085, 0092 and 0121; issue #1237):
// - Scripted engine (attached and daemon): composed semantic constructors,
//   SecretPlaceholder, immediate queries (`isVisible`, `isHidden`, `count`,
//   `all`), and `target_not_unique` / `target_unsupported` / `selector_invalid`
//   errors (`locators-wire-and-errors`).
// - Proving ground (attached): fills and reads `quotes/1` without a sleep
//   (oracle verified), verifies `target_not_unique` in TypeScript spelling,
//   immediate queries, `target_unsupported` with its three fields, `force`,
//   and `selector_invalid` for `text=` and `:has-text()`
//   (`locators-dependent-form-and-actionability`).
import {
  Collie,
  SelectorInvalidError,
  TargetNotUniqueError,
  TargetUnsupportedError,
  secret,
} from "@goodfetch/collie";
import {
  goodfetchFailure,
  judgeTask,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  taskStartUrl,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const COVERS_WIRE = [
  "story:11-78",
  "story:11-79",
  "story:11-80",
  "operation:locator.count",
  "operation:locator.is_visible",
  "operation:locator.is_hidden",
  "operation:locator.select_option",
  "operation:locator.drag_to",
  "operation:locator.press_sequentially",
  "error:selector_invalid",
  "error:target_not_unique",
  "error:target_unsupported",
] as const;

const COVERS_LIVE = [
  "story:11-78",
  "story:11-79",
  "story:11-80",
  "operation:locator.count",
  "operation:locator.is_visible",
  "operation:locator.is_hidden",
  "operation:locator.select_option",
  "error:selector_invalid",
  "error:target_not_unique",
  "error:target_unsupported",
] as const;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

async function exerciseScriptedLocators(collie: Collie) {
  const run = await collie.start();
  const page = await run.newPage();

  await page
    .getByRole("button", { name: /Search/i })
    .and(page.getByText("Search"))
    .filter({ visible: true })
    .first()
    .click({ force: true });
  await page.getByLabel("Password").fill(secret("account_pw"));
  await page.getByPlaceholder("Code").pressSequentially(secret("account_otp"));
  const selected = await page.getByLabel("Author").selectOption("Cleo Marsh");
  await page.getByTestId("card").dragTo(page.locator("#drop"));

  const visible = await page.locator("li.quote").isVisible();
  const hidden = await page.locator("#gone").isHidden();
  const total = await page.locator("li.quote").count();
  const items = await page.locator("li.quote").all();
  const second = items[1];
  if (second === undefined) {
    throw new Error(`expected 2 items from all(), got ${items.length}`);
  }
  const secondVisible = await second.isVisible();

  const notUnique = await goodfetchFailure(page.locator("select").isVisible());
  const unsupported = await goodfetchFailure(page.getByRole("button").check());
  const invalidSelector = await goodfetchFailure(page.locator("text=Search").click());

  await page.close();
  await run.finish();
  await collie.close();

  return {
    selected,
    visible,
    hidden,
    total,
    itemsLength: items.length,
    secondVisible,
    notUnique,
    unsupported,
    invalidSelector,
  };
}

describe("Locators wire contract and errors (Scripted engine)", () => {
  test(
    "sends composed locators, SecretPlaceholder, immediate queries, and maps locator errors (attached)",
    { tags: ["client_case/locators-wire-and-errors", "attached", ...COVERS_WIRE] },
    async ({ testEnv, clientCase }) => {
      const env = scriptedEngineEnv(testEnv, "collie", "run/locators-wire-and-errors.json");
      const { logger, warned } = recordingLogger();
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      const collie = await Collie.connect({ env, logger });
      const res = await exerciseScriptedLocators(collie);

      await clientCase.check("script played cleanly with zero engine warnings", () =>
        expect(warned).toEqual([]),
      );
      await clientCase.check("selectOption and immediate queries answered", () => {
        expect(res.selected).toEqual(["Cleo Marsh"]);
        expect([res.visible, res.hidden, res.total, res.itemsLength, res.secondVisible]).toEqual([
          true,
          true,
          2,
          2,
          true,
        ]);
      });
      await clientCase.check("locator errors carry typed details", () => {
        if (!(res.notUnique instanceof TargetNotUniqueError)) {
          throw new Error(`expected TargetNotUniqueError, got ${String(res.notUnique)}`);
        }
        expect(res.notUnique.typedDetails?.matches).toHaveLength(2);
        if (!(res.unsupported instanceof TargetUnsupportedError)) {
          throw new Error(`expected TargetUnsupportedError, got ${String(res.unsupported)}`);
        }
        expect(res.unsupported.typedDetails).toMatchObject({
          action: "locator.check",
          found: "<button>Search</button>",
        });
        if (!(res.invalidSelector instanceof SelectorInvalidError)) {
          throw new Error(`expected SelectorInvalidError, got ${String(res.invalidSelector)}`);
        }
        expect(res.invalidSelector.fix).toContain("getByText");
      });
    },
  );

  test(
    "sends composed locators, SecretPlaceholder, immediate queries, and maps locator errors (daemon)",
    { tags: ["client_case/locators-wire-and-errors", "daemon", ...COVERS_WIRE] },
    async ({ testEnv, processes, clientCase }) => {
      const daemon = await startScriptedDaemon(
        testEnv,
        processes,
        "run/locators-wire-and-errors-from-a-daemon.json",
        "socket",
      );
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      const collie = await Collie.connect({ env: testEnv.env, engine: "daemon" });
      const res = await exerciseScriptedLocators(collie);
      const exit = await daemon.exit;

      await clientCase.check("the Daemon played its script through", () =>
        expect(exit).toMatchObject({ code: 0 }),
      );
      await clientCase.check("selectOption, queries, and errors matched across Daemon", () => {
        expect(res.selected).toEqual(["Cleo Marsh"]);
        expect(res.itemsLength).toBe(2);
        expect(res.notUnique).toBeInstanceOf(TargetNotUniqueError);
        expect(res.unsupported).toBeInstanceOf(TargetUnsupportedError);
        expect(res.invalidSelector).toBeInstanceOf(SelectorInvalidError);
      });
    },
  );
});

describe("Locators dependent form and actionability on Proving ground", () => {
  test.override("provingGroundSeed", 1237);
  test.override("withBrowser", true);

  test(
    "fills and reads quotes/1 without sleeps and verifies actionability, queries, force, and selector_invalid",
    {
      tags: ["client_case/locators-dependent-form-and-actionability", "attached", ...COVERS_LIVE],
    },
    async ({ env, provingGround, clientCase }) => {
      const searchUrl = await taskStartUrl(provingGround, "quotes/1");
      // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
      await using collie = await Collie.connect({ env });
      const run = await collie.start();
      const page = await run.newPage();
      await page.goto(searchUrl);

      // 1. Immediate queries answer at once without waiting.
      const selectCount = await page.locator("select").count();
      const selectAll = await page.locator("select").all();
      const absentVisible = await page.locator("#does-not-exist").isVisible();
      const absentHidden = await page.locator("#does-not-exist").isHidden();
      const absentCount = await page.locator("#does-not-exist").count();
      const absentAll = await page.locator("#does-not-exist").all();

      // 2. Two matches raise target_not_unique listing them in TypeScript spelling.
      const ambiguous = await goodfetchFailure(page.locator("select").isVisible());

      // 3. Wrong-kind target raises target_unsupported with action, accepts, found.
      const wrongKind = await goodfetchFailure(
        page.getByRole("button", { name: "Search" }).check(),
      );

      // 4. Forbidden Playwright selector engines / CSS extensions fail selector_invalid naming the method.
      const textEngine = await goodfetchFailure(page.locator("text=Search").click());
      const hasTextPseudo = await goodfetchFailure(
        page.locator('button:has-text("Search")').click(),
      );

      // 5. `force` marks a call unguarded (clicking the initially disabled Tag select succeeds).
      await page.getByLabel("Tag", { exact: true }).click({ force: true });

      // 6. Dependent form quotes/1 filled and read without any sleep.
      await page.getByLabel("Author").selectOption("Cleo Marsh");
      await page.getByLabel("Tag", { exact: true }).selectOption("inspirational");
      await page.getByLabel("Confirm the tag").fill("inspirational");
      await page.getByRole("button", { name: "Search" }).click();

      const alertValue: unknown = await page
        .getByRole("alert")
        .evaluateAll("(els) => els.map((el) => el.textContent ?? '')");
      expect(Array.isArray(alertValue)).toBe(true);
      const alertFirst = Array.isArray(alertValue) ? String(alertValue[0] ?? "") : "";
      const match = /Type (\S+) to confirm the tag\./.exec(alertFirst);
      const confirmCode = match?.[1];
      if (confirmCode === undefined) {
        throw new Error(`unexpected alert text: ${alertFirst}`);
      }

      await page.getByLabel("Confirm the tag").fill(confirmCode);
      await page.getByRole("button", { name: "Search" }).click();

      const quoteCount = await page.locator("li.quote").count();
      const quoteLocators = await page.locator("li.quote").all();
      const recordsValue: unknown = await page.locator("li.quote").evaluateAll(
        `(els) => els.map((el) => ({
          id: el.getAttribute("data-id") ?? "",
          text: el.querySelector(".text")?.textContent ?? "",
          author: el.querySelector(".author")?.textContent ?? "",
          tag: el.querySelector(".tag")?.textContent ?? "",
        }))`,
      );
      expect(Array.isArray(recordsValue)).toBe(true);
      const records = Array.isArray(recordsValue) ? recordsValue.filter(isRecord) : [];

      await page.close();
      await run.finish();

      // 7. Waiting action on 2 matches under a short `timeout.action` raises
      // `target_not_unique` (replacing `deadline_exceeded`), naming `timeout.action`
      // in `limit` with `elapsed > 0`.
      const shortRun = await collie.start({ settings: { timeout: { action: 400 } } });
      const shortPage = await shortRun.newPage();
      await shortPage.goto(searchUrl);
      const ambiguousDeadline = await goodfetchFailure(shortPage.locator("select").click());
      await shortPage.close();
      await shortRun.finish();

      const answer = await judgeTask(provingGround, { task: "quotes/1", records });
      clientCase.oracleAnswer(answer);

      await clientCase.check("the oracle verifies the quotes/1 dependent form records", () => {
        expect(answer.outcome).toBe("verified");
        expect(quoteCount).toBeGreaterThanOrEqual(1);
        expect(quoteLocators).toHaveLength(quoteCount);
      });
      await clientCase.check("immediate queries answered at once", () => {
        expect([selectCount, selectAll.length]).toEqual([2, 2]);
        expect([absentVisible, absentHidden, absentCount, absentAll.length]).toEqual([
          false,
          true,
          0,
          0,
        ]);
      });
      await clientCase.check(
        "target_not_unique lists both matches in TypeScript spelling (immediate and waiting deadline)",
        () => {
          if (!(ambiguous instanceof TargetNotUniqueError)) {
            throw new Error(`expected TargetNotUniqueError, got ${String(ambiguous)}`);
          }
          const details = ambiguous.typedDetails;
          expect(details?.matches).toHaveLength(2);
          expect(details?.matches[0]?.locator).toBe("page.locator('select').nth(0)");
          expect(details?.matches[1]?.locator).toBe("page.locator('select').nth(1)");

          if (!(ambiguousDeadline instanceof TargetNotUniqueError)) {
            throw new Error(`expected TargetNotUniqueError, got ${String(ambiguousDeadline)}`);
          }
          const deadline = ambiguousDeadline.typedDetails;
          expect(deadline?.matches).toHaveLength(2);
          expect(deadline?.matches[0]?.locator).toBe("page.locator('select').nth(0)");
          expect(deadline?.matches[1]?.locator).toBe("page.locator('select').nth(1)");
          expect(ambiguousDeadline.limit?.key).toBe("timeout.action");
          expect(ambiguousDeadline.limit?.value).toBe(400);
          expect(deadline?.elapsed).toBeGreaterThan(0);
        },
      );
      await clientCase.check("target_unsupported carries action, accepts, and found", () => {
        if (!(wrongKind instanceof TargetUnsupportedError)) {
          throw new Error(`expected TargetUnsupportedError, got ${String(wrongKind)}`);
        }
        const details = wrongKind.typedDetails;
        expect(details?.action).toContain("check");
        expect(details?.accepts.length).toBeGreaterThan(0);
        expect(details?.found.toLowerCase()).toContain("button");
      });
      await clientCase.check(
        "text= and :has-text() fail selector_invalid naming the method",
        () => {
          if (!(textEngine instanceof SelectorInvalidError)) {
            throw new Error(`expected SelectorInvalidError, got ${String(textEngine)}`);
          }
          expect(textEngine.fix).toContain("getByText");
          if (!(hasTextPseudo instanceof SelectorInvalidError)) {
            throw new Error(`expected SelectorInvalidError, got ${String(hasTextPseudo)}`);
          }
          expect(hasTextPseudo.fix).toMatch(/filter|hasText/i);
        },
      );
    },
  );
});
