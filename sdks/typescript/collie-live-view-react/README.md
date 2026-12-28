# @goodfetch/collie-live-view-react

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This package publishes `<GoodfetchLiveView>`, the React wrapper around `<goodfetch-live-view>` (ADRs 0031, 0090, 0095 and 0149).

```sh
npm install @goodfetch/collie-live-view-react
```

Mint a short-lived grant for the origin serving your React application and pass `url`, `session`, and `token` with `onConnection`, `onControl`, and `onSession` handlers:

```ts
import { strictEqual } from "node:assert";
import { createElement } from "react";
import { Collie } from "@goodfetch/collie";
import { GoodfetchLiveView } from "@goodfetch/collie-live-view-react";

const collie = await Collie.connect();
const run = await collie.start();
const session = await run.newSession();
const grant = await session.grantLiveView("control", 60_000, {
  origins: ["http://127.0.0.1:4321"],
});

const element = createElement(GoodfetchLiveView, {
  url: grant.url,
  session: grant.sessionId,
  token: grant.token,
  onConnection: () => {},
  onControl: () => {},
  onSession: () => {},
});

strictEqual(element.type, GoodfetchLiveView);

await session.revokeLiveView(grant.id);
await run.finish();
await collie.close();
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).
