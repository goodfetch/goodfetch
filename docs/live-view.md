---
title: Live view
description: Watch and take control of a headless Session using short-lived Live view grants and your own viewer page.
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
