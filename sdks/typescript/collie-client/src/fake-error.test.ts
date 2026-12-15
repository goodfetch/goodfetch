// `fakeError` unit tests (issue 1293, ADRs 0069 and 0105): builds generated
// error classes with their group, retryable flag and typed details, with no
// engine, so a program unit-tests retry-by-code logic and plain literal results.
import { describe, expect, it } from "vitest";
import {
  BlockedError,
  CDPURLNotBrowserError,
  CDPURLUnauthorizedError,
  EffectUncertainError,
  GoodfetchError,
  NavigationFailedError,
  PageError,
  ProgramError,
  SettingInvalidError,
  type PageRead,
} from "./index.ts";
import { fakeError } from "./testing.ts";

/** Example retry-by-code helper a program unit-tests with no engine. */
async function retryByCode<T>(op: (attempt: number) => Promise<T>): Promise<T> {
  let attempt = 0;
  for (;;) {
    attempt += 1;
    try {
      return await op(attempt);
    } catch (error) {
      if (error instanceof GoodfetchError && error.retryable && attempt < 3) {
        continue;
      }
      throw error;
    }
  }
}

describe("fakeError", () => {
  it(
    "constructs an error once and inherits its details conversion",
    { tags: ["story:11-167"] },
    () => {
      const messages: string[] = [];
      class PaymentError extends EffectUncertainError {
        constructor(...args: ConstructorParameters<typeof EffectUncertainError>) {
          super(...args);
          messages.push(args[0]);
        }
      }

      const error = fakeError(PaymentError, {
        message: "lost reply",
        details: {
          entry: "1",
          key: "charge-1",
          reason: "failed_after_send",
          firstCommand: "page.goto",
          since: new Date("2026-11-29T00:00:00.000Z"),
        },
      });

      expect(messages).toEqual(["lost reply"]);
      expect(error.typedDetails?.firstCommand).toBe("page.goto");
    },
  );

  it(
    "produces instances with instanceof, group, retryable, and typed details for retry-by-code unit tests without an engine",
    { tags: ["story:11-167"] },
    async () => {
      let attempts = 0;
      const result = await retryByCode<PageRead>(async (n) => {
        attempts += 1;
        if (n < 3) {
          throw fakeError(NavigationFailedError, {
            message: "transient navigation failure",
            details: { url: "https://shop.test/item", reason: "connection_reset" },
          });
        }
        // TypeScript results are plain literals (ADR 0105).
        return { values: { title: "Widget" }, unread: [] };
      });
      expect(attempts).toBe(3);
      expect(result.values).toEqual({ title: "Widget" });

      let nonRetryableAttempts = 0;
      const settingErr = await retryByCode(async () => {
        nonRetryableAttempts += 1;
        throw fakeError(SettingInvalidError, {
          message: "timeout.navigation must be positive",
          details: {
            key: "timeout.navigation",
            reason: "must be positive",
            limit: {
              key: "timeout.navigation",
              value: 0,
              layer: "run",
              origin: "argument",
            },
          },
        });
      }).catch((err: unknown) => err);
      expect(nonRetryableAttempts).toBe(1);
      expect(settingErr).toBeInstanceOf(SettingInvalidError);
      expect(settingErr).toBeInstanceOf(ProgramError);
      expect(settingErr).toBeInstanceOf(GoodfetchError);
      if (!(settingErr instanceof SettingInvalidError)) {
        throw new Error("expected SettingInvalidError");
      }
      expect(settingErr.code).toBe("setting_invalid");
      expect(settingErr.group).toBe("program");
      expect(settingErr.retryable).toBe(false);
      expect(settingErr.typedDetails?.key).toBe("timeout.navigation");
      expect(settingErr.typedDetails?.reason).toBe("must be positive");

      const since = new Date("2026-11-29T00:00:00.000Z");
      const uncertain = fakeError(EffectUncertainError, {
        message: "effect may have happened",
        details: {
          entry: "1",
          key: "charge-1",
          reason: "failed_after_send",
          firstCommand: "page.goto",
          since,
        },
      });
      expect(uncertain).toBeInstanceOf(EffectUncertainError);
      expect(uncertain).toBeInstanceOf(PageError);
      expect(uncertain.code).toBe("effect_uncertain");
      expect(uncertain.group).toBe("page");
      expect(uncertain.retryable).toBe(false);
      expect(uncertain.typedDetails?.firstCommand).toBe("page.goto");
      expect(uncertain.typedDetails?.since).toEqual(since);

      const retryAt = new Date("2026-11-29T01:00:00.000Z");
      const blocked = fakeError(BlockedError, {
        message: "rate limited",
        details: {
          cause: "rate_limited",
          url: "https://shop.test/",
          status: 429,
          retryAfter: retryAt,
        },
      });
      expect(blocked).toBeInstanceOf(BlockedError);
      expect(blocked.retryAfter).toEqual(retryAt);
      expect(blocked.typedDetails?.cause).toBe("rate_limited");
    },
  );

  it("preserves initialisms via wire metadata and leaves user-data map keys untouched", () => {
    const notBrowser = fakeError(CDPURLNotBrowserError, {
      details: { layer: "run", browserURL: "http://127.0.0.1:9222" },
    });
    expect(notBrowser.details["browser_url"]).toBe("http://127.0.0.1:9222");
    expect(notBrowser.details["browser_u_r_l"]).toBeUndefined();
    expect(notBrowser.typedDetails?.browserURL).toBe("http://127.0.0.1:9222");

    const unauthorized = fakeError(CDPURLUnauthorizedError, {
      details: {
        layer: "run",
        status: 401,
        headers: {
          Authorization: "Bearer token",
          "X-API-Key": "secret-key",
        },
      },
    });
    expect(unauthorized.typedDetails?.headers).toEqual({
      Authorization: "Bearer token",
      "X-API-Key": "secret-key",
    });
    expect(unauthorized.details["headers"]).toEqual({
      Authorization: "Bearer token",
      "X-API-Key": "secret-key",
    });
  });
});
