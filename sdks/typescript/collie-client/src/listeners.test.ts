// A listener's subscription (ADR 0081) on a call faked here, which records
// the credits granted and sends `$/events` batches as the engine does: the
// listener gets its events one at a time, in order, a credit goes back only
// once it settled, and one that throws is removed, its call cancelled.
import { describe, expect, onTestFinished, test } from "vitest";
import { playedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection, type Stream } from "./client-connection.ts";
import { ListenerEventsLostError } from "./generated/errors.ts";
import { idOfPage } from "./generated/handles.ts";
import { collieErrorClasses, collieOperationNames } from "./generated/index.ts";
import type { Listener } from "./handle.ts";
import {
  CREDITS,
  MAX_LISTENER_QUEUE,
  REGRANT,
  subscribe,
  subscribePublished,
  type Listening,
} from "./listeners.ts";
import type { ChannelOpenOptions } from "./rpc.ts";
import { SharedSubscription } from "./shared-subscription.ts";
import type { StreamedEvent } from "./stream.ts";

/** A subscription on a faked call: its grants, its failures, and the engine's side of it. */
function subscribed<Payload>(event: string, listener: Listener<Payload>) {
  const granted: number[] = [];
  const failures: unknown[] = [];
  const endings: unknown[] = [];
  let endedCount = 0;
  let given: ChannelOpenOptions | undefined;
  let answer: { resolve(value: unknown): void; reject(error: unknown): void } | undefined;
  const result = new Promise<unknown>((resolve, reject) => {
    answer = { resolve, reject };
  });
  const open = (options: ChannelOpenOptions): Stream => {
    given = options;
    // As the Channel does, a cancelled call rejects with its signal's reason.
    options.signal?.addEventListener("abort", () => answer?.reject(options.signal?.reason));
    return { result, grant: (credits) => granted.push(credits) };
  };
  const listening: Listening<Payload> = {
    event,
    listener,
    failed: (cause) => failures.push(cause),
    ended: (error) => endings.push(error),
  };
  const subscription = subscribe(open, listening, () => {
    endedCount += 1;
  });
  onTestFinished(() => {
    subscription.close();
  });
  return {
    subscription,
    granted,
    failures,
    endings,
    ended: (): number => endedCount,
    /** Sends one `$/events` batch on the call. */
    send(...events: StreamedEvent[]): void {
      given?.notified?.("$/events", { id: 3, events });
    },
    cancelled: (): boolean => given?.signal?.aborted === true,
    answer: (): void => answer?.resolve({}),
    end: (error: unknown): void => answer?.reject(error),
  };
}

let position = 0;

/** The event `name` carrying `data`, at the next position. */
function streamed(name: string, data: unknown, dropped?: number): StreamedEvent {
  position += 1;
  return dropped === undefined
    ? { position, event: name, data }
    : { position, event: name, data, dropped };
}

/** Lets every pending callback and promise run. */
function settled(): Promise<void> {
  return new Promise((resolve) => setImmediate(resolve));
}

/** Extracts a string `requestId` from a CDP event params object. */
function requestIdOf(params: unknown): string | undefined {
  if (typeof params !== "object" || params === null || Array.isArray(params)) {
    return undefined;
  }
  const id: unknown = Reflect.get(params, "requestId");
  return typeof id === "string" ? id : undefined;
}

/** A promise and what settles it. */
function gate(): { readonly opened: Promise<void>; open(): void } {
  const { promise, resolve } = Promise.withResolvers<void>();
  return { opened: promise, open: () => resolve() };
}

