# `@goodfetch/collie-mastra`

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. This package is Collie's Mastra Framework adapter (ADRs 0011, 0070, 0095 and 0099).

Projects Collie's canonical MCP tool profiles (`browser`, `agent`, `run`, `code`, `full`) onto Mastra `createTool()` definitions backed by `@goodfetch/collie`.

```sh
npm install @goodfetch/collie @goodfetch/collie-mastra
```

```ts
import { Collie } from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-mastra";

await using collie = await Collie.connect();
const tools = collieTools(collie, { profile: "browser" });
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Peer range

- `@mastra/core`: `^1.0.0` (current major at first publish)

## Usage

```ts no_run
import { Collie } from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-mastra";
import { Agent } from "@mastra/core/agent";

await using collie = await Collie.connect();
const tools = collieTools(collie, { profile: "browser" });

const agent = new Agent({
  id: "collie-browser",
  name: "Collie browser agent",
  instructions: "Use the Collie tools to browse and read pages.",
  model,
  tools,
});
```
