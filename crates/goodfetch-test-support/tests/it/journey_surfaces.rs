//! Integration tests for Rust Journey surface helpers (`mcp-stdio`,
//! `mcp-http`, `skills`; ADRs 0063 and 0070, ticket #1549).

use std::path::PathBuf;

use goodfetch_test_support::{
    JourneyRun, JourneySurfaceError, McpHttpJourneyClient, McpJourneyOptions,
    McpStdioJourneyClient, Tool, read_installed_skills_over_mcp, tools,
};
use serde_json::Value;

fn fixture_journey(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test-support/typescript/tests/fixtures/journey-run")
        .join(name)
}

fn identity_doc(facts: Value) -> Value {
    let mut doc = facts;
    doc["outcome"] = Value::String("proved".to_owned());
    doc
}

#[test]
fn rust_mcp_stdio_and_http_and_skills_journey_helpers_work_against_collie() {
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_owned();

    // 1. mcp-stdio
    let mut run = JourneyRun::start_file(
        &fixture_journey("J-964.toml"),
        "mcp-stdio",
        &collie,
        identity_doc,
    )
    .unwrap();
    let mut stdio = McpStdioJourneyClient::start(&run, &McpJourneyOptions::default()).unwrap();
    run.step(
        "Connect the surface runner to the Product's artifact",
        |_| {
            assert_eq!(stdio.server_name(), "goodfetch-collie");
            let tools = stdio.list_tools().unwrap();
            assert!(tools.iter().any(|t| t.name == "run_start"));
        },
    );
    run.check("The runner reports the Product's capabilities", |_| {
        let resources = stdio.list_resources().unwrap();
        assert!(resources.iter().any(|u| u == "goodfetch://docs/llms.txt"));
    });
    stdio.close().unwrap();
    let finished = run.finish().unwrap();
    finished.assert_proved();

    // 2. mcp-http
    let mut http_run = JourneyRun::start_file(
        &fixture_journey("J-964.toml"),
        "mcp-http",
        &collie,
        identity_doc,
    )
    .unwrap();
    let mut http = McpHttpJourneyClient::start(&http_run, &McpJourneyOptions::default()).unwrap();
    http_run.step(
        "Connect the surface runner to the Product's artifact",
        |_| {
            assert_eq!(http.server_name(), "goodfetch-collie");
            let tools = http.list_tools().unwrap();
            assert!(tools.iter().any(|t| t.name == "run_start"));
        },
    );
    http_run.check("The runner reports the Product's capabilities", |_| {
        let docs = http.read_resource("goodfetch://docs/llms.txt").unwrap();
        assert!(docs.contains("Goodfetch Collie"));
    });
    http.close();
    let finished_http = http_run.finish().unwrap();
    finished_http.assert_proved();

    // 3. skills
    let mut skills_run = JourneyRun::start_file(
        &fixture_journey("J-964.toml"),
        "skills",
        &collie,
        identity_doc,
    )
    .unwrap();
    let mut skill_count = 0usize;
    skills_run.step(
        "Connect the surface runner to the Product's artifact",
        |r| {
            let skills = read_installed_skills_over_mcp(r).unwrap();
            assert!(skills.iter().any(|s| s.name == "goodfetch-collie"));
            assert!(skills.iter().all(|s| !s.contents.is_empty()));
            skill_count = skills.len();
        },
    );
    skills_run.check("The runner reports the Product's capabilities", |_| {
        assert!(skill_count > 0);
    });
    let finished_skills = skills_run.finish().unwrap();
    finished_skills.assert_proved();
}

#[test]
fn rust_mcp_stdio_helper_rejects_stray_stdout_via_strict_stdout() {
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_owned();
    let run = JourneyRun::start_file(
        &fixture_journey("J-964.toml"),
        "mcp-stdio",
        &collie,
        identity_doc,
    )
    .unwrap();
    let (program, args) = if cfg!(windows) {
        let shell = run
            .env()
            .env()
            .get("ComSpec")
            .cloned()
            .unwrap_or_else(|| "cmd.exe".to_owned());
        (shell, vec!["/C".to_owned(), "echo stray stdout".to_owned()])
    } else {
        (
            "/bin/sh".to_owned(),
            vec!["-c".to_owned(), "printf 'stray stdout\\n'".to_owned()],
        )
    };
    let opts = McpJourneyOptions {
        executable: Some(PathBuf::from(program)),
        args: Some(args),
        ..McpJourneyOptions::default()
    };
    let Err(err) = McpStdioJourneyClient::start(&run, &opts) else {
        panic!("stray stdout must fail StrictStdout");
    };
    assert!(
        matches!(err, JourneySurfaceError::StrictStdout(_)),
        "expected StrictStdout error, got {err:?}"
    );
    let _ = run.finish().unwrap();
}

#[test]
fn rust_mcp_stdio_helper_reaps_live_child_after_strict_stdout_failure() {
    let collie = tools().unwrap().path(Tool::Collie).unwrap().to_owned();
    let run = JourneyRun::start_file(
        &fixture_journey("J-964.toml"),
        "mcp-stdio",
        &collie,
        identity_doc,
    )
    .unwrap();
    let (program, args) = if cfg!(windows) {
        let shell = run
            .env()
            .env()
            .get("ComSpec")
            .cloned()
            .unwrap_or_else(|| "cmd.exe".to_owned());
        (
            shell,
            vec!["/C".to_owned(), "echo stray stdout & more".to_owned()],
        )
    } else {
        (
            "/bin/sh".to_owned(),
            vec![
                "-c".to_owned(),
                "printf 'stray stdout\\n'; while IFS= read -r _; do :; done".to_owned(),
            ],
        )
    };
    let opts = McpJourneyOptions {
        executable: Some(PathBuf::from(program)),
        args: Some(args),
        ..McpJourneyOptions::default()
    };
    let Err(err) = McpStdioJourneyClient::start(&run, &opts) else {
        panic!("stray stdout must fail StrictStdout");
    };
    assert!(
        matches!(err, JourneySurfaceError::StrictStdout(_)),
        "expected StrictStdout error, got {err:?}"
    );
    let _ = run.finish().unwrap();
}
