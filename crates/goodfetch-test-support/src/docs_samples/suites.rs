//! Shared end-to-end `trycmd`, `rmcp`, and `rustdoc` docs-sample suites for
//! both Collie and Foxhound integration tests (ADRs 0068, 0070 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration-test helpers running CLI/MCP/rustdoc fixtures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::browsers::browser_cache_in_home;
use crate::daemon::{DAEMON_DEADLINE, Daemon};
use crate::env::TestEnv;
use crate::proving_ground::ProvingGround;

use super::mcp::{
    dispatch_mcp_request, json_matches_expected, play_mcp_pair, read_mcp_pair,
    with_strict_mcp_client,
};
use super::{
    DOCS_ORIGIN_PLACEHOLDER, DocsSamplesError, RunnerCountReport, SampleCheck,
    active_docs_samples_run_id, docs_samples_counts_dir, read_manifest, run_trycmd_file,
    select_samples, write_runner_count,
};

/// Reads an optional JSON array of changed extracted sample files from
/// `GOODFETCH_DOCS_SAMPLES_FILTER` (`N5`, #4344).
fn read_samples_filter_from_env() -> Result<Option<BTreeSet<String>>, DocsSamplesError> {
    let Some(raw_path) = std::env::var_os("GOODFETCH_DOCS_SAMPLES_FILTER") else {
        return Ok(None);
    };
    if raw_path.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(raw_path);
    let text = std::fs::read_to_string(&path).map_err(|source| DocsSamplesError::Io {
        context: "reading",
        path: path.clone(),
        source,
    })?;
    let files: Vec<String> =
        serde_json::from_str(&text).map_err(|source| DocsSamplesError::Json { path, source })?;
    Ok(Some(files.into_iter().collect()))
}

