# `@goodfetch/foxhound-ai-sdk`

Foxhound's Vercel AI SDK framework adapter (ADRs 0011, 0070, 0095 and 0099).

- **Default profile:** `"crawl"` (also supports `"data"` and all Collie profiles: `"browser"`, `"agent"`, `"run"`, `"code"`, `"full"`).
- **Peer dependency range:** `ai: "^7.0.0"` (same peer range rule as `@goodfetch/collie-ai-sdk`).
- **Usage:** `foxhoundTools(foxhound, { profile: "crawl" })` returns a map of Vercel AI SDK `tool()` objects using Foxhound's canonical MCP projection names, descriptions, input schemas, and `error-json` error outputs.
