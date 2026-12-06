// `response_unavailable`, status rules and Fetch edge-case errors in
// TypeScript (ADRs 0092, 0093 and 0118): class, details, retryable flag, and
// `retryAfter` as a `Date` on `BlockedError` and `ResponseUnavailableError`.
// Python's `test_response_unavailable.py` is its twin.
//
// Covers: story:11-1036, story:11-1037, story:11-1038
import {
  BlockedError,
  NavigationFailedError,
  PageError,
  RefusedError,
  ResponseTruncatedError,
  SitePreferencesRefusedError,
  TooManyRedirectsError,
} from "@goodfetch/collie-client";
import { errorOfReply } from "@goodfetch/collie-client/browser";
import { describe, expect, test } from "vitest";
import { ResponseNotOKError, ResponseUnavailableError } from "./generated/errors.ts";
import { foxhound } from "./product.ts";

describe("ResponseUnavailableError", () => {
  test("reads retry_after as a point in time, null for a request held unsent", () => {
    const asked = new ResponseUnavailableError("unavailable", {
      details: { url: "https://a.test/", status: 503, retry_after: "2026-11-21T10:00:00+02:00" },
    });
    const held = new ResponseUnavailableError("unavailable", {
      details: { url: "https://a.test/", status: null },
    });

    expect([asked.retryAfter, held.retryAfter]).toEqual([new Date("2026-11-21T08:00:00Z"), null]);
  });
});

function asInstance<T>(value: unknown, Ctor: abstract new (...args: never[]) => T): T {
  expect(value).toBeInstanceOf(Ctor);
  if (!(value instanceof Ctor)) {
    throw new Error(`expected instance of ${Ctor.name}`);
  }
  return value;
}

describe("status rules and Fetch edge-case errors", () => {
  test("surfaces every status-rule and Fetch edge-case class, details, retryable flag, and retryAfter Date", () => {
    const unavailable503 = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "https://fetch-edge.test/retry-after/503/long answered 503",
          data: {
            code: "response_unavailable",
            retryable: true,
            url: "https://fetch-edge.test/retry-after/503/long",
            status: 503,
            retry_after: "2026-11-21T10:00:00+02:00",
            fix: "Raise `politeness.retry_after.max` or call `run.retry_failed`.",
          },
        },
        foxhound.errorClasses,
      ),
      ResponseUnavailableError,
    );
    expect(unavailable503).toBeInstanceOf(PageError);
    expect(unavailable503.retryable).toBe(true);
    expect(unavailable503.typedDetails?.status).toBe(503);
    expect(unavailable503.fix).toContain("politeness.retry_after.max");
    expect(unavailable503.retryAfter).toEqual(new Date("2026-11-21T08:00:00Z"));

    const unavailableNullStatus = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "held unsent",
          data: {
            code: "response_unavailable",
            retryable: true,
            status: null,
            retry_after: "2026-11-21T08:00:00Z",
            fix: "Raise `politeness.retry_after.max`.",
          },
        },
        foxhound.errorClasses,
      ),
      ResponseUnavailableError,
    );
    expect(unavailableNullStatus.retryable).toBe(true);
    expect(unavailableNullStatus.typedDetails?.status).toBeNull();
    expect(unavailableNullStatus.retryAfter).toEqual(new Date("2026-11-21T08:00:00Z"));

    const notOk = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "https://statuses.test/errors/404 answered 404.",
          data: {
            code: "response_not_ok",
            retryable: false,
            url: "https://statuses.test/errors/404",
            status: 404,
            fix: "List the status in `crawl.handle_statuses`.",
          },
        },
        foxhound.errorClasses,
      ),
      ResponseNotOKError,
    );
    expect(notOk).toBeInstanceOf(PageError);
    expect(notOk.retryable).toBe(false);
    expect(notOk.details?.["status"]).toBe(404);
    expect(notOk.fix).toContain("crawl.handle_statuses");

    const blocked = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "blocked",
          data: {
            code: "blocked",
            retryable: false,
            cause: "challenge",
            url: "https://access.test/corpus/interstitial",
            status: 403,
            retry_after: "2026-11-21T08:05:00Z",
          },
        },
        foxhound.errorClasses,
      ),
      BlockedError,
    );
    expect(blocked).toBeInstanceOf(PageError);
    expect(blocked.retryable).toBe(false);
    expect(blocked.typedDetails?.cause).toBe("challenge");
    expect(blocked.retryAfter).toEqual(new Date("2026-11-21T08:05:00Z"));

    const tooManyRedirects = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "too many redirects",
          data: {
            code: "too_many_redirects",
            retryable: false,
            url: "https://fetch-edge.test/redirect/loop",
            hops: ["https://fetch-edge.test/redirect/loop"],
            limit: { kind: "setting", name: "fetch.redirect.max", count: 19 },
          },
        },
        foxhound.errorClasses,
      ),
      TooManyRedirectsError,
    );
    expect(tooManyRedirects).toBeInstanceOf(PageError);
    expect(tooManyRedirects.retryable).toBe(false);
    expect(tooManyRedirects.typedDetails?.limit).toEqual({
      kind: "setting",
      name: "fetch.redirect.max",
      count: 19,
    });

    const truncated = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "response truncated",
          data: {
            code: "response_truncated",
            retryable: true,
            url: "https://fetch-edge.test/cut/content-length",
            received: 512,
            expected: 4096,
          },
        },
        foxhound.errorClasses,
      ),
      ResponseTruncatedError,
    );
    expect(truncated).toBeInstanceOf(PageError);
    expect(truncated.retryable).toBe(true);
    expect(truncated.url).toBe("https://fetch-edge.test/cut/content-length");
    expect(truncated.typedDetails).toEqual({
      received: 512,
      expected: 4096,
    });

    const badEncoding = asInstance(
      errorOfReply(
        {
          code: -32003,
          message: "decoding failed",
          data: {
            code: "navigation_failed",
            retryable: true,
            url: "https://1.content-coding.test/page",
            error: "net::ERR_CONTENT_DECODING_FAILED",
          },
        },
        foxhound.errorClasses,
      ),
      NavigationFailedError,
    );
    expect(badEncoding).toBeInstanceOf(PageError);
    expect(badEncoding.retryable).toBe(true);
    expect(badEncoding.details?.["error"]).toBe("net::ERR_CONTENT_DECODING_FAILED");

    for (const reason of ["robots_txt", "crawl_delay", "use_signals"] as const) {
      const refused = asInstance(
        errorOfReply(
          {
            code: -32004,
            message: `refused by ${reason}`,
            data: {
              code: "site_preferences_refused",
              retryable: false,
              url: "https://1.access-policy.test/private/catalog/2",
              reason,
            },
          },
          foxhound.errorClasses,
        ),
        SitePreferencesRefusedError,
      );
      expect(refused).toBeInstanceOf(RefusedError);
      expect(refused.retryable).toBe(false);
      expect(refused.url).toBe("https://1.access-policy.test/private/catalog/2");
      expect(refused.typedDetails).toEqual({ reason });
    }
  });
});
