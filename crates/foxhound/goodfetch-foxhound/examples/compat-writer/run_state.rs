//! Run state's writer for the Compatibility corpus (ADR 0066): runs fixed
//! scenarios against Foxhound's engine, whose run files hold every table
//! both Products' compositions add, over the in-memory network, on the test
//! `Clock` and a fixed `Entropy` seed, in a home of its own, its crawls
//! fetching a site served from memory on a forced `http` tier
//! (`support/site.rs`): under an
//! install Limit, whose Slices its run state journals, a tagged crawl of
//! six seeds, one with a Payload of a Label declared with its schema, beside
//! one declared without, one the Frontier answers `duplicate`,
//! one sent as a `POST` with a body under a declared key and one
//! `crawl.max_segment_repeats` refuses, with a Hook in code scoped to a
//! Label none of its requests has, which its run file keeps declared,
//! under a scope of every host
//! narrowed by an `include` and an `exclude` pattern and under a depth and
//! a request bound, and eleven more seeds on `list.test`, three pairs of
//! items with and without `ref`, three offsets of one listing and a guide
//! with and without its trailing slash, whose pages the writer's own
//! contribution hands the Frontier, which learns that `ref` has no effect,
//! ends a request of item 3 still pending then
//! and merges a seed it admits then, counts item 1's `rel=canonical`, reads
//! the cursor each page of the listing links until the third teaches it, and
//! learns the guide's trailing slash from its redirect until its two pages
//! differ and stop the rule, and a sitemap seed whose sitemap it reads as
//! listing an entry no rule matches and one the scope refuses, beside one
//! whose sitemap answered 404, whose handler enqueues a `forefront` request on another domain from the
//! first and pushes there a Record the engine rejects into its rejection table, pushes Records for its two Datasets, `pages` with a schema and
//! a key and `links` with neither, for the first, the `POST` and that request and
//! fails on the second, whose first byte never came, so its
//! domain still backs off when `run.finish` ends it, and whose last site
//! blocks its address, so its Session pool holds a Session retired by the
//! escalation, its position in the `egress.local_addresses` rotation and
//! the address block it blocked, and its domain's proxy tier; a code-free
//! crawl, whose extraction its run file keeps, of one seed
//! `crawl.max_segment_repeats` refuses, so it finishes at once, and one
//! declared as data, whose declaration its run file keeps, of that seed;
//! and a Run its program drives, under an Operator policy and with a setting that
//! weakens a guarantee, whose Key-value store keeps a cursor, a note in its
//! row and an archive over 1 MiB as a kept file, whose run
//! state holds its data key wrapped, and whose Effect journal holds an
//! Effect its program declared and closed, beside one left uncertain and
//! one a person reconciled, which the writer's own contribution records
//! since no window marks a send here, which `run.abort` stops; and a Run
//! bound to a
//! Browser host and holding to a Clean-up rules digest, started through a
//! contribution of the writer's own since no Client sets those yet, with a
//! warning and `nothingDone` its owners handed over, and three Sessions its
//! program opened, its default one open, another closed, with a proxy of
//! its own, and a third closed, on a Borrowed browser, its source sealed
//! (a fixed value of the sealed layout's shape), which that
//! contribution records since no browser runs here, and a Download's file
//! it keeps, which its Checkpoints carry, the robots.txt copies of two
//! origins its program's navigation read, one the site answered, one it
//! never did, whose Effect journal holds an order its program declared
//! and closed, beside an Effect left sent by a body no engine runs any
//! more, which that contribution records, whose program sets a progress
//! message, which `run.checkpoint` checkpoints and
//! `run.pause` pauses with a Checkpoint.
//! It writes each Run's file, as SQL text, into the folder given as the
//! only argument: `crawl.sql`, `code-free.sql`, `declared.sql`, `aborted.sql`,
//! `paused.sql` and `unclean.sql`, a Run at `off` whose writer then opens
//! its file again and ends as a crash ends it, without clearing its
//! "unclean" mark; and the
//! pause's real Checkpoint file, `checkpoint.sqlite`, as SQL text too,
//! `checkpoint.sql`, which alone holds the chunks of a kept file, with the
//! Checkpoint the pause reported, `checkpoint.json`, its location the file's name
//! (ADR 0066). `xtask compat write` runs it.
#![expect(
    clippy::disallowed_methods,
    reason = "a synchronous corpus writer that builds its runtime, writes files and runs on the test Clock (ADRs 0059 and 0066); its SQL statements are its own, on no Shared path (ADR 0140)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::robots_txt::Answer;
use goodfetch_engine::run_files::FileKind;
use goodfetch_engine::run_key::{self, StoredKey, Wrapped};
use goodfetch_engine::run_state::{Durability, RunState, RunStateOptions};
use goodfetch_engine::runs::{EndedBy, Start, Started};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Contribution, Dependencies, Engine, Handler, Identity,
};
use goodfetch_frontier::PageSeen;
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::checkpoint::RunBinding;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::home::{OPERATOR_POLICY_FILE, RUN_FILE, RUNS, per_major};
use goodfetch_protocol::run::{NothingDone, RedoneReport, RunId, RunKind, RunWarning, Tags};
use goodfetch_test_client::Hello;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::support::site;

/// How long the site takes to answer, on the paused clock, which passes
/// once the engine is idle: the crawl's pages arrive after `compat.learned`
/// taught the Frontier its own, so the lessons come in the scenario's order.
const SITE_LATENCY: Duration = Duration::from_secs(1);

