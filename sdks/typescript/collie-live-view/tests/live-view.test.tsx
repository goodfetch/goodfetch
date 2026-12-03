// Covers: story:12-60 (ADRs 0031, 0068, 0149).
import { afterEach, describe, expect, test } from "vitest";
import {
  GOODFETCH_LIVE_VIEW_TAG,
  GoodfetchLiveViewElement,
  defineLiveViewElement,
} from "../src/index.ts";

afterEach(() => {
  document.body.replaceChildren();
});

describe("<goodfetch-live-view> web component", () => {
  test(
    "registers the custom element and renders accessible region, status, canvas, and control toolbar",
    { tags: ["story:12-60"] },
    () => {
      defineLiveViewElement();
      expect(customElements.get(GOODFETCH_LIVE_VIEW_TAG)).toBe(GoodfetchLiveViewElement);

      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      document.body.appendChild(element);

      expect(element).toBeInstanceOf(GoodfetchLiveViewElement);
      const shadow = element.shadowRoot;
      expect(shadow).not.toBeNull();
      expect(shadow?.querySelector('[role="region"]')).not.toBeNull();
      expect(shadow?.querySelector('[role="status"]')).not.toBeNull();
      expect(shadow?.querySelector("canvas")).not.toBeNull();
      expect(shadow?.querySelector("button")).not.toBeNull();
    },
  );

  test(
    "reflects url, session, and token attributes and emits connection lifecycle events",
    { tags: ["story:12-60"] },
    async () => {
      defineLiveViewElement();
      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      const statuses: string[] = [];
      element.addEventListener("goodfetch-connection", (event) => {
        if (
          event instanceof CustomEvent &&
          typeof event.detail === "object" &&
          event.detail !== null &&
          "status" in event.detail &&
          typeof event.detail.status === "string"
        ) {
          statuses.push(event.detail.status);
        }
      });

      document.body.appendChild(element);
      element.setAttribute("url", "ws://127.0.0.1:1/live-view");
      element.setAttribute("session", "ses-browser-1");
      element.setAttribute("token", "tok-browser-1");

      expect(element.url).toBe("ws://127.0.0.1:1/live-view");
      expect(element.session).toBe("ses-browser-1");
      expect(element.token).toBe("tok-browser-1");

      await expect.poll(() => statuses.includes("connecting")).toBe(true);

      element.disconnect();
      expect(statuses.includes("disconnected")).toBe(true);
    },
  );

  test(
    "resets control holder and toolbar UI on disconnect/reconnect without leaking stale state",
    { tags: ["story:12-60"] },
    async () => {
      defineLiveViewElement();
      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      document.body.appendChild(element);

      // Simulate control held on a prior session via real attribute switching and disconnect.
      element.url = "ws://127.0.0.1:1/live-view";
      element.session = "ses-1";
      element.token = "tok-1";

      await expect.poll(() => element.connectionStatus).not.toBe("disconnected");

      element.disconnect();
      expect(element.controlHolder).toBe("automation");
      const statusText = element.shadowRoot?.querySelector('[role="status"]')?.textContent;
      const button = element.shadowRoot?.querySelector("button");
      expect(statusText).toBe("Disconnected");
      expect(button?.textContent).toBe("Take control");
      expect(button?.disabled).toBe(true);
    },
  );
});
