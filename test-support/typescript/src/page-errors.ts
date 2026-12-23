// What a served test's pages do wrong (ADR 0068): a `console` error, an
// uncaught page error, a CSP violation, seen both by the page's
// `securitypolicyviolation` event and as the report the browser sends to the
// CSP report endpoint, and a same-origin request that failed. The
// `failOnErrors` fixture fails a test that recorded any.
//
// A known issue of a test tool, such as a CSP violation the tool's own
// injected code raises, is tolerated only while the one action that raises
// it runs (`tolerating`), and only the errors it matches: a `csp_violation`
// it matches, and beside each such violation one `console` message and one
// `csp_report` it matches, which the browser sends for the same refusal.
// Tolerated errors never fail a test; they stay listed in `tolerated`.
import type { BrowserContext, Page } from "@playwright/test";
import { TestSupportError } from "./errors.ts";

/** Which way a page went wrong. */
export type PageErrorKind =
  /** A `console.error` message, or one the browser logged at the error level. */
  | "console"
  /** An error the page threw and nothing caught. */
  | "page"
  /** The CSP refused something, as the page's `securitypolicyviolation` event says. */
  | "csp_violation"
  /** The browser sent a CSP violation report. */
  | "csp_report"
  /** A same-origin request failed, or answered with an HTTP status of 400 or above. */
  | "request_failed";

/** One thing a page did wrong. */
export interface PageError {
  readonly kind: PageErrorKind;
  /** What happened, as the browser describes it. */
  readonly text: string;
  /** The URL of the page or request it happened on. */
  readonly url: string;
}

/** A fault of a test tool that makes a page error the page did not cause. */
export interface KnownIssue {
  /** A short name for it. */
  readonly id: string;
  /** Where it is tracked upstream, or what reporting it needs. */
  readonly upstream: string;
  /** Whether `error` is one this issue raises. */
  matches(error: PageError): boolean;
}

/** An error a known issue matched, which fails no test. */
export interface ToleratedError extends PageError {
  /** The `id` of the known issue that matched it. */
  readonly issue: string;
}

/** The errors of every page of one context. */
export interface PageErrorWatch {
  /** Every error recorded so far, in the order they came. */
  readonly errors: readonly PageError[];
  /** Every error a known issue matched while it was tolerated, in the order they came. */
  readonly tolerated: readonly ToleratedError[];
  /**
   * Runs `during`, tolerating the errors `issue` matches that the pages
   * raise meanwhile, once each open page has delivered those it raised.
   */
  tolerating<T>(issue: KnownIssue, during: () => Promise<T>): Promise<T>;
  /** Fails with `page_errors` when any error was recorded, once each open page has delivered those it raised. */
  check(): Promise<void>;
  /**
   * Answers and forgets every error recorded so far, once each open page
   * has delivered those it raised: a test that provokes errors on purpose,
   * such as the production CSP's refusals, asserts them, and `check` judges
   * only those that come after.
   */
  take(): Promise<readonly PageError[]>;
}

/** The page's function, exposed by the watch, that each CSP violation calls. */
const VIOLATION_BINDING = "__goodfetchSecurityPolicyViolation";

/** The content types of a CSP report: `report-uri`'s and the Reporting API's. */
const REPORT_TYPES = ["application/csp-report", "application/reports+json"];

/**
 * How each browser names a request it cancelled itself, which is no error:
 * the page navigated away or closed while the request was in flight.
 */
const CANCELLED = new Set(["net::ERR_ABORTED", "NS_BINDING_ABORTED", "cancelled"]);

/** The watch of each context, so a helper given a page finds its watch. */
const watches = new WeakMap<BrowserContext, PageErrorWatch>();

/** The watch recording the errors of `context`'s pages, if one does. */
export function watchOf(context: BrowserContext): PageErrorWatch | undefined {
  return watches.get(context);
}

