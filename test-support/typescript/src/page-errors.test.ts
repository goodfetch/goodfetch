// Deterministic unit tests for the navigation-origin tracker and helpers in `page-errors.ts`.
import { describe, expect, test } from "vitest";
import {
  commitsDocument,
  createNavigationOriginTracker,
  frameOf,
  originOf,
  type TrackedFrame,
  type TrackedRequest,
  type TrackedResponse,
  type TrackedWorker,
} from "./page-errors.ts";

interface MutableFrame extends TrackedFrame {
  setUrl(nextUrl: string): void;
}

function makeFrame(initialUrl: string): MutableFrame {
  let currentUrl = initialUrl;
  return {
    url: () => currentUrl,
    setUrl(nextUrl) {
      currentUrl = nextUrl;
    },
  };
}

interface RequestInitOptions {
  readonly url: string;
  readonly navigation?: boolean | undefined;
  readonly frame?: TrackedFrame | (() => never) | undefined;
  readonly worker?: TrackedWorker | null | undefined;
  readonly redirectedFrom?: TrackedRequest | null | undefined;
}

function makeRequest(options: RequestInitOptions): TrackedRequest {
  const frameSource = options.frame ?? makeFrame("about:blank");
  return {
    url: () => options.url,
    isNavigationRequest: () => options.navigation ?? false,
    serviceWorker: () => options.worker ?? null,
    frame: () => (typeof frameSource === "function" ? frameSource() : frameSource),
    redirectedFrom: () => options.redirectedFrom ?? null,
  };
}

interface ResponseInitOptions {
  readonly request: TrackedRequest;
  readonly url?: string | undefined;
  readonly status?: number | undefined;
  readonly headers?: Readonly<Record<string, string>> | undefined;
}

function makeResponse(options: ResponseInitOptions): TrackedResponse {
  return {
    request: () => options.request,
    url: () => options.url ?? options.request.url(),
    status: () => options.status ?? 200,
    headers: () => options.headers ?? {},
  };
}

function throwingFrame(): never {
  throw new Error(
    "Frame for this navigation request is not available, because the request was issued before the frame is created",
  );
}

describe("originOf", () => {
  test("extracts tuple origins for http, https, and non-opaque blob URLs", () => {
    expect(originOf("http://127.0.0.1:4100/page.html")).toBe("http://127.0.0.1:4100");
    expect(originOf("https://example.com:443/app?x=1#top")).toBe("https://example.com");
    expect(originOf("blob:http://127.0.0.1:4100/550e8400-e29b-41d4-a716-446655440000")).toBe(
      "http://127.0.0.1:4100",
    );
    expect(originOf("blob:https://example.com/1234")).toBe("https://example.com");
  });

  test.for([
    "about:blank",
    "data:text/html,<h1>hi</h1>",
    "blob:null/550e8400-e29b-41d4-a716-446655440000",
    "file:///tmp/page.html",
    "javascript:void(0)",
    "",
    "not a valid url",
  ])("returns undefined for opaque or unparsable URL %s", (url) => {
    expect(originOf(url)).toBeUndefined();
  });
});

describe("commitsDocument", () => {
  test.for([100, 102, 103, 204, 205, 301, 302, 303, 307, 308])(
    "returns false for non-committing HTTP status %i",
    (status) => {
      expect(commitsDocument({ status: () => status, headers: () => ({}) })).toBe(false);
    },
  );

  test.for([200, 201, 304, 404, 500])("returns true for committing HTTP status %i", (status) => {
    expect(commitsDocument({ status: () => status, headers: () => ({}) })).toBe(true);
  });

  test.for([
    { label: "bare attachment", disposition: "attachment" },
    { label: "quoted filename", disposition: 'attachment; filename="report.pdf"' },
    { label: "padded uppercase", disposition: "  ATTACHMENT ; filename=archive.zip" },
    {
      label: "tab-delimited RFC 5987 filename",
      disposition: "attachment\t; filename*=UTF-8''file.bin",
    },
  ])("returns false for Content-Disposition ($label)", ({ disposition }) => {
    expect(
      commitsDocument({
        status: () => 200,
        headers: () => ({ "content-disposition": disposition }),
      }),
    ).toBe(false);
  });

  test.for(["", "inline", 'inline; filename="doc.pdf"', "attachment-preview"])(
    "returns true for non-attachment Content-Disposition %s",
    (disposition) => {
      expect(
        commitsDocument({
          status: () => 200,
          headers: () => ({ "content-disposition": disposition }),
        }),
      ).toBe(true);
    },
  );
});

describe("frameOf", () => {
  test("returns the frame when accessible", () => {
    const frame = makeFrame("http://origin-a.test/");
    expect(frameOf({ frame: () => frame })).toBe(frame);
  });

  test("returns undefined when request.frame() throws", () => {
    expect(frameOf({ frame: throwingFrame })).toBeUndefined();
  });
});