/// What the Client asks, in order; each call waits for its reply.
fn scenario() -> Vec<Value> {
    // Every host a request of the crawls names, so that no name is looked
    // up: a lookup takes real time, which the paused clock does not keep.
    let (fetch, network) = goodfetch_memory_site::settings([
        "shop.test",
        "api.test",
        "guarded.test",
        "list.test",
        "maps.test",
        "outlet.test",
    ]);
    let call = |id: i64, method: &str, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    vec![
        call(
            0,
            "hello",
            Hello::needing(Product::Foxhound)
                .surface(Surface::Rust)
                .params(),
        ),
        call(
            10,
            "usage.set",
            json!({ "scope": "install", "usage_kind": "requests", "amount": 1_000 }),
        ),
        call(
            1,
            "crawl.start",
            json!({
                "run_id": "crawl",
                "tags": ["schedule:nightly"],
                "labels": {
                    "home": { "payload": { "type": ["object", "null"] } },
                    "product": {},
                    "guarded": {},
                    "listed": {},
                    "archived": {},
                },
                "datasets": [
                    {
                        "name": "pages",
                        "schema": {
                            "type": "object",
                            "required": ["url"],
                            "properties": { "url": { "type": "string" }, "title": { "type": "string" } },
                        },
                        "key": ["url"],
                    },
                    { "name": "links" },
                ],
                // A Hook in code its run file keeps declared, scoped to a
                // Label none of its requests has, so the engine never calls it.
                "hooks": [{ "name": "audit", "stage": "page_ready", "labels": ["archived"] }],
                "seeds": [
                    { "url": "https://shop.test/", "label": "home", "payload": { "depth": 0 } },
                    { "url": "https://shop.test/broken", "label": "product" },
                    { "url": "https://SHOP.test:443/", "label": "home" },
                    { "url": "https://api.test/search", "label": "home", "method": "POST", "body": "eyJwYWdlIjoxfQ==", "headers": { "X-Compat": "1" }, "secret_headers": { "Authorization": { "form": "value", "placeholder": "api_token", "prefix": "Bearer " } }, "key": "search-1" },
                    { "url": "https://guarded.test/", "label": "guarded" },
                    { "url": "https://shop.test/more/more/more/", "label": "home" },
                    { "url": "https://list.test/items?n=1", "label": "listed" },
                    { "url": "https://list.test/items?n=1&ref=a", "label": "listed" },
                    { "url": "https://list.test/items?n=2", "label": "listed" },
                    { "url": "https://list.test/items?n=2&ref=b", "label": "listed" },
                    { "url": "https://list.test/items?n=3", "label": "listed" },
                    { "url": "https://list.test/items?n=3&ref=c", "label": "listed" },
                    { "url": "https://list.test/rows?offset=0", "label": "listed" },
                    { "url": "https://list.test/rows?offset=20", "label": "listed" },
                    { "url": "https://list.test/rows?offset=40", "label": "listed" },
                    { "url": "https://shop.test/pages/1", "label": "home" },
                    { "url": "https://shop.test/pages/2", "label": "home" },
                    { "url": "https://list.test/guide", "label": "listed" },
                    { "url": "https://list.test/guide/", "label": "listed" },
                ],
                "settings": {
                    "crawl": {
                        "scope": { "strategy": "all", "include": ["**/sale"], "exclude": ["**/admin/**"] },
                        "max_depth": 3,
                        "max_requests": 100,
                        "path_budgets": [{ "pattern": "/pages/*", "max_requests": 1 }],
                        "yield": { "min_documents": 1 },
                    },
                    "egress": { "local_addresses": ["127.0.0.1"] },
                    "fetch": fetch,
                    "network": network,
                },
            }),
        ),
        call(15, "compat.learned", json!({ "run_id": "crawl" })),
        call(2, "run.finish", json!({ "run_id": "crawl" })),
        call(
            3,
            "run.start",
            json!({
                "run_id": "aborted",
                "tags": ["manual"],
                "settings": { "tls": { "accept_invalid_certs": { "intranet.test": null } } },
            }),
        ),
        call(
            11,
            "key_value_store.set",
            json!({ "run_id": "aborted", "key": "cursor", "value": { "page": 2, "seen": [1, null] } }),
        ),
        call(
            13,
            "key_value_store.set_bytes",
            json!({ "run_id": "aborted", "key": "note", "content": "aGk=", "content_type": "text/plain" }),
        ),
        // 1,048,578 zero bytes, a multiple of 3 just over 1 MiB, are this
        // Base64 with no padding: kept as a file the row references.
        call(
            14,
            "key_value_store.set_bytes",
            json!({ "run_id": "aborted", "key": "archive", "content": "A".repeat(1_398_104), "content_type": "application/octet-stream" }),
        ),
        call(12, "compat.keyed", json!({ "run_id": "aborted" })),
        // The Effect journal's Run secret, fixed, and an Effect left
        // uncertain and one a person reconciled, then an Effect its program
        // declares and closes, entry 3 since the journal holds two.
        call(18, "compat.effects", json!({ "run_id": "aborted" })),
        call(
            19,
            "effect.open",
            json!({ "run_id": "aborted", "key": "receipt", "repeatable": true }),
        ),
        call(
            20,
            "effect.close",
            json!({ "run_id": "aborted", "entry": "3", "outcome": { "ended": "returned", "output": { "order": "A-1" } } }),
        ),
        call(4, "run.abort", json!({ "run_id": "aborted" })),
        call(
            16,
            "crawl.start",
            json!({
                "run_id": "code-free",
                "seeds": [{ "url": "https://shop.test/more/more/more/", "label": "page" }],
                "extraction": { "formats": { "markdown": true }, "follow": "none" },
                "settings": { "fetch": fetch, "network": network },
            }),
        ),
        call(
            24,
            "crawl.start",
            json!({
                "run_id": "declared",
                "seeds": [{ "url": "https://shop.test/more/more/more/", "label": "page" }],
                "declaration": {
                    "labels": [{
                        "name": "page",
                        "follow": [{ "links": "a", "label": "page", "include": ["https://shop.test/**"] }],
                        "extract": [{
                            "dataset": "titles",
                            "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } },
                        }],
                    }],
                    "datasets": [{ "name": "titles" }],
                },
                "settings": { "fetch": fetch, "network": network },
            }),
        ),
        // A Run at `off`, whose file the writer reopens below.
        call(
            17,
            "run.start",
            json!({ "run_id": "unclean", "settings": { "run_state": { "durability": "off" } } }),
        ),
        call(5, "compat.bound", json!({})),
        // An Effect left sent by a body no engine runs any more, beside an
        // order its program declared and closed, entry 2 since the journal
        // holds one: a resume checks the order and reports the other as
        // uncertain (story 3-34).
        call(
            21,
            "compat.effects",
            json!({ "run_id": "paused", "sent": "label" }),
        ),
        call(
            22,
            "effect.open",
            json!({ "run_id": "paused", "key": "order" }),
        ),
        call(
            23,
            "effect.close",
            json!({ "run_id": "paused", "entry": "2", "outcome": { "ended": "returned", "output": { "order": "placed" } } }),
        ),
        call(
            6,
            "run.set_progress_message",
            json!({ "run_id": "paused", "message": "Waiting for the next page" }),
        ),
        call(7, "run.checkpoint", json!({ "run_id": "paused" })),
        call(8, "run.pause", json!({ "run_id": "paused" })),
    ]
}

/// The digest of the Clean-up rules the bound Run records.
const CLEAN_UP_DIGEST: &str = "6c8abc7a55f570dbb19512bdf4a9321337d1cb2c9b507c105b01b87fabbcc34b";

/// Starts the Run `paused`, bound to a Browser host and holding to
/// [`CLEAN_UP_DIGEST`], which no Client's call sets yet.
const BOUND: Operation = Operation {
    name: "compat.bound",
    description: "Starts a Run bound to a Browser host with a Clean-up rules digest.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

/// Stores a wrapped data key in a live Run's run state: one of the
/// layout's shape (version, nonce, 32 bytes and their tag), fixed, since a
/// real one is random and the set must be the same at each write.
const KEYED: Operation = Operation {
    name: "compat.keyed",
    description: "Stores a fixed wrapped data key in a Run's run state.",
    ..BOUND
};

async fn keyed(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default()).expect("a Run ID");
    let run = context.runs().live(run_id).await.expect("the Run is live");
    let stored = StoredKey {
        wrapped: Wrapped::from_bytes(
            std::iter::once(1_u8)
                .chain((0..72).map(|byte: u8| byte.wrapping_mul(37)))
                .collect(),
        ),
        key_reference: "secretfile:run-state-key".to_owned(),
    };
    run.state
        .write(move |connection| run_key::store(connection, &stored))
        .await
        .expect("the wrapped data key is kept");
    Ok(json!({ "keyed": true }))
}

/// Stores the Effect journal's Run secret in a live Run's run state, fixed,
/// since a real one is random and the set must be the same at each write,
/// and entries no call of a Client's leaves yet, since no window marks a
/// command sent here and no operation answers about an uncertain Effect:
/// with `sent`, one entry of that key whose first command went out and
/// whose body no engine runs any more; otherwise one left uncertain after
/// its first command went out, and one a person answered "it happened"
/// about (ADR 0106).
const EFFECTS: Operation = Operation {
    name: "compat.effects",
    description: "Stores a fixed Effect secret and a sent, or an uncertain and a reconciled, Effect.",
    ..BOUND
};

