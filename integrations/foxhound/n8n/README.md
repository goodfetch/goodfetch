# `@goodfetch/n8n-nodes-foxhound`

Verified n8n community node for Goodfetch Foxhound (ADRs 0027, 0070, 0090, 0095).

## Reachability

- **Local Daemon**: Works directly with self-hosted n8n when the Foxhound Daemon's HTTP listener (`goodfetch-foxhound daemon`, `http_listener.enabled`) is on loopback or a reachable private address (`http://127.0.0.1:7801`).
- **Exposed Daemon**: Works with both self-hosted n8n and n8n Cloud when the Foxhound Daemon is exposed over TLS with a Bearer token (ADRs 0017, 0049).
- **Tunnel**: Works with n8n Cloud when a tunnel exposes the Daemon's HTTP listener over HTTPS with a Bearer token.
- **Goodfetch Cloud**: Not reachable yet: Goodfetch Cloud has no Foxhound listener for workflow tools.

Each call announces Product `foxhound` in `hello` (the `Goodfetch-Product` header), so pointed at a Collie engine it fails with `not_in_product` before any action runs (ADRs 0087, 0095).

## Actions and Triggers

- `start-recipe` (`recipe.start`, detached)
- `start-catalog-run` (`catalog_run.start`, detached; a code-free crawl with `kind: crawl`)
- `get-run-report` (`run.report`)
- `get-run-progress` (`run.progress`)
- `start-crawl` (`recipe.start` of a Recipe whose manifest names Foxhound, detached)
- `get-records` (`dataset.page` over an inclusive range `from`..`to`: at most 1,000 Records per answer, with `next`, the first number not returned, or `null`)
- `export-dataset` (`run.export`: all 12 Export formats and optional `none`/`gzip`/`zstd` compression, answering the Export's ID, format, Record count, size and SHA-256)
- `notification` trigger (`notification.subscribe` / `notification.unsubscribe` with Standard Webhooks `v1`/`v2a` verification and single-delivery deduplication by `event_id`; Collie's events and Foxhound's `records_changed`, `sink_behind`, `sink_failed`, `sink_paused`, `sink_recovered`, `dataset_schema_changed` and `sink_auth_expired`)
- `new-records` trigger (static webhook receiver for thin webhook Sink `records.available` deliveries carrying `{ type, run_id, dataset, from, to, count, fetch_url }` with zero Records; verifies Standard Webhooks `v1`/`v2a` signatures fail-closed, deduplicates on `(run_id, dataset, from)` across Run resumes, and changes no engine configuration)

## Verified-Node Constraints

This package has zero runtime dependencies and does not access `process.env`, the filesystem, or Node.js built-in modules.
