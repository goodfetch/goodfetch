# A broad catalog of Sinks, each held to the delivery contract at the guarantee class a probe proves

Status: Amended

V1 ships first-party Sinks for about sixty destinations, in seven families:
- **Relational**: PostgreSQL, pgvector, Supabase, MySQL/MariaDB, SQL Server, SQLite.
- **Document and search**: MongoDB, Elasticsearch, OpenSearch, Redis.
- **Warehouses and lakes**: Snowflake, BigQuery, Redshift, ClickHouse, Databricks/Delta, Iceberg, DuckDB/MotherDuck.
- **Vector stores**: Qdrant, Pinecone, Weaviate, Milvus, Chroma, LanceDB.
- **Files and apps**: S3-compatible stores, GCS, Azure Blob, SFTP, FTP/FTPS, Google Drive, Google Sheets, Dropbox, OneDrive/SharePoint, Box, Airtable, Notion.
- **Queues and streams**: Kafka/Redpanda, SQS, Kinesis, Firehose, Pub/Sub, Service Bus, Event Hubs, RabbitMQ, NATS JetStream, Redis Streams.
- **Email and webhooks**: SMTP, SES, Resend, Postmark, SendGrid, Mailgun and signed webhooks.

> Note (2026-11-24, the Kept ready parity re-check, `.claude/handoff/ticket-merge-review-20261123/parity-recheck-sinks.md`): SNS leaves this catalog for ADR 0027's Notification channels (#3680, split from #1190). What changedetection.io publishes to an SNS topic, through Apprise, is an event, not a Dataset's Records.

Every Sink keeps ADR 0008's contract: a delivery ID and the run epoch on every write, and retries.

A destination's name does not fix what it can guarantee. AWS S3 and R2 have conditional writes while Backblaze B2 and Wasabi document none. MongoDB fences only on a replica set, and SQS dedups only for five minutes. So each Sink is **probed** when it is configured and again at run start, and it earns one of four **guarantee classes**:
- **Fenced**: the epoch check and the whole batch are atomic.
- **Record-fenced**: a stale epoch cannot overwrite a record but can add one.
- **Keyed**: a retry lands on the same key, sometimes only within a dedup window.
- **At-least-once**: the receiver dedups on the delivery ID.

A run can require a minimum class and is refused before it starts if a Sink cannot meet it. No surveyed product fences sink writes with a run epoch; the closest are Kafka transactions and Snowpipe Streaming channels, which fence a producer or channel but not a resumed run. Users' two most frequent complaints are silent failure and duplicates. Decided in [Export connectors and integrations catalog](https://github.com/goodfetch/goodfetch/issues/88).

Evidence: sinks, notifications and integrations research (`goodfetch/research`: `rnd/research/architecture-and-engines/crawl-and-storage/2026-10-11-sinks-integrations/README.md`), including delivery best practice (`goodfetch/research`: `rnd/research/architecture-and-engines/crawl-and-storage/2026-10-11-sinks-integrations/g-best-practice.md`) and 65 coded user pains (`goodfetch/research`: `rnd/research/architecture-and-engines/crawl-and-storage/2026-10-11-sinks-integrations/f-user-pains.md`).

## Considered Options

