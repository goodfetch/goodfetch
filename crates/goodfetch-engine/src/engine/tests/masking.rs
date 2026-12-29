//! Masking through the engine's public interface over the in-memory network
//! (spec #564's protocol seam; ADRs 0014, 0016 and 0092): the value of a
//! credential setting a Run resolved, here its key-encryption key named by
//! `run_state.key_reference`, is masked as `%run_state.key_reference%` in
//! every message a Client receives (call results, events and `$/log`
//! lines), in what run state and the Run index keep (its warnings and
//! progress message) and in the Run trace, raw and in every encoding. A
//! test operation stands for a page whose text reflects the value: it
//! logs that text, hands it over as a warning, writes it into the Run
//! trace and returns it. With `security.redaction` off, the value stays in
//! the Run trace alone.

use std::ffi::OsString;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_protocol::run::{RunId, RunKind, RunWarning, StartInput};
use goodfetch_test_support::{Canaries, Output, SecretKind, TestEnv};
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt as _;

use super::{Client, attached_with, dependencies, engine_with};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Dependencies;
use crate::log::LogEvents;
use crate::run_trace::RequestLog;
use crate::runs::{EndedBy, Start, StartError, Started};

/// The variable the Run's key-encryption key is read from.
const KEY_VARIABLE: &str = "GF_TEST_RUN_KEY";

/// A key-encryption key no canary holds, for the positive control.
const UNPLANTED_KEY: &str = "a key-encryption key no canary holds";

/// Logs, warns, traces and returns a text, as a page reflecting it would.
const REFLECT: Operation = Operation {
    name: "test.reflect",
    description: "Logs a text, hands it over as a warning, writes it into the Run trace and returns it.",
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

async fn reflect(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let text = params["text"].as_str().unwrap().to_owned();
    let run = context.runs().live(run_id).await.unwrap();
    tracing::info!(text = %text, "the page said {text}");
    run.warnings
        .warn(RunWarning {
            code: "page_said".to_owned(),
            message: text.clone(),
            sessions: Vec::new(),
            folder: None,
            path: None,
            details: None,
        })
        .await
        .unwrap();
    RequestLog::new(&run.trace)
        .record(&PAGE_REQUEST_FAILED, &json!({ "url": text }))
        .await
        .unwrap();
    Ok(json!({ "text": text }))
}

/// A text holding `value` raw, URL-encoded with `%20` and with `+`, as the
/// password of a Basic `Authorization` header, in base64url and in hex;
/// its message carries it JSON-escaped.
fn reflecting(value: &str) -> String {
    let percent: String = value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect();
    format!(
        "raw {value} | url {percent} | form {} | Authorization: Basic {} | b64url {} | hex {} {}",
        percent.replace("%20", "+"),
        data_encoding::BASE64.encode(format!("user:{value}").as_bytes()),
        data_encoding::BASE64URL.encode(value.as_bytes()),
        data_encoding::HEXLOWER.encode(value.as_bytes()),
        data_encoding::HEXUPPER.encode(value.as_bytes()),
    )
}

/// `env`'s dependencies, whose environment holds the Run's key, a canary,
/// which the user configuration names by reference.
#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Goodfetch home's user configuration itself"
)]
fn keyed(env: &TestEnv, key: &str) -> Dependencies {
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        format!(
            "version = \"0.1\"\n\n[settings]\nrun_state.key_reference = \"env:{KEY_VARIABLE}\"\n"
        ),
    )
    .unwrap();
    Dependencies {
        environment: [(OsString::from(KEY_VARIABLE), OsString::from(key))].into(),
        ..dependencies(env)
    }
}

