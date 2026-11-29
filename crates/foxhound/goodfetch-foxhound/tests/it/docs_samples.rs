//! Runs Foxhound's extracted `trycmd` console samples and `rmcp` MCP
//! request/answer pairs against a local Proving ground (ADRs 0068 and 0097).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test reads extracted samples and writes runner counts in temp/target folders"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use goodfetch_test_support::docs_samples::{
    McpPair, RunnerCountReport, SampleCheck, json_matches_expected, read_manifest, read_mcp_pair,
    run_trycmd_file, select_samples, write_runner_count,
};
use goodfetch_test_support::{ProvingGround, TestEnv};
use rmcp::ServiceExt as _;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

use crate::FOXHOUND;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}

fn configure_proving_ground_resolve(env: &TestEnv, pg: &ProvingGround) {
    let config_dir = env.home().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), pg.description().reaching()).unwrap();
}

#[test]
fn trycmd_docs_samples_run_against_local_proving_ground() {
    let env = TestEnv::new();
    let pg = ProvingGround::start(&env, 1).unwrap();
    configure_proving_ground_resolve(&env, &pg);
    let origin = format!("http://{}", pg.description().address);

    let mut bins = BTreeMap::new();
    bins.insert("goodfetch-foxhound".to_owned(), PathBuf::from(FOXHOUND));
    let child_env: Vec<(String, String)> = env
        .env_os()
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();

    let fixture_dir = env.folder().join("trycmd-fixture");
    std::fs::create_dir_all(&fixture_dir).unwrap();
    let fixture = fixture_dir.join("version.trycmd");
    std::fs::write(
        &fixture,
        "```console\n$ goodfetch-foxhound --version\ngoodfetch-foxhound [..]\n```\n",
    )
    .unwrap();
    run_trycmd_file(&fixture, &fixture_dir, &origin, &bins, &child_env)
        .expect("fixture trycmd sample must pass");

    let manifest_dir = repo_root().join("target/docs-samples");
    let manifest_path = manifest_dir.join("manifest.json");
    if !manifest_path.exists() {
        return;
    }
    let manifest = read_manifest(&manifest_path).unwrap();
    let samples = select_samples(&manifest, "trycmd", "foxhound", SampleCheck::Run);
    for sample in &samples {
        let rel = sample.file.as_deref().unwrap();
        let source = manifest_dir.join(rel);
        let work = env.folder().join(format!("trycmd-{}", sample.line));
        std::fs::create_dir_all(&work).unwrap();
        run_trycmd_file(&source, &work, &origin, &bins, &child_env).unwrap();
    }
    write_runner_count(
        &manifest_dir.join("counts/trycmd-foxhound.json"),
        &RunnerCountReport {
            runner: "trycmd".to_owned(),
            product: "foxhound".to_owned(),
            count: samples.len(),
        },
    )
    .unwrap();
}

async fn play_mcp_pair(env: &TestEnv, pair: &McpPair) -> Result<Value, String> {
    let mut command = tokio::process::Command::new(FOXHOUND);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--attached"]);
    let transport = TokioChildProcess::new(command)
        .map_err(|err| format!("starting goodfetch-foxhound mcp: {err}"))?;
    let client = ()
        .serve(transport)
        .await
        .map_err(|err| format!("initializing rmcp client: {err}"))?;

    let method = pair
        .request
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| "MCP request missing `method`".to_owned())?;

    let actual = match method {
        "tools/list" => {
            let list = client
                .list_tools(None)
                .await
                .map_err(|err| format!("tools/list failed: {err}"))?;
            json!({ "result": serde_json::to_value(list).map_err(|e| e.to_string())? })
        }
        "tools/call" => {
            let params = pair
                .request
                .get("params")
                .ok_or_else(|| "tools/call missing `params`".to_owned())?;
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "tools/call missing `params.name`".to_owned())?
                .to_owned();
            let arguments = params.get("arguments").and_then(Value::as_object).cloned();
            let mut call = CallToolRequestParams::new(name);
            if let Some(args) = arguments {
                call = call.with_arguments(args);
            }
            let result = client
                .call_tool(call)
                .await
                .map_err(|err| format!("tools/call failed: {err}"))?;
            json!({ "result": serde_json::to_value(result).map_err(|e| e.to_string())? })
        }
        other => return Err(format!("unsupported MCP docs sample method `{other}`")),
    };

    let _ = client.cancel().await;
    Ok(actual)
}

#[test]
fn rmcp_docs_samples_run_against_local_proving_ground() {
    let env = TestEnv::new();
    let pg = ProvingGround::start(&env, 1).unwrap();
    configure_proving_ground_resolve(&env, &pg);
    let origin = format!("http://{}", pg.description().address);

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();

    let manifest_dir = repo_root().join("target/docs-samples");
    let manifest_path = manifest_dir.join("manifest.json");
    if !manifest_path.exists() {
        return;
    }
    let manifest = read_manifest(&manifest_path).unwrap();
    let samples = select_samples(&manifest, "rmcp", "foxhound", SampleCheck::Run);
    for sample in &samples {
        let rel = sample.file.as_deref().unwrap();
        let source = manifest_dir.join(rel);
        let work = env.folder().join(format!("mcp-{}", sample.line));
        std::fs::create_dir_all(&work).unwrap();
        let pair = read_mcp_pair(&source, &work, &origin).unwrap();
        let response = rt.block_on(play_mcp_pair(&env, &pair)).unwrap();
        assert!(
            json_matches_expected(&pair.answer, &response),
            "{rel}: MCP answer mismatch\nexpected: {}\nactual: {response}",
            pair.answer
        );
    }
    write_runner_count(
        &manifest_dir.join("counts/rmcp-foxhound.json"),
        &RunnerCountReport {
            runner: "rmcp".to_owned(),
            product: "foxhound".to_owned(),
            count: samples.len(),
        },
    )
    .unwrap();
}