async fn effects(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default()).expect("a Run ID");
    let run = context.runs().live(run_id).await.expect("the Run is live");
    let secret: Vec<u8> = (0..32).map(|byte: u8| byte.wrapping_mul(53)).collect();
    let sent = params["sent"].as_str().map(str::to_owned);
    run.state
        .write(move |connection| {
            connection.execute("INSERT INTO effect_secret (id, secret) VALUES (1, ?1)", [secret])?;
            if let Some(key) = sent {
                connection.execute(
                    "INSERT INTO effect_journal (namespace, key, repeatable, state, first_command, since) \
                     VALUES ('', ?1, 0, 'sent', 'Input.dispatchMouseEvent', '2026-01-05T09:00:01Z')",
                    [key],
                )?;
                return Ok(());
            }
            connection.execute(
                "INSERT INTO effect_journal (namespace, key, repeatable, state, reason, first_command, since) \
                 VALUES ('', 'refund', 0, 'uncertain', 'interrupted', 'Input.dispatchMouseEvent', '2026-01-05T09:00:01Z')",
                [],
            )?;
            connection.execute(
                "INSERT INTO effect_journal (namespace, request_url, request_label, key, repeatable, state, reason, first_command, since, reconciled_by, reconciled_at) \
                 VALUES ('1', 'https://shop.test/item/1', 'item', 'payment', 0, 'reconciled', 'failed_after_send', 'Input.dispatchKeyEvent', '2026-01-05T09:00:02Z', 'ada', '2026-01-05T09:00:03Z')",
                [],
            )?;
            connection.execute(
                "INSERT INTO notification_deliveries (event_id, channel, state, attempt, run_epoch, next_attempt_at, failure) \
                 VALUES ('evt_compat_1', 'ops-webhook', 'waiting', 1, 1, 1767603605000, 'timeout')",
                [],
            )?;
            connection.execute(
                "INSERT OR REPLACE INTO run_plugins \
                 (name, form, kind, origin, digest, network_level, confinement, confinement_missing) \
                 VALUES ('pager', 'process', NULL, 'third_party', \
                 'sha256:0000000000000000000000000000000000000000000000000000000000000001', \
                 'direct', 'full', '[]')",
                [],
            )?;
            connection.execute(
                "INSERT OR REPLACE INTO run_plugins \
                 (name, form, kind, origin, digest, network_level, confinement, confinement_missing) \
                 VALUES ('inline-extract', 'sdk_handler', 'extract', NULL, NULL, \
                 'unconfined', 'unconfined', '[]')",
                [],
            )?;
            connection.execute(
                "INSERT OR REPLACE INTO warc_files (sequence, filename, committed_length) \
                 VALUES (1, 'compat-run-00001.warc.gz', 1024)",
                [],
            )?;
            connection.execute(
                "INSERT OR REPLACE INTO plugin_change_acceptances \
                 (run_epoch, plugin, previous_digest, new_digest, accepted_at) \
                 VALUES (2, 'pager', \
                 'sha256:0000000000000000000000000000000000000000000000000000000000000000', \
                 'sha256:0000000000000000000000000000000000000000000000000000000000000001', \
                 '2026-01-05T09:00:04Z')",
                [],
            )?;
            connection.execute(
                "INSERT OR REPLACE INTO record_drop_counts (dataset, reason, count) \
                 VALUES ('links', 'stale', 1)",
                [],
            )?;
            seed_batch_compat_rows(connection)?;
            connection.execute(
                "INSERT OR REPLACE INTO raw_cdp_attaches \
                 (attach_id, page_id, session_id, work_item_id, opened_at, cut_reason, cut_at) \
                 VALUES ('page-1.lend-1', 'page-1', 'session-1', 'work-1', \
                 '2026-01-05T09:00:01Z', 'closed', '2026-01-05T09:00:02Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("the Effect journal's entries are kept");
    Ok(json!({ "journaled": true }))
}

/// Inserts deterministic sample rows into `batch_meta`, `batch_positions`, and
/// `batch_deliveries` so `compat/run-state` covers every batch ledger column
/// (ADRs 0066 and 0103, spec #4753).
fn seed_batch_compat_rows(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT OR REPLACE INTO batch_meta \
         (id, owner_principal, owner_account_id, detached, default_label) \
         VALUES (1, 'os_user', 'acct_compat', 0, 'page')",
        [],
    )?;
    connection.execute(
        r#"INSERT OR REPLACE INTO batch_positions
           (position, input_url, correlation_json, crawl_request_id, duplicate_of_request_id,
            duplicate_proof_identity, refusal_reason, invalid_reason, latest_delivery_seq)
           VALUES
           (0, 'https://shop.test/', '{"kind":"admitted","crawl_request_id":"1"}', '1', NULL, NULL, NULL, NULL, 1),
           (1, 'https://SHOP.test:443/', '{"kind":"duplicate_of","original_crawl_request_id":"1","original_position":0,"proof":{"matched_identity":"https://shop.test/"}}', NULL, '1', 'https://shop.test/', NULL, NULL, 2),
           (2, 'https://shop.test/more/more/more/', '{"kind":"refused","reason":"max_segment_repeats"}', NULL, NULL, NULL, 'max_segment_repeats', NULL, 3),
           (3, 'not-a-url', '{"kind":"invalid_input","reason":"invalid URL"}', NULL, NULL, NULL, NULL, 'invalid URL', 4)"#,
        [],
    )?;
    connection.execute(
        r#"INSERT OR REPLACE INTO batch_deliveries
           (delivery_seq, position, crawl_request_id, outcome_position, kind,
            attempt_superseded, correlation_json, record_refs_json, chain_digest)
           VALUES
           (1, 0, '1', 1, 'outcome', 0, '{"kind":"admitted","crawl_request_id":"1"}', '[{"dataset":"pages","sequence":1}]', X'0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20'),
           (2, 1, '1', 1, 'outcome', 0, '{"kind":"duplicate_of","original_crawl_request_id":"1","original_position":0,"proof":{"matched_identity":"https://shop.test/"}}', '[{"dataset":"pages","sequence":1}]', X'2122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f40'),
           (3, 2, NULL, NULL, 'refused', 0, '{"kind":"refused","reason":"max_segment_repeats"}', '[]', X'4142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f60'),
           (4, 3, NULL, NULL, 'invalid_input', 0, '{"kind":"invalid_input","reason":"invalid URL"}', '[]', X'6162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f80')"#,
        [],
    )?;
    Ok(())
}

/// Hands the Frontier of a live crawl the pages of its `list.test/items`
/// seeds, as a fetch tier would once it fetched them, before the site
/// served from memory answers with pages that read the same way: item `n`'s page reads alike with or without
/// `ref`, so `ref` is learned to have no effect, which ends a request of
/// item 3 admitted pending just before, and a seed differing from
/// an admitted one only by `ref`, admitted in the same write so that no
/// attempt of the crawl's runs between, is merged. Each page of the
/// `list.test/rows` listing then links a cursor of its own, which the
/// third teaches.
const LEARNED: Operation = Operation {
    name: "compat.learned",
    description: "Hands a crawl's Frontier the pages of its `list.test/items` seeds.",
    ..BOUND
};

async fn learned(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default()).expect("a Run ID");
    let run = context.runs().live(run_id).await.expect("the Run is live");
    run.state
        .write(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, url FROM work_items WHERE url LIKE 'https://list.test/items%' ORDER BY position",
            )?;
            let pages = statement
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let get = HttpMethod::get();
            let invariants = goodfetch_frontier::Invariants::read(connection)?;
            let policy = goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str])
                .expect("every host is a policy");
            let pending = goodfetch_frontier::admit(
                connection,
                &invariants,
                &policy,
                goodfetch_frontier::Candidate::Seed {
                    url: "https://list.test/items?n=3&ref=d",
                    declared: goodfetch_frontier::Declared {
                        method: &get,
                        body: None,
                        key: None,
                        keeps_fragment: false,
                    },
                },
                |url| work_item(connection, url, "pending"),
            )?;
            assert!(
                matches!(pending, goodfetch_protocol::foxhound::frontier::Enqueued::Added { .. }),
                "the request the rule ends is admitted: {pending:?}"
            );
            for (crawl_request, url) in pages {
                let url = goodfetch_frontier::Url::parse(&url).expect("a seed's URL parses");
                let item = url
                    .query_pairs()
                    .find(|(name, _)| name == "n")
                    .map_or(0, |(_, value)| value.bytes().next().unwrap_or(0));
                // Item 1 names its `http` URL as its canonical, evidence
                // short of the `scheme` form.
                let canonical = (url.query() == Some("n=1"))
                    .then(|| goodfetch_frontier::Url::parse("http://list.test/items?n=1"))
                    .transpose()
                    .expect("a canonical parses");
                goodfetch_frontier::learn(
                    connection,
                    PageSeen {
                        crawl_request: &crawl_request,
                        url: &url,
                        method: &get,
                        body: None,
                        signature: [item; 32],
                        canonical: canonical.as_ref(),
                    },
                    &mut Ending,
&goodfetch_counted_work::CountedWork::default(),
                )?;
            }
            learn_guide(connection)?;
            let merged = goodfetch_frontier::admit(
                connection,
                &invariants,
                &policy,
                goodfetch_frontier::Candidate::Seed {
                    url: "https://list.test/items?n=1&ref=z",
                    declared: goodfetch_frontier::Declared {
                        method: &get,
                        body: None,
                        key: None,
                        keeps_fragment: false,
                    },
                },
                |_| Err(rusqlite::Error::InvalidQuery),
            )?;
            assert!(
                matches!(merged, goodfetch_protocol::foxhound::frontier::Enqueued::NotAdded { .. }),
                "the learned rule merges the seed"
            );
            link_cursors(connection, &invariants, &policy)?;
            read_sitemap(connection)?;
            read_syndication(connection)?;
            record_dead_letter(connection)
        })
        .await
        .expect("the pages are learned from");
    Ok(json!({ "learned": true }))
}

