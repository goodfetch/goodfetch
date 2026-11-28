//! J-059, "Install the skills for a coding agent and find them over MCP", on
//! `skills` and `mcp-stdio` (ADRs 0063, 0070; spec #609, issue 1454).
#![expect(
    clippy::disallowed_methods,
    reason = "Journey test reads installed skill files and spawns goodfetch-collie"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;

use goodfetch_mcp::resources::SKILL_TREE_DIGEST_META_KEY;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::JourneyRun;
use rmcp::ServiceExt as _;
use rmcp::model::{
    GetSkillRequestParams, ReadResourceRequestParams, ResourceContents, SkillResources,
};
use rmcp::transport::TokioChildProcess;
use serde_json::Value;

struct StopDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

const STEP_INSTALL: &str =
    "Install Collie's embedded skills into a coding agent's project folder with `skill install`";
const STEP_MCP_LIST: &str =
    "Connect an MCP client over stdio and list the embedded skills with `skills/list`";
const STEP_EXAMPLES: &str =
    "Run example commands from the installed CLI skill against Collie's executable";

const CHECK_INSTALL: &str =
    "`skill install` writes the host's skills folder with each embedded skill and its digest";
const CHECK_DIGESTS: &str =
    "Every installed skill's digest matches what `skills/list` serves over MCP";
const CHECK_EXAMPLES: &str =
    "The installed CLI skill's example commands run and produce valid JSON answers";

fn extract_console_commands(markdown: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut in_console = false;
    let mut fenced = false;
    for line in markdown.lines() {
        if let Some(info) = line.trim_start().strip_prefix("```") {
            in_console = !fenced && info.trim() == "console";
            fenced = !fenced;
        } else if in_console && let Some(cmd) = line.strip_prefix("$ ") {
            commands.push(cmd.split_whitespace().map(str::to_owned).collect());
        }
    }
    commands
}

