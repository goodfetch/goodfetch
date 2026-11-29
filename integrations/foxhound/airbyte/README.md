# `source-goodfetch-foxhound`

Airbyte Connector Builder source for Goodfetch Foxhound Datasets (ADRs 0027, 0070 and 0095).

- **Config:** `url` (Daemon HTTP listener base URL), `token` (secret Bearer token), `run_id` and `datasets` (plus optional `page_size`, 1..=1000).
- **Streams:** one stream per named Dataset, incremental by `number` (`from = state + 1`, `to = from + page_size - 1`, paged by `next`).
- **Records:** flattened `DatasetRecord` objects preserving `number`, `request_id`, `url`, `committed_at`, and `provenance` alongside top-level fields from `value`.
- **Reaches:** `GET /v1/runs/<run>/datasets/<dataset>/records?from=<n>&to=<m>` on a Foxhound Daemon with `http_listener.enabled = true`.