fn env_pairs(env: &TestEnv) -> Vec<(String, String)> {
    env.env_os()
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

fn setup_proving_ground_with_browser(env: &TestEnv) -> Result<ProvingGround, DocsSamplesError> {
    let pg = ProvingGround::start(env, 1).map_err(|err| DocsSamplesError::Setup {
        message: format!("starting Proving ground: {err}"),
    })?;
    browser_cache_in_home(env).map_err(|err| DocsSamplesError::Setup {
        message: format!("preparing browser cache: {err}"),
    })?;
    env.user_configuration(&pg.reaching_configuration());
    Ok(pg)
}

fn observation_count(pg: &ProvingGround) -> Result<usize, DocsSamplesError> {
    let requests = pg
        .received_requests()
        .map_err(|err| DocsSamplesError::Setup {
            message: format!("reading Proving ground observations: {err}"),
        })?;
    Ok(requests.of_the_case().count())
}

fn run_cli_json(binary: &Path, env: &TestEnv, args: &[&str]) -> Result<Value, DocsSamplesError> {
    let output = Command::new(binary)
        .env_clear()
        .envs(env.env_os())
        .args(args)
        .output()
        .map_err(|err| DocsSamplesError::Spawn {
            step: 0,
            program: binary.display().to_string(),
            source: err,
        })?;
    if !output.status.success() {
        return Err(DocsSamplesError::Setup {
            message: format!(
                "{} {:?} failed ({}):\nstdout:\n{}\nstderr:\n{}",
                binary.display(),
                args,
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        });
    }
    serde_json::from_slice(&output.stdout).map_err(DocsSamplesError::Serialize)
}

fn run_trycmd_proving_ground_fixture(
    env: &TestEnv,
    pg: &ProvingGround,
    origin: &str,
    binary_name: &str,
    binary_path: &Path,
    bins: &BTreeMap<String, PathBuf>,
    child_env: &[(String, String)],
) -> Result<(), DocsSamplesError> {
    let started = run_cli_json(binary_path, env, &["run", "start", "--json"])?;
    let run_id = started["run_id"]
        .as_str()
        .ok_or_else(|| DocsSamplesError::Setup {
            message: format!("run start missing run_id: {started}"),
        })?
        .to_owned();
    let opened = run_cli_json(binary_path, env, &["run", "new-page", &run_id, "--json"])?;
    let page_id = opened["page_id"]
        .as_str()
        .ok_or_else(|| DocsSamplesError::Setup {
            message: format!("run new-page missing page_id: {opened}"),
        })?
        .to_owned();

    let obs_before = observation_count(pg)?;
    let fixture_dir = env.folder().join("trycmd-fixture");
    std::fs::create_dir_all(&fixture_dir).map_err(|source| DocsSamplesError::Io {
        context: "creating",
        path: fixture_dir.clone(),
        source,
    })?;
    let fixture = fixture_dir.join("goto.trycmd");
    let passing_trycmd = format!(
        "```console\n$ {binary_name} page goto {page_id} --url {DOCS_ORIGIN_PLACEHOLDER}/ --json\n...\n```\n"
    );
    std::fs::write(&fixture, passing_trycmd).map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: fixture.clone(),
        source,
    })?;
    let res = run_trycmd_file(&fixture, &fixture_dir, origin, bins, child_env).and_then(|()| {
        let obs_after = observation_count(pg)?;
        if obs_after <= obs_before {
            return Err(DocsSamplesError::Setup {
                message: format!(
                    "trycmd fixture did not reach local Proving ground (observations {obs_before} -> {obs_after})"
                ),
            });
        }
        let failing_trycmd = format!(
            "```console\n$ {binary_name} page goto {page_id} --url {DOCS_ORIGIN_PLACEHOLDER}/ --json\nimpossible-mutated-output\n```\n"
        );
        std::fs::write(&fixture, failing_trycmd).map_err(|source| DocsSamplesError::Io {
            context: "writing",
            path: fixture.clone(),
            source,
        })?;
        match run_trycmd_file(&fixture, &fixture_dir, origin, bins, child_env) {
            Err(DocsSamplesError::StdoutMismatch(_)) => Ok(()),
            other => Err(DocsSamplesError::Setup {
                message: format!("expected StdoutMismatch on mutated trycmd fixture, got {other:?}"),
            }),
        }
    });
    let _ = run_cli_json(binary_path, env, &["run", "finish", &run_id, "--json"]);
    res
}