/// Every message the Client received while a Run of `settings` started,
/// reflected `text` and finished, its `hello` asking for `info` log lines.
fn reflected(env: &TestEnv, key: &str, settings: &Value, text: &str) -> Vec<Value> {
    let log_events = LogEvents::new();
    let subscriber = tracing_subscriber::registry().with(log_events.layer());
    let engine = engine_with(
        Product::Collie,
        Some(Contribution::new("test-reflect").with_handler(Handler::new(&REFLECT, reflect))),
    )
    .with_log_events(log_events);
    let calls = [
        (
            "run.start",
            json!({ "run_id": "masked", "settings": settings }),
        ),
        ("events.subscribe", json!({})),
        ("test.reflect", json!({ "run_id": "masked", "text": text })),
        (
            "run.set_progress_message",
            json!({ "run_id": "masked", "message": text }),
        ),
        ("run.finish", json!({ "run_id": "masked" })),
    ];
    tracing::subscriber::with_default(subscriber, || {
        attached_with(
            &engine,
            || keyed(env, key),
            |mut client: Client| async move {
                let mut received = Vec::new();
                client
                    .send(&[json!({
                        "jsonrpc": "2.0", "id": 0, "method": "hello",
                        "params": {
                            "protocol_version": "0.1", "surface": "sdk_typescript",
                            "needs": "collie", "product_version": "1.4.0", "log_level": "info",
                        },
                    })])
                    .await;
                for (id, (method, params)) in (1_i64..).zip(calls) {
                    client
                        .send(&[json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })])
                        .await;
                    if method == "events.subscribe" {
                        client
                            .send(&[json!({ "jsonrpc": "2.0", "method": "$/credit", "params": { "id": id, "credits": 64 } })])
                            .await;
                        continue;
                    }
                    loop {
                        let message = client.next().await.expect("the engine replies");
                        let replied = message["id"] == json!(id);
                        received.push(message);
                        if replied {
                            break;
                        }
                    }
                }
                client.close().await;
                while let Some(message) = client.next().await {
                    received.push(message);
                }
                received
            },
        )
    })
}

/// Each leak of `canaries` in `received` and in every file of `env`'s
/// folder, as the canary and the output it is in.
fn leaks(canaries: &Canaries, env: &TestEnv, received: &[Value]) -> Vec<String> {
    let received = serde_json::to_vec(received).unwrap();
    let mut leaks: Vec<String> = canaries
        .leaks(&[
            Output::Bytes {
                name: "received",
                bytes: &received,
            },
            Output::Path(env.folder()),
        ])
        .unwrap()
        .into_iter()
        .map(|hit| format!("{:?} in {}", hit.encoding, relative(env, &hit.output)))
        .collect();
    leaks.sort();
    leaks.dedup();
    leaks
}

/// `output` from the test's folder, with `/` between its names on every OS.
fn relative(env: &TestEnv, output: &str) -> String {
    output
        .strip_prefix(&env.folder().display().to_string())
        .unwrap_or(output)
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// Covers: `story:4-56`, `setting:run_state.key_reference`
#[test]
fn a_resolved_credential_is_masked_as_its_key_in_every_message_run_state_and_the_run_trace() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();

    let received = reflected(&env, &key, &json!({}), &reflecting(&key));

    let mut masked: Vec<&str> = received
        .iter()
        .filter(|message| {
            message
                .to_string()
                .contains("raw %run_state.key_reference% |")
        })
        .map(|message| {
            message["method"]
                .as_str()
                .or_else(|| message["result"].get("text").map(|_| "result"))
                .or_else(|| message["result"].get("warnings").map(|_| "report"))
                .or_else(|| message["result"].get("message").map(|_| "progress"))
                .unwrap_or("other")
        })
        .collect();
    masked.sort_unstable();
    masked.dedup();
    assert_eq!(
        (leaks(&canaries, &env, &received), masked),
        (
            Vec::<String>::new(),
            vec!["$/events", "$/log", "progress", "report", "result"]
        )
    );
}

/// Covers: `story:4-76`, `setting:security.redaction`
#[test]
fn with_redaction_off_a_resolved_credential_stays_only_in_the_run_trace() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();

    let received = reflected(
        &env,
        &key,
        &json!({ "security": { "redaction": false } }),
        &reflecting(&key),
    );

    let in_the_trace: Vec<String> = leaks(&canaries, &env, &received)
        .into_iter()
        .map(|leak| leak.split(" in ").nth(1).unwrap_or_default().to_owned())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let weakened: Vec<&Value> = received
        .iter()
        .filter_map(|message| message["result"]["weakened"].as_array())
        .flatten()
        .map(|weakened| &weakened["key"])
        .collect();
    assert_eq!(
        (in_the_trace, weakened),
        (
            vec!["/home/1/runs/masked/trace/requests.jsonl".to_owned()],
            vec![&json!("security.redaction")]
        )
    );
}

