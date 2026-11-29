# Goodfetch Collie LangChain and LangGraph adapters

Goodfetch Collie is the Product that drives one browser page at a time: the CDP driver and its guard, the page API, AI actions, and Extraction from the page it is on. These Framework adapters project Collie's MCP tool profiles onto LangChain tools used by both LangChain and LangGraph in TypeScript (`@goodfetch/collie-langchain`) and Python (`goodfetch-collie-langchain`) (ADRs 0011, 0070, 0095 and 0099).

```sh
npm install @goodfetch/collie @goodfetch/collie-langchain
uv add goodfetch-collie goodfetch-collie-langchain
```

Read [Goodfetch Collie's docs](https://goodfetch.dev/docs/collie/), or [choose between Goodfetch Collie and Goodfetch Foxhound](https://goodfetch.dev/docs/).

## Peer range

- TypeScript (`@goodfetch/collie-langchain`): `@langchain/core`: `^1.1.8` (current major at first publish)
- Python (`goodfetch-collie-langchain`): `langchain-core>=1.0.0,<2` (current major at first publish)

## TypeScript

```ts
import { Collie } from "@goodfetch/collie";
import { collieTools } from "@goodfetch/collie-langchain";

await using collie = await Collie.connect();
const tools = collieTools(collie, { profile: "browser" });
```

## Python

```python
from goodfetch_collie import Collie
from goodfetch_collie_langchain import collie_tools

with Collie.connect() as collie:
    tools = collie_tools(collie, profile="browser")
```