/// Runs the `trycmd` docs-samples suite for `product` (`"collie"` or
/// `"foxhound"`): exercises a fixture `.trycmd` session hitting a real local
/// Proving ground (pass + mutated-output fail), runs every extracted manifest
/// sample with unique work dirs collecting all failures, and writes
/// `target/docs-samples/counts/trycmd-<product>.json`.
///
/// # Errors
/// Returns [`DocsSamplesError`] on setup, fixture, or extracted sample failure.
pub fn run_trycmd_docs_samples(
    product: &str,
    binary_name: &str,
    binary_path: &Path,
    repo_root: &Path,
) -> Result<(), DocsSamplesError> {
    let env = TestEnv::new();
    let pg = setup_proving_ground_with_browser(&env)?;
    let origin = pg.url("search.test", "");
    let daemon = Daemon::start_program(&env, binary_path, DAEMON_DEADLINE).map_err(|err| {
        DocsSamplesError::Setup {
            message: format!("starting {binary_name} daemon: {err}"),
        }
    })?;

    let mut bins = BTreeMap::new();
    bins.insert(binary_name.to_owned(), binary_path.to_path_buf());
    let child_env = env_pairs(&env);

    let filter = read_samples_filter_from_env()?;
    if filter.is_none() {
        let fixture_res = run_trycmd_proving_ground_fixture(
            &env,
            &pg,
            &origin,
            binary_name,
            binary_path,
            &bins,
            &child_env,
        );
        if let Err(err) = fixture_res {
            let _ = daemon.stop(&env);
            return Err(err);
        }
    }

    let manifest_dir = repo_root.join("target/docs-samples");
    let manifest_path = manifest_dir.join("manifest.json");
    let mut batch_errors = Vec::new();
    let mut executed = 0usize;
    if manifest_path.exists() {
        let manifest = read_manifest(&manifest_path)?;
        let samples: Vec<_> = select_samples(&manifest, "trycmd", product, SampleCheck::Run)
            .into_iter()
            .filter(|sample| {
                filter.as_ref().is_none_or(|allowed| {
                    sample
                        .file
                        .as_deref()
                        .is_some_and(|file| allowed.contains(file))
                })
            })
            .collect();
        if filter.is_some() && samples.is_empty() {
            batch_errors.push(format!(
                "GOODFETCH_DOCS_SAMPLES_FILTER matched zero trycmd samples for {product}"
            ));
        }
        for (idx, sample) in samples.iter().enumerate() {
            let Some(rel) = sample.file.as_deref() else {
                batch_errors.push(format!(
                    "{}:{}: missing extracted file",
                    sample.page, sample.line
                ));
                continue;
            };
            let source = manifest_dir.join(rel);
            let work = env.folder().join(format!("trycmd-{idx}-{}", sample.line));
            if let Err(err) = std::fs::create_dir_all(&work) {
                batch_errors.push(format!("{rel}: creating work dir failed: {err}"));
                continue;
            }
            match run_trycmd_file(&source, &work, &origin, &bins, &child_env) {
                Ok(()) => executed += 1,
                Err(err) => batch_errors.push(format!("{rel}: {err}")),
            }
        }
        if filter.is_none() && batch_errors.is_empty() {
            write_runner_count(
                &docs_samples_counts_dir(&manifest_dir).join(format!("trycmd-{product}.json")),
                &RunnerCountReport {
                    runner: "trycmd".to_owned(),
                    product: product.to_owned(),
                    count: executed,
                    run_id: active_docs_samples_run_id(),
                },
            )?;
        }
    }

    daemon.stop(&env).map_err(|err| DocsSamplesError::Setup {
        message: format!("stopping {binary_name} daemon: {err}"),
    })?;
    if !batch_errors.is_empty() {
        return Err(DocsSamplesError::BatchFailed {
            details: batch_errors.join("\n---\n"),
        });
    }
    Ok(())
}