- **A small catalog plus community plugins** (Scrapy, Crawlee): rejected. V1 is complete scope, and the research shows Apify, Bright Data, Spider Cloud and Octoparse each ship destinations the others lack. Database sinks are rare among scrapers, which leaves them open for Goodfetch to cover.
- **Three classes, as ADR 0008 implied**: rejected. Elasticsearch, Qdrant and LanceDB reject a stale record but let a zombie insert new ones, which fits neither fenced nor keyed.
- **The class looked up from the protocol name**: rejected, because "S3-compatible" and "MongoDB" each cover deployments with different guarantees.
- **Every client compiled into the binary** (Vector, OpenTelemetry Collector): rejected. The AWS, Azure and Google SDKs, Kafka's C library and the database drivers would swell the binary and its notice inventory for everyone.
- **WASM components for third-party Sinks**: rejected for V1. No surveyed system uses WASM for output plugins, Vector removed its WASM transform in 2021, and a Postgres or Kafka sink would need `wasi:sockets`, whose Wasmtime defaults are documented inconsistently.
- **DuckDB only as a reader**, as ADR 0008 decided: reversed. DuckDB and MotherDuck are now Sinks, because the owner asked for every destination competitors ship (dlt and Airbyte write to them), and DuckDB is fenced with a fence table. DuckDB still reads run files and Parquet Exports directly, as ADR 0008 documents.
- **Append-only delivery deduplicated by delivery ID alone**: rejected. It stops retries from duplicating but not the same product scraped again, the most frequent duplicate complaint.

## Consequences

**Classes by destination.** Every row is the target class. A Sink claims it only once the conformance suite proves it, and until then reports the class the suite has proved so far. "Lab" marks a row whose fence recipe is an inference or untested in the research, and needs a lab proof before its suite is even written.

| Class | Destinations |
| --- | --- |
| Fenced | PostgreSQL, pgvector, Supabase direct, MySQL/MariaDB, SQL Server, SQLite on a local disk, MongoDB replica sets, DuckDB. Lab: Snowflake, BigQuery, Redshift, MotherDuck, Databricks (multi-statement transactions), Supabase through a fencing function, Kafka/Redpanda (one `transactional.id` kept across a run's epochs, so Kafka's own producer epoch fences the zombie), NATS JetStream (expected sequence), AWS S3, R2 (single-part writes; its multipart completion has no condition), GCS, Azure Blob, Dropbox, OneDrive/SharePoint and Box (their conditional writes are documented; using them as an epoch fence through a fence object is an inference), Iceberg (Goodfetch sends the REST catalog commit itself, because `iceberg-rust` re-asserts against a reloaded snapshot) |
| Record-fenced | Elasticsearch, OpenSearch, Qdrant, LanceDB, standalone MongoDB |
| Keyed | ClickHouse, Pinecone, Weaviate, Milvus, Chroma, SFTP, FTP, Google Drive, Airtable, SQS FIFO, Service Bus, RabbitMQ Streams, Redis keys and Redis Streams (a crash or failover can lose an acknowledged fence write), S3-compatibles without conditional writes, Resend |
| At-least-once | Webhooks, Google Sheets (a lab test may promote it to Keyed through developer metadata), Notion, SQS standard, Kinesis, Firehose, Pub/Sub, Event Hubs, RabbitMQ classic queues, SMTP, SES and Postmark |

**Reporting the class.** The class appears in `goodfetch sinks list`, in the run report and in the Console. When a retry falls outside a destination's dedup window, that delivery is reported as at-least-once.

> Amended by [ADR 0137](0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md): no Product carries a Console. The engine behaviour this ADR describes stands and the Console's part does not; a Client reaches it.

**Two modes.** A Sink takes Records mode (rows or messages, delivered while the run goes), Files mode, or both. In Files mode, Exports roll into numbered parts by count, size or time, and a final part is written at run end. Each part's key carries the delivery ID and the epoch.

**Write modes.** Every Sink that can supports these, keyed on user-declared fields:
- append
- upsert
- insert-only
- replace (written apart, then swapped in atomically)
- history (versions with valid-from and valid-to)

> Amended by [ADR 0103](0103-a-handler-pushes-records-staged-with-its-attempt-into-datasets-its-crawl-declares-and-a-reader-never-slows-the-crawl.md): the user-declared fields are the Sink's own `key`, or else the `key` of each Dataset it receives, which the crawl declares. The run's start refuses with `setting_invalid` a Sink in a keyed mode with no key of its own when any of its Datasets has none, and a Sink key naming a field that a schema of one of its Datasets does not require; a Record of a Dataset with no schema that reaches a keyed Sink without its key fields joins the Sink's dead letters. A Record is identified by its Dataset and its number, so record ranges and the order by record number are per Dataset. Sinks are configured as `sinks.<name>.*` settings on a connection or a crawl's Run, refused on a Label and when set on a Collie Run; a Sink inherited from the connection or from configuration is inactive for a Collie Run. A Collie engine refuses one given to a Run or a connection with `not_in_product` (ADR 0087), and leaves configuration's `sinks.*` to Foxhound.

