# `@goodfetch/foxhound-mastra`

Foxhound's Mastra framework adapter (ADRs 0011, 0070, 0095 and 0099).

- **Default profile:** `"crawl"` (also supports `"data"` and all Collie profiles: `"browser"`, `"agent"`, `"run"`, `"code"`, `"full"`).
- **Peer dependency range:** `@mastra/core: "^1.0.0"` (same peer range rule as `@goodfetch/collie-mastra`).
- **Usage:** `foxhoundTools(foxhound, { profile: "crawl" })` returns a Mastra tool map using Foxhound's canonical MCP projection names, descriptions, input schemas, and error outputs.
