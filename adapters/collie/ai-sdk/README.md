# `@goodfetch/collie-ai-sdk`

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This package is Collie's Framework adapter for the [Vercel AI SDK](https://ai-sdk.dev/) (ADRs 0011, 0070, 0095 and 0099).

```sh
npm install @goodfetch/collie @goodfetch/collie-ai-sdk
```

```ts
import { Collie } from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-ai-sdk";

await using collie = await Collie.connect();
const tools = collieTools(collie, { profile: "browser" });
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Peer range

- `ai`: `^7.0.0` (current major at first publish)

## Usage

```ts no_run
import { Collie } from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-ai-sdk";
import { generateText } from "ai";

await using collie = await Collie.connect();
const tools = collieTools(collie, { profile: "browser" });

const result = await generateText({
  model,
  tools,
  prompt: "Open https://example.com and read its title.",
});
```

### Profiles

`collieTools(connection, { profile })` accepts Collie's five MCP profiles (`"browser"` by default, `"agent"`, `"run"`, `"code"`, `"full"`). Only agent-surface operations are exposed; granting, person-only, and SDK-only operations (`page.lend`, `plugin.*`, `model.set_price`, `session.cookies`, `effect.*`, `live_view.*`, etc.) are never offered.