The last record in a batch wins. "Only new or changed" delivers what change tracking reports against the Baseline. A record missing since the Baseline can be soft-deleted, by a complete run only (ADR 0036). The engine refuses a mode a destination cannot support. On Sheets and Notion, the engine does the lookup itself.

> Amendment (2026-12-13, [ADR 0139](0139-a-continuous-crawl-is-a-run-that-revisits-each-url-by-its-revisit-policy-reads-syndication-feeds-as-standing-sources-and-ends-only-when-told.md)): in a Continuous crawl, "only new or changed" compares by key within the Run, a `gone` URL soft-deletes its Records, Sinks are probed again periodically, and Files Sinks roll by size and age.

**Schema.** The declared schema comes first; otherwise it is inferred.
- **Columns:** only added. A conflicting value widens the column to its lossless supertype, or goes to a variant column `<field>__v_<type>`.
- **Contracts:** dlt-style, per Sink: `evolve` (the default), `freeze`, `discard_row` or `discard_value`.
- **Files mode:** every part carries the union of all fields seen so far.
- **Names:** normalized to snake_case, with collisions suffixed.
- **Nesting:** nested data keeps the destination's native JSON, VARIANT or STRUCT type, with a `flatten` option.
- **Changes:** each schema change emits an event.
- **System columns:** `_goodfetch_record_number`, `_goodfetch_delivery_id`, `_goodfetch_run_id`, `_goodfetch_run_epoch`, `_goodfetch_committed_at` and `_goodfetch_meta`. Write modes that need them add `_goodfetch_deleted`, `_goodfetch_valid_from` and `_goodfetch_valid_to`.
- **Delivery table:** each destination gets an `_goodfetch_deliveries` table holding the fence row and the delivery log.