/** Records the errors of every page `context` has or opens from now on. */
export async function watchPageErrors(context: BrowserContext): Promise<PageErrorWatch> {
  const errors: PageError[] = [];
  const tolerated: ToleratedError[] = [];
  // The issue tolerated now, and how many of each issue's CSP violations
  // still wait for the report the browser sends for each.
  let active: KnownIssue | undefined;
  const issues = new Map<string, KnownIssue>();
  const reportsDue = new Map<string, number>();
  const record = (kind: PageErrorKind, text: string, url: string): void => {
    const error = { kind, text, url };
    if (active?.matches(error) === true) {
      // Checked against the violations once the action ends.
      tolerated.push({ ...error, issue: active.id });
      return;
    }
    if (kind === "csp_report") {
      // A report may come after its action ended: it is tolerated as the
      // report of a violation an issue matched, whenever it comes.
      for (const [id, due] of reportsDue) {
        if (due > 0 && issues.get(id)?.matches(error) === true) {
          reportsDue.set(id, due - 1);
          tolerated.push({ ...error, issue: id });
          return;
        }
      }
    }
    errors.push(error);
  };
  await context.exposeBinding(VIOLATION_BINDING, ({ page }, violation: string) => {
    record("csp_violation", violation, page.url());
  });
  await context.addInitScript((binding) => {
    document.addEventListener(
      "securitypolicyviolation",
      (event) => {
        const report: unknown = Reflect.get(globalThis, binding);
        if (typeof report === "function") {
          report(
            `${event.effectiveDirective} refused ${event.blockedURI || "inline code"} at ${event.sourceFile}:${event.lineNumber}`,
          );
        }
      },
      true,
    );
  }, VIOLATION_BINDING);
  context.on("console", (message) => {
    if (message.type() === "error") {
      record("console", message.text(), message.page()?.url() ?? "");
    }
  });
  context.on("weberror", (error) => {
    record("page", String(error.error()), error.page()?.url() ?? "");
  });
  context.on("request", (request) => {
    const type = request.headers()["content-type"] ?? "";
    if (REPORT_TYPES.some((reportType) => type.startsWith(reportType))) {
      record("csp_report", request.postData() ?? "", request.url());
    }
  });
  // On Firefox, parent-process network events (`response`, `requestfailed`)
  // for a new document's subresources can arrive before the content process's
  // `Page.navigationCommitted` IPC updates `request.frame().url()`, leaving it
  // at `about:blank` or the previous origin. Track each frame's latest
  // document-committing navigation origin until that navigation commits,
  // fails, or turns into a download.
  const navigationOrigins = createNavigationOriginTracker();
  const watchDownloads = (page: Page): void => {
    page.on("download", (download) => {
      const downloadUrl = download.url();
      if (!navigationOrigins.onDownload(page.frames(), downloadUrl)) {
        for (const other of context.pages()) {
          if (other !== page) {
            navigationOrigins.onDownload(other.frames(), downloadUrl);
          }
        }
      }
    });
  };
  for (const page of context.pages()) {
    watchDownloads(page);
  }
  context.on("page", watchDownloads);
  context.on("framenavigated", (frame) => {
    navigationOrigins.onFrameNavigated(frame);
  });
  context.on("requestfailed", (request) => {
    navigationOrigins.onRequestFailed(request);
    const failure = request.failure()?.errorText ?? "failed";
    if (!CANCELLED.has(failure) && navigationOrigins.isSameOrigin(request)) {
      record("request_failed", failure, request.url());
    }
  });
  context.on("response", (response) => {
    const request = response.request();
    navigationOrigins.onResponse(response);
    if (response.status() >= 400 && navigationOrigins.isSameOrigin(request)) {
      record("request_failed", `HTTP ${response.status()}`, response.url());
    }
  });
  // A violation reaches the watch through the page's own event loop: the
  // browser queues a task to fire its event (Chromium on its networking task
  // queue), and an evaluation can run before that task does. Each open page
  // answers from a task of its own, queued after those already raised.
  const delivered = async (): Promise<void> => {
    await Promise.all(
      context.pages().map(async (page) => {
        await page
          .evaluate(() => new Promise((resolve) => setTimeout(resolve, 0)))
          .catch(() => undefined);
      }),
    );
  };
  const watch: PageErrorWatch = {
    errors,
    tolerated,
    tolerating: async (issue, during) => {
      if (active !== undefined) {
        throw new TestSupportError(
          "known_issue_nested",
          `the known issue ${issue.id} is tolerated while ${active.id} is`,
        );
      }
      issues.set(issue.id, issue);
      const start = tolerated.length;
      active = issue;
      try {
        return await during();
      } finally {
        await delivered();
        active = undefined;
        const violations = tolerated
          .slice(start)
          .filter(({ kind }) => kind === "csp_violation").length;
        returnUnpaired("console", violations, tolerated, errors, start);
        const reports = returnUnpaired("csp_report", violations, tolerated, errors, start);
        reportsDue.set(issue.id, (reportsDue.get(issue.id) ?? 0) + violations - reports);
      }
    },
    take: async () => {
      await delivered();
      return errors.splice(0);
    },
    check: async () => {
      await delivered();
      if (errors.length > 0) {
        const lines = errors.map((error) => `- ${error.kind} at ${error.url}: ${error.text}`);
        throw new TestSupportError(
          "page_errors",
          `the test's pages went wrong:\n${lines.join("\n")}`,
        );
      }
    },
  };
  watches.set(context, watch);
  return watch;
}