/// The positive control of the searches above (spec #564): the same Run
/// reflects the canary, but resolves another key-encryption key, so no
/// `Mask` knows the canary, and the same search finds it in every output
/// the Run wrote it to. A search that finds nothing then proves what it
/// claims, with no switch in the masking path. The run file's pages are in
/// its WAL, which its writer leaves beside it once the Run ended (#2117),
/// and so is the Run index's row, whose connections leave their WAL as it
/// is when they close (#2110).
/// Covers: `story:4-91`
#[test]
fn with_the_reflected_value_resolved_by_no_run_the_search_finds_it_in_every_output() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let reflected_value = canaries.plant(SecretKind::RunDataKey).value().to_owned();

    let received = reflected(
        &env,
        UNPLANTED_KEY,
        &json!({}),
        &reflecting(&reflected_value),
    );

    let outputs: std::collections::BTreeSet<String> = leaks(&canaries, &env, &received)
        .into_iter()
        .map(|leak| leak.split(" in ").nth(1).unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        outputs.into_iter().collect::<Vec<_>>(),
        vec![
            "/home/1/run-index.sqlite-wal",
            "/home/1/runs/masked/run.sqlite-wal",
            "/home/1/runs/masked/trace/requests.jsonl",
            "received",
        ]
    );
}

/// Spec #564's short-value rule through the engine: a resolved value of
/// seven characters, a short Secret canary, is left in what a call returns
/// and an event carries, where a page read may hold it by chance, and is
/// masked in everything the engine keeps: run state, the Run index and the
/// Run trace. The search reads the messages as page reads, so it finds no
/// leak there, and every kept file as an output.
/// Covers: `story:4-91`, `setting:run_state.key_reference`
#[test]
fn a_short_resolved_value_stays_in_a_read_and_is_masked_in_what_the_engine_keeps() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries
        .plant_short(SecretKind::TypedPassword)
        .value()
        .to_owned();

    let received = reflected(&env, &key, &json!({}), &reflecting(&key));

    let read = serde_json::to_vec(&received).unwrap();
    let leaks: Vec<String> = canaries
        .leaks(&[
            Output::Read {
                name: "received",
                bytes: &read,
            },
            Output::Path(env.folder()),
        ])
        .unwrap()
        .into_iter()
        .map(|hit| format!("{:?} in {}", hit.encoding, relative(&env, &hit.output)))
        .collect();
    let returned = received
        .iter()
        .find_map(|message| message["result"]["text"].as_str())
        .is_some_and(|text| text.starts_with(&format!("raw {key} |")));
    assert_eq!((leaks, returned), (Vec::<String>::new(), true));
}

/// Starts a Run of its own under `run_id`, tagged `tags` with the crawl
/// seeds `seeds` as its inputs, as a crawl's start would.
const START_TAGGED: Operation = Operation {
    name: "test.start_tagged",
    description: "Starts a Run with tags and seeds.",
    ..REFLECT
};