/** Opens a Run, Page, Session, and CDPSession on an in-memory `playedEngine`. */
async function openPlayedCdpAndSession() {
  const engine = playedEngine();
  const opening = ClientConnection.open({
    transport: engine.transport,
    needs: "collie",
    errorClasses: collieErrorClasses,
    operationNames: collieOperationNames,
  });
  const hello = await engine.next();
  expect(hello["method"]).toBe("hello");
  engine.send({
    id: hello["id"],
    result: {
      protocol_version: "0.1",
      product: "collie",
      product_version: "0.0.0",
      engine_instance: "0123456789abcdef",
    },
  });
  const connection = await opening;
  onTestFinished(async () => {
    engine.end();
    await connection.close().catch(() => undefined);
  });

  const starting = connection.start();
  const startReq = await engine.next();
  expect(startReq["method"]).toBe("run.start");
  engine.send({
    id: startReq["id"],
    result: {
      run_id: "01ke6p4ym0j8x3v5wq2rtbn7hc",
      lifecycle: "running",
      needs: "collie",
      started_as: "new",
    },
  });
  const run = await starting;

  const openingPage = run.newPage();
  const pageReq = await engine.next();
  expect(pageReq["method"]).toBe("run.new_page");
  engine.send({
    id: pageReq["id"],
    result: { page_id: "page-1", session_id: "session-1" },
  });
  const page = await openingPage;

  const openingCdp = page.newCDPSession();
  const cdpReq = await engine.next();
  expect(cdpReq["method"]).toBe("page.new_cdp_session");
  engine.send({
    id: cdpReq["id"],
    result: { cdp_session_id: "page-1.cdp-1" },
  });
  const cdp = await openingCdp;

  const closeRunCleanly = async (): Promise<void> => {
    const closingRun = run.close();
    const abortReq = await engine.next();
    expect(abortReq["method"]).toBe("run.abort");
    engine.send({
      id: abortReq["id"],
      result: {
        run_id: "01ke6p4ym0j8x3v5wq2rtbn7hc",
        lifecycle: "stopped",
        outcome: "incomplete",
      },
    });
    await expect(closingRun).resolves.toBeUndefined();
  };

  return { engine, run, page, session: page.session(), cdp, closeRunCleanly };
}

/** A faked `subscribePublished` harness exposing both the shared stream and arming call. */
function publishedHarness<Payload>(
  listener: Listener<Payload>,
  listenerQueue = MAX_LISTENER_QUEUE,
) {
  let subOptions: ChannelOpenOptions | undefined;
  let armOptions: ChannelOpenOptions | undefined;
  let armResolve: ((value: unknown) => void) | undefined;
  let armReject: ((error: unknown) => void) | undefined;
  const failures: unknown[] = [];
  const endings: unknown[] = [];
  let endedCount = 0;

  const shared = new SharedSubscription(
    (options) => {
      subOptions = options;
      const { promise, reject } = Promise.withResolvers<unknown>();
      options.signal?.addEventListener("abort", () => reject(options.signal?.reason));
      return { result: promise, grant: () => undefined };
    },
    undefined,
    listenerQueue,
  );
  const subscription = subscribePublished(
    (options) => {
      armOptions = options;
      const { promise, resolve, reject } = Promise.withResolvers<unknown>();
      armResolve = resolve;
      armReject = reject;
      options.signal?.addEventListener("abort", () => reject(options.signal?.reason));
      return { result: promise, grant: () => undefined };
    },
    shared,
    (data) =>
      typeof data === "object" && data !== null && Reflect.get(data, "session_id") === "session-1",
    {
      event: "session.page",
      listener,
      failed: (cause) => failures.push(cause),
      ended: (error) => endings.push(error),
    },
    () => {
      endedCount += 1;
    },
  );
  onTestFinished(() => {
    subscription.close();
  });

  return {
    subscription,
    failures,
    endings,
    ended: (): number => endedCount,
    subCancelled: (): boolean => subOptions?.signal?.aborted === true,
    armCancelled: (): boolean => armOptions?.signal?.aborted === true,
    publish(...events: StreamedEvent[]): void {
      subOptions?.notified?.("$/events", { id: 1, events });
    },
    answerArming: (): void => armResolve?.({}),
    rejectArming: (error: unknown): void => armReject?.(error),
  };
}

