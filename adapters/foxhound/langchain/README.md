# `@goodfetch/foxhound-langchain` & `goodfetch-foxhound-langchain`

Foxhound's LangChain and LangGraph framework adapters for TypeScript and Python (ADRs 0011, 0070, 0095 and 0099).

- **Default profile:** `"crawl"` (also supports `"data"` and all Collie profiles: `"browser"`, `"agent"`, `"run"`, `"code"`, `"full"`).
- **Peer dependency ranges:** TypeScript `@langchain/core: "^1.1.8"`, Python `langchain-core>=1.0.0,<2` (same peer range rule as Collie's LangChain adapters).
- **Usage:** `foxhoundTools(foxhound, { profile: "crawl" })` (TS) / `foxhound_tools(foxhound, profile="crawl")` (Python).