/**
 * Moves back to `errors` each error of `kind` tolerated since `start` beyond
 * `violations`, one per CSP violation tolerated with it, and answers how
 * many it kept: a console message or a report, which may name no page or
 * file, is tolerated only beside the violation it reports.
 */
function returnUnpaired(
  kind: "console" | "csp_report",
  violations: number,
  tolerated: ToleratedError[],
  errors: PageError[],
  start: number,
): number {
  const count = tolerated.slice(start).filter((error) => error.kind === kind).length;
  let spare = count - violations;
  for (let index = tolerated.length - 1; index >= start && spare > 0; index -= 1) {
    const error = tolerated[index];
    if (error?.kind === kind) {
      tolerated.splice(index, 1);
      errors.push({ kind: error.kind, text: error.text, url: error.url });
      spare -= 1;
    }
  }
  return Math.min(count, violations);
}

/** The narrow frame surface {@link createNavigationOriginTracker} reads. */
export interface TrackedFrame {
  url(): string;
}

/** The narrow service-worker surface {@link createNavigationOriginTracker} reads. */
export interface TrackedWorker {
  url(): string;
}

/** The narrow request surface {@link createNavigationOriginTracker} reads. */
export interface TrackedRequest {
  url(): string;
  isNavigationRequest(): boolean;
  serviceWorker(): TrackedWorker | null;
  frame(): TrackedFrame;
  redirectedFrom(): TrackedRequest | null;
}

/** The narrow response surface {@link createNavigationOriginTracker} reads. */
export interface TrackedResponse {
  url(): string;
  status(): number;
  headers(): Readonly<Record<string, string>>;
  request(): TrackedRequest;
}

/** Tracks each frame's pending document-committing navigation origin for same-origin checks. */
export interface NavigationOriginTracker {
  /** Clears any pending navigation origin for `frame` once it navigates. */
  onFrameNavigated(frame: TrackedFrame): void;
  /** Clears the pending navigation origin when `request` is the tracked navigation that failed. */
  onRequestFailed(request: TrackedRequest): void;
  /** Records or clears a frame's pending navigation origin from a navigation response. */
  onResponse(response: TrackedResponse): void;
  /**
   * Clears any pending navigation origin on `frames` whose request triggered a
   * download at `downloadUrl`, and answers whether any entry was cleared.
   */
  onDownload(frames: readonly TrackedFrame[], downloadUrl: string): boolean;
  /** Whether `request` went to the origin of the page, pending navigation, or worker that made it. */
  isSameOrigin(request: TrackedRequest): boolean;
}

interface PendingNavigation {
  readonly request: TrackedRequest;
  readonly origin: string;
  readonly normalizedUrl: string;
}

/**
 * Creates a per-context tracker of pending document-committing navigations so
 * early subresources on Firefox still resolve as same-origin before
 * `framenavigated` updates `frame.url()`, without blinding the current
 * document's origin or letting downloads poison the frame.
 */
