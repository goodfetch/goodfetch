// `<goodfetch-live-view>` Web Component (ADRs 0031, 0073, 0149; issues #1020, #987).
import {
  LiveViewChannel,
  type LiveViewConnectionEventDetail,
  type LiveViewConnectionStatus,
  type LiveViewControlEventDetail,
  type LiveViewSessionEventDetail,
} from "./channel.ts";
import {
  EscapeChordFilter,
  TouchIdNormalizer,
  escapeChordLabel,
  isComposingKeyEvent,
  mapClientPoint,
  modifiersFromEvent,
} from "./input.ts";
import type { LiveViewControl, LiveViewInput, LiveViewScreen, LiveViewSignal } from "./protocol.ts";

/** Custom element tag name for Goodfetch Collie's Live view component. */
export const GOODFETCH_LIVE_VIEW_TAG = "goodfetch-live-view" as const;

/** CustomEvent names emitted by `<goodfetch-live-view>`. */
export interface GoodfetchLiveViewEventMap {
  readonly "goodfetch-connection": CustomEvent<LiveViewConnectionEventDetail>;
  readonly "goodfetch-control": CustomEvent<LiveViewControlEventDetail>;
  readonly "goodfetch-session": CustomEvent<LiveViewSessionEventDetail>;
}

const OBSERVED_ATTRIBUTES: readonly string[] = ["url", "session", "token", "webrtc"];
const TOUCH_MOUSE_GUARD_MS = 500;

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
  position: relative;
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 8px 12px;
  padding: 8px 12px;
  background: #ffffff;
  border-bottom: 1px solid #d1d5db;
}
.status-group {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
}
.status {
  font-size: 14px;
  line-height: 1.4;
  color: #111827;
}
.chord-hint {
  display: inline-block;
  padding: 2px 8px;
  font-size: 12px;
  line-height: 1.4;
  font-weight: 500;
  color: #111827;
  background: #f3f4f6;
  border: 1px solid #9ca3af;
  border-radius: 4px;
}
.chord-hint[hidden] {
  display: none;
}
.actions {
  position: relative;
  display: flex;
  flex-wrap: wrap;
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
button.secondary {
  color: #111827;
  background: #f3f4f6;
  border-color: #6b7280;
}
button:disabled {
  color: #374151;
  background: #e5e7eb;
  border-color: #d1d5db;
  cursor: not-allowed;
}
button:focus-visible,
input:focus-visible {
  outline: 2px solid #1d4ed8;
  outline-offset: 2px;
}
.menu {
  position: absolute;
  top: calc(100% + 4px);
  right: 0;
  z-index: 20;
  display: flex;
  flex-direction: column;
  min-width: 210px;
  padding: 4px;
  background: #ffffff;
  border: 1px solid #6b7280;
  border-radius: 6px;
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.14);
}
.menu[hidden] {
  display: none;
}
.menu button {
  width: 100%;
  text-align: left;
  color: #111827;
  background: #ffffff;
  border: 1px solid transparent;
  border-radius: 4px;
}
.menu button:hover:not(:disabled),
.menu button:focus-visible {
  background: #dbeafe;
  border-color: #1d4ed8;
}
.menu button:disabled {
  color: #4b5563;
  background: #f3f4f6;
  border-color: transparent;
}
.keyboard-bar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  padding: 8px 12px;
  background: #f3f4f6;
  border-bottom: 1px solid #d1d5db;
}
.keyboard-bar[hidden] {
  display: none;
}
.keyboard-bar label {
  font-size: 13px;
  font-weight: 500;
  color: #111827;
}
.keyboard-input {
  flex: 1 1 180px;
  min-height: 36px;
  padding: 6px 10px;
  font: inherit;
  font-size: 16px;
  color: #111827;
  background: #ffffff;
  border: 1px solid #4b5563;
  border-radius: 4px;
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
.stage.focused {
  outline: 2px solid #2563eb;
  outline-offset: -2px;
}
.stage.in-control canvas,
.stage.in-control video {
  touch-action: none;
}
canvas,
video {
  display: block;
  max-width: 100%;
  height: auto;
  background: #111827;
}
canvas[hidden],
video[hidden] {
  display: none;
}
.ime-capture {
  position: absolute;
  top: 0;
  left: 0;
  width: 1px;
  height: 1px;
  opacity: 0;
  padding: 0;
  margin: 0;
  border: 0;
  resize: none;
  color: #ffffff;
  background: #111827;
  pointer-events: none;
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

const EXTERNAL_FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not(:disabled)",
  "input:not(:disabled):not([type='hidden'])",
  "select:not(:disabled)",
  "textarea:not(:disabled)",
  "[tabindex]:not([tabindex='-1'])",
].join(", ");

/**
 * `<goodfetch-live-view>` custom element that opens a Live view channel with a
 * short-lived grant, renders incoming frames, forwards pointer/wheel/keyboard/
 * composition/touch input while in control, provides a phone pop-up keyboard
 * field and the documented escape chord (`Ctrl+Alt+Shift` /
 * `Control+Option+Shift` on macOS), and emits connection, control, and Session
 * events.
 */
export class GoodfetchLiveViewElement extends BaseElement {
  static readonly observedAttributes: readonly string[] = OBSERVED_ATTRIBUTES;

  readonly #chordFilter = new EscapeChordFilter();
  readonly #touchNormalizer = new TouchIdNormalizer();

  #channel: LiveViewChannel | null = null;
  #resizeObserver: ResizeObserver | null = null;
  #statusEl: HTMLSpanElement | null = null;
  #chordHintEl: HTMLSpanElement | null = null;
  #controlButton: HTMLButtonElement | null = null;
  #keyboardButton: HTMLButtonElement | null = null;
  #menuButton: HTMLButtonElement | null = null;
  #menuEl: HTMLDivElement | null = null;
  #menuReturnItem: HTMLButtonElement | null = null;
  #menuControlItem: HTMLButtonElement | null = null;
  #menuKeyboardItem: HTMLButtonElement | null = null;
  #keyboardBar: HTMLDivElement | null = null;
  #keyboardInput: HTMLInputElement | null = null;
  #imeCapture: HTMLTextAreaElement | null = null;
  #canvas: HTMLCanvasElement | null = null;
  #video: HTMLVideoElement | null = null;
  #stage: HTMLDivElement | null = null;
  #peer: RTCPeerConnection | null = null;
  #webrtcActive = false;

  #connectionStatus: LiveViewConnectionStatus = "disconnected";
  #controlHolder: LiveViewControl = "automation";
  #connected = false;
  #connectScheduled = false;
  #renderingFrame = false;
  #renderGeneration = 0;
  #frameWidth = 1280;
  #frameHeight = 720;
  #keyboardOpen = false;
  #menuOpen = false;
  #isComposing = false;
  #lastKeyUnidentified = false;
  #lastTouchTime = 0;
  #lastExternalFocus: HTMLElement | null = null;
  #escapeChordText: string = escapeChordLabel();

  constructor() {
    super();
    if (typeof document !== "undefined" && typeof this.attachShadow === "function") {
      this.#buildShadowDom();
      this.addEventListener("focusin", (event) => {
        const related = event.relatedTarget;
        if (related instanceof HTMLElement && !this.contains(related)) {
          this.#lastExternalFocus = related;
        }
      });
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

  /** The platform-appropriate escape chord label (`Ctrl+Alt+Shift` or `Control+Option+Shift`). */
  get escapeChord(): string {
    return this.#escapeChordText;
  }

  connectedCallback(): void {
    this.#connected = true;
    this.#escapeChordText = escapeChordLabel();
    this.#startResizeObserver();
    this.#updateUi();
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
    if (name === "url" || name === "session" || name === "token" || name === "webrtc") {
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
    this.#resetInputState();
    this.#renderGeneration += 1;
    this.#renderingFrame = false;
    this.#controlHolder = "automation";
    this.#keyboardOpen = false;
    this.#menuOpen = false;
    if (this.#channel !== null) {
      this.#channel.disconnect();
      this.#channel = null;
    }
    this.#updateUi();
    this.#closeWebRtc();
    const channel = new LiveViewChannel({
      url,
      session,
      token,
      screen: this.#measureScreen(),
      onConnection: (detail) => this.#onConnection(detail),
      onControl: (detail) => this.#onControl(detail),
      onSession: (detail) => this.#onSession(detail),
      onSignal: (signal) => this.#onSignal(signal),
    });
    this.#channel = channel;
    channel.open();
  }

  /** Disconnects the active Live view channel if open. */
  disconnect(): void {
    this.#closeWebRtc();
    this.#resetInputState();
    this.#renderGeneration += 1;
    this.#renderingFrame = false;
    this.#controlHolder = "automation";
    this.#keyboardOpen = false;
    this.#menuOpen = false;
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

  /** Sends an ordered input event to the shown page. */
  sendInput(input: LiveViewInput): void {
    this.#channel?.sendInput(input);
  }

  /** Moves keyboard focus into the remote page's input capture surface when in control. */
  focusRemotePage(): void {
    if (this.#canForwardInput() && this.#imeCapture !== null) {
      this.#imeCapture.focus({ preventScroll: true });
    }
  }

  /** Opens or closes the pop-up keyboard field for phone / IME input. */
  setKeyboardOpen(open: boolean): void {
    const next = open && this.#canForwardInput();
    this.#keyboardOpen = next;
    this.#updateUi();
    if (next && this.#keyboardInput !== null) {
      this.#keyboardInput.focus();
    }
  }

  #canForwardInput(): boolean {
    return this.#connectionStatus === "connected" && this.#controlHolder === "you";
  }

  #resetInputState(): void {
    this.#chordFilter.reset();
    this.#touchNormalizer.reset();
    this.#isComposing = false;
    this.#lastKeyUnidentified = false;
    if (this.#imeCapture !== null) {
      this.#imeCapture.value = "";
    }
    if (this.#keyboardInput !== null) {
      this.#keyboardInput.value = "";
    }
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

    const statusGroup = document.createElement("div");
    statusGroup.className = "status-group";

    const status = document.createElement("span");
    status.className = "status";
    status.setAttribute("role", "status");
    status.setAttribute("aria-live", "polite");
    status.textContent = "Disconnected";

    const chordHint = document.createElement("span");
    chordHint.className = "chord-hint";
    chordHint.hidden = true;
    chordHint.textContent = `Leave remote page: ${this.#escapeChordText}`;

    statusGroup.appendChild(status);
    statusGroup.appendChild(chordHint);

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

    const keyboardButton = document.createElement("button");
    keyboardButton.type = "button";
    keyboardButton.className = "secondary";
    keyboardButton.textContent = "Keyboard";
    keyboardButton.disabled = true;
    keyboardButton.setAttribute("aria-pressed", "false");
    keyboardButton.addEventListener("click", () => {
      this.setKeyboardOpen(!this.#keyboardOpen);
    });

    const menuButton = document.createElement("button");
    menuButton.type = "button";
    menuButton.className = "secondary";
    menuButton.textContent = "Menu";
    menuButton.setAttribute("aria-haspopup", "menu");
    menuButton.setAttribute("aria-expanded", "false");
    menuButton.setAttribute("aria-controls", "live-view-menu");
    menuButton.addEventListener("click", () => {
      if (this.#menuOpen) {
        this.#closeMenu(true);
      } else {
        this.#openMenu();
      }
    });

    const menu = document.createElement("div");
    menu.id = "live-view-menu";
    menu.className = "menu";
    menu.setAttribute("role", "menu");
    menu.setAttribute("aria-label", "Live view menu");
    menu.hidden = true;

    const menuReturnItem = document.createElement("button");
    menuReturnItem.type = "button";
    menuReturnItem.setAttribute("role", "menuitem");
    menuReturnItem.textContent = "Return focus to page";
    menuReturnItem.addEventListener("click", () => {
      this.#closeMenu(false);
      this.#returnFocusToEmbeddingPage();
    });

    const menuControlItem = document.createElement("button");
    menuControlItem.type = "button";
    menuControlItem.setAttribute("role", "menuitem");
    menuControlItem.textContent = "Take control";
    menuControlItem.disabled = true;
    menuControlItem.addEventListener("click", () => {
      this.#closeMenu(true);
      if (this.#controlHolder === "you") {
        this.handBack();
      } else {
        this.takeControl();
      }
    });

    const menuKeyboardItem = document.createElement("button");
    menuKeyboardItem.type = "button";
    menuKeyboardItem.setAttribute("role", "menuitem");
    menuKeyboardItem.textContent = "Show keyboard";
    menuKeyboardItem.disabled = true;
    menuKeyboardItem.addEventListener("click", () => {
      const open = !this.#keyboardOpen;
      this.#closeMenu(!open);
      this.setKeyboardOpen(open);
    });

    menu.appendChild(menuReturnItem);
    menu.appendChild(menuControlItem);
    menu.appendChild(menuKeyboardItem);
    menu.addEventListener("keydown", (event) => this.#onMenuKeyDown(event));
    menu.addEventListener("focusout", (event) => {
      const next = event.relatedTarget;
      if (this.#menuOpen && !(next instanceof Node && menu.contains(next))) {
        this.#closeMenu(false);
      }
    });

    actions.appendChild(controlButton);
    actions.appendChild(keyboardButton);
    actions.appendChild(menuButton);
    actions.appendChild(menu);

    toolbar.appendChild(statusGroup);
    toolbar.appendChild(actions);

    const keyboardBar = document.createElement("div");
    keyboardBar.className = "keyboard-bar";
    keyboardBar.hidden = true;

    const keyboardLabel = document.createElement("label");
    keyboardLabel.htmlFor = "live-view-keyboard-input";
    keyboardLabel.textContent = "Type into remote page";

    const keyboardInput = document.createElement("input");
    keyboardInput.id = "live-view-keyboard-input";
    keyboardInput.className = "keyboard-input";
    keyboardInput.type = "text";
    keyboardInput.autocomplete = "off";
    keyboardInput.setAttribute("autocorrect", "off");
    keyboardInput.setAttribute("autocapitalize", "off");
    keyboardInput.spellcheck = false;
    keyboardInput.setAttribute("enterkeyhint", "send");

    const closeKeyboardButton = document.createElement("button");
    closeKeyboardButton.type = "button";
    closeKeyboardButton.className = "secondary";
    closeKeyboardButton.textContent = "Close keyboard";
    closeKeyboardButton.addEventListener("click", () => {
      this.setKeyboardOpen(false);
      keyboardButton.focus();
    });

    keyboardBar.appendChild(keyboardLabel);
    keyboardBar.appendChild(keyboardInput);
    keyboardBar.appendChild(closeKeyboardButton);

    const stage = document.createElement("div");
    stage.className = "stage";

    const canvas = document.createElement("canvas");
    canvas.width = 1280;
    canvas.height = 720;
    canvas.setAttribute("role", "img");
    canvas.setAttribute("aria-label", "Live view of the remote browser page");

    const video = document.createElement("video");
    video.autoplay = true;
    video.muted = true;
    video.playsInline = true;
    video.hidden = true;
    video.setAttribute("aria-label", "Live view WebRTC video of the remote browser page");

    const imeCapture = document.createElement("textarea");
    imeCapture.className = "ime-capture";
    imeCapture.tabIndex = -1;
    imeCapture.autocomplete = "off";
    imeCapture.setAttribute("autocorrect", "off");
    imeCapture.setAttribute("autocapitalize", "off");
    imeCapture.spellcheck = false;
    imeCapture.setAttribute(
      "aria-label",
      `Remote browser page input (press ${this.#escapeChordText} to leave)`,
    );

    imeCapture.addEventListener("focus", () => {
      stage.classList.add("focused");
    });
    imeCapture.addEventListener("blur", () => {
      stage.classList.remove("focused");
      this.#chordFilter.reset();
      this.#isComposing = false;
      this.#lastKeyUnidentified = false;
      imeCapture.value = "";
    });

    this.#attachKeyboardHandlers(imeCapture, true);
    this.#attachKeyboardHandlers(keyboardInput, false);
    this.#attachPointerAndTouchHandlers(canvas);
    this.#attachPointerAndTouchHandlers(video);

    stage.appendChild(canvas);
    stage.appendChild(video);
    stage.appendChild(imeCapture);
    section.appendChild(toolbar);
    section.appendChild(keyboardBar);
    section.appendChild(stage);
    root.appendChild(section);

    this.#statusEl = status;
    this.#chordHintEl = chordHint;
    this.#controlButton = controlButton;
    this.#keyboardButton = keyboardButton;
    this.#menuButton = menuButton;
    this.#menuEl = menu;
    this.#menuReturnItem = menuReturnItem;
    this.#menuControlItem = menuControlItem;
    this.#menuKeyboardItem = menuKeyboardItem;
    this.#keyboardBar = keyboardBar;
    this.#keyboardInput = keyboardInput;
    this.#imeCapture = imeCapture;
    this.#canvas = canvas;
    this.#video = video;
    this.#stage = stage;
  }

  #attachPointerAndTouchHandlers(canvas: HTMLElement): void {
    const mapPointer = (event: MouseEvent): { readonly x: number; readonly y: number } | null => {
      const rect = canvas.getBoundingClientRect();
      return mapClientPoint(
        event.clientX,
        event.clientY,
        rect,
        this.#frameWidth,
        this.#frameHeight,
      );
    };

    const isSyntheticMouseAfterTouch = (): boolean =>
      Date.now() - this.#lastTouchTime < TOUCH_MOUSE_GUARD_MS;

    canvas.addEventListener("mousedown", (event) => {
      if (!this.#canForwardInput() || isSyntheticMouseAfterTouch()) {
        return;
      }
      event.preventDefault();
      this.focusRemotePage();
      const point = mapPointer(event);
      if (point === null) {
        return;
      }
      const modifiers = modifiersFromEvent(event);
      this.sendInput({
        device: "pointer",
        press: "down",
        x: point.x,
        y: point.y,
        button: event.button,
        click: Math.max(1, event.detail),
        ...(modifiers.length > 0 ? { modifiers } : {}),
      });
    });

    canvas.addEventListener("mouseup", (event) => {
      if (!this.#canForwardInput() || isSyntheticMouseAfterTouch()) {
        return;
      }
      event.preventDefault();
      const point = mapPointer(event);
      if (point === null) {
        return;
      }
      const modifiers = modifiersFromEvent(event);
      this.sendInput({
        device: "pointer",
        press: "up",
        x: point.x,
        y: point.y,
        button: event.button,
        click: Math.max(1, event.detail),
        ...(modifiers.length > 0 ? { modifiers } : {}),
      });
    });

    canvas.addEventListener("mousemove", (event) => {
      if (!this.#canForwardInput() || isSyntheticMouseAfterTouch()) {
        return;
      }
      const point = mapPointer(event);
      if (point === null) {
        return;
      }
      const modifiers = modifiersFromEvent(event);
      this.sendInput({
        device: "pointer",
        press: "move",
        x: point.x,
        y: point.y,
        click: 0,
        ...(modifiers.length > 0 ? { modifiers } : {}),
      });
    });

    canvas.addEventListener("contextmenu", (event) => {
      if (this.#canForwardInput()) {
        event.preventDefault();
      }
    });

    canvas.addEventListener(
      "wheel",
      (event) => {
        if (!this.#canForwardInput()) {
          return;
        }
        event.preventDefault();
        const point = mapPointer(event);
        if (point === null) {
          return;
        }
        this.sendInput({
          device: "wheel",
          x: point.x,
          y: point.y,
          deltaX: event.deltaX,
          deltaY: event.deltaY,
        });
      },
      { passive: false },
    );

    const handleTouch = (press: "down" | "move" | "up", event: TouchEvent): void => {
      if (!this.#canForwardInput()) {
        return;
      }
      event.preventDefault();
      this.#lastTouchTime = Date.now();
      const rect = canvas.getBoundingClientRect();
      const active: Array<{
        readonly identifier: number;
        readonly clientX: number;
        readonly clientY: number;
      }> = [];
      for (let i = 0; i < event.touches.length; i += 1) {
        const touch = event.touches.item(i);
        if (touch !== null) {
          active.push({
            identifier: touch.identifier,
            clientX: touch.clientX,
            clientY: touch.clientY,
          });
        }
      }
      const points = this.#touchNormalizer.mapPoints(
        active,
        rect,
        this.#frameWidth,
        this.#frameHeight,
      );
      this.sendInput({
        device: "touch",
        press,
        points,
      });
    };

    canvas.addEventListener("touchstart", (event) => handleTouch("down", event), {
      passive: false,
    });
    canvas.addEventListener("touchmove", (event) => handleTouch("move", event), {
      passive: false,
    });
    canvas.addEventListener("touchend", (event) => handleTouch("up", event), {
      passive: false,
    });
    canvas.addEventListener("touchcancel", (event) => handleTouch("up", event), {
      passive: false,
    });
  }

  #attachKeyboardHandlers(
    target: HTMLInputElement | HTMLTextAreaElement,
    captureTab: boolean,
  ): void {
    const host: HTMLElement = target;

    host.addEventListener("compositionstart", () => {
      if (!this.#canForwardInput()) {
        return;
      }
      this.#isComposing = true;
      this.#chordFilter.reset();
    });

    host.addEventListener("compositionupdate", (event) => {
      if (!this.#canForwardInput()) {
        return;
      }
      this.#isComposing = true;
      this.sendInput({
        device: "composition",
        text: event.data,
        ended: false,
      });
    });

    host.addEventListener("compositionend", (event) => {
      const wasComposing = this.#isComposing;
      this.#isComposing = false;
      target.value = "";
      if (!this.#canForwardInput() || !wasComposing) {
        return;
      }
      this.sendInput({
        device: "composition",
        text: event.data,
        ended: true,
      });
    });

    host.addEventListener("keydown", (event) => {
      if (!this.#canForwardInput()) {
        return;
      }
      // Enter (or any key) during IME composition submits nothing and sends no Key message.
      if (isComposingKeyEvent(event, this.#isComposing)) {
        if (event.key === "Enter") {
          event.preventDefault();
        }
        return;
      }
      // Mobile soft keyboards often report `Unidentified` on keydown and emit text via `input`.
      if (event.key === "Unidentified") {
        this.#lastKeyUnidentified = true;
        return;
      }
      this.#lastKeyUnidentified = false;

      // In the pop-up keyboard bar, Tab navigates component controls rather than trapping focus.
      if (!captureTab && event.key === "Tab") {
        return;
      }

      const result = this.#chordFilter.handleKey({
        press: "down",
        code: event.code,
        key: event.key,
        modifiers: modifiersFromEvent(event),
        repeat: event.repeat,
      });
      // Do not suppress browser dead-key resolution on `"Dead"` so the next key receives the composed character.
      if (event.key !== "Dead") {
        event.preventDefault();
      }
      for (const input of result.forward) {
        this.sendInput(input);
      }
      if (result.escaped) {
        this.#handleEscapeChord();
      }
    });

    host.addEventListener("keyup", (event) => {
      if (!this.#canForwardInput()) {
        return;
      }
      if (isComposingKeyEvent(event, this.#isComposing) || event.key === "Unidentified") {
        return;
      }
      if (!captureTab && event.key === "Tab") {
        return;
      }
      const result = this.#chordFilter.handleKey({
        press: "up",
        code: event.code,
        key: event.key,
        modifiers: modifiersFromEvent(event),
        repeat: event.repeat,
      });
      if (event.key !== "Dead") {
        event.preventDefault();
      }
      for (const input of result.forward) {
        this.sendInput(input);
      }
      if (result.escaped) {
        this.#handleEscapeChord();
      }
    });

    host.addEventListener("beforeinput", (event) => {
      if (!this.#canForwardInput() || this.#isComposing) {
        return;
      }
      if (
        event instanceof InputEvent &&
        event.inputType === "deleteContentBackward" &&
        this.#lastKeyUnidentified
      ) {
        event.preventDefault();
        this.sendInput({ device: "key", press: "down", code: "Backspace", key: "Backspace" });
        this.sendInput({ device: "key", press: "up", code: "Backspace", key: "Backspace" });
        this.#lastKeyUnidentified = false;
      }
    });

    host.addEventListener("input", (event) => {
      if (!this.#canForwardInput()) {
        target.value = "";
        return;
      }
      if (
        this.#isComposing ||
        (event instanceof InputEvent &&
          (event.isComposing || event.inputType === "insertCompositionText"))
      ) {
        return;
      }
      const inserted = target.value;
      target.value = "";
      if (inserted.length > 0) {
        this.sendInput({
          device: "composition",
          text: inserted,
          ended: true,
        });
      }
    });
  }

  #handleEscapeChord(): void {
    this.#resetInputState();
    this.#openMenu();
  }

  #openMenu(): void {
    if (this.#menuEl === null || this.#menuButton === null) {
      return;
    }
    this.#menuOpen = true;
    this.#menuEl.hidden = false;
    this.#menuButton.setAttribute("aria-expanded", "true");
    const first = this.#enabledMenuItems()[0];
    if (first !== undefined) {
      first.focus();
    }
  }

  #closeMenu(restoreTriggerFocus: boolean): void {
    if (this.#menuEl === null || this.#menuButton === null) {
      return;
    }
    this.#menuOpen = false;
    this.#menuEl.hidden = true;
    this.#menuButton.setAttribute("aria-expanded", "false");
    if (restoreTriggerFocus) {
      this.#menuButton.focus();
    }
  }

  #enabledMenuItems(): readonly HTMLButtonElement[] {
    const items = [this.#menuReturnItem, this.#menuControlItem, this.#menuKeyboardItem];
    return items.filter((item): item is HTMLButtonElement => item !== null && !item.disabled);
  }

  #onMenuKeyDown(event: KeyboardEvent): void {
    if (event.key === "Escape") {
      event.preventDefault();
      this.#closeMenu(true);
      return;
    }
    if (event.key === "Tab") {
      this.#closeMenu(false);
      return;
    }
    const items = this.#enabledMenuItems();
    if (items.length === 0) {
      return;
    }
    const active = this.shadowRoot?.activeElement;
    const currentIndex = items.findIndex((item) => item === active);
    if (event.key === "ArrowDown") {
      event.preventDefault();
      const next = items[(currentIndex + 1 + items.length) % items.length];
      next?.focus();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      const prev = items[(currentIndex - 1 + items.length) % items.length];
      prev?.focus();
    } else if (event.key === "Home") {
      event.preventDefault();
      items[0]?.focus();
    } else if (event.key === "End") {
      event.preventDefault();
      items[items.length - 1]?.focus();
    }
  }

  #returnFocusToEmbeddingPage(): void {
    if (
      this.#lastExternalFocus !== null &&
      this.#lastExternalFocus.isConnected &&
      !this.contains(this.#lastExternalFocus)
    ) {
      this.#lastExternalFocus.focus();
      return;
    }
    if (typeof document === "undefined") {
      return;
    }
    const candidates = document.querySelectorAll<HTMLElement>(EXTERNAL_FOCUSABLE_SELECTOR);
    for (const candidate of candidates) {
      if (!this.contains(candidate) && candidate !== this) {
        candidate.focus();
        return;
      }
    }
    this.#menuButton?.focus();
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
    if (detail.status === "connected") {
      if (this.#shouldUseWebRtc()) {
        this.#startWebRtc();
      }
    } else {
      this.#closeWebRtc();
      this.#keyboardOpen = false;
      this.#resetInputState();
    }
    this.#updateUi();
    this.#emit("goodfetch-connection", detail);
  }

  #shouldUseWebRtc(): boolean {
    if (typeof RTCPeerConnection === "undefined") {
      return false;
    }
    if (this.hasAttribute("webrtc")) {
      return this.getAttribute("webrtc") !== "false";
    }
    try {
      const host = new URL(this.url).hostname;
      return host !== "127.0.0.1" && host !== "localhost" && host !== "::1" && host !== "[::1]";
    } catch {
      return false;
    }
  }

  #startWebRtc(): void {
    this.#closeWebRtc();
    const channel = this.#channel;
    if (channel === null || typeof RTCPeerConnection === "undefined") {
      return;
    }
    let peer: RTCPeerConnection;
    try {
      peer = new RTCPeerConnection({ iceServers: [] });
    } catch {
      return;
    }
    this.#peer = peer;
    peer.addTransceiver("video", { direction: "recvonly" });

    peer.addEventListener("icecandidate", (event) => {
      if (this.#peer !== peer || this.#channel !== channel) {
        return;
      }
      if (event.candidate !== null && event.candidate.candidate !== "") {
        channel.sendSignal({ step: "candidate", candidate: event.candidate.candidate });
      }
    });

    peer.addEventListener("track", (event) => {
      if (this.#peer !== peer || this.#video === null) {
        return;
      }
      const stream = event.streams[0] ?? new MediaStream([event.track]);
      this.#video.srcObject = stream;
      this.#webrtcActive = true;
      this.#video.hidden = false;
      if (this.#canvas !== null) {
        this.#canvas.hidden = true;
      }
      void this.#video.play().catch(() => {
        if (this.#peer === peer) {
          this.#closeWebRtc();
        }
      });
    });

    peer.addEventListener("iceconnectionstatechange", () => {
      if (this.#peer !== peer) {
        return;
      }
      if (
        peer.iceConnectionState === "failed" ||
        peer.iceConnectionState === "disconnected" ||
        peer.iceConnectionState === "closed"
      ) {
        this.#closeWebRtc();
      }
    });

    void (async () => {
      try {
        const offer = await peer.createOffer();
        if (this.#peer !== peer || this.#channel !== channel || offer.sdp === undefined) {
          return;
        }
        await peer.setLocalDescription(offer);
        if (this.#peer !== peer || this.#channel !== channel) {
          return;
        }
        channel.sendSignal({ step: "offer", sdp: offer.sdp });
      } catch {
        if (this.#peer === peer) {
          this.#closeWebRtc();
        }
      }
    })();
  }

  #onSignal(signal: LiveViewSignal): void {
    const peer = this.#peer;
    if (peer === null) {
      return;
    }
    if (signal.step === "answer") {
      void peer.setRemoteDescription({ type: "answer", sdp: signal.sdp }).catch(() => {
        if (this.#peer === peer) {
          this.#closeWebRtc();
        }
      });
    } else if (signal.step === "candidate") {
      void peer.addIceCandidate({ candidate: signal.candidate, sdpMid: "0" }).catch(() => {
        if (this.#peer === peer) {
          this.#closeWebRtc();
        }
      });
    }
  }

  #closeWebRtc(): void {
    const peer = this.#peer;
    this.#peer = null;
    this.#webrtcActive = false;
    if (peer !== null) {
      peer.close();
    }
    if (this.#video !== null) {
      this.#video.srcObject = null;
      this.#video.hidden = true;
    }
    if (this.#canvas !== null) {
      this.#canvas.hidden = false;
    }
  }

  #onControl(detail: LiveViewControlEventDetail): void {
    const wasInControl = this.#controlHolder === "you";
    this.#controlHolder = detail.holder;
    if (wasInControl && detail.holder !== "you") {
      this.#keyboardOpen = false;
      this.#resetInputState();
    }
    this.#updateUi();
    this.#emit("goodfetch-control", detail);
  }

  #onSession(detail: LiveViewSessionEventDetail): void {
    if (detail.kind === "frame") {
      if (this.#webrtcActive || this.#peer !== null) {
        this.#closeWebRtc();
      }
      if (detail.width > 0) {
        this.#frameWidth = detail.width;
      }
      if (detail.height > 0) {
        this.#frameHeight = detail.height;
      }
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
    const connected = this.#connectionStatus === "connected";
    const inControl = this.#canForwardInput();

    if (this.#statusEl !== null) {
      if (connected) {
        this.#statusEl.textContent = inControl ? "Connected — You are in control" : "Connected";
      } else if (this.#connectionStatus === "connecting") {
        this.#statusEl.textContent = "Connecting";
      } else if (this.#connectionStatus === "error") {
        this.#statusEl.textContent = "Connection error";
      } else {
        this.#statusEl.textContent = "Disconnected";
      }
    }
    if (this.#chordHintEl !== null) {
      this.#chordHintEl.hidden = !inControl;
      this.#chordHintEl.textContent = `Leave remote page: ${this.#escapeChordText}`;
    }
    if (this.#controlButton !== null) {
      this.#controlButton.disabled = !connected;
      this.#controlButton.textContent = inControl ? "Hand back" : "Take control";
    }
    if (this.#keyboardButton !== null) {
      this.#keyboardButton.disabled = !inControl;
      this.#keyboardButton.setAttribute("aria-pressed", String(this.#keyboardOpen && inControl));
    }
    if (this.#menuControlItem !== null) {
      this.#menuControlItem.disabled = !connected;
      this.#menuControlItem.textContent = inControl ? "Hand back" : "Take control";
    }
    if (this.#menuKeyboardItem !== null) {
      this.#menuKeyboardItem.disabled = !inControl;
      this.#menuKeyboardItem.textContent =
        this.#keyboardOpen && inControl ? "Hide keyboard" : "Show keyboard";
    }
    if (this.#keyboardBar !== null) {
      this.#keyboardBar.hidden = !(this.#keyboardOpen && inControl);
    }
    if (this.#stage !== null) {
      this.#stage.classList.toggle("in-control", inControl);
    }
    if (this.#imeCapture !== null) {
      this.#imeCapture.setAttribute(
        "aria-label",
        `Remote browser page input (press ${this.#escapeChordText} to leave)`,
      );
    }
    if (this.#menuEl !== null && this.#menuButton !== null && !this.#menuOpen) {
      this.#menuEl.hidden = true;
      this.#menuButton.setAttribute("aria-expanded", "false");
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