describe("createNavigationOriginTracker", () => {
  test("about:blank -> A matches early A subresources before framenavigated", () => {
    const tracker = createNavigationOriginTracker();
    const frame = makeFrame("about:blank");

    const earlyBeforeResponse = makeRequest({ url: "http://origin-a.test/missing.js", frame });
    expect(tracker.isSameOrigin(earlyBeforeResponse)).toBe(false);

    const nav = makeRequest({ url: "http://origin-a.test/index.html", navigation: true, frame });
    tracker.onResponse(makeResponse({ request: nav, status: 200 }));

    // Frame URL is still about:blank while early subresources arrive.
    expect(
      tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/missing.js", frame })),
    ).toBe(true);
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/third.js", frame }))).toBe(
      false,
    );

    frame.setUrl("http://origin-a.test/index.html");
    tracker.onFrameNavigated(frame);

    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/late.js", frame }))).toBe(
      true,
    );
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/third.js", frame }))).toBe(
      false,
    );
  });

  test("A -> B matches both late-A and early-B subresources without blinding Origin A", () => {
    const tracker = createNavigationOriginTracker();
    const frame = makeFrame("http://origin-a.test/page.html");

    const navB = makeRequest({ url: "http://origin-b.test/next.html", navigation: true, frame });
    tracker.onResponse(makeResponse({ request: navB, status: 200 }));

    // Before framenavigated, both late A and early B subresources match, while C does not.
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/late.js", frame }))).toBe(
      true,
    );
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/early.js", frame }))).toBe(
      true,
    );
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-c.test/other.js", frame }))).toBe(
      false,
    );

    // Once B commits, only B matches.
    frame.setUrl("http://origin-b.test/next.html");
    tracker.onFrameNavigated(frame);

    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/stale.js", frame }))).toBe(
      false,
    );
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/ok.js", frame }))).toBe(
      true,
    );
  });

  test("any framenavigated clears a stale pending origin even when frame stays on Origin A", () => {
    const tracker = createNavigationOriginTracker();
    const frame = makeFrame("http://origin-a.test/page.html");

    const stalledB = makeRequest({ url: "http://origin-b.test/stalled", navigation: true, frame });
    tracker.onResponse(makeResponse({ request: stalledB, status: 200 }));
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/x.js", frame }))).toBe(
      true,
    );

    frame.setUrl("http://origin-a.test/page.html#section");
    tracker.onFrameNavigated(frame);

    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/ok.js", frame }))).toBe(
      true,
    );
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/x.js", frame }))).toBe(
      false,
    );
  });

  test("handles throwing request.frame() on pre-page popup navigations and subresources", () => {
    const tracker = createNavigationOriginTracker();

    const popup404 = makeRequest({
      url: "http://origin-a.test/missing-popup",
      navigation: true,
      frame: throwingFrame,
    });
    expect(() =>
      tracker.onResponse(makeResponse({ request: popup404, status: 404 })),
    ).not.toThrow();
    expect(tracker.isSameOrigin(popup404)).toBe(true);

    const popupBroken = makeRequest({
      url: "http://origin-a.test/broken-popup",
      navigation: true,
      frame: throwingFrame,
    });
    expect(() => tracker.onRequestFailed(popupBroken)).not.toThrow();
    expect(tracker.isSameOrigin(popupBroken)).toBe(true);

    const orphanSubresource = makeRequest({
      url: "http://origin-a.test/sub.js",
      navigation: false,
      frame: throwingFrame,
    });
    expect(tracker.isSameOrigin(orphanSubresource)).toBe(false);
  });

  test("clears pending origin when an application/octet-stream download starts without Content-Disposition", () => {
    const tracker = createNavigationOriginTracker();
    const mainFrame = makeFrame("http://origin-a.test/index.html");
    const iframe = makeFrame("http://origin-a.test/embed.html");

    const mainDownload = makeRequest({
      url: "http://origin-b.test/file.bin",
      navigation: true,
      frame: mainFrame,
    });
    tracker.onResponse(
      makeResponse({
        request: mainDownload,
        status: 200,
        headers: { "content-type": "application/octet-stream" },
      }),
    );

    // Download URL with a hash fragment still matches the stripped request URL.
    expect(tracker.onDownload([mainFrame, iframe], "http://origin-b.test/file.bin#download")).toBe(
      true,
    );
    expect(
      tracker.isSameOrigin(
        makeRequest({ url: "http://origin-b.test/missing.js", frame: mainFrame }),
      ),
    ).toBe(false);
    expect(
      tracker.isSameOrigin(
        makeRequest({ url: "http://origin-a.test/missing.js", frame: mainFrame }),
      ),
    ).toBe(true);

    // Redirected iframe download clears only the iframe and leaves sibling frames untouched.
    const hop1 = makeRequest({
      url: "http://origin-b.test/redirect",
      navigation: true,
      frame: iframe,
    });
    const hop2 = makeRequest({
      url: "http://origin-c.test/archive.zip",
      navigation: true,
      frame: iframe,
      redirectedFrom: hop1,
    });
    const mainPendingC = makeRequest({
      url: "http://origin-c.test/page.html",
      navigation: true,
      frame: mainFrame,
    });
    tracker.onResponse(makeResponse({ request: hop1, status: 302 }));
    tracker.onResponse(
      makeResponse({
        request: hop2,
        status: 200,
        headers: { "content-type": "application/zip" },
      }),
    );
    tracker.onResponse(makeResponse({ request: mainPendingC, status: 200 }));

    expect(tracker.onDownload([mainFrame, iframe], "http://origin-b.test/redirect")).toBe(true);
    expect(
      tracker.isSameOrigin(makeRequest({ url: "http://origin-c.test/sub.js", frame: iframe })),
    ).toBe(false);
    expect(
      tracker.isSameOrigin(makeRequest({ url: "http://origin-c.test/sub.js", frame: mainFrame })),
    ).toBe(true);
  });

  test("superseded navigation requestfailed does not delete a newer same-origin pending entry", () => {
    const tracker = createNavigationOriginTracker();
    const frame = makeFrame("about:blank");

    const nav1 = makeRequest({ url: "http://origin-a.test/first", navigation: true, frame });
    const nav2 = makeRequest({ url: "http://origin-a.test/second", navigation: true, frame });

    tracker.onResponse(makeResponse({ request: nav1, status: 200 }));
    tracker.onResponse(makeResponse({ request: nav2, status: 200 }));

    // Stale failure from nav1 must not clear nav2's pending origin.
    tracker.onRequestFailed(nav1);
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/app.js", frame }))).toBe(
      true,
    );

    // Failure of nav2 itself clears the pending entry.
    tracker.onRequestFailed(nav2);
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/app.js", frame }))).toBe(
      false,
    );
  });

  test("ignores non-committing navigation responses and handles opaque URLs and service workers", () => {
    const tracker = createNavigationOriginTracker();
    const frame = makeFrame("about:blank");

    for (const response of [
      makeResponse({
        request: makeRequest({ url: "http://origin-b.test/early", navigation: true, frame }),
        status: 103,
      }),
      makeResponse({
        request: makeRequest({ url: "http://origin-b.test/empty", navigation: true, frame }),
        status: 204,
      }),
      makeResponse({
        request: makeRequest({ url: "http://origin-b.test/reset", navigation: true, frame }),
        status: 205,
      }),
      makeResponse({
        request: makeRequest({ url: "http://origin-b.test/redir", navigation: true, frame }),
        status: 302,
      }),
      makeResponse({
        request: makeRequest({ url: "http://origin-b.test/dl", navigation: true, frame }),
        status: 200,
        headers: { "content-disposition": 'attachment; filename="a.bin"' },
      }),
    ]) {
      tracker.onResponse(response);
    }
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/sub.js", frame }))).toBe(
      false,
    );

    // 304 cached document commits and sets pending origin.
    const cachedNav = makeRequest({ url: "http://origin-a.test/cached", navigation: true, frame });
    tracker.onResponse(makeResponse({ request: cachedNav, status: 304 }));
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/sub.js", frame }))).toBe(
      true,
    );

    // Opaque subresource URLs never match even when the frame itself is opaque.
    for (const opaqueUrl of [
      "about:blank",
      "data:text/plain,hello",
      "blob:null/1234",
      "file:///tmp/local.js",
    ]) {
      expect(tracker.isSameOrigin(makeRequest({ url: opaqueUrl, frame }))).toBe(false);
    }

    // Navigation to an opaque URL clears pending origin.
    const dataNav = makeRequest({ url: "data:text/html,hi", navigation: true, frame });
    tracker.onResponse(makeResponse({ request: dataNav, status: 200 }));
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/sub.js", frame }))).toBe(
      false,
    );

    // Service worker requests compare against the worker's origin and never mutate pending origins.
    const sw: TrackedWorker = { url: () => "http://origin-a.test/sw.js" };
    const swNav = makeRequest({
      url: "http://origin-b.test/page",
      navigation: true,
      frame,
      worker: sw,
    });
    tracker.onResponse(makeResponse({ request: swNav, status: 200 }));
    expect(tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/sub.js", frame }))).toBe(
      false,
    );
    expect(
      tracker.isSameOrigin(makeRequest({ url: "http://origin-a.test/api", frame, worker: sw })),
    ).toBe(true);
    expect(
      tracker.isSameOrigin(makeRequest({ url: "http://origin-b.test/api", frame, worker: sw })),
    ).toBe(false);
  });
});