async fn start_tagged(params: Value, context: CallContext) -> Result<Value, CallError> {
    let started = context
        .runs()
        .start(Start {
            run_id: Some(RunId::parse(params["run_id"].as_str().unwrap()).unwrap()),
            tags: serde_json::from_value(params["tags"].clone()).unwrap(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            inputs: [(StartInput::Seeds, params["seeds"].clone())].into(),
            ended_by: EndedBy::Finish,
            initialize: None,
            initialize_sealed: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: None,
            detached: false,
        })
        .await;
    Ok(match started {
        Ok(Started::New(_)) => json!("new"),
        Ok(Started::Interrupted(_)) => json!("interrupted"),
        Ok(Started::Ended(_)) => json!("ended"),
        Err(StartError::Live { .. }) => json!("live"),
        Err(error) => json!(error.to_string()),
    })
}

/// A Run's tags and inputs, here a crawl's seeds, pass through the `Mask`
/// before run state and the Run index keep them (spec #564): a value
/// another Run resolved, its key-encryption key, is in no file once a Run
/// tagged and seeded with it started, and the same start again still
/// finds that Run, live, rather than a conflict.
/// Covers: `story:4-56`, `setting:run_state.key_reference`
#[test]
fn a_runs_tags_and_inputs_are_masked_in_what_the_engine_keeps() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-tagged")
                .with_handler(Handler::new(&START_TAGGED, start_tagged)),
        ),
    );
    let tagged = json!({
        "run_id": "tagged",
        "tags": [format!("token {key}")],
        "seeds": [format!("https://shop.test/?token={key}")],
    });

    let answers = attached_with(
        &engine,
        || keyed(&env, &key),
        |mut client: Client| async move {
            let mut answers = Vec::new();
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": {
                        "protocol_version": "0.1", "surface": "sdk_typescript",
                        "needs": "collie", "product_version": "1.4.0",
                    },
                })])
                .await;
            client.next().await;
            for (id, (method, params)) in (1_i64..).zip([
                ("run.start", json!({ "run_id": "masked" })),
                ("test.start_tagged", tagged.clone()),
                ("test.start_tagged", tagged),
            ]) {
                client
                    .send(&[
                        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                    ])
                    .await;
                loop {
                    let message = client.next().await.expect("the engine replies");
                    if message["id"] == json!(id) {
                        answers.push(message["result"].clone());
                        break;
                    }
                }
            }
            answers
        },
    );

    assert_eq!(
        (leaks(&canaries, &env, &[]), &answers[1..]),
        (Vec::<String>::new(), &[json!("new"), json!("live")][..]),
        "{answers:?}"
    );
}

/// Stores a response body through `RunFiles::store_body` (`body::store`), as
/// `page.request` and `response.body` do.
const STORE_BODY: Operation = Operation {
    name: "test.store_body",
    description: "Stores a response body in the Run's folder and returns its BodyHandle.",
    ..REFLECT
};

async fn store_body(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let text = params["text"].as_str().unwrap().to_owned();
    let hint = crate::run_files::BodyEncodingHint::new(
        params.get("document_encoding").and_then(Value::as_str),
        params.get("content_type").and_then(Value::as_str),
    );
    let run = context.runs().live(run_id).await.unwrap();
    let handle = run
        .files
        .store_body(text.into_bytes().into(), hint)
        .await
        .unwrap();
    Ok(serde_json::to_value(handle).unwrap())
}

/// A response body stored on disk through `RunFiles::store_body` (`body::store`)
/// passes through `Masks` at `Scope::Returned` before writing to
/// `<run_folder>/bodies/<sha256>`, so neither disk contents nor local
/// `ClientConnection::read_body` ever observe raw or encoded Secret values
/// (ADR 0092, BUG-05).
/// Covers: `story:4-56`, `setting:run_state.key_reference`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test reads back the stored body file directly from disk to verify local client reads"
)]
fn a_stored_response_body_masks_resolved_secrets_before_writing_to_disk() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-store-body")
                .with_handler(Handler::new(&STORE_BODY, store_body)),
        ),
    );
    let body_text = reflecting(&key);

    let handle_value = attached_with(
        &engine,
        || keyed(&env, &key),
        |mut client: Client| async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": {
                        "protocol_version": "0.1", "surface": "sdk_typescript",
                        "needs": "collie", "product_version": "1.4.0",
                    },
                })])
                .await;
            client.next().await;
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 1, "method": "run.start",
                    "params": { "run_id": "body-masked" },
                })])
                .await;
            loop {
                let message = client.next().await.expect("run.start replies");
                if message["id"] == json!(1) {
                    break;
                }
            }
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 2, "method": "test.store_body",
                    "params": { "run_id": "body-masked", "text": body_text },
                })])
                .await;
            loop {
                let message = client.next().await.expect("test.store_body replies");
                if message["id"] == json!(2) {
                    break message["result"].clone();
                }
            }
        },
    );

    let path = handle_value["path"].as_str().expect("BodyHandle.path");
    let size = handle_value["size"].as_u64().expect("BodyHandle.size");
    assert_eq!(handle_value["encoding"], json!("UTF-8"));
    let disk_bytes = std::fs::read(path).expect("stored body exists on disk");
    assert_eq!(disk_bytes.len() as u64, size);
    let disk_text = String::from_utf8(disk_bytes.clone()).expect("masked body is valid UTF-8");
    assert!(
        disk_text.contains("%run_state.key_reference%"),
        "expected placeholder in stored body, got: {disk_text}"
    );
    assert_eq!(
        leaks(&canaries, &env, &[]),
        Vec::<String>::new(),
        "canary leaked into stored body or run folder"
    );
}

