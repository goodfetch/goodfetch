// A listener's subscription (ADR 0081) on a call faked here, which records
// the credits granted and sends `$/events` batches as the engine does: the
// listener gets its events one at a time, in order, a credit goes back only
// once it settled, and one that throws is removed, its call cancelled.
import { describe, expect, onTestFinished, test } from "vitest";
import { playedEngine } from "../tests/helpers/played-engine.ts";
import { ClientConnection, type Stream } from "./client-connection.ts";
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
  const subscription = subscribe(open, listening);
  onTestFinished(() => {
    subscription.close();
  });
  return {
    subscription,
    granted,
    failures,
    endings,
    /** Sends one `$/events` batch on the call. */
    send(...events: StreamedEvent[]): void {
      given?.notified?.("$/events", { id: 3, events });
    },
    cancelled: (): boolean => given?.signal?.aborted === true,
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

/** A promise and what settles it. */
function gate(): { readonly opened: Promise<void>; open(): void } {
  const { promise, resolve } = Promise.withResolvers<void>();
  return { opened: promise, open: () => resolve() };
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
    "subscribePublished invokes onEnded when its arming call resolves cleanly while still delivering taken events",
    { tags: ["story:11-62"] },
    async () => {
      let subOptions: ChannelOpenOptions | undefined;
      let armResolve: ((value: unknown) => void) | undefined;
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
      const seen: unknown[] = [];
      let ended = 0;
      const subscription = subscribePublished(
        (options) => {
          const { promise, resolve, reject } = Promise.withResolvers<unknown>();
          armResolve = resolve;
          options.signal?.addEventListener("abort", () => reject(options.signal?.reason));
          return { result: promise, grant: () => undefined };
        },
        shared,
        (data) =>
          typeof data === "object" &&
          data !== null &&
          Reflect.get(data, "session_id") === "session-1",
        {
          event: "session.page",
          listener: (page) => {
            seen.push(page);
          },
          failed: () => undefined,
          ended: () => undefined,
        },
        () => {
          ended += 1;
        },
      );
      onTestFinished(() => {
        subscription.close();
      });

      subOptions?.notified?.("$/events", {
        id: 1,
        events: [streamed("session.page", { session_id: "session-1", page_id: "page-1" })],
      });
      armResolve?.({});
      await settled();

      expect(seen).toEqual([{ session_id: "session-1", page_id: "page-1" }]);
      expect(ended).toBe(1);

      subscription.close();
      expect(ended).toBe(1);
    },
  );

  test(
    "public subscriptions omit internal stop() and handle close suppresses $/credit, $/cancel, and late rejections",
    { tags: ["story:11-88"] },
    async () => {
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

      const inFlight = Promise.withResolvers<void>();
      const cdpSub = cdp.on("Network.requestWillBeSent", async () => {
        await inFlight.promise;
      });
      const onReq = await engine.next();
      expect(onReq["method"]).toBe("cdp_session.on");
      const initialCredit = await engine.next();
      expect(initialCredit["method"]).toBe("$/credit");

      const sessionSub = page.session().on("page", () => undefined);
      const eventsSubReq = await engine.next();
      expect(eventsSubReq["method"]).toBe("events.subscribe");
      const sharedCredit = await engine.next();
      expect(sharedCredit["method"]).toBe("$/credit");
      const sessionOnReq = await engine.next();
      expect(sessionOnReq["method"]).toBe("session.on");

      expect("stop" in cdpSub).toBe(false);
      expect(Object.keys(cdpSub)).toEqual(["close"]);
      expect(typeof cdpSub[Symbol.dispose]).toBe("function");
      expect("stop" in sessionSub).toBe(false);
      expect(Object.keys(sessionSub)).toEqual(["close"]);
      expect(typeof sessionSub[Symbol.dispose]).toBe("function");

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

      const closingCdp = cdp.close();
      const closeReq = await engine.next();
      expect(closeReq["method"]).toBe("cdp_session.close");
      const sentAtCdpClose = engine.written.length;
      engine.send({ id: closeReq["id"], result: {} });
      await closingCdp;

      inFlight.reject(new Error("late failure after cdp.close"));
      await settled();

      const sentAfterCdpClose = engine.written.slice(sentAtCdpClose);
      expect(sentAfterCdpClose).toEqual([]);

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
    },
  );
});