export function createNavigationOriginTracker(): NavigationOriginTracker {
  const pendingOrigins = new WeakMap<TrackedFrame, PendingNavigation>();
  return {
    onFrameNavigated(frame) {
      pendingOrigins.delete(frame);
    },
    onRequestFailed(request) {
      if (!request.isNavigationRequest() || request.serviceWorker() !== null) {
        return;
      }
      const frame = frameOf(request);
      if (frame !== undefined && pendingOrigins.get(frame)?.request === request) {
        pendingOrigins.delete(frame);
      }
    },
    onResponse(response) {
      const request = response.request();
      if (
        !request.isNavigationRequest() ||
        request.serviceWorker() !== null ||
        !commitsDocument(response)
      ) {
        return;
      }
      const frame = frameOf(request);
      if (frame === undefined) {
        return;
      }
      const nextOrigin = originOf(response.url());
      if (nextOrigin !== undefined && nextOrigin !== originOf(frame.url())) {
        pendingOrigins.set(frame, {
          request,
          origin: nextOrigin,
          normalizedUrl: normalizeUrl(response.url()),
        });
      } else {
        pendingOrigins.delete(frame);
      }
    },
    onDownload(frames, downloadUrl) {
      const normalizedDownloadUrl = normalizeUrl(downloadUrl);
      let cleared = false;
      for (const frame of frames) {
        const pending = pendingOrigins.get(frame);
        if (
          pending !== undefined &&
          (pending.normalizedUrl === normalizedDownloadUrl ||
            matchesDownloadRequest(pending.request, normalizedDownloadUrl))
        ) {
          pendingOrigins.delete(frame);
          cleared = true;
        }
      }
      return cleared;
    },
    isSameOrigin(request) {
      // A navigation's own URL is the origin its page takes.
      if (request.isNavigationRequest()) {
        return true;
      }
      const targetOrigin = originOf(request.url());
      if (targetOrigin === undefined) {
        return false;
      }
      const worker = request.serviceWorker();
      if (worker !== null) {
        return targetOrigin === originOf(worker.url());
      }
      const frame = frameOf(request);
      if (frame === undefined) {
        return false;
      }
      const currentOrigin = originOf(frame.url());
      const pendingOrigin = pendingOrigins.get(frame)?.origin;
      return targetOrigin === currentOrigin || targetOrigin === pendingOrigin;
    },
  };
}

/**
 * The frame of `request`, or `undefined` when Playwright rejects access (such
 * as a popup or `target="_blank"` navigation issued before its page attaches).
 */
export function frameOf(request: Pick<TrackedRequest, "frame">): TrackedFrame | undefined {
  try {
    return request.frame();
  } catch {
    return undefined;
  }
}

/** Whether a navigation response commits a new document in its frame rather than redirecting, leaving the page in place, or downloading. */
export function commitsDocument(response: Pick<TrackedResponse, "status" | "headers">): boolean {
  const status = response.status();
  if (status < 200 || status === 204 || status === 205) {
    return false;
  }
  if (status >= 300 && status < 400 && status !== 304) {
    return false;
  }
  const disposition = response.headers()["content-disposition"] ?? "";
  return !/^\s*attachment(?:$|[\s;])/iu.test(disposition);
}

/** The non-opaque origin of `url`, or `undefined` when `url` is unparsable or opaque (such as `about:blank`). */
export function originOf(url: string): string | undefined {
  const origin = URL.parse(url)?.origin;
  return origin === undefined || origin === "null" ? undefined : origin;
}

/** Canonicalizes `url` and strips any `#fragment` so `download.url()` matches `request.url()`. */
function normalizeUrl(url: string): string {
  const parsed = URL.parse(url);
  if (parsed === null) {
    return url;
  }
  parsed.hash = "";
  return parsed.href;
}

/** Whether `request` or an earlier redirect hop matches `normalizedDownloadUrl`. */
function matchesDownloadRequest(request: TrackedRequest, normalizedDownloadUrl: string): boolean {
  let current: TrackedRequest | null = request;
  while (current !== null) {
    if (normalizeUrl(current.url()) === normalizedDownloadUrl) {
      return true;
    }
    current = current.redirectedFrom();
  }
  return false;
}
