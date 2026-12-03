// `<goodfetch-live-view>` Web Component (ADRs 0031, 0073, 0149).
import {
  LiveViewChannel,
  type LiveViewConnectionEventDetail,
  type LiveViewConnectionStatus,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "./channel.ts";
import type { LiveViewControl, LiveViewScreen } from "./protocol.ts";

/** Custom element tag name for Goodfetch Collie's Live view component. */
export const GOODFETCH_LIVE_VIEW_TAG = "goodfetch-live-view" as const;

/** CustomEvent names emitted by `<goodfetch-live-view>`. */
export interface GoodfetchLiveViewEventMap {
  readonly "goodfetch-connection": CustomEvent<LiveViewConnectionEventDetail>;
  readonly "goodfetch-control": CustomEvent<LiveViewControlEventDetail>;
  readonly "goodfetch-session": CustomEvent<LiveViewSessionEventDetail>;
}

const OBSERVED_ATTRIBUTES: readonly string[] = ["url", "session", "token"];

class SsrElement {
  readonly tagName: string = GOODFETCH_LIVE_VIEW_TAG;
}

const BaseElement: typeof HTMLElement =
  typeof HTMLElement === "undefined"
    ? // oxlint-disable-next-line typescript/no-unsafe-type-assertion -- HTMLElement is absent in Node/SSR runtimes.
      (SsrElement as unknown as typeof HTMLElement)
    : HTMLElement;

const SHADOW_STYLES = `
:host {
  display: block;
  box-sizing: border-box;
  font-family: system-ui, -apple-system, sans-serif;
  color: #111827;
  background: #f9fafb;
  border: 1px solid #d1d5db;
  border-radius: 6px;
  overflow: hidden;
}
.root {
  display: flex;
  flex-direction: column;
  width: 100%;
  height: 100%;
}
.toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 8px 12px;
  background: #ffffff;
  border-bottom: 1px solid #d1d5db;
}
.status {
  font-size: 14px;
  line-height: 1.4;
  color: #111827;
}
.actions {
  display: flex;
  align-items: center;
  gap: 8px;
}
button {
  min-height: 32px;
  min-width: 32px;
  padding: 6px 12px;
  font: inherit;
  font-size: 14px;
  font-weight: 500;
  color: #ffffff;
  background: #1d4ed8;
  border: 1px solid #1e40af;
  border-radius: 4px;
  cursor: pointer;
}
button:disabled {
  color: #374151;
  background: #e5e7eb;
  border-color: #d1d5db;
  cursor: not-allowed;
}
button:focus-visible {
  outline: 2px solid #1d4ed8;
  outline-offset: 2px;
}
.stage {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
  background: #111827;
  min-height: 240px;
  width: 100%;
}
canvas {
  display: block;
  max-width: 100%;
  height: auto;
  background: #111827;
}
`;

function applyShadowStyles(root: ShadowRoot): void {
  if (typeof CSSStyleSheet !== "undefined" && "adoptedStyleSheets" in root) {
    try {
      const sheet = new CSSStyleSheet();
      sheet.replaceSync(SHADOW_STYLES);
      root.adoptedStyleSheets = [sheet];
      return;
    } catch {
      // Fall back to a style element if adoptedStyleSheets is unavailable.
    }
  }
  const style = document.createElement("style");
  style.textContent = SHADOW_STYLES;
  root.appendChild(style);
}

/**
 * `<goodfetch-live-view>` custom element that opens a Live view channel with a
 * short-lived grant, renders incoming frames, and emits connection, control,
 * and Session events.
 */
export class GoodfetchLiveViewElement extends BaseElement {
  static readonly observedAttributes: readonly string[] = OBSERVED_ATTRIBUTES;

  #channel: LiveViewChannel | null = null;
  #resizeObserver: ResizeObserver | null = null;
  #statusEl: HTMLSpanElement | null = null;
  #controlButton: HTMLButtonElement | null = null;
  #canvas: HTMLCanvasElement | null = null;
  #stage: HTMLDivElement | null = null;
  #connectionStatus: LiveViewConnectionStatus = "disconnected";
  #controlHolder: LiveViewControl = "automation";
  #connected = false;
  #connectScheduled = false;
  #renderingFrame = false;
  #renderGeneration = 0;

  constructor() {
    super();
    if (typeof document !== "undefined" && typeof this.attachShadow === "function") {
      this.#buildShadowDom();
    }
  }

  /** WebSocket URL of the Daemon's `/live-view` channel. */
  get url(): string {
    return this.getAttribute("url") ?? "";
  }

  set url(value: string) {
    if (value === "") {
      this.removeAttribute("url");
    } else {
      this.setAttribute("url", value);
    }
  }

  /** Session identifier to watch. */
  get session(): string {
    return this.getAttribute("session") ?? "";
  }

  set session(value: string) {
    if (value === "") {
      this.removeAttribute("session");
    } else {
      this.setAttribute("session", value);
    }
  }

  /** Short-lived grant token (or Daemon/Named token) for the channel. */
  get token(): string {
    return this.getAttribute("token") ?? "";
  }

  set token(value: string) {
    if (value === "") {
      this.removeAttribute("token");
    } else {
      this.setAttribute("token", value);
    }
  }

  /** Current connection status. */
  get connectionStatus(): LiveViewConnectionStatus {
    return this.#connectionStatus;
  }

  /** Current control holder. */
  get controlHolder(): LiveViewControl {
    return this.#controlHolder;
  }

  connectedCallback(): void {
    this.#connected = true;
    this.#startResizeObserver();
    this.#scheduleConnect();
  }

  disconnectedCallback(): void {
    this.#connected = false;
    this.#connectScheduled = false;
    this.#stopResizeObserver();
    this.disconnect();
  }

  attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void {
    if (oldValue === newValue || !this.#connected) {
      return;
    }
    if (name === "url" || name === "session" || name === "token") {
      this.disconnect();
      this.#scheduleConnect();
    }
  }

  /** Opens the channel using the current `url`, `session`, and `token`. */
  open(): void {
    const url = this.url;
    const session = this.session;
    const token = this.token;
    if (url === "" || session === "" || token === "") {
      return;
    }
    this.#renderGeneration += 1;
    this.#renderingFrame = false;
    this.#controlHolder = "automation";
    if (this.#channel !== null) {
      this.#channel.disconnect();
      this.#channel = null;
    }
    this.#updateUi();
    const channel = new LiveViewChannel({
      url,
      session,
      token,
      screen: this.#measureScreen(),
      onConnection: (detail) => this.#onConnection(detail),
      onControl: (detail) => this.#onControl(detail),
      onSession: (detail) => this.#onSession(detail),
    });
    this.#channel = channel;
    channel.open();
  }

  /** Disconnects the active Live view channel if open. */
  disconnect(): void {
    this.#renderGeneration += 1;
    this.#renderingFrame = false;
    this.#controlHolder = "automation";
    const channel = this.#channel;
    this.#channel = null;
    if (channel !== null) {
      channel.disconnect();
    }
    this.#updateUi();
  }

  /** Requests control of the Session. */
  takeControl(): void {
    this.#channel?.takeControl();
  }

  /** Hands control of the Session back. */
  handBack(): void {
    this.#channel?.handBack();
  }

  /** Forces control as an operator. */
  forceControl(): void {
    this.#channel?.forceControl();
  }

  /** Grants a pending control request from another viewer. */
  grantControlRequest(): void {
    this.#channel?.grantControlRequest();
  }

  /** Denies a pending control request from another viewer. */
  denyControlRequest(): void {
    this.#channel?.denyControlRequest();
  }

  /** Switches the shown tab to `page`. */
  selectTab(page: string): void {
    this.#channel?.selectTab(page);
  }

  #buildShadowDom(): void {
    const root = this.attachShadow({ mode: "open" });
    applyShadowStyles(root);

    const section = document.createElement("section");
    section.className = "root";
    section.setAttribute("role", "region");
    section.setAttribute("aria-label", "Goodfetch Live view");

    const toolbar = document.createElement("div");
    toolbar.className = "toolbar";

    const status = document.createElement("span");
    status.className = "status";
    status.setAttribute("role", "status");
    status.setAttribute("aria-live", "polite");
    status.textContent = "Disconnected";

    const actions = document.createElement("div");
    actions.className = "actions";

    const controlButton = document.createElement("button");
    controlButton.type = "button";
    controlButton.textContent = "Take control";
    controlButton.disabled = true;
    controlButton.addEventListener("click", () => {
      if (this.#controlHolder === "you") {
        this.handBack();
      } else {
        this.takeControl();
      }
    });

    actions.appendChild(controlButton);
    toolbar.appendChild(status);
    toolbar.appendChild(actions);

    const stage = document.createElement("div");
    stage.className = "stage";

    const canvas = document.createElement("canvas");
    canvas.width = 1280;
    canvas.height = 720;
    canvas.setAttribute("role", "img");
    canvas.setAttribute("aria-label", "Live view of the remote browser page");

    stage.appendChild(canvas);
    section.appendChild(toolbar);
    section.appendChild(stage);
    root.appendChild(section);

    this.#statusEl = status;
    this.#controlButton = controlButton;
    this.#canvas = canvas;
    this.#stage = stage;
  }

  #scheduleConnect(): void {
    if (this.#connectScheduled) {
      return;
    }
    this.#connectScheduled = true;
    queueMicrotask(() => {
      this.#connectScheduled = false;
      if (this.#connected && this.url !== "" && this.session !== "" && this.token !== "") {
        this.open();
      }
    });
  }

  #measureScreen(): LiveViewScreen {
    const rect = this.#stage?.getBoundingClientRect();
    const width = rect !== undefined && rect.width > 0 ? Math.round(rect.width) : 1280;
    const height = rect !== undefined && rect.height > 0 ? Math.round(rect.height) : 720;
    const dpr =
      typeof window !== "undefined" && window.devicePixelRatio > 0 ? window.devicePixelRatio : 1;
    return { width, height, devicePixelRatio: dpr };
  }

  #startResizeObserver(): void {
    if (typeof ResizeObserver === "undefined" || this.#stage === null) {
      return;
    }
    this.#resizeObserver = new ResizeObserver(() => {
      this.#channel?.sendScreen(this.#measureScreen());
    });
    this.#resizeObserver.observe(this.#stage);
  }

  #stopResizeObserver(): void {
    this.#resizeObserver?.disconnect();
    this.#resizeObserver = null;
  }

  #onConnection(detail: LiveViewConnectionEventDetail): void {
    this.#connectionStatus = detail.status;
    this.#updateUi();
    this.#emit("goodfetch-connection", detail);
  }

  #onControl(detail: LiveViewControlEventDetail): void {
    this.#controlHolder = detail.holder;
    this.#updateUi();
    this.#emit("goodfetch-control", detail);
  }

  #onSession(detail: LiveViewSessionEventDetail): void {
    if (detail.kind === "frame") {
      this.#drawFrame(detail.frame, detail.width, detail.height, detail.data);
    }
    this.#emit("goodfetch-session", detail);
  }

  #drawFrame(frame: number, width: number, height: number, data: string): void {
    const canvas = this.#canvas;
    const channel = this.#channel;
    if (canvas === null || channel === null) {
      return;
    }
    if (this.#renderingFrame) {
      channel.acknowledge(frame);
      return;
    }
    const ctx = canvas.getContext("2d");
    if (ctx === null) {
      channel.acknowledge(frame);
      return;
    }
    this.#renderingFrame = true;
    const generation = this.#renderGeneration;
    const img = new Image();
    img.addEventListener(
      "load",
      () => {
        if (generation !== this.#renderGeneration || this.#channel !== channel) {
          return;
        }
        this.#renderingFrame = false;
        const targetWidth = Math.max(1, Math.round(width));
        const targetHeight = Math.max(1, Math.round(height));
        if (canvas.width !== targetWidth || canvas.height !== targetHeight) {
          canvas.width = targetWidth;
          canvas.height = targetHeight;
        }
        ctx.drawImage(img, 0, 0, targetWidth, targetHeight);
        channel.acknowledge(frame);
      },
      { once: true },
    );
    img.addEventListener(
      "error",
      () => {
        if (generation !== this.#renderGeneration || this.#channel !== channel) {
          return;
        }
        this.#renderingFrame = false;
        channel.acknowledge(frame);
      },
      { once: true },
    );
    img.src = `data:image/jpeg;base64,${data}`;
  }

  #updateUi(): void {
    if (this.#statusEl !== null) {
      if (this.#connectionStatus === "connected") {
        this.#statusEl.textContent =
          this.#controlHolder === "you" ? "Connected — You are in control" : "Connected";
      } else if (this.#connectionStatus === "connecting") {
        this.#statusEl.textContent = "Connecting";
      } else if (this.#connectionStatus === "error") {
        this.#statusEl.textContent = "Connection error";
      } else {
        this.#statusEl.textContent = "Disconnected";
      }
    }
    if (this.#controlButton !== null) {
      const connected = this.#connectionStatus === "connected";
      this.#controlButton.disabled = !connected;
      this.#controlButton.textContent =
        this.#controlHolder === "you" ? "Hand back" : "Take control";
    }
  }

  #emit<K extends keyof GoodfetchLiveViewEventMap>(
    type: K,
    detail: GoodfetchLiveViewEventMap[K]["detail"],
  ): void {
    if (typeof CustomEvent === "undefined" || typeof this.dispatchEvent !== "function") {
      return;
    }
    this.dispatchEvent(
      new CustomEvent(type, {
        detail,
        bubbles: true,
        composed: true,
      }),
    );
  }
}

/** Registers `<goodfetch-live-view>` if `customElements` is available and it is not already defined. */
export function defineLiveViewElement(): void {
  if (
    typeof customElements !== "undefined" &&
    customElements.get(GOODFETCH_LIVE_VIEW_TAG) === undefined
  ) {
    customElements.define(GOODFETCH_LIVE_VIEW_TAG, GoodfetchLiveViewElement);
  }
}

declare global {
  interface HTMLElementTagNameMap {
    "goodfetch-live-view": GoodfetchLiveViewElement;
  }
}
