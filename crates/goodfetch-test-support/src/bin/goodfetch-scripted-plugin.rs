//! `goodfetch-scripted-plugin` (ADR 0033): a process Plugin that answers
//! each call from a script, real code over the plugin protocol on which
//! the engine's Plugin host is tested, never a mock. Written once here, so
//! each test scripts the Plugin it needs rather than writing one.
//!
//! It refuses to run, writing nothing on stdout and exiting 1, unless its
//! environment holds the plugin protocol's cookie, as a Plugin's SDK-free
//! start does. Then it reads its script, the JSON file its one argument
//! names, relative to its working folder or not, else the `script.json`
//! beside its executable, as when the engine starts it from the Plugin
//! store with no argument:
//!
//! ```json
//! {
//!   "hello": { "protocol_version": "0.1", "name": "scripted", … },
//!   "after_hello": [ { "jsonrpc": "2.0", "id": 99, "result": {} } ],
//!   "answers": { "sample_store.put": { "result": { "replaced": false } } }
//! }
//! ```
//!
//! - `hello` is its answer to `hello`, sent as it is;
//! - `after_hello` are messages it sends once that answer is sent, such as
//!   a second answer to `hello` or an answer to no call;
//! - `answers` answer each other call by its method with the `result` or
//!   the `error` given, or leave it unanswered on `{ "silent": true }`; a
//!   method it has no answer for is answered JSON-RPC's method-not-found
//!   error. On `"with_environment": true`, each `${NAME}` in the answer's
//!   strings is replaced with its environment variable `NAME`'s value, or
//!   with nothing when it has none, as a Plugin reads its settings. An
//!   answer's `"writes": { "<path>": "<text>" }` are written, relative to
//!   its working folder or not, before it is sent, as a Plugin keeps what
//!   it read; a write the OS refuses answers its error instead. An
//!   answer `{ "call_back": { "method": …, "params": {…} } }` calls back
//!   into the engine first: it sends that request, its `params` given the
//!   served call's id as `call_id` unless they name one, and answers the
//!   call with the engine's
//!   whole reply to it as its `result` once that reply arrives; with
//!   `"keep": "<path>"` beside `method`, that reply is written to the file
//!   instead, as a Plugin keeps what it fetched, and with `"then":
//!   {answer}`, the call is answered with that answer. An answer
//!   `{ "hold": "<gate>", "then": {answer} }` holds its reply until another
//!   call with `{ "release": "<gate>", "then": {answer} }` arrives, which
//!   answers the held calls in order and then itself; an answer
//!   `{ "answer_on_cancel": {answer} }` stays silent until `$/cancel` names
//!   its call id, then sends `{answer}` as a late reply.
//!
//! It records every message it reads and answers three methods of its own
//! whatever the script says:
//! - `scripted.environment`: its whole environment, its working folder,
//!   the handles it holds beyond stdio, asked of the OS one number at a
//!   time, and its process ID;
//! - `scripted.calls`: every message it read before this call;
//! - `scripted.write`: writes `{"path", "text"}`'s text to the file, and
//!   answers `{}`, or the OS's refusal as an error.
//!
//! It exits 0 when its stdin closes, and 2, with the reason on standard
//! error, on a script it cannot read or a line that is no JSON.
//!
//! A test-only executable that no Product ships: it speaks over its own
//! stdio and writes its own stdout, beyond `STYLE.md`'s three writers.
#![expect(
    clippy::disallowed_methods,
    reason = "the test-only scripted Plugin reads its environment and files and speaks over its own stdio, as a Plugin does (ADR 0033)"
)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead as _, Write as _};
use std::process::ExitCode;

use serde_json::{Map, Value, json};

/// The plugin protocol's cookie, which `goodfetch-protocol` defines: test
/// support depends on no Goodfetch crate (ADR 0062).
const COOKIE_VARIABLE: &str = "GOODFETCH_PLUGIN_COOKIE";

/// The cookie's value.
const COOKIE: &str = "goodfetch-plugin-protocol";

