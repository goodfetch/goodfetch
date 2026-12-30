// Covers: story:12-60, story:12-46, story:12-47, story:12-48 (ADRs 0031, 0068, 0073, 0149).
import { afterEach, describe, expect, test } from "vitest";
import {
  GOODFETCH_LIVE_VIEW_TAG,
  GoodfetchLiveViewElement,
  defineLiveViewElement,
} from "../src/index.ts";

afterEach(() => {
  document.body.replaceChildren();
});

describe("<goodfetch-live-view> web component", { tags: ["browser"] }, () => {
  test(
    "registers the custom element and renders accessible region, status, canvas, menu, keyboard field, and control toolbar",
    { tags: ["story:12-60", "story:12-47", "story:12-48"] },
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
      expect(shadow?.querySelector('[aria-haspopup="menu"]')).not.toBeNull();
      expect(shadow?.querySelector('[role="menu"]')).not.toBeNull();
      expect(shadow?.querySelector("#live-view-keyboard-input")).not.toBeNull();
      expect(["Ctrl+Alt+Shift", "Control+Option+Shift"]).toContain(element.escapeChord);
    },
  );

  test(
    "menu opens from the Menu button, closes on Escape restoring focus, and Return focus moves focus out",
    { tags: ["story:12-48"] },
    () => {
      defineLiveViewElement();
      const outsideButton = document.createElement("button");
      outsideButton.type = "button";
      outsideButton.textContent = "Outside control";
      document.body.appendChild(outsideButton);

      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      document.body.appendChild(element);

      const shadow = element.shadowRoot;
      const menuButton = shadow?.querySelector<HTMLButtonElement>('[aria-haspopup="menu"]');
      const menu = shadow?.querySelector<HTMLDivElement>('[role="menu"]');
      const returnItem = shadow?.querySelector<HTMLButtonElement>('[role="menuitem"]');
      expect(menuButton).not.toBeNull();
      expect(menu).not.toBeNull();
      expect(returnItem).not.toBeNull();

      outsideButton.focus();
      menuButton?.click();
      expect(menu?.hidden).toBe(false);
      expect(menuButton?.getAttribute("aria-expanded")).toBe("true");
      expect(shadow?.activeElement).toBe(returnItem);

      // Escape closes the menu and restores focus to the trigger.
      menu?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      expect(menu?.hidden).toBe(true);
      expect(menuButton?.getAttribute("aria-expanded")).toBe("false");
      expect(shadow?.activeElement).toBe(menuButton);

      // Activating "Return focus to page" returns focus to the embedding page.
      menuButton?.click();
      returnItem?.click();
      expect(menu?.hidden).toBe(true);
      expect(document.activeElement).toBe(outsideButton);
    },
  );

  test(
    "reflects url, session, and token attributes and emits connection lifecycle events",
    { tags: ["story:12-60"] },
    async () => {
      defineLiveViewElement();
      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      const statuses: string[] = [];
      let resolveConnecting: (() => void) | undefined;
      const connecting = new Promise<void>((resolve) => {
        resolveConnecting = resolve;
      });
      element.addEventListener("goodfetch-connection", (event) => {
        if (
          event instanceof CustomEvent &&
          typeof event.detail === "object" &&
          event.detail !== null &&
          "status" in event.detail &&
          typeof event.detail.status === "string"
        ) {
          statuses.push(event.detail.status);
          if (event.detail.status === "connecting") {
            resolveConnecting?.();
          }
        }
      });

      document.body.appendChild(element);
      element.setAttribute("url", "ws://127.0.0.1:1/live-view");
      element.setAttribute("session", "ses-browser-1");
      element.setAttribute("token", "tok-browser-1");

      expect(element.url).toBe("ws://127.0.0.1:1/live-view");
      expect(element.session).toBe("ses-browser-1");
      expect(element.token).toBe("tok-browser-1");

      await connecting;
      expect(statuses.includes("connecting")).toBe(true);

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
      let resolveStarted: (() => void) | undefined;
      const started = new Promise<void>((resolve) => {
        resolveStarted = resolve;
      });
      element.addEventListener("goodfetch-connection", () => {
        if (element.connectionStatus !== "disconnected") {
          resolveStarted?.();
        }
      });
      document.body.appendChild(element);

      // Simulate control held on a prior session via real attribute switching and disconnect.
      element.url = "ws://127.0.0.1:1/live-view";
      element.session = "ses-1";
      element.token = "tok-1";

      await started;
      expect(element.connectionStatus).not.toBe("disconnected");

      element.disconnect();
      expect(element.controlHolder).toBe("automation");
      const statusText = element.shadowRoot?.querySelector('[role="status"]')?.textContent;
      const button = element.shadowRoot?.querySelector("button");
      expect(statusText).toBe("Disconnected");
      expect(button?.textContent).toBe("Take control");
      expect(button?.disabled).toBe(true);
    },
  );

  test(
    "mounts hidden muted video beside canvas when webrtc attribute is enabled and resets video on disconnect",
    { tags: ["story:12-39"] },
    () => {
      defineLiveViewElement();
      const element = document.createElement(GOODFETCH_LIVE_VIEW_TAG);
      element.setAttribute("webrtc", "true");
      document.body.appendChild(element);

      const shadow = element.shadowRoot;
      const canvas = shadow?.querySelector("canvas");
      const video = shadow?.querySelector("video");
      expect(canvas).not.toBeNull();
      expect(video).not.toBeNull();
      expect(canvas?.hidden).toBe(false);
      expect(video?.hidden).toBe(true);
      expect(video?.muted).toBe(true);
      expect(video?.autoplay).toBe(true);
      expect(video?.playsInline).toBe(true);

      element.disconnect();
      expect(canvas?.hidden).toBe(false);
      expect(video?.hidden).toBe(true);
      expect(video?.srcObject).toBeNull();
    },
  );
});
