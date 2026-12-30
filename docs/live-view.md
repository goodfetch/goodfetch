---
title: Live view
description: Watch and take control of a headless Session using short-lived Live view grants and your own viewer page.
products:
  - collie
---

# Live view

Goodfetch's Live view streams frames from a headless Session over the Daemon's WebSocket channel (`/live-view`) without serving any web page from the engine or the CLI (ADRs 0031 and 0149).

## Issuing a grant from the CLI

At an interactive terminal, run:

```sh
goodfetch-collie session live <session-id> --origin http://127.0.0.1:4321
```

Confirm the prompt to receive a short-lived, single-use grant (`id`, `token`, `url`, `expires_at`). Neither the CLI nor the Daemon serves a viewer page: serve the sample HTML page below from the origin you passed to `--origin` (for example with `python3 -m http.server 4321 --bind 127.0.0.1`).

Pass `--mode view` for a view-only grant (the engine drops every input event), or `--ttl <ms>` up to `live_view.grant.max_ttl` (default 1 hour). When you omit `--origin`, only a non-browser client that sends no `Origin` header is admitted.

## Embedding with `<goodfetch-live-view>`

Install `@goodfetch/collie-live-view` (or `@goodfetch/collie-live-view-react` for React) to embed the Live view in your own page. The component opens the channel with a short-lived grant, draws incoming frames, forwards pointer, wheel, keyboard (with both `code` and `key` for non-QWERTY layouts and dead keys), IME composition, and touch input while you hold control, and emits `goodfetch-connection`, `goodfetch-control`, and `goodfetch-session` events.

In control mode, the control bar shows the escape chord (`Ctrl+Alt+Shift`, or `Control+Option+Shift` on macOS) pressed and released together with no other key: it opens the component's menu, moves keyboard focus out of the remote page, and sends nothing to the remote page. Phones and touch devices can use the **Keyboard** button to open the pop-up keyboard field; pressing `Enter` during an IME composition submits nothing.

```ts
import { strictEqual } from "node:assert";
import { Collie } from "@goodfetch/collie";
import { GOODFETCH_LIVE_VIEW_TAG } from "@goodfetch/collie-live-view";

const collie = await Collie.connect();
const run = await collie.start();
const session = await run.newSession();
const grant = await session.grantLiveView("control", 60_000, {
  origins: ["http://127.0.0.1:4321"],
});

strictEqual(GOODFETCH_LIVE_VIEW_TAG, "goodfetch-live-view");
strictEqual(grant.url.endsWith("/live-view"), true);

await session.revokeLiveView(grant.id);
await run.finish();
await collie.close();
```

## Sample viewer page

Save this file as `live-view-sample.html` and serve it from your chosen origin:

```html
<!doctype html>
<html lang="en">
  <head>
    <meta charset="utf-8" />
    <title>Goodfetch Live view sample</title>
  </head>
  <body>
    <form id="connect">
      <input id="url" placeholder="ws://127.0.0.1:7878/live-view" required />
      <input id="session" placeholder="Session ID" required />
      <input id="token" type="password" placeholder="Grant token" required />
      <button type="submit">Connect</button>
      <button id="take" type="button">Take control</button>
      <button id="hand-back" type="button">Hand back</button>
    </form>
    <p id="status"></p>
    <canvas id="view" width="1280" height="720"></canvas>
    <script>
      const canvas = document.getElementById("view");
      const ctx = canvas.getContext("2d");
      const status = document.getElementById("status");
      let ws = null;

      document.getElementById("connect").addEventListener("submit", (event) => {
        event.preventDefault();
        ws = new WebSocket(document.getElementById("url").value);
        ws.addEventListener("open", () => {
          ws.send(
            JSON.stringify({
              kind: "open",
              token: document.getElementById("token").value,
              session: document.getElementById("session").value,
              screen: {
                width: canvas.width,
                height: canvas.height,
                device_pixel_ratio: window.devicePixelRatio || 1,
              },
            }),
          );
        });
        ws.addEventListener("message", async (event) => {
          const msg = JSON.parse(event.data);
          if (msg.kind === "frame") {
            const img = new Image();
            img.onload = () => ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
            img.src = `data:image/jpeg;base64,${msg.data}`;
            ws.send(JSON.stringify({ kind: "acknowledge", frame: msg.frame }));
          } else {
            status.textContent = JSON.stringify(msg);
          }
        });
      });

      document.getElementById("take").addEventListener("click", () => {
        ws?.send(JSON.stringify({ kind: "control", act: "take" }));
      });
      document.getElementById("hand-back").addEventListener("click", () => {
        ws?.send(JSON.stringify({ kind: "control", act: "hand_back" }));
      });
    </script>
  </body>
</html>
```

## Attended Sessions: model isolation and limits

When a Session opens with `session.attended.enabled` set to `true`, a person can take control at any time through Live view or through the SDK operations `session.take_control` and `session.hand_back`.

- **Control operations stay off model surfaces:** `session.take_control` and `session.hand_back` are SDK-only and are absent from the CLI, MCP tool profiles, skills, Code mode, and Framework adapters. Sending them directly from a Client acting for a model (`mcp`, `worker`, `http_listener`, or a Framework adapter tool call) is refused with `permission_denied`.
- **No model observation while control is held:** While a person holds control of a Session, reads, snapshots, evaluations, and waits from any Client acting for a model wait until control is released (sending no CDP command while waiting), page and Session events during that interval are withheld from that Client, and the Run trace records the observation gap. `session.control` reports `acting` without naming the holder, and `session_control_held` omits the holder for Clients acting for a model.
- **No lending on an Attended Session:** `page.lend()` is refused on an Attended Session with `setting_not_applicable` naming `session.attended.enabled`, so no outside automation library attached over CDP can race the person.

### Known limits

Two limits remain by design:

1. **Physical input in a headful desktop window:** Keystrokes and pointer actions performed directly in a headful desktop browser window bypass Live view and cannot be observed by the engine.
2. **A program's own `evaluate`:** `page.evaluate` (and `locator.evaluateAll`) called from the program's own Connection keeps the read class so the program's own reads and callbacks do not stall while a person holds control. A Client acting for a model's `evaluate` still waits until control is released.