/// Records one dead-letter row, one Sink state row, and one Sink Notification
/// row on `crawl` so `compat/run-state` covers every column of
/// `sink_dead_letters`, `sink_state`, and `sink_notifications` (ADRs 0026 and
/// 0066).
fn record_dead_letter(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    let masks = goodfetch_engine::mask::Masks::new();
    goodfetch_sink::dead_letters::record(
        connection,
        &goodfetch_sink::dead_letters::DeadLetter {
            sink: "warehouse".to_owned(),
            delivery_id: goodfetch_sink::DeliveryId::new("crawl", "warehouse", "links", 1),
            run: goodfetch_sink::RunCopy {
                run_id: "crawl".to_owned(),
                run_epoch: 1,
            },
            dataset: "links".to_owned(),
            number: 1,
            committed_at: "2026-01-05T09:00:01Z".to_owned(),
            value: json!({ "href": "https://shop.test/broken" }),
            reason: "check constraint failed".to_owned(),
            attempts: 1,
        },
        &masks,
    )?;
    goodfetch_sink::report::record_state(
        connection,
        &goodfetch_sink::SinkStateRow {
            sink: "warehouse".to_owned(),
            guarantee_class: goodfetch_sink::GuaranteeClass::Fenced,
            status: goodfetch_protocol::foxhound::report::SinkStatus::CompleteWithRejections,
            paused_reason: Some(goodfetch_sink::PauseReason::ThreeDaysFailing),
            outside_dedup_window: 0,
            undeclared_datasets: Vec::new(),
        },
    )?;
    let source = goodfetch_sink::report::record_notification(
        connection,
        &goodfetch_sink::SinkNotification {
            sink: "warehouse".to_owned(),
            run_id: "crawl".to_owned(),
            event: goodfetch_sink::SinkNotificationEvent::Paused,
            reason: "three days failing".to_owned(),
            occurred_at: std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_767_603_601),
        },
        &masks,
    )?;
    let event = goodfetch_notification::dispatch::deterministic_event_id(
        "sink",
        &["crawl", "warehouse", &source.to_string()],
        "sink_paused",
    );
    connection.execute(
        "INSERT INTO notification_deliveries
         (event_id, channel, state, attempt, run_epoch, next_attempt_at, sink_owner, sink_notification_id)
         VALUES (?1, 'ops-webhook', 'waiting', 0, 1, 0, ?2, ?3)",
        (event.as_str(), [0x42_u8; 16], source),
    )?;
    Ok(())
}

/// Hands the Frontier the guide of `list.test`: it redirects to its slashed
/// URL, which teaches the trailing slash's form, and then both URLs serve
/// pages that differ, which stops it.
fn learn_guide(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    let get = HttpMethod::get();
    let mut statement = connection.prepare(
        "SELECT id, url FROM work_items WHERE url LIKE 'https://list.test/guide%' ORDER BY position",
    )?;
    let guides = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let urls: Vec<goodfetch_frontier::Url> = guides
        .iter()
        .map(|(_, url)| goodfetch_frontier::Url::parse(url).expect("a seed's URL parses"))
        .collect();
    goodfetch_frontier::learn_redirect(
        connection,
        goodfetch_frontier::Redirect {
            from: &urls[0],
            to: &urls[1],
            method: &get,
            body: None,
        },
        &mut Ending,
        &goodfetch_counted_work::CountedWork::default(),
    )?;
    for (index, ((crawl_request, _), url)) in guides.iter().zip(&urls).enumerate() {
        goodfetch_frontier::learn(
            connection,
            PageSeen {
                crawl_request,
                url,
                method: &get,
                body: None,
                signature: [u8::try_from(index).expect("two guides") + b'g'; 32],
                canonical: None,
            },
            &mut Ending,
            &goodfetch_counted_work::CountedWork::default(),
        )?;
    }
    Ok(())
}

/// Admits the link each page of the `list.test/rows` listing gives to the
/// rows after it by a cursor of its own, a token that ends as the scope's
/// `include` asks, which the third page's link teaches.
fn link_cursors(
    connection: &rusqlite::Connection,
    invariants: &goodfetch_frontier::Invariants,
    policy: &goodfetch_engine::egress::Policy,
) -> rusqlite::Result<()> {
    for (offset, after) in [(0, "r20"), (20, "r40"), (40, "r60")] {
        let page =
            goodfetch_frontier::Url::parse(&format!("https://list.test/rows?offset={offset}"))
                .expect("a listing's page parses");
        let cursor = goodfetch_frontier::admit(
            connection,
            invariants,
            policy,
            goodfetch_frontier::Candidate::Href {
                href: &format!("?after={after}/sale"),
                base: &page,
                encoding: goodfetch_frontier::Encoding::for_label(b"utf-8")
                    .expect("UTF-8 is an encoding"),
                keeps_fragment: false,
                from: &page,
                narrowing: goodfetch_frontier::Narrowing::none(),
                depth: 1,
            },
            |url| work_item(connection, url, "succeeded"),
        )?;
        assert!(
            matches!(
                cursor,
                goodfetch_protocol::foxhound::frontier::Enqueued::Added { .. }
            ),
            "the cursor link is admitted: {cursor:?}"
        );
    }
    Ok(())
}