async fn open_mcp_page(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> Result<(String, String), DocsSamplesError> {
    let started = dispatch_mcp_request(
        client,
        &json!({ "method": "tools/call", "params": { "name": "run_start", "arguments": {} } }),
    )
    .await?;
    let run_id = started["result"]["structuredContent"]["run_id"]
        .as_str()
        .ok_or_else(|| DocsSamplesError::Mcp {
            message: format!("run_start missing structuredContent.run_id: {started}"),
        })?
        .to_owned();
    let sess = dispatch_mcp_request(
        client,
        &json!({
            "method": "tools/call",
            "params": { "name": "run_new_session", "arguments": { "run_id": run_id } }
        }),
    )
    .await?;
    let session_id = sess["result"]["structuredContent"]["session_id"]
        .as_str()
        .ok_or_else(|| DocsSamplesError::Mcp {
            message: format!("run_new_session missing session_id: {sess}"),
        })?
        .to_owned();
    let opened = dispatch_mcp_request(
        client,
        &json!({
            "method": "tools/call",
            "params": { "name": "session_new_page", "arguments": { "session_id": session_id } }
        }),
    )
    .await?;
    let page_id = opened["result"]["structuredContent"]["page_id"]
        .as_str()
        .ok_or_else(|| DocsSamplesError::Mcp {
            message: format!("session_new_page missing page_id: {opened}"),
        })?
        .to_owned();
    Ok((run_id, page_id))
}

async fn run_rmcp_fixture_session(
    client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
    folder: &Path,
    origin: &str,
) -> Result<(), DocsSamplesError> {
    let list_resp =
        dispatch_mcp_request(&client, &json!({ "method": "tools/list", "params": {} })).await?;
    if !json_matches_expected(&json!({ "result": {} }), &list_resp) {
        return Err(DocsSamplesError::Mcp {
            message: format!("tools/list answer mismatch: {list_resp}"),
        });
    }
    if json_matches_expected(
        &json!({ "result": { "tools": ["nonexistent-tool"] } }),
        &list_resp,
    ) {
        return Err(DocsSamplesError::Mcp {
            message: "mutated tools/list expectation unexpectedly matched".to_owned(),
        });
    }

    let err_resp = dispatch_mcp_request(
        &client,
        &json!({
            "method": "tools/call",
            "params": { "name": "nonexistent_docs_sample_tool", "arguments": {} }
        }),
    )
    .await?;
    if !json_matches_expected(&json!({ "error": {} }), &err_resp) {
        return Err(DocsSamplesError::Mcp {
            message: format!("expected JSON-RPC error object for unknown tool, got {err_resp}"),
        });
    }

    let (run_id, page_id) = open_mcp_page(&client).await?;

    let goto_fixture = folder.join("mcp-fixture-goto.json");
    std::fs::write(
        &goto_fixture,
        serde_json::to_string_pretty(&json!({
            "request": {
                "method": "tools/call",
                "params": {
                    "name": "page_goto",
                    "arguments": {
                        "page_id": page_id,
                        "url": format!("{DOCS_ORIGIN_PLACEHOLDER}/")
                    }
                }
            },
            "answer": { "result": { "isError": false } }
        }))?,
    )
    .map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: goto_fixture.clone(),
        source,
    })?;
    let pair = read_mcp_pair(&goto_fixture, &folder.join("mcp-fixture"), origin)?;
    let goto_resp = dispatch_mcp_request(&client, &pair.request).await?;
    if !json_matches_expected(&pair.answer, &goto_resp) {
        return Err(DocsSamplesError::Mcp {
            message: format!("page_goto answer mismatch: {goto_resp}"),
        });
    }
    if json_matches_expected(&json!({ "result": { "isError": true } }), &goto_resp) {
        return Err(DocsSamplesError::Mcp {
            message: "mutated page_goto answer unexpectedly matched".to_owned(),
        });
    }

    let _ = dispatch_mcp_request(
        &client,
        &json!({
            "method": "tools/call",
            "params": { "name": "run_finish", "arguments": { "run_id": run_id } }
        }),
    )
    .await;
    let _ = client.cancel().await;
    Ok(())
}