#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
fn run_variant(surface: &str) {
    let mut run = JourneyRun::start("J-059", surface, Path::new(COLLIE), ResultDocument::journey)
        .unwrap_or_else(|error| panic!("J-059 {surface} starts: {error}"));

    let mut installed_digests = BTreeMap::new();
    let mut installed_paths = BTreeMap::new();
    let mut served_digests = BTreeMap::new();
    let mut example_report_lifecycle = String::new();

    run.step(STEP_INSTALL, |run| {
        let output = run
            .command()
            .args([
                "skill",
                "install",
                "--for",
                "claude-code",
                "--project",
                "--json",
            ])
            .output()
            .expect("skill install runs");
        assert!(
            output.status.success(),
            "skill install failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: Value =
            serde_json::from_slice(&output.stdout).expect("skill install prints valid JSON");
        for entry in parsed["installed"].as_array().expect("installed array") {
            let name = entry["name"].as_str().expect("skill name").to_owned();
            let digest = entry["digest"].as_str().expect("skill digest").to_owned();
            let path = entry["path"].as_str().expect("skill path").to_owned();
            installed_digests.insert(name.clone(), digest);
            installed_paths.insert(name, path);
        }
    });

    run.step(STEP_MCP_LIST, |run| {
        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mut command = tokio::process::Command::new(run.engine());
        command
            .env_clear()
            .envs(run.env().env_os())
            .args(["mcp", "--attached", "--profile", "code"])
            .stderr(Stdio::piped());
        served_digests = rt.block_on(async {
            let child = TokioChildProcess::new(command).expect("spawn mcp --profile code");
            let client = ().serve(child).await.expect("rmcp stdio connects");
            let listed = client.list_skills(None).await.expect("skills/list");
            let mut digests = BTreeMap::new();
            for skill in &listed.skills {
                skill.validate().expect("SEP-2640 skill validation");
                let fetched = client
                    .get_skill(GetSkillRequestParams::new(skill.uri.clone()))
                    .await
                    .expect("skills/get");
                assert_eq!(fetched.skill, *skill);
                let digest = skill
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.get(SKILL_TREE_DIGEST_META_KEY))
                    .and_then(Value::as_str)
                    .expect("goodfetch_digest metadata")
                    .to_owned();
                digests.insert(skill.name().to_owned(), digest);

                let SkillResources::Files(ref files) = skill.resources else {
                    panic!("expected static skill files with digests");
                };
                for file in files {
                    let read = client
                        .read_resource(ReadResourceRequestParams::new(file.uri.clone()))
                        .await
                        .expect("read skill file");
                    let ResourceContents::TextResourceContents { text, .. } = &read.contents[0]
                    else {
                        panic!("expected text skill resource");
                    };
                    file.verify(text.as_bytes())
                        .expect("skill file digest verification");
                }
            }
            let _ = client.cancel().await;
            digests
        });
    });

    run.step(STEP_EXAMPLES, |run| {
        let cli_skill_dir = installed_paths
            .get("goodfetch-collie-cli")
            .expect("goodfetch-collie-cli installed");
        let markdown = std::fs::read_to_string(Path::new(cli_skill_dir).join("SKILL.md"))
            .expect("read installed SKILL.md");
        let commands = extract_console_commands(&markdown);
        assert!(
            commands.len() >= 3,
            "installed CLI skill must carry runnable console examples"
        );

        let mut stop_daemon = run.command();
        stop_daemon.args(["daemon", "stop", "--json"]);
        let _stop = StopDaemon(move || {
            let _ = stop_daemon.output();
        });

        let mut run_id = String::new();
        for words in &commands {
            let Some((_, args)) = words.split_first() else {
                continue;
            };
            // Exercise the non-page lifecycle commands (`run start`, `run finish`, `run report`)
            // directly from the installed SKILL.md without needing a Proving ground page.
            let is_lifecycle = matches!(
                args.iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
                ["run", "start" | "finish" | "report", ..]
            );
            if !is_lifecycle {
                continue;
            }
            let substituted: Vec<String> = args
                .iter()
                .map(|arg| arg.replace("<run-id>", &run_id))
                .collect();
            let output = run
                .command()
                .args(&substituted)
                .output()
                .unwrap_or_else(|error| panic!("skill example {substituted:?} failed: {error}"));
            assert!(
                output.status.success(),
                "skill example {substituted:?} exited non-zero: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let answer: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("invalid JSON from {substituted:?}: {error}"));
            if substituted[1] == "start" {
                answer["run_id"]
                    .as_str()
                    .expect("run start returns run_id")
                    .clone_into(&mut run_id);
            } else if substituted[1] == "report" {
                answer["lifecycle"]
                    .as_str()
                    .unwrap_or_default()
                    .clone_into(&mut example_report_lifecycle);
            }
        }
    });

    run.check(CHECK_INSTALL, |run| {
        assert!(
            !installed_digests.is_empty(),
            "at least one skill installed"
        );
        let host_folder = run.env().folder().join(".claude").join("skills");
        assert!(
            host_folder.is_dir(),
            "host skills folder {} must exist",
            host_folder.display()
        );
        for (name, path) in &installed_paths {
            let skill_file = Path::new(path).join("SKILL.md");
            assert!(
                skill_file.is_file(),
                "installed skill `{name}` missing {}",
                skill_file.display()
            );
        }
    });

    run.check(CHECK_DIGESTS, |_| {
        assert_eq!(installed_digests, served_digests);
    });

    run.check(CHECK_EXAMPLES, |_| {
        assert_eq!(example_report_lifecycle, "finished");
    });

    run.finish()
        .unwrap_or_else(|error| panic!("J-059 {surface} finishes: {error}"))
        .assert_proved();
}

#[test]
fn skills() {
    run_variant("skills");
}

#[test]
fn mcp_stdio() {
    run_variant("mcp-stdio");
}