/// Admits a sitemap seed on `maps.test` whose fetch already ended, since
/// no fetch tier runs over the in-memory network, and reads its sitemap as
/// listing `/about`, which its rule does not match (`no_rule`), and
/// `/books/1`, which the scope's `include` refuses (`out_of_scope`); and a
/// second seed whose sitemap answered 404, its fetch failed.
fn read_sitemap(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    use goodfetch_frontier::sitemap;
    use goodfetch_protocol::foxhound::crawl::{SitemapRule, SitemapSeed};
    use goodfetch_protocol::foxhound::frontier::Enqueued;
    use goodfetch_protocol::foxhound::outcomes::{AttemptError, Ending};

    let policy = goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str])
        .expect("every host is a policy");
    let seed = SitemapSeed {
        sitemap: "https://maps.test/sitemap.xml".to_owned(),
        rules: vec![SitemapRule {
            pattern: "**/books/*".into(),
            label: "home".to_owned(),
        }],
    };
    let invariants = goodfetch_frontier::Invariants::read(connection)?;
    let admit = |seed: &SitemapSeed, status: &str| {
        let answer = sitemap::admit_seed(connection, &invariants, &policy, seed, |url| {
            work_item(connection, url, status)
        })?;
        let Enqueued::Added { id, .. } = answer else {
            panic!("the sitemap seed is admitted: {answer:?}");
        };
        Ok::<String, rusqlite::Error>(id)
    };
    let id = admit(&seed, "succeeded")?;
    sitemap::read(
        connection,
        &invariants,
        &policy,
        &id,
        &sitemap::Document::Entries {
            entries: vec![
                sitemap::SitemapEntry::loc("/about"),
                sitemap::SitemapEntry::loc("/books/1"),
            ],
            is_news: true,
        },
        sitemap::ReadOptions::default(),
        &goodfetch_counted_work::CountedWork::default(),
        |_, _| Err(rusqlite::Error::InvalidQuery),
    )?;
    connection.execute(
        "UPDATE work_items SET initial_interval_ms = 3600000 WHERE id = ?1",
        [&id],
    )?;
    connection.execute(
        "INSERT OR REPLACE INTO rate_limit_retries (work_item, retried_from, recovery_attempt) VALUES (?1, 0, 2)",
        [&id],
    )?;
    goodfetch_dataset::acknowledge_sink(connection, "books", "warehouse", 1)?;
    goodfetch_frontier::VisitedStore::new(connection).stamp_unseen(1_767_603_600_000)?;
    let missing = SitemapSeed {
        sitemap: "https://maps.test/missing.xml".to_owned(),
        rules: seed.rules.clone(),
    };
    let id = admit(&missing, "failed")?;
    let mut details = serde_json::Map::new();
    details.insert("url".to_owned(), json!(missing.sitemap));
    details.insert("status".to_owned(), json!(404));
    sitemap::ended(
        connection,
        &id,
        &Ending::Failed {
            error: AttemptError {
                attempt: 1,
                code: "response_not_ok".to_owned(),
                message: format!(
                    "The sitemap {} answered 404, not a sitemap.",
                    missing.sitemap
                ),
                details,
            },
        },
    )
}

/// Admits one readable and one missing syndication seed so `syndication_sources`,
/// `syndication_entries` and `syndication_failures` carry scenario values.
fn read_syndication(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    use goodfetch_frontier::syndication::{self, FeedDocument};
    use goodfetch_protocol::foxhound::crawl::{SitemapRule, SyndicationSeed};
    use goodfetch_protocol::foxhound::frontier::Enqueued;
    use goodfetch_protocol::foxhound::outcomes::{AttemptError, Ending};

    let policy = goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str])
        .expect("every host is a policy");
    let invariants = goodfetch_frontier::Invariants::read(connection)?;
    let rules = vec![SitemapRule {
        pattern: "**/articles/*".into(),
        label: "home".to_owned(),
    }];
    let good = SyndicationSeed {
        syndication: "https://feeds.test/atom.xml".to_owned(),
        rules: rules.clone(),
    };
    let Enqueued::Added { id: good_id, .. } =
        syndication::admit_seed(connection, &invariants, &policy, &good, |url| {
            work_item(connection, url, "succeeded")
        })?
    else {
        panic!("syndication seed must be admitted");
    };
    let feed_document = FeedDocument {
        entries: vec![syndication::FeedEntry::link("/about")],
        ttl_minutes: Some(45),
        sy_update_period: Some(syndication::SyUpdatePeriod::Hourly),
        sy_update_frequency: Some(2),
        ..FeedDocument::default()
    };
    let read = syndication::read(
        connection,
        &invariants,
        &policy,
        &good_id,
        syndication::ReadInput {
            document: &feed_document,
            options: goodfetch_frontier::sitemap::ReadOptions::default(),
        },
        &goodfetch_counted_work::CountedWork::default(),
        |_, _| Err(rusqlite::Error::InvalidQuery),
    )?;
    let hub = goodfetch_frontier::Url::parse("https://hub.test/subscribe").expect("public hub");
    read.record_poll(connection, &good_id, Some(900_000), Some(&hub))?;
    let bad = SyndicationSeed {
        syndication: "https://feeds.test/missing.xml".to_owned(),
        rules,
    };
    let Enqueued::Added { id: bad_id, .. } =
        syndication::admit_seed(connection, &invariants, &policy, &bad, |url| {
            work_item(connection, url, "failed")
        })?
    else {
        panic!("missing syndication seed must be admitted");
    };
    let details = serde_json::Map::from_iter([
        ("url".to_owned(), json!(bad.syndication)),
        ("status".to_owned(), json!(404)),
    ]);
    syndication::ended(
        connection,
        &bad_id,
        &Ending::Failed {
            error: AttemptError {
                attempt: 1,
                code: "response_not_ok".to_owned(),
                message: format!("The syndication feed {} answered 404.", bad.syndication),
                details,
            },
        },
    )
}

/// Adds the work item of `url`, already `status`, as the writer's own
/// admissions do where no fetch tier runs: at the position after every one
/// the run file holds or an attempt's staged enqueue reserved, as the
/// crawl's own adds take theirs. Answers its ID.
fn work_item(
    connection: &rusqlite::Connection,
    url: &goodfetch_frontier::Url,
    status: &str,
) -> rusqlite::Result<String> {
    connection.query_row(
        "INSERT INTO work_items
             (id, position, url, method, label, depth, status, attempts, retried_from, lease_epoch, domain_key, priority)
         SELECT CAST(next AS TEXT), next, ?1, 'GET', '', 0, ?2, 1, 0, 1, ?3, 0
         FROM (SELECT max(
             (SELECT coalesce(max(position), 0) FROM work_items),
             (SELECT coalesce(max(reserved), 0) FROM work_item_positions)
         ) + 1 AS next)
         RETURNING id",
        [url.as_str(), status, url.host_str().unwrap_or_default()],
        |row| row.get(0),
    )
}

/// The writer's side of a rule learned later: of the requests the rule
/// shows to be one page, it ends each still pending, `skipped`, as the
/// crawl ends them. The one rule it stops had ended none, so it has none
/// to give back.
struct Ending;

impl goodfetch_frontier::EndMerged for Ending {
    fn end_merged(
        &mut self,
        connection: &rusqlite::Connection,
        crawl_requests: &std::collections::BTreeSet<String>,
    ) -> rusqlite::Result<Vec<goodfetch_frontier::Ended>> {
        let mut ended = Vec::new();
        for crawl_request in crawl_requests {
            let url = connection
                .query_row(
                    "UPDATE work_items SET status = 'skipped'
                     WHERE id = ?1 AND status = 'pending' RETURNING url",
                    [crawl_request],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })?;
            ended.extend(url.map(|url| goodfetch_frontier::Ended {
                crawl_request: crawl_request.clone(),
                url,
            }));
        }
        Ok(ended)
    }

    fn give_back(
        &mut self,
        _: &rusqlite::Connection,
        _: &[String],
    ) -> rusqlite::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

fn bound() -> Contribution {
    Contribution::new("compat-run-state")
        .with_handler(Handler::new(&KEYED, keyed))
        .with_handler(Handler::new(&EFFECTS, effects))
        .with_handler(Handler::new(&LEARNED, learned))
        .with_handler(Handler::new(&BOUND, bind))
}