/// Runs the `rmcp` docs-samples suite for `product` (`"collie"` or
/// `"foxhound"`): exercises a real Proving ground fixture session (`tools/list`,
/// `run_start` -> `run_new_session` -> `session_new_page` -> `page_goto` ->
/// `run_finish`, plus JSON-RPC error translation and mutated-answer rejection)
/// over `StrictStdout`-framed stdio under `trace` logging, runs every extracted
/// manifest pair collecting all failures, and writes
/// `target/docs-samples/counts/rmcp-<product>.json`.
///
/// # Errors
/// Returns [`DocsSamplesError`] on setup, fixture, framing, or sample failure.
pub fn run_rmcp_docs_samples(
    product: &str,
    binary_path: &Path,
    repo_root: &Path,
) -> Result<(), DocsSamplesError> {
    let env = TestEnv::new();
    let pg = setup_proving_ground_with_browser(&env)?;
    let origin = pg.url("search.test", "");
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .map_err(|err| DocsSamplesError::Setup {
            message: format!("building tokio runtime: {err}"),
        })?;

    let filter = read_samples_filter_from_env()?;
    if filter.is_none() {
        let obs_before = observation_count(&pg)?;
        rt.block_on(with_strict_mcp_client(&env, binary_path, |client| {
            let folder = env.folder().to_path_buf();
            let origin_owned = origin.clone();
            async move { run_rmcp_fixture_session(client, &folder, &origin_owned).await }
        }))?;

        let obs_after = observation_count(&pg)?;
        if obs_after <= obs_before {
            return Err(DocsSamplesError::Setup {
                message: format!(
                    "rmcp fixture did not reach local Proving ground (observations {obs_before} -> {obs_after})"
                ),
            });
        }
    }

    let manifest_dir = repo_root.join("target/docs-samples");
    let manifest_path = manifest_dir.join("manifest.json");
    if !manifest_path.exists() {
        return Ok(());
    }
    let manifest = read_manifest(&manifest_path)?;
    let samples: Vec<_> = select_samples(&manifest, "rmcp", product, SampleCheck::Run)
        .into_iter()
        .filter(|sample| {
            filter.as_ref().is_none_or(|allowed| {
                sample
                    .file
                    .as_deref()
                    .is_some_and(|file| allowed.contains(file))
            })
        })
        .collect();
    let mut batch_errors = Vec::new();
    if filter.is_some() && samples.is_empty() {
        batch_errors.push(format!(
            "GOODFETCH_DOCS_SAMPLES_FILTER matched zero rmcp samples for {product}"
        ));
    }
    let mut executed = 0usize;
    for (idx, sample) in samples.iter().enumerate() {
        let Some(rel) = sample.file.as_deref() else {
            batch_errors.push(format!(
                "{}:{}: missing extracted file",
                sample.page, sample.line
            ));
            continue;
        };
        let source = manifest_dir.join(rel);
        let work = env.folder().join(format!("mcp-{idx}-{}", sample.line));
        if let Err(err) = std::fs::create_dir_all(&work) {
            batch_errors.push(format!("{rel}: creating work dir failed: {err}"));
            continue;
        }
        let pair = match read_mcp_pair(&source, &work, &origin) {
            Ok(pair) => pair,
            Err(err) => {
                batch_errors.push(format!("{rel}: {err}"));
                continue;
            }
        };
        match rt.block_on(play_mcp_pair(&env, binary_path, &pair)) {
            Ok(response) if json_matches_expected(&pair.answer, &response) => executed += 1,
            Ok(response) => batch_errors.push(format!(
                "{rel}: MCP answer mismatch\nexpected: {}\nactual: {response}",
                pair.answer
            )),
            Err(err) => batch_errors.push(format!("{rel}: {err}")),
        }
    }
    if !batch_errors.is_empty() {
        return Err(DocsSamplesError::BatchFailed {
            details: batch_errors.join("\n---\n"),
        });
    }
    if filter.is_none() {
        write_runner_count(
            &docs_samples_counts_dir(&manifest_dir).join(format!("rmcp-{product}.json")),
            &RunnerCountReport {
                runner: "rmcp".to_owned(),
                product: product.to_owned(),
                count: executed,
                run_id: active_docs_samples_run_id(),
            },
        )?;
    }
    Ok(())
}