describe("a listener's subscription", () => {
  test(
    "gives its listener the events one at a time, in order, awaiting each before the next",
    { tags: ["story:11-63"] },
    async () => {
      const seen: string[] = [];
      const first = gate();
      const call = subscribed<string>("page.console", async (text) => {
        seen.push(`start ${text}`);
        if (text === "1") await first.opened;
        seen.push(`end ${text}`);
      });

      call.send(streamed("page.console", "1"), streamed("page.console", "2"));
      call.send(streamed("page.console", "3"));
      await settled();
      expect(seen).toEqual(["start 1"]);
      first.open();
      await settled();

      expect(seen).toEqual(["start 1", "end 1", "start 2", "end 2", "start 3", "end 3"]);
    },
  );

  test(
    "grants its credits when sent, and more only once its listener settled the events they cover",
    { tags: ["story:11-63"] },
    async () => {
      const first = gate();
      const call = subscribed<number>("page.console", async (index) => {
        if (index === 0) await first.opened;
      });
      expect(call.granted).toEqual([16]);

      call.send(...Array.from({ length: 8 }, (_, index) => streamed("page.console", index)));
      await settled();
      expect(call.granted).toEqual([16]);
      first.open();
      await settled();

      expect(call.granted).toEqual([16, 8]);
    },
  );

  test(
    "skips the call's other events, which still count toward its credits",
    { tags: ["story:11-62"] },
    async () => {
      const seen: unknown[] = [];
      const call = subscribed("page.web_socket", (socket) => {
        seen.push(socket);
      });

      call.send(
        streamed("page.web_socket", "socket"),
        ...Array.from({ length: 7 }, () => streamed("web_socket.frame_sent", "frame")),
      );
      await settled();

      expect(seen).toEqual(["socket"]);
      expect(call.granted).toEqual([16, 8]);
    },
  );

  test(
    "hands its listener how many telemetry events the engine replaced, and 0 for a lossless one",
    { tags: ["story:11-62"] },
    async () => {
      const dropped: number[] = [];
      const call = subscribed("engine.system_info", (_, count) => {
        dropped.push(count);
      });

      call.send(streamed("engine.system_info", {}, 3), streamed("engine.system_info", {}));
      await settled();

      expect(dropped).toEqual([3, 0]);
    },
  );

  test.for([
    [
      "throws",
      (): never => {
        throw new Error("the listener's bug");
      },
    ],
    [
      "returns an awaitable that fails",
      (): Promise<never> => Promise.reject(new Error("the listener's bug")),
    ],
  ] as const)(
    "removes a listener that %s: its call is cancelled and its value hears it once",
    { tags: ["story:11-63"] },
    async ([, listener]) => {
      let calls = 0;
      const call = subscribed("page.console", () => {
        calls += 1;
        return listener();
      });

      call.send(streamed("page.console", "1"), streamed("page.console", "2"));
      await settled();
      call.send(streamed("page.console", "3"));
      await settled();

      expect(calls).toBe(1);
      expect(call.cancelled()).toBe(true);
      expect(call.failures).toEqual([new Error("the listener's bug")]);
      expect(call.endings).toEqual([]);
    },
  );

  test(
    "closes synchronously: it cancels its call once, and an event still waiting never reaches the listener",
    { tags: ["story:11-62"] },
    async () => {
      const seen: unknown[] = [];
      const first = gate();
      const call = subscribed("page.console", async (text) => {
        seen.push(text);
        await first.opened;
      });

      call.send(streamed("page.console", "1"), streamed("page.console", "2"));
      call.subscription.close();
      call.subscription[Symbol.dispose]();
      first.open();
      await settled();

      expect(call.cancelled()).toBe(true);
      expect(seen).toEqual(["1"]);
      expect(call.endings).toEqual([]);
    },
  );

  test(
    "tells its value the error that ended its call, such as `page_events_lost`",
    { tags: ["story:11-62"] },
    async () => {
      const call = subscribed("page.console", () => {});
      const lost = new Error("page_events_lost");

      call.end(lost);
      await settled();

      expect(call.endings).toEqual([lost]);
    },
  );

  test(
    "stops without cancelling its call and suppresses $/credit regrants when queued events cross REGRANT",
    { tags: ["story:11-88"] },
    async () => {
      const seen: number[] = [];
      const first = gate();
      const call = subscribed<number>("cdp_session.event", async (index) => {
        seen.push(index);
        await first.opened;
      });
      expect(call.granted).toEqual([CREDITS]);

      call.send(
        ...Array.from({ length: REGRANT + 2 }, (_, index) => streamed("cdp_session.event", index)),
      );
      await settled();
      expect(call.granted).toEqual([CREDITS]);

      call.subscription.stop();
      first.open();
      await settled();

      expect(call.granted).toEqual([CREDITS]);
      expect(call.cancelled()).toBe(false);
      expect(seen).toEqual([0]);
      expect(call.endings).toEqual([]);
    },
  );

  test(
    "ignores a late rejection from an in-flight async listener after stop() without cancelling or recording a failure",
    { tags: ["story:11-88"] },
    async () => {
      const inFlight = Promise.withResolvers<void>();
      const call = subscribed("cdp_session.event", async () => {
        await inFlight.promise;
      });

      call.send(streamed("cdp_session.event", "1"), streamed("cdp_session.event", "2"));
      await settled();

      call.subscription.stop();
      inFlight.reject(new Error("late failure after close"));
      await settled();

      expect(call.cancelled()).toBe(false);
      expect(call.failures).toEqual([]);
      expect(call.endings).toEqual([]);
    },
  );

  test(
    "drains queued events after clean call resolution without regranting credits and calls onEnded only once empty",
    { tags: ["story:11-88"] },
    async () => {
      const seen: number[] = [];
      const first = gate();
      const call = subscribed<number>("cdp_session.event", async (index) => {
        seen.push(index);
        if (index === 0) {
          await first.opened;
        }
      });

      call.send(
        ...Array.from({ length: REGRANT + 2 }, (_, index) => streamed("cdp_session.event", index)),
      );
      await settled();
      call.answer();
      await settled();

      expect(seen).toEqual([0]);
      expect(call.ended()).toBe(0);
      expect(call.granted).toEqual([CREDITS]);

      first.open();
      await settled();

      expect(seen).toEqual(Array.from({ length: REGRANT + 2 }, (_, index) => index));
      expect(call.granted).toEqual([CREDITS]);
      expect(call.cancelled()).toBe(false);
      expect(call.ended()).toBe(1);
      expect(call.endings).toEqual([]);
    },
  );

  test(
    "records failure once, drops remaining events, and does not cancel when a listener throws mid-drain after call resolution",
    { tags: ["story:11-88"] },
    async () => {
      const seen: number[] = [];
      const inFlight = Promise.withResolvers<void>();
      const call = subscribed<number>("cdp_session.event", async (index) => {
        seen.push(index);
        await inFlight.promise;
      });

      call.send(
        streamed("cdp_session.event", 0),
        streamed("cdp_session.event", 1),
        streamed("cdp_session.event", 2),
      );
      await settled();
      call.answer();
      await settled();
      expect(call.ended()).toBe(0);

      const bug = new Error("listener threw mid-drain");
      inFlight.reject(bug);
      await settled();

      expect(seen).toEqual([0]);
      expect(call.failures).toEqual([bug]);
      expect(call.cancelled()).toBe(false);
      expect(call.ended()).toBe(1);
      expect(call.granted).toEqual([CREDITS]);
    },
  );

  test(
    "stops iterating a multi-event batch when the listener closes or throws synchronously on event 0",
    { tags: ["story:11-88"] },
    async () => {
      const seen: number[] = [];
      let call: ReturnType<typeof subscribed<number>> | undefined;
      call = subscribed<number>("cdp_session.event", (index) => {
        seen.push(index);
        call?.subscription.close();
      });

      call.send(
        ...Array.from({ length: REGRANT + 2 }, (_, index) => streamed("cdp_session.event", index)),
      );
      await settled();

      expect(seen).toEqual([0]);
      expect(call.cancelled()).toBe(true);
      expect(call.granted).toEqual([CREDITS]);
      expect(call.ended()).toBe(1);
    },
  );

  test(
    "subscribePublished drains held events after clean arming resolution, leaves immediately, and calls onEnded only once empty",
    { tags: ["story:11-62"] },
    async () => {
      const seen: unknown[] = [];
      const first = gate();
      const harness = publishedHarness(async (page) => {
        seen.push(page);
        if (seen.length === 1) {
          await first.opened;
        }
      });

      harness.publish(
        streamed("session.page", { session_id: "session-1", page_id: "page-1" }),
        streamed("session.page", { session_id: "session-1", page_id: "page-2" }),
      );
      await settled();
      harness.answerArming();
      await settled();

      expect(seen).toEqual([{ session_id: "session-1", page_id: "page-1" }]);
      expect(harness.subCancelled()).toBe(true);
      expect(harness.armCancelled()).toBe(false);
      expect(harness.ended()).toBe(0);

      first.open();
      await settled();

      expect(seen).toEqual([
        { session_id: "session-1", page_id: "page-1" },
        { session_id: "session-1", page_id: "page-2" },
      ]);
      expect(harness.armCancelled()).toBe(false);
      expect(harness.ended()).toBe(1);
      expect(harness.endings).toEqual([]);
    },
  );

  test(
    "subscribePublished reports listener_events_lost once held events drain after clean arming resolution",
    { tags: ["story:11-63", "error:listener_events_lost"] },
    async () => {
      const seen: unknown[] = [];
      const first = gate();
      const harness = publishedHarness(async (page) => {
        seen.push(page);
        if (seen.length === 1) {
          await first.opened;
        }
      }, 2);

      harness.publish(
        streamed("session.page", { session_id: "session-1", page_id: "page-1" }),
        streamed("session.page", { session_id: "session-1", page_id: "page-2" }),
        streamed("session.page", { session_id: "session-1", page_id: "page-3" }),
        streamed("session.page", { session_id: "session-1", page_id: "page-4" }),
      );
      await settled();
      harness.answerArming();
      await settled();

      expect(harness.subCancelled()).toBe(true);
      expect(harness.armCancelled()).toBe(false);
      expect(harness.ended()).toBe(0);
      expect(harness.endings).toEqual([]);

      first.open();
      await settled();

      expect(seen).toEqual([
        { session_id: "session-1", page_id: "page-1" },
        { session_id: "session-1", page_id: "page-2" },
      ]);
      expect(harness.armCancelled()).toBe(false);
      expect(harness.ended()).toBe(1);
      expect(harness.endings).toHaveLength(1);
      expect(harness.endings[0]).toBeInstanceOf(ListenerEventsLostError);
      expect(harness.endings[0]).toMatchObject({
        code: "listener_events_lost",
        details: { event: "session.page", lost: 2 },
      });
    },
  );

  test(
    "subscribePublished leaves SharedSubscription if open() throws synchronously",
    { tags: ["story:11-62"] },
    () => {
      let subOptions: ChannelOpenOptions | undefined;
      const shared = new SharedSubscription(
        (options) => {
          subOptions = options;
          const { promise, reject } = Promise.withResolvers<unknown>();
          options.signal?.addEventListener("abort", () => reject(options.signal?.reason));
          return { result: promise, grant: () => undefined };
        },
        undefined,
        MAX_LISTENER_QUEUE,
      );

      expect(() =>
        subscribePublished(
          () => {
            throw new Error("open failed");
          },
          shared,
          () => true,
          {
            event: "session.page",
            listener: () => undefined,
            failed: () => undefined,
            ended: () => undefined,
          },
        ),
      ).toThrow("open failed");
      expect(subOptions?.signal?.aborted).toBe(true);
    },
  );

  test(
    "public Subscription surfaces from cdp.on and session.on expose only close and Symbol.dispose",
    { tags: ["story:11-88"] },
    async () => {
      const { engine, session, cdp } = await openPlayedCdpAndSession();

      const cdpSub = cdp.on("Network.requestWillBeSent", () => undefined);
      expect((await engine.next())["method"]).toBe("cdp_session.on");
      expect((await engine.next())["method"]).toBe("$/credit");

      const sessionSub = session.on("page", () => undefined);
      expect((await engine.next())["method"]).toBe("events.subscribe");
      expect((await engine.next())["method"]).toBe("$/credit");
      expect((await engine.next())["method"]).toBe("session.on");

      expect("stop" in cdpSub).toBe(false);
      expect(Object.keys(cdpSub)).toEqual(["close"]);
      expect(typeof cdpSub[Symbol.dispose]).toBe("function");
      expect("stop" in sessionSub).toBe(false);
      expect(Object.keys(sessionSub)).toEqual(["close"]);
      expect(typeof sessionSub[Symbol.dispose]).toBe("function");
    },
  );

  test.for(["resolve", "reject"] as const)(
    "cdp.close() halts queued events, $/credit, $/cancel, and late %s when cdp_session.on resolves BEFORE cdp_session.close",
    { tags: ["story:11-88"] },
    async (settlement) => {
      const { engine, cdp, closeRunCleanly } = await openPlayedCdpAndSession();
      const seen: string[] = [];
      const inFlight = Promise.withResolvers<void>();

      cdp.on("Network.requestWillBeSent", async (params) => {
        const requestId = requestIdOf(params);
        if (requestId !== undefined) {
          seen.push(requestId);
        }
        await inFlight.promise;
      });
      const onReq = await engine.next();
      expect(onReq["method"]).toBe("cdp_session.on");
      expect((await engine.next())["method"]).toBe("$/credit");

      engine.send({
        method: "$/events",
        params: {
          id: onReq["id"],
          events: Array.from({ length: REGRANT + 2 }, (_, index) => ({
            position: index + 1,
            event: "cdp_session.event",
            data: {
              cdp_session_id: "page-1.cdp-1",
              method: "Network.requestWillBeSent",
              params: { requestId: `r-${index}` },
            },
          })),
        },
      });
      await settled();
      expect(seen).toEqual(["r-0"]);

      const closingCdp = cdp.close();
      const closeReq = await engine.next();
      expect(closeReq["method"]).toBe("cdp_session.close");
      const sentAtClose = engine.written.length;
      // Engine wakes serve_cdp_session_on before replying to cdp_session.close.
      engine.send({ id: onReq["id"], result: {} });
      engine.send({ id: closeReq["id"], result: {} });
      await closingCdp;

      if (settlement === "resolve") {
        inFlight.resolve();
      } else {
        inFlight.reject(new Error("late failure after cdp.close"));
      }
      await settled();

      expect(seen).toEqual(["r-0"]);
      expect(engine.written.slice(sentAtClose)).toEqual([]);
      await closeRunCleanly();
    },
  );

  test(
    "cdp.close() halts queued events, $/credit, $/cancel, and late rejections when cdp_session.close resolves BEFORE cdp_session.on",
    { tags: ["story:11-88"] },
    async () => {
      const { engine, cdp, closeRunCleanly } = await openPlayedCdpAndSession();
      const seen: string[] = [];
      const inFlight = Promise.withResolvers<void>();

      cdp.on("Network.requestWillBeSent", async (params) => {
        const requestId = requestIdOf(params);
        if (requestId !== undefined) {
          seen.push(requestId);
        }
        await inFlight.promise;
      });
      const onReq = await engine.next();
      expect(onReq["method"]).toBe("cdp_session.on");
      expect((await engine.next())["method"]).toBe("$/credit");

      engine.send({
        method: "$/events",
        params: {
          id: onReq["id"],
          events: Array.from({ length: REGRANT + 2 }, (_, index) => ({
            position: index + 1,
            event: "cdp_session.event",
            data: {
              cdp_session_id: "page-1.cdp-1",
              method: "Network.requestWillBeSent",
              params: { requestId: `r-${index}` },
            },
          })),
        },
      });
      await settled();
      expect(seen).toEqual(["r-0"]);

      const closingCdp = cdp.close();
      const closeReq = await engine.next();
      expect(closeReq["method"]).toBe("cdp_session.close");
      const sentAtClose = engine.written.length;
      engine.send({ id: closeReq["id"], result: {} });
      await closingCdp;

      inFlight.reject(new Error("late failure after cdp.close"));
      engine.send({ id: onReq["id"], result: {} });
      await settled();

      expect(seen).toEqual(["r-0"]);
      expect(engine.written.slice(sentAtClose)).toEqual([]);
      await closeRunCleanly();
    },
  );

  test.for(["resolve", "reject"] as const)(
    "session.close() halts held events, $/cancel, and late %s when session.on resolves BEFORE session.close",
    { tags: ["story:11-88"] },
    async (settlement) => {
      const { engine, session, closeRunCleanly } = await openPlayedCdpAndSession();
      const seen: string[] = [];
      const inFlight = Promise.withResolvers<void>();

      session.on("page", async (openedPage) => {
        seen.push(idOfPage(openedPage));
        await inFlight.promise;
      });
      const eventsSubReq = await engine.next();
      expect(eventsSubReq["method"]).toBe("events.subscribe");
      expect((await engine.next())["method"]).toBe("$/credit");
      const sessionOnReq = await engine.next();
      expect(sessionOnReq["method"]).toBe("session.on");

      engine.send({
        method: "$/events",
        params: {
          id: eventsSubReq["id"],
          events: [
            {
              position: 1,
              event: "session.page",
              data: { session_id: "session-1", page_id: "p-1" },
            },
            {
              position: 2,
              event: "session.page",
              data: { session_id: "session-1", page_id: "p-2" },
            },
          ],
        },
      });
      await settled();
      expect(seen).toEqual(["p-1"]);

      const closingSession = session.close();
      const sessionCloseReq = await engine.next();
      expect(sessionCloseReq["method"]).toBe("session.close");
      const sentAtClose = engine.written.length;
      // Engine ends session.on before replying to session.close.
      engine.send({ id: sessionOnReq["id"], result: {} });
      engine.send({ id: sessionCloseReq["id"], result: {} });
      await closingSession;

      if (settlement === "resolve") {
        inFlight.resolve();
      } else {
        inFlight.reject(new Error("late failure after session.close"));
      }
      await settled();

      expect(seen).toEqual(["p-1"]);
      const cancelEventsSub = await engine.next();
      expect(cancelEventsSub).toMatchObject({
        method: "$/cancel",
        params: { id: eventsSubReq["id"] },
      });
      expect(engine.written.slice(sentAtClose)).toEqual([cancelEventsSub]);
      await closeRunCleanly();
    },
  );
});