/// Inserts the deterministic sample rows kept in the paused Run's state.
fn seed_paused_rows(
    connection: &rusqlite::Connection,
    sealed_source: &[u8],
    sealed_state: &[u8],
) -> rusqlite::Result<()> {
    connection
        .execute(
            r#"INSERT INTO page_sessions (position, is_default, closed, settings, identity_seed, source, state) VALUES (1, 1, 0, '{}', 6178731391398722387, NULL, NULL), (2, 0, 1, '{"filter_lists.ads":false,"proxy.server":"http://proxy.example:3128","proxy.username":"user","proxy.password":"env:PROXY_PASSWORD"}', -2937466112876520115, NULL, ?2), (3, 0, 1, '{}', 4417291851073961183, ?1, NULL)"#,
            rusqlite::params![sealed_source, sealed_state],
        )
        .map(drop)?;
    // What a Label learned on a domain (#926): a split Label, one segment on
    // `http`, one still sampled.
    connection
        .execute(
            r#"INSERT INTO tier_choices (label, domain_key, unit) VALUES ('home', 'shop.test', '{"kind":"split","segments":[{"name":"products","matched":3,"tier":"http"},{"name":"blog","matched":0,"tier":"browser"},{"name":"mixed","matched":1,"tier":null}],"since":1790000000000}')"#,
            [],
        )
        .map(drop)?;
    // A recorded response kept in the run file until the Run ends (ADR 0105, issue 800).
    connection
        .execute(
            r#"INSERT INTO recorded_responses (recorded_at, method, url, request_headers, request_body, status, response_headers, response_body, truncated) VALUES ('2026-01-05T09:00:00Z', 'GET', 'https://shop.test/', '[["accept","text/html"]]', X'', 200, '[["content-type","text/html"]]', X'3c68313e6f6b3c2f68313e', 0)"#,
            [],
        )
        .map(drop)?;
    // A request added through a link its served document's markup hides (#1153).
    goodfetch_frontier::trap_links::suspect(
        connection,
        None,
        "2",
        goodfetch_frontier::trap_links::Mark::Hidden,
    )?;
    // A scheduled revisit row for a Continuous crawl (#1839), plus sample
    // `<lastmod>` trust and open-claim rows (#1855).
    goodfetch_frontier::revisit::upsert(connection, &sample_revisit())?;
    goodfetch_frontier::lastmod_trust::open_claim(
        connection,
        "1",
        "shop.test",
        "shop.test",
        goodfetch_frontier::lastmod_trust::ClaimKind::Lastmod,
        1_790_000_010_000,
    )?;
    goodfetch_frontier::lastmod_trust::judge_visit(
        connection,
        "1",
        "shop.test",
        "shop.test",
        true,
        true,
        goodfetch_frontier::lastmod_trust::TrustThresholds::default(),
    )?;
    goodfetch_frontier::lastmod_trust::open_claim(
        connection,
        "2",
        "shop.test",
        "shop.test",
        goodfetch_frontier::lastmod_trust::ClaimKind::Lastmod,
        1_790_000_020_000,
    )
}