> Note (agent decision, not read by the owner), 2026-11-27, [#1133](https://github.com/goodfetch/goodfetch/issues/1133): the SQLite Sink's rows also carry `_goodfetch_dataset` and, under every mode, `_goodfetch_key`, the JSON array of a Record's key values, which a keyed mode makes unique per Dataset under a partial index; `null` under `append`. `replace` writes a Run's Records apart, in `<target>__goodfetch_staging` keyed per Run, and swaps them into the target in one transaction at the end of a Run that finished, whatever its completeness; a table `_goodfetch_swaps` records each swap's Run and epoch, so a second finish swaps nothing and an older copy is fenced out. A failed swap is logged and the destination keeps what it held. `history` adds a version on every delivery and closes the current one at the new Record's commit time. Until dead letters land ([#1139](https://github.com/goodfetch/goodfetch/issues/1139)), a Record without its key fields fails a keyed Sink with `rejected_records`.
>
> Amendment (2026-12-21, code state from `e7f89da18d` / [#1139](https://github.com/goodfetch/goodfetch/issues/1139)): rejected-batch splitting and per-Sink dead-letter persistence (`crates/foxhound/goodfetch-sink/src/dead_letters.rs`) have landed.
>
> Amendment (2026-12-28): built-in SQL row-store Sinks (`sqlite`, `postgres`, `supabase`, `mysql`, `duckdb`) share one canonical 11-column schema, three metadata tables, per-Run `replace` staging isolation, scoped `history` takeover reopening with SCD Type 2 open-tombstone soft-deletes, and unified `probe` fencing; see [Row-store Sink schema, takeover and probe alignment (2026-12-28)](#row-store-sink-schema-takeover-and-probe-alignment-2026-12-28) below.

**Failure handling.**
- **Collection:** does not stop for a Sink unless the run opts in with `on_sink_failure: stop`. Each Sink keeps its own cursor.
- **Rejected Records:** a rejected batch is split recursively until the bad Records are isolated. They go to a per-Sink dead-letter list with the destination's reason and are retried on later runs. A value the engine had to null or truncate is recorded in `_goodfetch_meta`.
- **Delivery status:** `complete`, `complete with rejections`, `behind` or `failed`. Every failed page also emits an event.
- **Retry schedule:** the Standard Webhooks schedule (immediately, 5 s, 5 min, 30 min, 2 h, 5 h, 10 h, 14 h, 20 h, 24 h).
  - Only 408, 429 and 5xx responses are retried, and `Retry-After` is honoured.
  - A `410` pauses the Sink.
  - After three days of total failure the Sink pauses and sends a Notification, with another one on recovery.
- **After the run:** a Daemon keeps delivering a finished run's backlog. `goodfetch deliver` can redeliver a delivery, recover failures since a date, replay what was never attempted, or backfill any past run to any Sink.

**Throughput.**
- **Rate limiting:** each Sink ships a token bucket preset to its destination's published quotas, such as Sheets' 60 writes per minute per user and Airtable's 5 requests per second with 10 records each.
- **Batching:** batches are sized for each API, such as BigQuery's Storage Write API and Snowflake files of 100 to 250 MB.
- **Concurrency:** adaptive by default, as in Vector.
- **Quota exhaustion:** the Sink is reported as `behind`, not `failed`.
- **Size limits:** a hard size limit is warned at 80%, then spills into numbered tabs or files.

**Logging and metrics.** Every attempt is logged in the run file. The Console shows each Sink's deliveries as stages from received to delivered. Delivery metrics go to OpenTelemetry.

> Amended by [ADR 0137](0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md): no Product carries a Console, so what this says of the Console ends; the rest stands.

**How Sinks are built.**
- **In the binary:** Export formats, the object stores through `object_store`, SFTP/FTP, PostgreSQL, pgvector, Supabase, MySQL/MariaDB, SQLite, DuckDB, webhooks, SMTP and every Notification channel.
  > Amendment (2026-12-28): built-in object-store Sinks (`s3`, `gcs`, `azure_blob`) leave `object_store` for the shared `goodfetch-engine::object_storage` driver over `goodfetch-engine::http_client`; see [Object-store Sinks over the shared `http_client` driver (2026-12-28)](#object-store-sinks-over-the-shared-http_client-driver-2026-12-28) below.
- **As first-party sink processes:** every other Sink. They are written in Rust, speak the public sink protocol (the `sink.*` group of the plugin protocol, ADR 0033) over stdio JSON-RPC, are released at the engine's version, and are cached by digest like browsers (ADR 0024). Where the Rust client is weak, they call the destination's HTTP API: Snowflake's SQL API, Weaviate, Airtable, Box, Notion, Microsoft Graph.

**Third-party Sinks.** These come in three forms:
- an SDK handler function
  > Amended by [ADR 0104](0104-a-crawl-declares-its-hooks-per-stage-in-code-a-hook-returns-its-change-and-a-program-registers-its-own-plugins-by-name.md): a program registers its Sink on its connection by name (`connect({ sinks })`; in Rust, `ConnectOptions::sink(name)` and `gf.sink_requests(name)`), which is a Rust program's form too, a linked engine included. It serves the `sinks.<name>` entry of its name, and its own exception is `sink_handler_failed`, retried on ADR 0008's schedule.
- a sink process (a process Plugin, ADR 0033)
- a Rust trait implementation
  > Amended by [ADR 0104](0104-a-crawl-declares-its-hooks-per-stage-in-code-a-hook-returns-its-change-and-a-program-registers-its-own-plugins-by-name.md): not a form of the SDK API. A Rust program's own Sink is the SDK-handler form, with every engine; the Rust-trait form is the engine's seam for its built-ins.

They share one interface and one conformance suite, and earn the class they pass.

**Bridge Sinks.** Bridges run a user-chosen Airbyte destination image or Singer target, as a container image on a rootless runtime, at ADR 0033's `direct` level, each named by image digest in Operator policy. Goodfetch bundles none of them, because Airbyte connectors moved to ELv2 in July 2025 and several Singer targets are AGPL. The delivery ID is the primary key, and the probe reports the class. dlt is reached through a documented SDK handler.

**Vector stores.** The engine chunks and embeds through a Model provider (ADR 0012).
- Every embedding call goes through the Effect journal and counts against a currency Limit.
- A content-hash cache means a retry never pays twice.
- Chunk IDs are UUIDv5 of the delivery ID and chunk index.
- Provenance goes into chunk metadata.
- A run may supply its own vectors.

**Export formats.** JSON, JSONL, CSV, XLSX, XML and Parquet are joined by HTML table, RSS/Atom, Avro, Arrow IPC and Markdown, with gzip or zstd compression.

> Amended by [ADR 0119](0119-every-fetch-tier-decodes-a-crawls-document-as-the-browser-does-a-label-names-the-content-types-its-handler-takes-and-exports-are-utf-8.md): every text Export format is UTF-8, JSON and JSONL with no BOM and characters written as themselves, and CSV with a BOM only when `export.csv.bom` is on (off by default); values are written as decoded, never normalized or repaired.

**OAuth.** Tokens are Secret references obtained by a loopback `goodfetch auth <provider>` flow, or by service accounts.
- Refreshed and rotated tokens are written back to a writable Secret provider (keychain, encrypted file, vaults). With a read-only provider such as `env:`, they are kept in the run's encrypted state (ADR 0015) and the docs advise a writable provider for rotating tokens.
- The run-start probe checks every token and sends an `auth expired` Notification before collection.
- Bring-your-own OAuth clients come first, and the docs warn that Google expires refresh tokens after 7 days while an app is in testing.
- Goodfetch may also register its own Google app as an option. If it does, the app must be verified for production as a launch task and use the narrowest scopes, such as Drive's `drive.file`.

**Webhook payloads.** Webhook Sinks send record batches capped at 256 KB by default. A thin shape instead carries a record range and a fetch URL, and is the default for workflow-tool Integrations.

**Conformance.** One sink conformance suite covers:
- a crash in mid-delivery
- a retry whose write had already landed
- two run copies with different epochs
- order by record number
- an interrupted part file
- a schema change in mid-run

It runs on every pull request against emulators and containers: LocalStack or RustFS rather than the archived MinIO, Azurite, fake-gcs, Kafka, MongoDB, Elasticsearch. It runs nightly against real accounts, which the owner approves case by case, for Snowflake, BigQuery, Sheets, Drive, Pinecone and the other SaaS destinations.

## Batch replacement and missing Records (2026-12-12)

[#4869](https://github.com/goodfetch/goodfetch/issues/4869) supersedes the #1133 note permitting SQLite replacement regardless of Completeness. Bind the full selection and target version at preparation. Publish in one transaction only after a finished, complete Run with a non-rejected Verdict, a successful final commit and every required delivery accounted for without rejection. Require evidence that any declared useful minimum passed. A complete empty selection can qualify. Changes alone, staged rows or matching counts cannot establish completeness.

Check the expected target version atomically at publication, including delayed delivery and recovery. If B publishes while A waits, A reports a conflict and leaves B intact. Repeating A after a lost acknowledgement must recover its actual outcome without replacing a later publication. Preserve the existing Run fence, Dataset-scoped keys, Record commit times and per-delivery identity. The dated Receipt in [#4766](https://github.com/goodfetch/goodfetch/issues/4766) distinguishes staged, visible, withheld, conflicting, failed and unknown outcomes without adding a delivery guarantee.

Soft deletion in a batch crawl keeps its existing prerequisites. Also require proof of any declared minimum of useful documents. A definitive failure to fetch or parse an admitted sitemap or syndication source makes coverage incomplete even when sources overlap and the minimum passes. This prevents soft deletion and automatic Baseline selection. Keep the missing Records, counts and reason visible. Reevaluate at each actual ending. No implicit minimum or new general veto on a review reason follows. Ordinary deliveries and the Continuous crawl rule for a proven gone URL stay unchanged.

## Row-store Sink schema, takeover and probe alignment (2026-12-28)

Decided with the owner during the `RowStoreSink` grilling (2026-12-28), aligning all built-in SQL row-store Sinks (`sqlite`, `postgres`, `supabase`, `mysql`, `duckdb`) and the first-party MongoDB Sink under ADR 0129 while keeping ADR 0140 Shared path `F6` owned by `goodfetch-sink`'s delivery driver with all `F6` caps unchanged (`F6.opens == 0`, `F6.transactions == 1`, `F6.writer_reads == 0`, `F6.postgres_round_trips_per_batch <= 3`).

- **Canonical 11 system columns and 3 metadata tables (SQLite aligned):** every built-in SQL row-store Sink creates all 11 system columns unconditionally in the same canonical order (`_goodfetch_delivery_id`, `_goodfetch_dataset`, `_goodfetch_record_number`, `_goodfetch_run_id`, `_goodfetch_run_epoch`, `_goodfetch_committed_at`, `_goodfetch_meta`, `_goodfetch_key`, `_goodfetch_deleted` defaulting to false / `0` in SQLite `STRICT`, `_goodfetch_valid_from`, `_goodfetch_valid_to`), superseding the earlier conditional-column wording above and the 8-column SQLite drift from `#1133`; MySQL/MariaDB appends one dialect-internal indexing column (`_goodfetch_key_hash`) after them as specified below. Every built-in SQL row-store Sink also maintains the same three metadata tables: `_goodfetch_deliveries (target, run_id, run_epoch)` for the Run-level epoch fence, `_goodfetch_delivery_log (target, delivery_id, run_id, run_epoch, dataset, record_number)` for per-delivery idempotency and per-Dataset watermarks, and `_goodfetch_swaps (target, run_id, run_epoch)` for atomic replacement swap tracking.
- **Authoritative complete Record key identity (2026-12-28, Lot G2):** `RowStoreSink` (`row_store.rs`) owns the single authoritative complete-key identity across planning and persistence (`conflict_key_columns`, `plan_admitted_rows`, and a domain-tagged length-prefixed SHA-256 helper `conflict_key_digest` using tag `"gf-key-v1"` over `(dataset, key)` for `upsert`/`insert_only`/`history` and `(run_id, dataset, key)` for `replace` staging). No SQL dialect may enforce uniqueness over a truncated prefix of `_goodfetch_key`, `_goodfetch_dataset`, or `_goodfetch_run_id`.
  - **MySQL / MariaDB (`pre-release` schema replacement, portable across Oracle MySQL 8.0/8.4 and MariaDB 11):** stores `_goodfetch_key` and `_goodfetch_dataset` as `LONGTEXT` on data and staging tables, stores `_goodfetch_delivery_log.dataset` as `LONGTEXT` (keeping all 6 canonical columns with `INDEX idx_gf_log_run (target, run_id, run_epoch, record_number)`), and appends `_goodfetch_key_hash BINARY(32)` as a dialect-internal 12th column after `_goodfetch_valid_to` (`NULL` under `append`). Keyed uniqueness uses `UNIQUE KEY uq_gf_key (_goodfetch_key_hash)` on `upsert`/`insert_only` targets and `replace` staging (none on `replace` targets), while `history` uses non-unique `INDEX idx_gf_history (_goodfetch_key_hash, _goodfetch_valid_to)` with exact `_goodfetch_key_hash = ? AND _goodfetch_dataset = ? AND _goodfetch_key = ?` filters on close and takeover reopening. Data writes and `_goodfetch_delivery_log` admission replace `INSERT IGNORE` with strict `INSERT ... ON DUPLICATE KEY UPDATE` no-op semantics (`client_found_rows(false)` enforced on pool creation; `upsert` and `replace` also keep `_goodfetch_key` and `_goodfetch_deleted` synchronized on update), and `MySqlDialect` explicitly rejects `delivery_id` exceeding 512 characters (`FailureKind::RejectedRecords`) before writing so even non-strict MySQL servers never silently truncate. SQLite, PostgreSQL, and DuckDB retain their 11-column schema unchanged.
  - **PostgreSQL B-tree limit:** `map_postgres_error` maps `SQLSTATE 54000` (`PROGRAM_LIMIT_EXCEEDED`, raised when an indexed key exceeds PostgreSQL's ~2704-byte B-tree tuple limit) to `FailureKind::RejectedRecords` so oversized keys isolate to dead letters instead of retrying as `Unrecognized`, leaving PostgreSQL's 11-column schema and `F6.postgres_round_trips_per_batch <= 3` unchanged.
  - **Cross-engine parity:** `row_store_parity.rs` exercises distinct keys sharing >255-character and >512-character prefixes across `insert_only`, `upsert`, `replace` (concurrent multi-Run staging and swap), and `history` (chaining and takeover) on SQLite, DuckDB, PostgreSQL, MariaDB, and MongoDB, plus MariaDB checks for >191-character Dataset names, >512-character `delivery_id` refusal, `_goodfetch_key_hash` placement, and zero steady-state `Com_create_table`.
- **Per-Run `replace` staging isolation and implicit-commit DDL fencing:** `<target>__goodfetch_staging` keys staged entries by `(_goodfetch_run_id, _goodfetch_dataset, _goodfetch_key)` across every SQL row-store Sink (matching MongoDB), preventing concurrent Runs from overwriting each other before `finish`. Dialects whose DDL commits implicitly (such as MySQL/MariaDB `ALTER TABLE`) check the epoch fence before executing DDL on both `write` and `finish`, and cache table-readiness per connection/pool rather than re-running `CREATE TABLE IF NOT EXISTS` on every batch.
- **`history` takeover reopening and SCD Type 2 open-tombstone soft-deletes (SQL and MongoDB):** on an epoch takeover (`run_epoch > current`), removing stale versions of `(run_id, run_epoch < current)` captures only the deleted `(_goodfetch_dataset, _goodfetch_key)` pairs and, for each affected key with no remaining open version (`_goodfetch_valid_to IS NULL`), reopens its latest remaining version using the deterministic portable ordering `(_goodfetch_valid_to DESC, _goodfetch_valid_from DESC, _goodfetch_record_number DESC, _goodfetch_delivery_id DESC)` (also restoring `_goodfetch_open: true` on MongoDB). Keys untouched by the deleted epoch or holding an open version from another Run are never modified. Under `history`, soft deletion (`#1045`, `#1862`) closes the current version (`_goodfetch_valid_to = committed_at`) and inserts an open tombstone version (`_goodfetch_deleted = true`, `_goodfetch_valid_from = committed_at`, `_goodfetch_valid_to = NULL`), preserving the 11-column schema, preventing cross-Run resurrection on takeover, and allowing a takeover to undo a stale epoch's soft-delete. On standalone `Record-fenced` MongoDB (without multi-document transactions), affected `(dataset, key)` pairs are persisted on the `_goodfetch_deliveries` fence document (`history_reopen_pending` via `$addToSet`) before `delete_many` and cleared alongside `cleanup_pending_before_epoch` only after idempotent reopening completes.
- **Unified `probe` fencing and supersession:** an ad-hoc `sink.probe` outside any Run (`run_id` empty) checks reachability and Guarantee class read-only without mutating `_goodfetch_deliveries`. A Run-scoped `probe` (`run_id` non-empty) atomically checks and bumps the epoch fence on every built-in SQL row-store Sink and MongoDB so a resumed copy with zero new Records fences out older copies immediately. `Probe` surfaces `superseded_by` (with optional `superseded_run_epoch` on `SinkPluginProbeResult` in `goodfetch-protocol`) and `Driver::probe()` returns a typed `ProbeOutcome` (`Ready(GuaranteeClass)` | `Superseded { run_epoch }`) so a superseded Sink stops cleanly at probe time without recording a failure or emitting a failure Notification.
- **Boundary with `#4869`:** `RowStoreSink::finish` provides the single swap orchestration seam for SQL row-store Sinks; `#4869`'s completeness, Verdict, target-version conflict, and Receipt (`#4766`) rules remain owned by `#4869` (`#4888`–`#4890`).

## Object-store Sinks over the shared `http_client` driver (2026-12-28)

Decided with the owner during the Lot G1 grilling (`T16`/`B08`, 2026-12-28), amending the "How Sinks are built" line above while keeping ADR 0140 Shared path `F6` owned by `goodfetch-sink`'s delivery driver with all `F6` Cost contract caps unchanged (`F6.opens == 0`, `F6.transactions == 1`, `F6.writer_reads == 0`, `F6.postgres_round_trips_per_batch <= 3`).

- **Shared `goodfetch-engine::object_storage` driver replaces `object_store`:** `s3`, `gcs`, and `azure_blob` Files-mode Sinks drop the `object_store` crate and share one object-storage driver (`goodfetch-engine::object_storage`) with Checkpoint storage (`checkpoint_storage` becomes a thin facade over it). Extending the shared driver with `GET` returning `ETag`/generation metadata, conditional `PUT` (`If-None-Match` / `If-Match` on S3 and Azure Blob; `ifGenerationMatch` on the native GCS JSON API, degrading from `Fenced` to `Keyed` when a store reports conditional writes unsupported), and paginated prefix `LIST` gives object-store Sinks full `http_client` parity: `Gate::pass` DNS-rebinding pinning on every request, `network.resolve`, `tls.trusted_cas`, `tls.client_certificates`, RFC 8305 Happy Eyeballs (ADR 0118), structured XML/JSON status translation (ADR 0127) with no substring error matching, and zero implicit cloud IMDS/metadata probes when credentials are omitted (ADR 0043).
- **GCS authentication without new dependencies:** the shared driver supports both direct Bearer `access_token` and Google `service_account_key` JSON, signing RFC 7523 RS256 JWT assertions through `rustls`'s existing `ring` provider, exchanging them at `token_uri` through `goodfetch-engine::http_client` (under the same egress and TLS rules), and caching the issued access token for its lifetime.
- **Egress class, open-time fail-closed check, and `F6.opens == 0`:** built-in object-store Sinks run under `ConfiguredKind::Sink` (`OperatorConfigured` governed by `egress.no_private_endpoints` from every allowed layer, matching ADR 0017 and other built-in Sinks), while Checkpoint storage keeps `ConfiguredKind::CheckpointStorage` with its existing Run/Recipe `PageReachable` downgrade. Sink open resolves the concrete default or custom S3/GCS/Azure endpoint URL through the shared driver and judges it fail-closed before `probe()` (closing the `s3`/`gs`/`az` skip in `destination_uri.rs`). `EndpointSettings` pre-loads and caches `Trust` once when the Run or Sink opens rather than re-reading `tls.trusted_cas` files per HTTP request, preserving `F6.opens == 0`. `FileDestination` keeps its synchronous `block_on_current` bridge required by `Primitives` (refactoring `Primitives` to async stays outside this change). `object_store` is removed from `Cargo.toml` and `goodfetch-sink/Cargo.toml` while its defensive ban remains in `ci/deny/collie.toml`.

> Amendment (2026-12-13, [#4594](https://github.com/goodfetch/goodfetch/issues/4594)): the `rnd/research/` evidence files cited above moved to the private repository `goodfetch/research` at the same relative paths (without the `rnd/research/` prefix).