/// Runs a standalone `rustdoc --test` fixture against a real local Proving
/// ground: verifies a doctest using `goodfetch_docs_origin!` passes and reaches
/// the Proving ground, and verifies mutating expected output fails `rustdoc`.
///
/// # Errors
/// Returns [`DocsSamplesError`] if the passing fixture fails, does not hit the
/// Proving ground, or if the mutated fixture unexpectedly passes.
pub fn run_rustdoc_proving_ground_fixture() -> Result<(), DocsSamplesError> {
    let env = TestEnv::new();
    let pg = ProvingGround::start(&env, 1).map_err(|err| DocsSamplesError::Setup {
        message: format!("starting Proving ground: {err}"),
    })?;
    let origin = format!("http://{}", pg.address());
    let obs_before = observation_count(&pg)?;

    let fixture_md = env.folder().join("rustdoc-fixture.md");
    let pass_doc = concat!(
        "```rust\n",
        "# macro_rules! goodfetch_docs_origin { ($path:literal) => { concat!(env!(\"GOODFETCH_DOCS_ORIGIN\"), $path) }; }\n",
        "use std::io::{Read as _, Write as _};\n",
        "use std::net::TcpStream;\n",
        "let url = goodfetch_docs_origin!(\"/\");\n",
        "let addr = url.strip_prefix(\"http://\").unwrap().trim_end_matches('/');\n",
        "let mut stream = TcpStream::connect(addr).unwrap();\n",
        "write!(stream, \"GET / HTTP/1.1\\r\\nHost: search.test\\r\\nConnection: close\\r\\n\\r\\n\").unwrap();\n",
        "let mut buf = String::new();\n",
        "stream.read_to_string(&mut buf).unwrap();\n",
        "assert!(buf.starts_with(\"HTTP/1.1 200\"), \"unexpected response: {buf}\");\n",
        "```\n",
    );
    std::fs::write(&fixture_md, pass_doc).map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: fixture_md.clone(),
        source,
    })?;

    let pass_out = Command::new("rustdoc")
        .args(["--test", "--edition=2024"])
        .arg(&fixture_md)
        .env("GOODFETCH_DOCS_ORIGIN", &origin)
        .output()
        .map_err(|err| DocsSamplesError::Spawn {
            step: 0,
            program: "rustdoc".to_owned(),
            source: err,
        })?;
    if !pass_out.status.success() {
        return Err(DocsSamplesError::Setup {
            message: format!(
                "passing rustdoc fixture failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&pass_out.stdout),
                String::from_utf8_lossy(&pass_out.stderr)
            ),
        });
    }

    let obs_after = observation_count(&pg)?;
    if obs_after <= obs_before {
        return Err(DocsSamplesError::Setup {
            message: format!(
                "rustdoc fixture did not reach local Proving ground (observations {obs_before} -> {obs_after})"
            ),
        });
    }

    let fail_doc = concat!(
        "```rust\n",
        "# macro_rules! goodfetch_docs_origin { ($path:literal) => { concat!(env!(\"GOODFETCH_DOCS_ORIGIN\"), $path) }; }\n",
        "let url = goodfetch_docs_origin!(\"/\");\n",
        "assert_eq!(url, \"impossible-mutated-origin\");\n",
        "```\n",
    );
    std::fs::write(&fixture_md, fail_doc).map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: fixture_md.clone(),
        source,
    })?;
    let fail_out = Command::new("rustdoc")
        .args(["--test", "--edition=2024"])
        .arg(&fixture_md)
        .env("GOODFETCH_DOCS_ORIGIN", &origin)
        .output()
        .map_err(|err| DocsSamplesError::Spawn {
            step: 1,
            program: "rustdoc".to_owned(),
            source: err,
        })?;
    if fail_out.status.success() {
        return Err(DocsSamplesError::Setup {
            message: "mutated rustdoc fixture unexpectedly passed".to_owned(),
        });
    }
    Ok(())
}

/// Verifies that a Foxhound `no_run` doctest with a wrong import fails
/// `rustdoc --test` compilation (ADR 0097, issue 437).
///
/// # Errors
/// Returns [`DocsSamplesError`] if the wrong-import doctest unexpectedly compiles.
pub fn run_rustdoc_wrong_import_fixture() -> Result<(), DocsSamplesError> {
    let env = TestEnv::new();
    let fixture_md = env.folder().join("foxhound-wrong-import.md");
    let bad_doc = concat!(
        "```rust no_run\n",
        "use goodfetch_foxhound::NotOnFoxhound;\n",
        "let _ = std::any::type_name::<NotOnFoxhound>();\n",
        "```\n",
    );
    std::fs::write(&fixture_md, bad_doc).map_err(|source| DocsSamplesError::Io {
        context: "writing",
        path: fixture_md.clone(),
        source,
    })?;
    let out = Command::new("rustdoc")
        .args(["--test", "--edition=2024"])
        .arg(&fixture_md)
        .output()
        .map_err(|err| DocsSamplesError::Spawn {
            step: 0,
            program: "rustdoc".to_owned(),
            source: err,
        })?;
    if out.status.success() {
        return Err(DocsSamplesError::Setup {
            message: "Foxhound no_run wrong-import doctest unexpectedly passed".to_owned(),
        });
    }
    Ok(())
}
