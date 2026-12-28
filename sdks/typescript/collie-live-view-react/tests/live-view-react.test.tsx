// Covers: story:12-60 (ADRs 0031, 0068, 0149).
import { type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, test } from "vitest";
import {
  GoodfetchLiveView,
  type GoodfetchLiveViewElement,
  type LiveViewConnectionEventDetail,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "../src/index.ts";

let root: Root | null = null;
let container: HTMLDivElement | null = null;

function mount(element: ReactElement): HTMLDivElement {
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  root.render(element);
  return container;
}

function createRefSignal(): {
  readonly ref: (node: GoodfetchLiveViewElement | null) => void;
  readonly current: Promise<GoodfetchLiveViewElement>;
} {
  let resolveCurrent: ((node: GoodfetchLiveViewElement) => void) | undefined;
  const current = new Promise<GoodfetchLiveViewElement>((resolve) => {
    resolveCurrent = resolve;
  });
  return {
    ref(node) {
      if (node !== null) {
        resolveCurrent?.(node);
      }
    },
    current,
  };
}

afterEach(() => {
  if (root !== null) {
    root.unmount();
    root = null;
  }
  container?.remove();
  container = null;
});

describe("<GoodfetchLiveView> React wrapper", { tags: ["browser"] }, () => {
  test(
    "renders <goodfetch-live-view>, forwards ref, and delivers connection, control, and session events",
    { tags: ["story:12-60"] },
    async () => {
      const refSignal = createRefSignal();
      const connections: LiveViewConnectionEventDetail[] = [];
      const controls: LiveViewControlEventDetail[] = [];
      const sessions: LiveViewSessionEventDetail[] = [];
      let resolveConnecting: (() => void) | undefined;
      const connecting = new Promise<void>((resolve) => {
        resolveConnecting = resolve;
      });

      mount(
        <GoodfetchLiveView
          ref={refSignal.ref}
          url="ws://127.0.0.1:1/live-view"
          session="ses-react-1"
          token="tok-react-1"
          onConnection={(detail) => {
            connections.push(detail);
            if (detail.status === "connecting") {
              resolveConnecting?.();
            }
          }}
          onControl={(detail) => controls.push(detail)}
          onSession={(detail) => sessions.push(detail)}
        />,
      );

      const element = await refSignal.current;
      expect(element.tagName.toLowerCase()).toBe("goodfetch-live-view");
      expect(element.url).toBe("ws://127.0.0.1:1/live-view");
      expect(element.session).toBe("ses-react-1");
      expect(element.token).toBe("tok-react-1");

      await connecting;
      expect(connections.some((detail) => detail.status === "connecting")).toBe(true);

      element.dispatchEvent(
        new CustomEvent<LiveViewControlEventDetail>("goodfetch-control", {
          detail: { holder: "you", holderName: "alice" },
          bubbles: true,
          composed: true,
        }),
      );
      element.dispatchEvent(
        new CustomEvent<LiveViewSessionEventDetail>("goodfetch-session", {
          detail: { kind: "tabs", tabs: [{ page: "page-1", paused: false }], shown: "page-1" },
          bubbles: true,
          composed: true,
        }),
      );

      expect(controls).toEqual([{ holder: "you", holderName: "alice" }]);
      expect(sessions).toEqual([
        { kind: "tabs", tabs: [{ page: "page-1", paused: false }], shown: "page-1" },
      ]);
    },
  );

  test(
    "ignores malformed CustomEvent payloads instead of passing invalid data to callbacks",
    { tags: ["story:12-60"] },
    async () => {
      const refSignal = createRefSignal();
      const connections: LiveViewConnectionEventDetail[] = [];
      const controls: LiveViewControlEventDetail[] = [];
      const sessions: LiveViewSessionEventDetail[] = [];

      mount(
        <GoodfetchLiveView
          ref={refSignal.ref}
          onConnection={(detail) => connections.push(detail)}
          onControl={(detail) => controls.push(detail)}
          onSession={(detail) => sessions.push(detail)}
        />,
      );

      const element = await refSignal.current;

      // Malformed frame missing required `frame`, `page`, `width`, `height`, `data`.
      element.dispatchEvent(
        new CustomEvent("goodfetch-session", {
          detail: { kind: "frame" },
          bubbles: true,
          composed: true,
        }),
      );
      // Malformed connection with unknown status.
      element.dispatchEvent(
        new CustomEvent("goodfetch-connection", {
          detail: { status: "bogus" },
          bubbles: true,
          composed: true,
        }),
      );
      // Malformed control with unknown holder.
      element.dispatchEvent(
        new CustomEvent("goodfetch-control", {
          detail: { holder: "stranger" },
          bubbles: true,
          composed: true,
        }),
      );

      expect(sessions).toEqual([]);
      expect(connections).toEqual([]);
      expect(controls).toEqual([]);
    },
  );
});