/// Starts the Run `paused` as [`BOUND`] says, with what its owners and its
/// program left in it.
async fn bind(_: Value, context: CallContext) -> Result<Value, CallError> {
    let started = context
        .runs()
        .start(Start {
            run_id: Some(RunId::parse("paused").expect("a Run ID")),
            tags: Tags::default(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Finish,
            initialize: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: Some(RunBinding::BrowserHost {
                browser_host: "laptop".to_owned(),
            }),
            clean_up_digest: Some(CLEAN_UP_DIGEST.to_owned()),
            checkpoint_interval: None,
            timeout: None,
            settings: None,
            detached: false,
        })
        .await
        .map_err(goodfetch_engine::run::start_error)?;
    if let Started::New(run) = started {
        let warning = RunWarning {
            code: "storage_low".to_owned(),
            message: "The run folder's filesystem met the `low` storage level.".to_owned(),
            sessions: vec!["laptop".to_owned()],
            folder: Some("runs/paused".to_owned()),
            path: None,
            details: None,
        };
        let warnings = &run.warnings;
        warnings.warn(warning).await.expect("the warning is kept");
        let file_warning = RunWarning {
            code: "file_write_failed".to_owned(),
            message: "The Response recording replaced `recording.warc`, but synchronizing its folder failed.".to_owned(),
            sessions: Vec::new(),
            folder: None,
            path: Some("recording.warc".to_owned()),
            details: Some(
                serde_json::json!({
                    "reason": "permission_denied",
                    "os_code": "EACCES",
                    "path": "recording.warc",
                    "side": "program",
                    "replaced": true,
                    "durability": "uncertain",
                })
                .as_object()
                .cloned()
                .expect("object"),
            ),
        };
        warnings
            .warn(file_warning)
            .await
            .expect("the file warning is kept");
        warnings
            .nothing_done(NothingDone::NothingPending)
            .await
            .expect("`nothingDone` is kept");
        warnings
            .record_redone(RedoneReport {
                attempts: 1,
                batch_writes: 2,
            })
            .await
            .expect("`redone` is kept");
        run.charging
            .charge_part("proxy_bytes", "datacenter", 4_096, None)
            .await
            .expect("the proxy bytes are counted");
        write_partitioned_crawl_membership(&run.state).await;
        write_paused_challenge_learned_step(&run.state).await;
        write_paused_clean_up_switch(
            &run.state,
            std::time::SystemTime::from(context.engine().clock().timestamp()),
        )
        .await;
        write_paused_robots_txt(&run.own_robots_txt).await;
        // Keep one `KeyValue` file in `run_files` so the `run_files` table
        // remains covered without colliding with `run_downloads` position 1.
        run.files
            .keep_file(
                FileKind::KeyValue,
                "large-kv-entry".to_owned(),
                std::io::Cursor::new(b"key-value-kept-payload\n".to_vec()),
            )
            .await
            .expect("the KeyValue file is kept");
        // Seed `books.csv` as `run_downloads` position 1 (`paused.download-1`)
        // alongside failed rows covering both `download_failed` and
        // `file_write_failed` with `(failure_io_reason, failure_os_code)` so
        // the run-state and checkpoint compatibility corpora cover every
        // Download ledger column without a dual-table position-1 collision
        // (ADRs 0066, 0085 and 0116; #3288).
        let completed_dl = run
            .files
            .begin_download(
                Some("paused.page-1".to_owned()),
                "https://shop.test/books.csv".to_owned(),
                "books.csv".to_owned(),
            )
            .await
            .expect("completed download begins");
        run.files
            .complete_download_from_reader(
                completed_dl,
                std::io::Cursor::new(b"title,price\nDune,9.99\n".to_vec()),
            )
            .await
            .expect("completed download is kept");
        let failed_dl = run
            .files
            .begin_download(
                Some("paused.page-1".to_owned()),
                "https://shop.test/broken.bin".to_owned(),
                "broken.bin".to_owned(),
            )
            .await
            .expect("failed download begins");
        run.files
            .fail_download(
                failed_dl,
                "download_failed",
                "the browser cancelled or failed the download".to_owned(),
            )
            .await
            .expect("failed download is recorded");
        let storage_failed_dl = run
            .files
            .begin_download(
                Some("paused.page-1".to_owned()),
                "https://shop.test/full.bin".to_owned(),
                "full.bin".to_owned(),
            )
            .await
            .expect("storage-failed download begins");
        run.files
            .fail_download_with_io(
                storage_failed_dl,
                "file_write_failed",
                "could not keep the download in the Run's folder: No space left on device"
                    .to_owned(),
                Some("storage_full"),
                Some("ENOSPC"),
            )
            .await
            .expect("storage-failed download is recorded");
        // Fixed blobs of the sealed layout's shape (version, nonce, payload
        // and tag) on closed rows so no resume opens them.
        let sealed_source = sealed_fixture(90, 53);
        let sealed_state = sealed_fixture(64, 71);
        run.state
            .write(move |connection| seed_paused_rows(connection, &sealed_source, &sealed_state))
            .await
            .expect(
                "the Sessions, a tier choice, a suspected trap link and a revisit row are kept",
            );
    }
    Ok(json!({ "run_id": "paused" }))
}

/// Deterministic bytes of the sealed-column layout (version byte `1`, 24-byte
/// nonce, `payload` bytes, and 16-byte tag), used on closed Session rows so
/// every `compat write` produces identical bytes.
fn sealed_fixture(payload: u8, multiplier: u8) -> Vec<u8> {
    std::iter::once(1_u8)
        .chain((0..24 + payload + 16).map(|byte| byte.wrapping_mul(multiplier)))
        .collect()
}

/// Records a `partitioned_crawl_membership` row and a `partition_domain_state`
/// row so the run-state and checkpoint compatibility corpora cover both
/// (ADRs 0054 and 0066).
async fn write_partitioned_crawl_membership(state: &RunState) {
    state
        .write(|connection| {
            let crawl_id = RunId::parse("partitioned-1").expect("valid RunId");
            let map = goodfetch_partitioned_crawl::rendezvous::PartitionMap::new(
                1,
                vec![goodfetch_partitioned_crawl::rendezvous::PartitionSlot {
                    partition: 0,
                    member: "member-a".to_owned(),
                    run_id: RunId::parse("paused").expect("valid RunId"),
                    peer_address: "127.0.0.1:9443".to_owned(),
                }],
            );
            goodfetch_partitioned_crawl::store::write_partition_membership(
                connection, &crawl_id, 0, &map,
            )?;
            goodfetch_partitioned_crawl::handoff::attach_domain_state(
                connection,
                "shop.test",
                "wall_allowance",
                &json!({ "refetch_stopped": true }),
            )
        })
        .await
        .expect("partitioned_crawl_membership and partition_domain_state are recorded");
}

/// Records a per-domain learned Challenge step in the paused Run so the
/// run-state and checkpoint compatibility corpora cover `challenge_learned_steps`
/// (ADRs 0004, 0035 and 0066; #1071).
async fn write_paused_challenge_learned_step(state: &RunState) {
    state
        .write(|connection| {
            connection
                .execute(
                    "INSERT INTO challenge_learned_steps (domain_key, step) VALUES (?1, ?2)",
                    rusqlite::params![
                        "shop.test",
                        goodfetch_protocol::page::challenge::ChallengeStep::TimedWait.as_str(),
                    ],
                )
                .map(drop)
        })
        .await
        .expect("challenge_learned_steps row is recorded");
}

/// Records a Clean-up rules switch on the paused Run (ADR 0139).
async fn write_paused_clean_up_switch(state: &RunState, switched_at: std::time::SystemTime) {
    let published_at = switched_at - Duration::from_hours(1);
    state
        .write(move |connection| {
            let switch = goodfetch_protocol::clean_up_rules::CleanUpRulesSwitch {
                from_version:
                    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_owned(),
                to_version: CLEAN_UP_DIGEST.to_owned(),
                published_at,
                switched_at,
            };
            goodfetch_engine::run_state::run_row::set_clean_up_version(
                connection,
                &switch.to_version,
                switch.published_at,
            )?;
            goodfetch_engine::run_state::run_row::record_clean_up_switch(connection, &switch)
        })
        .await
        .expect("the clean-up rules switch is kept");
}

/// Records two origins' robots.txt copies in the paused Run (ADR 0098):
/// one answered by the site and one unreachable.
async fn write_paused_robots_txt(own_robots_txt: &goodfetch_engine::robots_txt::OwnCopies) {
    for (location, answer) in [
        (
            "https://shop.test/robots.txt",
            Answer::Response {
                status: 200,
                body: b"User-agent: *\nDisallow: /cart/\n".to_vec(),
            },
        ),
        (
            "https://down.test/robots.txt",
            Answer::Unreachable(
                "the navigation to https://down.test/robots.txt failed: net::ERR_CONNECTION_REFUSED"
                    .to_owned(),
            ),
        ),
    ] {
        let location = url::Url::parse(location).expect("a robots.txt URL");
        own_robots_txt
            .copy_or_fetch(&location, async { Ok(answer) })
            .await
            .expect("the copy is read");
    }
}

fn sample_revisit() -> goodfetch_frontier::revisit::RevisitRow {
    goodfetch_frontier::revisit::RevisitRow {
        work_item: "1".to_owned(),
        identity: "https://shop.test/".to_owned(),
        domain_key: "shop.test".to_owned(),
        next_visit_at: Some(1_790_000_060_000),
        interval_ms: Some(60_000),
        last_fetched_at: Some(1_790_000_000_000),
        last_changed_at: Some(1_790_000_000_000),
        signature: Some("sha256:0000".to_owned()),
        etag: Some("\"v1\"".to_owned()),
        last_modified: Some("Mon, 05 Jan 2026 09:00:00 GMT".to_owned()),
        visits: 1,
        changes: 1,
        consecutive_gone: 0,
        last_tier: Some("http".to_owned()),
        at_min_floor: false,
        floor_at_ms: Some(1_790_000_030_000),
    }
}

/// The handler's enqueue, from the home page's attempt, of a request that
/// goes ahead of its domain's pending ones, on a domain of its own so the
/// home page's domain still waits when `run.finish` ends the crawl. It is
/// sent once `compat.learned`'s write committed, so the crawl's writes
/// interleave alike at every write, however soon the attempt starts.
fn enqueue(request: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": "enqueue",
        "method": "crawl_request.enqueue",
        "params": {
            "run_id": request["params"]["run_id"],
            "crawl_request_id": request["params"]["crawl_request"]["id"],
            "lease_epoch": request["params"]["lease_epoch"],
            "url": "https://outlet.test/sale",
            "label": "home",
            "forefront": true,
        },
    })
}

/// The handler's push, from the home page's attempt, of a `pages` Record
/// without its `url`, which the engine's check rejects, so its rejection
/// enters `pages`' rejection table with the attempt.
fn reject(request: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": "reject",
        "method": "crawl_request.push",
        "params": {
            "run_id": request["params"]["run_id"],
            "crawl_request_id": request["params"]["crawl_request"]["id"],
            "lease_epoch": request["params"]["lease_epoch"],
            "dataset": "pages",
            "records": [{ "title": "No address" }],
        },
    })
}

/// A `crawl_request.push` call from `request`'s attempt for `dataset` with
/// `record`, under JSON-RPC id `id`.
fn push_record(request: &Value, id: &str, dataset: &str, record: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "crawl_request.push",
        "params": {
            "run_id": request["params"]["run_id"],
            "crawl_request_id": request["params"]["crawl_request"]["id"],
            "lease_epoch": request["params"]["lease_epoch"],
            "dataset": dataset,
            "records": [record],
        },
    })
}

/// Which of a `"home"` request's two Records is currently in flight.
enum PushStage {
    Pages,
    Links,
}

/// An in-flight `"home"` handler request pushing its `pages` and `links`
/// Records before answering `{}`.
struct HomePush {
    request: Value,
    stage: PushStage,
}

/// Starts pushing `pages` and `links` for a `"home"` handler request and
/// tracks it in `pushing` under its `pages` push id.
fn start_home_pushes(pushing: &mut BTreeMap<String, HomePush>, request: Value) -> Value {
    let handle_id = &request["id"];
    let push_id = format!("push-pages-{handle_id}");
    let message = push_record(
        &request,
        &push_id,
        "pages",
        &json!({ "url": "https://shop.test/", "title": "Shop" }),
    );
    pushing.insert(
        push_id,
        HomePush {
            request,
            stage: PushStage::Pages,
        },
    );
    message
}