/// The script it plays when no argument names one, beside its executable,
/// as a Plugin the engine starts from the Plugin store, with no argument,
/// finds it in its bundle.
const SCRIPT: &str = "script.json";

/// JSON-RPC's code for a method the Plugin does not have.
const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC's code for a call it cannot carry out.
const INTERNAL_ERROR: i64 = -32603;

fn main() -> ExitCode {
    if std::env::var_os(COOKIE_VARIABLE).as_deref() != Some(COOKIE.as_ref()) {
        return ExitCode::FAILURE;
    }
    match play() {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            let _ = writeln!(io::stderr(), "goodfetch-scripted-plugin: {reason}");
            ExitCode::from(2)
        }
    }
}

/// Plays the script its argument names, else the `script.json` beside its
/// executable, until its stdin closes.
fn play() -> Result<(), String> {
    let path = match std::env::args_os().nth(1) {
        Some(path) => std::path::PathBuf::from(path),
        None => std::env::current_exe()
            .map_err(|error| format!("cannot find its executable: {error}"))?
            .with_file_name(SCRIPT),
    };
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let script: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{} is no JSON: {error}", path.display()))?;
    let mut calls: Vec<Value> = Vec::new();
    // The calls it serves that wait on a call back, by the call back's id,
    // each with the call back it made.
    let mut calling_back: BTreeMap<String, (Value, Value)> = BTreeMap::new();
    // Calls held under a named gate until a releasing call arrives.
    let mut held: BTreeMap<String, Vec<(Value, Value)>> = BTreeMap::new();
    // Calls that send a late reply once `$/cancel` names their call id.
    let mut on_cancel: BTreeMap<String, (Value, Value)> = BTreeMap::new();
    let (stdin, mut stdout) = (io::stdin().lock(), io::stdout().lock());
    for line in stdin.lines() {
        let line = line.map_err(|error| error.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value =
            serde_json::from_str(&line).map_err(|error| format!("{line:?} is no JSON: {error}"))?;
        let mut sent = Vec::new();
        if message.get("method").is_none()
            && let Some((served, call_back)) = message["id"]
                .as_str()
                .and_then(|id| calling_back.remove(id))
        {
            sent.push(with_id(replied(&call_back, &message), &served));
        }
        if message.get("id").is_none()
            && message["method"].as_str() == Some("$/cancel")
            && let Some(call_id) = message["params"].get("call_id")
            && let Some((served_id, late_answer)) = on_cancel.remove(&call_id.to_string())
        {
            sent.push(with_id(late_answer, &served_id));
        }
        if let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) {
            let answer = answer(&script, method, &message["params"], &calls);
            if let Some(handled) = maybe_crash_or_exceed(&answer, id)? {
                sent.extend(handled);
            } else if let Some(call_back) = answer.get("call_back") {
                let call_back_id = format!("call-back-{}", calls.len());
                let params = call_back_params(call_back, &message["params"], id);
                sent.push(json!({
                    "jsonrpc": "2.0",
                    "id": call_back_id,
                    "method": call_back["method"],
                    "params": params,
                }));
                calling_back.insert(call_back_id, (id.clone(), call_back.clone()));
            } else if let Some(gate) = answer["hold"].as_str() {
                held.entry(gate.to_owned())
                    .or_default()
                    .push((id.clone(), answer["then"].clone()));
            } else if let Some(gate) = answer["release"].as_str() {
                if let Some(waiting) = held.remove(gate) {
                    for (held_id, held_answer) in waiting {
                        sent.push(with_id(held_answer, &held_id));
                    }
                }
                sent.push(with_id(answer["then"].clone(), id));
            } else if let Some(late_answer) = answer.get("answer_on_cancel") {
                on_cancel.insert(id.to_string(), (id.clone(), late_answer.clone()));
            } else if answer["silent"] != json!(true) {
                sent.push(with_id(answer, id));
            }
            if method == "hello" {
                sent.extend(
                    script["after_hello"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
        calls.push(message);
        for message in sent {
            let mut line = serde_json::to_vec(&message).map_err(|error| error.to_string())?;
            line.push(b'\n');
            stdout
                .write_all(&line)
                .and_then(|()| stdout.flush())
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Builds the `params` of a `call_back`, copying `url`, `method`, `headers`,
/// and `body` from `request_params` when `from_request` is true and filling
/// `call_id` with `id` when unset.
fn call_back_params(call_back: &Value, request_params: &Value, id: &Value) -> Value {
    let mut params = call_back["params"].clone();
    if call_back["from_request"] == json!(true)
        && let (Some(dst), Some(src)) = (params.as_object_mut(), request_params.as_object())
    {
        for key in ["url", "method", "headers", "body"] {
            if !dst.contains_key(key)
                && let Some(value) = src.get(key)
            {
                dst.insert(key.to_owned(), value.clone());
            }
        }
    }
    if params.get("call_id").is_none() {
        params["call_id"] = id.clone();
    }
    params
}

/// The answer to `method` with `params`, with no id yet.
fn answer(script: &Value, method: &str, params: &Value, calls: &[Value]) -> Value {
    match method {
        "hello" => json!({ "result": script["hello"] }),
        "scripted.environment" => json!({ "result": environment() }),
        "scripted.calls" => json!({ "result": calls }),
        "scripted.write" => {
            let written = match (params["path"].as_str(), params["text"].as_str()) {
                (Some(path), Some(text)) => {
                    fs::write(path, text).map_err(|error| error.to_string())
                }
                _ => Err("`scripted.write` takes a path and a text".to_owned()),
            };
            match written {
                Ok(()) => json!({ "result": {} }),
                Err(reason) => error(INTERNAL_ERROR, &reason),
            }
        }
        "scripted.proxy_connect" => match proxy_connect(params) {
            Ok(result) => json!({ "result": result }),
            Err(reason) => error(INTERNAL_ERROR, &reason),
        },
        "$/ping" => match script["answers"].get("$/ping").cloned() {
            Some(scripted) => scripted,
            None => json!({ "result": {} }),
        },
        _ => match script["answers"].get(method).cloned() {
            Some(Value::Array(items)) if !items.is_empty() => {
                let seen = calls
                    .iter()
                    .filter(|entry| entry["method"].as_str() == Some(method))
                    .count();
                resolve_scripted(items[seen.min(items.len() - 1)].clone())
            }
            Some(scripted) => resolve_scripted(scripted),
            None => error(METHOD_NOT_FOUND, &format!("no answer to `{method}`")),
        },
    }
}

/// Applies optional `with_environment` expansion and `writes` side effects to
/// a scripted answer object.
fn resolve_scripted(scripted: Value) -> Value {
    match scripted {
        Value::Object(mut members) => {
            let scripted = if members.remove("with_environment") == Some(json!(true)) {
                expanded(Value::Object(members))
            } else {
                Value::Object(members)
            };
            written(scripted)
        }
        other => other,
    }
}

/// The answer to the call that made `call_back`, once the engine's `reply`
/// to it arrived: the reply as its `result`, or, once the reply is written
/// to the file `call_back`'s `keep` names, its `then`.
fn replied(call_back: &Value, reply: &Value) -> Value {
    if let Some(path) = call_back["keep"].as_str()
        && let Err(refusal) = fs::write(path, reply.to_string())
    {
        return error(INTERNAL_ERROR, &format!("cannot write {path}: {refusal}"));
    }
    if call_back["forward_reply"] == json!(true) {
        if let Some(result) = reply.get("result") {
            let mut result = result.clone();
            if let Some(header) = call_back.get("add_header")
                && let Some(headers) = result
                    .as_object_mut()
                    .and_then(|object| object.get_mut("headers"))
                    .and_then(Value::as_array_mut)
            {
                headers.push(header.clone());
            }
            return json!({ "result": result });
        }
        if let Some(err) = reply.get("error") {
            return json!({ "error": err });
        }
    }
    match call_back.get("then") {
        Some(then) => {
            let mut then = then.clone();
            if let Some(header_name) = call_back["reply_in_header"].as_str()
                && let Some(headers) = then
                    .get_mut("result")
                    .and_then(Value::as_object_mut)
                    .and_then(|result| result.get_mut("headers"))
                    .and_then(Value::as_array_mut)
            {
                headers.push(json!({
                    "name": header_name,
                    "value": reply.to_string(),
                }));
            }
            then
        }
        None => json!({ "result": reply }),
    }
}

/// `answer` without its `writes`, once each of its texts is written to
/// the file its path names, or the OS's refusal as an error.
fn written(mut answer: Value) -> Value {
    let Some(Value::Object(writes)) = answer
        .as_object_mut()
        .and_then(|answer| answer.remove("writes"))
    else {
        return answer;
    };
    for (path, text) in writes {
        if let Err(refusal) = fs::write(&path, text.as_str().unwrap_or_default()) {
            return error(INTERNAL_ERROR, &format!("cannot write {path}: {refusal}"));
        }
    }
    answer
}

/// `value` with each `${NAME}` in its strings replaced with the
/// environment variable `NAME`'s value, or with nothing.
fn expanded(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(expanded_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(expanded).collect()),
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .map(|(key, value)| (key, expanded(value)))
                .collect(),
        ),
        other => other,
    }
}

/// `text` with each `${NAME}` replaced with the variable `NAME`'s value.
fn expanded_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let Some(length) = rest[start + 2..].find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &rest[start + 2..start + 2 + length];
        out.push_str(&std::env::var(name).unwrap_or_default());
        rest = &rest[start + 3 + length..];
    }
    out.push_str(rest);
    out
}

fn error(code: i64, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

/// Handles scripted crash, counted-crash, and resource-limit triggers,
/// returning `Ok(Some(replies))` when handled, `Ok(None)` for normal answers,
/// or `Err` to terminate with a non-zero exit status.
fn maybe_crash_or_exceed(answer: &Value, id: &Value) -> Result<Option<Vec<Value>>, String> {
    if answer["crash"] == json!(true) {
        return Err("scripted crash".to_owned());
    }
    if let Some(counter_path) = answer["crash_count_file"].as_str() {
        let fail_times = answer["fail_times"].as_u64().unwrap_or(1);
        let seen: u64 = fs::read_to_string(counter_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let next = seen + 1;
        let _ = fs::write(counter_path, next.to_string());
        if next <= fail_times {
            return Err(format!("scripted crash {next}/{fail_times}"));
        }
        let then = answer["then"].clone();
        let replies = if then["silent"] == json!(true) {
            Vec::new()
        } else {
            vec![with_id(then, id)]
        };
        return Ok(Some(replies));
    }
    if let Some(resource) = answer["exceed"].as_str() {
        exceed_resource(resource)?;
        return Ok(Some(Vec::new()));
    }
    Ok(None)
}

/// Deliberately exceeds a declared resource limit (`memory`, `cpu_time`, or
/// `open_files`) so Plugin host tests can prove `plugin_limit_exceeded`.
fn exceed_resource(resource: &str) -> Result<(), String> {
    match resource {
        "memory" => {
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            loop {
                let mut block = vec![1_u8; 1024 * 1024];
                block[0] = u8::try_from(chunks.len() & 0xff).unwrap_or(1);
                chunks.push(block);
            }
        }
        "cpu_time" => {
            let mut acc: u64 = 1;
            loop {
                acc = acc.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                std::hint::black_box(acc);
            }
        }
        "open_files" => {
            let mut held: Vec<fs::File> = Vec::new();
            for index in 0..4096_u32 {
                match fs::File::create(format!("fd-{index}.tmp")) {
                    Ok(file) => held.push(file),
                    Err(_) => break,
                }
            }
            loop {
                std::thread::sleep(std::time::Duration::from_mins(1));
                std::hint::black_box(&held);
            }
        }
        other => Err(format!("unknown exceed resource `{other}`")),
    }
}

/// Opens an HTTP `CONNECT` tunnel through `HTTP_PROXY` (using the embedded
/// Basic credentials), optionally writes `payload` and reads back up to 256
/// bytes, returning `{ status, response, http_proxy }`.
#[expect(
    clippy::disallowed_types,
    reason = "test-only scripted Plugin connects to its own HTTP_PROXY loopback relay inside confinement (ADR 0033)"
)]
fn proxy_connect(params: &Value) -> Result<Value, String> {
    use std::io::Read as _;
    use std::net::TcpStream;

    let target = params["target"]
        .as_str()
        .ok_or_else(|| "`scripted.proxy_connect` requires `target` (host:port)".to_owned())?;
    let payload = params["payload"].as_str().unwrap_or("");
    let proxy = std::env::var("HTTP_PROXY")
        .map_err(|_| "HTTP_PROXY is not set in the Plugin environment".to_owned())?;
    let rest = proxy
        .strip_prefix("http://")
        .ok_or_else(|| format!("unexpected HTTP_PROXY scheme: {proxy}"))?;
    let (userinfo, addr) = rest
        .split_once('@')
        .ok_or_else(|| "HTTP_PROXY carries no credentials".to_owned())?;
    let auth = data_encoding::BASE64.encode(userinfo.as_bytes());
    let mut stream =
        TcpStream::connect(addr).map_err(|err| format!("connect to proxy {addr}: {err}"))?;
    let req = format!(
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {auth}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|err| format!("write CONNECT: {err}"))?;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 4096 {
        let n = stream
            .read(&mut byte)
            .map_err(|err| format!("read CONNECT response: {err}"))?;
        if n == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let head_str = String::from_utf8_lossy(&head);
    let status: u16 = head_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let mut response = String::new();
    if status == 200 && !payload.is_empty() {
        stream
            .write_all(payload.as_bytes())
            .map_err(|err| format!("write tunnel payload: {err}"))?;
        let mut reply = [0_u8; 256];
        let n = stream
            .read(&mut reply)
            .map_err(|err| format!("read tunnel reply: {err}"))?;
        response = String::from_utf8_lossy(&reply[..n]).into_owned();
    }
    Ok(json!({
        "status": status,
        "response": response,
        "http_proxy": proxy,
    }))
}

/// `answer` as the reply to the request `id`.
fn with_id(answer: Value, id: &Value) -> Value {
    let mut reply = Map::new();
    reply.insert("jsonrpc".to_owned(), json!("2.0"));
    reply.insert("id".to_owned(), id.clone());
    if let Value::Object(members) = answer {
        reply.extend(members);
    }
    Value::Object(reply)
}

/// Its environment, working folder, handles beyond stdio and process ID.
fn environment() -> Value {
    let variables: BTreeMap<String, String> = std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let folder = std::env::current_dir()
        .map(|folder| folder.to_string_lossy().into_owned())
        .unwrap_or_default();
    json!({
        "variables": variables,
        "folder": folder,
        "handles": handles(),
        "process": std::process::id(),
    })
}

/// The numbers of the handles it holds beyond stdio, asked of each number
/// in turn: a confined Plugin may not read `/proc`, where Linux lists them.
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "asking whether a handle is open is a raw system call"
)]
fn handles() -> Vec<i32> {
    /// Past the handles a Plugin could inherit: its launcher keeps none.
    const ASKED: i32 = 1024;
    (3..ASKED)
        // SAFETY: `F_GETFD` only reads the handle's flags, of a number that
        // need not be open.
        .filter(|&number| unsafe { libc::fcntl(number, libc::F_GETFD) } != -1)
        .collect()
}

/// None off Unix, where no Plugin runs.
#[cfg(not(unix))]
fn handles() -> Vec<i32> {
    Vec::new()
}
