# @goodfetch/collie-live-view

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This package publishes `<goodfetch-live-view>`, the web component for embedding a Session's Live view on your own page using a short-lived grant (ADRs 0031, 0090, 0095 and 0149).

```sh
npm install @goodfetch/collie-live-view
```

Mint a short-lived grant from your backend for the origin serving your page, then pass `url`, `session`, and `token` to `<goodfetch-live-view>`:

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
strictEqual(grant.sessionId.length > 0, true);

await session.revokeLiveView(grant.id);
await run.finish();
await collie.close();
```

In your HTML page served from `http://127.0.0.1:4321`, import `@goodfetch/collie-live-view` and listen for `goodfetch-connection`, `goodfetch-control`, and `goodfetch-session` events. While in control, the component forwards pointer, wheel, layout-aware keyboard (`code` and `key`), IME composition, and touch input, offers a pop-up keyboard field for phones, and reserves `Ctrl+Alt+Shift` (`Control+Option+Shift` on macOS) pressed and released alone to open the component's menu and move focus out of the remote page. A complete standalone page lives in `sample/index.html`.

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).