/// What a `"home"` attempt sends after `received`, the reply to its enqueue,
/// rejected push, or `pages`/`links` push: the next step in sequence, ending
/// with its empty answer; `None` for any other message.
fn after_home_step(
    enqueuing: &mut Option<Value>,
    pushing: &mut BTreeMap<String, HomePush>,
    received: &Value,
) -> Result<Option<Value>, String> {
    if let Some(request) = enqueuing.as_ref() {
        if received["id"] == "enqueue" {
            if received["result"]["kind"] != "added" {
                return Err(format!("the enqueue failed: {received}"));
            }
            return Ok(Some(reject(request)));
        }
        if received["id"] == "reject" {
            if received["error"]["data"]["code"] != "record_invalid" {
                return Err(format!("the push was not rejected: {received}"));
            }
            let request = enqueuing
                .take()
                .ok_or_else(|| "missing enqueuing request".to_owned())?;
            return Ok(Some(start_home_pushes(pushing, request)));
        }
    }
    if let Some(id) = received["id"].as_str()
        && let Some(pending) = pushing.remove(id)
    {
        if received.get("result").is_none() {
            return Err(format!("the home push {id} failed: {received}"));
        }
        return match pending.stage {
            PushStage::Pages => {
                let handle_id = &pending.request["id"];
                let links_id = format!("push-links-{handle_id}");
                let message = push_record(
                    &pending.request,
                    &links_id,
                    "links",
                    &json!({ "href": "https://shop.test/broken" }),
                );
                pushing.insert(
                    links_id,
                    HomePush {
                        request: pending.request,
                        stage: PushStage::Links,
                    },
                );
                Ok(Some(message))
            }
            PushStage::Links => Ok(Some(handle(&pending.request))),
        };
    }
    Ok(None)
}

/// The handler's answer to one handler request.
fn handle(request: &Value) -> Value {
    let id = &request["id"];
    if request["params"]["crawl_request"]["label"] == "guarded" {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32003,
                "message": "the site asked for a challenge",
                "data": { "code": "blocked", "retryable": false, "cause": "challenge" },
            },
        })
    } else if request["params"]["crawl_request"]["label"] == "home" {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {},
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32005,
                "message": "no first byte",
                "data": {
                    "code": "deadline_exceeded",
                    "retryable": false,
                    "limit": { "key": "timeout.first_byte", "value": 30_000, "layer": "default" },
                    "elapsed": 30_000,
                    "waited_for": "first_byte",
                },
            },
        })
    }
}

fn dependencies(home: &Path) -> Dependencies {
    Dependencies {
        environment: std::collections::BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        // 2026-01-05T09:00:00Z, test support's `START_TIME`.
        clock: Clock::paused(UNIX_EPOCH + Duration::from_hours(491_001)),
        entropy: Entropy::seeded(0),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

fn line(message: &Value) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

/// Opens the run file at `path` at `off` again and ends its writer without
/// its clean stop, as a crash ends it: the file keeps its "unclean" mark
/// (ADR 0138).
async fn leave_unclean(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let options = RunStateOptions {
        durability: Durability::OFF,
        ..RunStateOptions::default()
    };
    let writer = RunState::open(path.to_owned(), &options, Vec::new(), 1, &owner).await?;
    writer
        .write(|connection| {
            goodfetch_engine::run_trace::index::write_run_end_index(
                connection,
                &[],
                goodfetch_protocol::run_trace::TraceKeep::WhenNeeded,
                Some(&goodfetch_protocol::run_trace::NoTraceMark {
                    mark: "no_trace".to_owned(),
                    reason: "storage_critical".to_owned(),
                    folder: Some("runs/unclean/trace".to_owned()),
                    stopped_at: Some("2026-01-01T00:00:00Z".to_owned()),
                }),
            )
        })
        .await?;
    drop(writer);
    owner.wait().await;
    Ok(())
}

/// Writes each Run's file in `runs`, as SQL text, into `folder`.
fn dump_run_files(runs: &Path, folder: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for run_id in [
        "crawl",
        "code-free",
        "declared",
        "aborted",
        "paused",
        "unclean",
    ] {
        let connection = rusqlite::Connection::open(runs.join(run_id).join(RUN_FILE))?;
        std::fs::write(
            folder.join(format!("{run_id}.sql")),
            goodfetch_test_support::sql_dump(&connection)?,
        )?;
    }
    Ok(())
}

/// The engine's fetch tiers, serving the Memory site of [`site::page`]
/// [`SITE_LATENCY`] after each request.
fn tiers() -> goodfetch_fetch_tier::FetchTiers {
    goodfetch_memory_site::MemorySite::new(site::page)
        .with_latency(SITE_LATENCY)
        .tiers()
}

/// Drives `scenario()` against the attached engine over `dialer`, returning
/// the final response (`run.pause`).
async fn run_scenario(
    dialer: transport::InMemoryDialer,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (reader, mut writer) = dialer.connect().await?.split();
    let mut messages = BufReader::new(reader).lines();
    let mut last = Value::Null;
    let mut enqueuing = None;
    let mut pushing = BTreeMap::new();
    // The home page's handler request, held until `compat.learned`
    // answered.
    let mut home = None;
    let mut learned = false;
    for message in scenario() {
        writer.write_all(&line(&message)?).await?;
        loop {
            let received: Value = serde_json::from_str(
                &messages
                    .next_line()
                    .await?
                    .ok_or("the engine closed early")?,
            )?;
            if received["method"] == "crawl_request.handle" {
                if received["params"]["crawl_request"]["url"] == "https://shop.test/" {
                    if learned {
                        writer.write_all(&line(&enqueue(&received))?).await?;
                        enqueuing = Some(received);
                    } else {
                        home = Some(received);
                    }
                } else if received["params"]["crawl_request"]["label"] == "home" {
                    let push = start_home_pushes(&mut pushing, received);
                    writer.write_all(&line(&push)?).await?;
                } else {
                    writer.write_all(&line(&handle(&received))?).await?;
                }
            } else if let Some(next) = after_home_step(&mut enqueuing, &mut pushing, &received)? {
                writer.write_all(&line(&next)?).await?;
            } else if received["id"] == message["id"] {
                if received.get("error").is_some() {
                    return Err(format!("the scenario failed: {received}").into());
                }
                learned |= message["method"] == "compat.learned";
                if learned && let Some(request) = home.take() {
                    writer.write_all(&line(&enqueue(&request))?).await?;
                    enqueuing = Some(request);
                }
                last = received;
                break;
            }
        }
    }
    writer.shutdown().await?;
    while messages.next_line().await?.is_some() {}
    Ok(last)
}

pub(crate) fn run(output_dir: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let folder = output_dir;
    let version = ProductVersion::parse("0.0.0")?;
    let identity = Identity {
        product: Product::Foxhound,
        product_version: version.clone(),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers()).with(bound());
    let engine = Engine::new(identity, &composition)?;
    let home = tempfile::tempdir()?;
    // The folder of the engine's own pinned version, not of the workspace's.
    let engine_folder = per_major(home.path(), &version);
    std::fs::create_dir_all(&engine_folder)?;
    std::fs::write(
        engine_folder.join(OPERATOR_POLICY_FILE),
        "version = \"0.1\"\n",
    )?;
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()?;
    let paused = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (served, talked) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies(home.path())),
            run_scenario(dialer)
        );
        served?;
        talked
    })?;
    let runs = engine_folder.join(RUNS);
    runtime.block_on(leave_unclean(&runs.join("unclean").join(RUN_FILE)))?;
    dump_run_files(&runs, &folder)?;
    std::fs::copy(
        runs.join("paused").join("checkpoint.sqlite"),
        folder.join("checkpoint.sqlite"),
    )?;
    let checkpointed = rusqlite::Connection::open(runs.join("paused").join("checkpoint.sqlite"))?;
    std::fs::write(
        folder.join("checkpoint.sql"),
        goodfetch_test_support::sql_dump(&checkpointed)?,
    )?;
    let mut checkpoint = paused["result"]["checkpoint"].clone();
    checkpoint["location"] = json!("checkpoint.sqlite");
    let mut text = serde_json::to_string_pretty(&checkpoint)?;
    text.push('\n');
    std::fs::write(folder.join("checkpoint.json"), text)?;
    Ok(())
}
