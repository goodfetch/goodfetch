// Semantic locators, combinators, `fill(secret(...))`, instant queries, and
// locator errors (ADRs 0085, 0092 and 0121; spec #607, issue 1237): the
// `locators-constructors-combinators-and-errors` client conformance case on
// the Scripted engine (attached and daemon).
import {
  Collie,
  SelectorInvalidError,
  TargetNotUniqueError,
  TargetUnsupportedError,
  secret,
} from "@goodfetch/collie";
import {
  failure,
  recordingLogger,
  scriptedEngineEnv,
  startScriptedDaemon,
  test,
} from "@goodfetch/test-support";
import { describe, expect } from "vitest";

const COVERS_ALL = [
  "story:11-78",
  "story:11-79",
  "story:11-80",
  "operation:locator.fill",
  "operation:locator.click",
  "operation:locator.count",
  "operation:locator.is_visible",
  "error:target_not_unique",
  "error:target_unsupported",
  "error:selector_invalid",
] as const;

async function exerciseLocators(collie: Collie) {
  const run = await collie.start();
  const page = await run.newPage();

  await page
    .getByRole("button", { name: /save/i, exact: true, disabled: false })
    .filter({
      hasText: "Save",
      hasNotText: /draft/i,
      has: page.getByTestId("icon"),
      hasNot: page.locator(".spinner"),
      visible: true,
    })
    .and(page.getByTitle("Save changes"))
    .or(page.getByText("Submit", { exact: true }))
    .first()
    .last()
    .nth(0)
    .click();

  await page.getByLabel("Password", { exact: true }).fill(secret("account_password"));

  const visible = await page.getByPlaceholder("Search").or(page.getByAltText("Logo")).isVisible();

  const itemsLocator = page.getByTestId("item");
  const count = await itemsLocator.count();
  const items = await itemsLocator.all();
  const second = items[1];
  if (!second) {
    throw new Error(`expected at least 2 items, got ${items.length}`);
  }
  await second.click();

  const notUnique = await failure(page.locator("#items li").isVisible());
  const unsupported = await failure(page.locator("#text-wrap").fill("hello"));
  const invalid = await failure(page.locator("text=Save").click());

  await run.finish();
  return { visible, count, allLen: items.length, notUnique, unsupported, invalid };
}

describe(
  "Locators constructors, combinators, and errors (Scripted engine)",
  { tags: ["hermetic"] },
  () => {
    test(
      "sends constructors, combinators, fill(secret), queries and surfaces locator errors on an Attached engine",
      {
        tags: [
          "client_case/locators-constructors-combinators-and-errors",
          "attached",
          ...COVERS_ALL,
        ],
      },
      async ({ testEnv, clientCase }) => {
        const env = scriptedEngineEnv(
          testEnv,
          "collie",
          "page/locators-constructors-combinators-and-errors.json",
        );
        const { logger, warned } = recordingLogger();
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        const collie = await Collie.connect({ env, logger });
        const result = await exerciseLocators(collie);
        await collie.close();

        await clientCase.check("the Attached Scripted engine matched every wire step", () =>
          expect(warned).toEqual([]),
        );
        await clientCase.check("instant isVisible, count and all answer without waiting", () =>
          expect([result.visible, result.count, result.allLen]).toEqual([true, 2, 2]),
        );
        await clientCase.check(
          "target_not_unique surfaces matches in TypeScript spelling with elapsed 0",
          () => {
            expect(result.notUnique).toBeInstanceOf(TargetNotUniqueError);
            if (!(result.notUnique instanceof TargetNotUniqueError)) {
              throw new Error("expected TargetNotUniqueError");
            }
            expect(result.notUnique.typedDetails?.elapsed).toBe(0);
            expect(result.notUnique.limit).toBeUndefined();
            expect(result.notUnique.typedDetails?.matches).toEqual([
              {
                element: '<li id="first">First</li>',
                locator: "page.locator('#items li').nth(0)",
              },
              {
                element: '<li id="second">Second</li>',
                locator: "page.locator('#items li').nth(1)",
              },
            ]);
          },
        );
        await clientCase.check("target_unsupported surfaces action, accepts and found", () => {
          expect(result.unsupported).toBeInstanceOf(TargetUnsupportedError);
          if (!(result.unsupported instanceof TargetUnsupportedError)) {
            throw new Error("expected TargetUnsupportedError");
          }
          expect(result.unsupported.typedDetails).toMatchObject({
            action: "locator.fill",
            accepts: "<input>, <textarea>, or [contenteditable]",
            found: '<div id="text-wrap">Hello</div>',
          });
        });
        await clientCase.check("selector_invalid surfaces selector, reason and fix", () => {
          expect(result.invalid).toBeInstanceOf(SelectorInvalidError);
          if (!(result.invalid instanceof SelectorInvalidError)) {
            throw new Error("expected SelectorInvalidError");
          }
          expect(result.invalid.typedDetails?.selector).toBe("text=Save");
          expect(result.invalid.fix).toContain("getByText");
        });
      },
    );

    test(
      "sends constructors, combinators, fill(secret), queries and surfaces locator errors against a Daemon",
      {
        tags: ["client_case/locators-constructors-combinators-and-errors", "daemon", ...COVERS_ALL],
      },
      async ({ testEnv, processes, clientCase }) => {
        const daemon = await startScriptedDaemon(
          testEnv,
          processes,
          "page/locators-constructors-combinators-and-errors-from-a-daemon.json",
          "socket",
        );
        // oxlint-disable-next-line no-restricted-properties -- `Collie.connect` is the SDK's own factory (ADR 0078).
        const collie = await Collie.connect({ env: testEnv.env, engine: "daemon" });
        const result = await exerciseLocators(collie);
        await collie.close();
        const exit = await daemon.exit;

        await clientCase.check("the Daemon played its script through", () =>
          expect(exit).toMatchObject({ code: 0 }),
        );
        await clientCase.check("instant isVisible, count and all answer without waiting", () =>
          expect([result.visible, result.count, result.allLen]).toEqual([true, 2, 2]),
        );
        await clientCase.check("target_not_unique surfaces matches and elapsed 0", () => {
          expect(result.notUnique).toBeInstanceOf(TargetNotUniqueError);
          if (!(result.notUnique instanceof TargetNotUniqueError)) {
            throw new Error("expected TargetNotUniqueError");
          }
          expect(result.notUnique.typedDetails?.matches).toHaveLength(2);
          expect(result.notUnique.typedDetails?.elapsed).toBe(0);
        });
        await clientCase.check("target_unsupported surfaces action, accepts and found", () => {
          expect(result.unsupported).toBeInstanceOf(TargetUnsupportedError);
          if (!(result.unsupported instanceof TargetUnsupportedError)) {
            throw new Error("expected TargetUnsupportedError");
          }
          expect(result.unsupported.typedDetails?.action).toBe("locator.fill");
          expect(result.unsupported.typedDetails?.found).toContain("<div");
        });
        await clientCase.check("selector_invalid surfaces selector and fix", () => {
          expect(result.invalid).toBeInstanceOf(SelectorInvalidError);
          if (!(result.invalid instanceof SelectorInvalidError)) {
            throw new Error("expected SelectorInvalidError");
          }
          expect(result.invalid.typedDetails?.selector).toBe("text=Save");
          expect(result.invalid.fix).toContain("getByText");
        });
      },
    );
  },
);