/// `RunFiles::store_body` resolves canonical WHATWG `BodyHandle.encoding` on
/// the post-masking bytes written to disk (ADR 0119).
/// Covers: `story:11-85`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test reads back the stored body file directly from disk to verify post-masking bytes"
)]
fn a_stored_response_body_resolves_canonical_encoding_on_post_masking_bytes() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let key = canaries.plant(SecretKind::RunDataKey).value().to_owned();
    let placeholder = "%run_state.key_reference%";
    assert!(
        key.len() > placeholder.len(),
        "expected RunDataKey canary ({}) to be longer than placeholder ({})",
        key.len(),
        placeholder.len()
    );
    let engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test-store-body")
                .with_handler(Handler::new(&STORE_BODY, store_body)),
        ),
    );
    // Position `<meta charset="sjis">` past 1,024 bytes after `<body>` before
    // masking, and within 1,024 bytes after masking replaces each `key` with
    // the shorter placeholder, proving resolution runs on post-masking bytes.
    let diff = key.len() - placeholder.len();
    let reps = 80_usize.div_ceil(diff);
    let masked_before_meta = "<html><body><p>".len() + reps * placeholder.len() + "</p>".len();
    let pad_len = 980 - masked_before_meta;
    let body_text = format!(
        "<html><body><p>{}{}</p><meta charset=\"sjis\"></body></html>",
        key.repeat(reps),
        "a".repeat(pad_len)
    );
    assert_eq!(
        goodfetch_encoding::response_encoding(body_text.as_bytes(), None, Some("text/html")).name(),
        "UTF-8",
        "pre-masking bytes must resolve to UTF-8"
    );

    let (meta_handle, doc_handle, header_handle) = attached_with(
        &engine,
        || keyed(&env, &key),
        |mut client: Client| async move {
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 0, "method": "hello",
                    "params": {
                        "protocol_version": "0.1", "surface": "sdk_typescript",
                        "needs": "collie", "product_version": "1.4.0",
                    },
                })])
                .await;
            client.next().await;
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 1, "method": "run.start",
                    "params": { "run_id": "body-encoding" },
                })])
                .await;
            loop {
                let message = client.next().await.expect("run.start replies");
                if message["id"] == json!(1) {
                    break;
                }
            }
            let call = |id: i64, params: Value| {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "test.store_body",
                    "params": params,
                })
            };
            client
                .send(&[
                    call(
                        2,
                        json!({
                            "run_id": "body-encoding",
                            "text": body_text,
                            "content_type": "text/html",
                        }),
                    ),
                    call(
                        3,
                        json!({
                            "run_id": "body-encoding",
                            "text": "<p>hi</p>",
                            "document_encoding": "latin1",
                            "content_type": "text/html; charset=utf-8",
                        }),
                    ),
                    call(
                        4,
                        json!({
                            "run_id": "body-encoding",
                            "text": "plain",
                            "content_type": "text/plain; charset=sjis",
                        }),
                    ),
                ])
                .await;
            let mut replies = std::collections::BTreeMap::new();
            while replies.len() < 3 {
                let message = client.next().await.expect("test.store_body replies");
                if let Some(id) = message["id"].as_i64() {
                    replies.insert(id, message["result"].clone());
                }
            }
            (
                replies.remove(&2).unwrap(),
                replies.remove(&3).unwrap(),
                replies.remove(&4).unwrap(),
            )
        },
    );

    assert_eq!(meta_handle["encoding"], json!("Shift_JIS"));
    assert_eq!(doc_handle["encoding"], json!("windows-1252"));
    assert_eq!(header_handle["encoding"], json!("Shift_JIS"));
    let disk = std::fs::read_to_string(meta_handle["path"].as_str().unwrap()).unwrap();
    assert!(disk.contains(placeholder));
    assert_eq!(leaks(&canaries, &env, &[]), Vec::<String>::new());
}
