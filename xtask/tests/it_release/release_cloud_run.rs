//! Tests for the release-candidate Google Cloud Run gen2 deploy workflow and
//! script (spec #130, issue 209; ADRs 0043, 0049, 0064, 0076 and 0094).

use std::path::Path;

#[cfg(unix)]
use crate::common::workspace::{Workspace, write_executable};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[cfg(unix)]
fn bash_in(workspace: &Workspace, script: &Path) -> std::process::Command {
    let mut command = workspace.command("bash");
    command
        .arg(script)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_is_inconclusive_without_gcp_config() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let notes = workspace.path().join("notes.md");

    let output = bash_in(&workspace, &script)
        .env("CANDIDATE_TAG", "v0.1.0-rc.1")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy inconclusive");

    assert_eq!(output.status.code(), Some(75));
    let notes_text = std::fs::read_to_string(&notes).expect("read inconclusive notes");
    assert!(notes_text.contains("inconclusive"), "{notes_text}");
    assert!(notes_text.contains("v0.1.0-rc.1"), "{notes_text}");
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_refuses_stored_service_account_keys() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let notes = workspace.path().join("notes.md");

    let rejected = bash_in(&workspace, &script)
        .env("GCP_SA_KEY", "not-a-real-key")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy with stored key");

    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("Workload Identity Federation"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
}

#[cfg(unix)]
fn write_happy_fakes(
    workspace: &Workspace,
    gcloud_log: &Path,
    curl_log: &Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let fake_gcloud = workspace.path().join("fake-gcloud.sh");
    write_executable(
        &fake_gcloud,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"{}"
if [[ "$1" == "auth" && "$2" == "login" ]]; then
  echo "wif-logged-in"
elif [[ "$1" == "run" && "$2" == "deploy" ]]; then
  echo "https://$3.a.run.app"
elif [[ "$1" == "auth" && "$2" == "print-identity-token" ]]; then
  echo "fake-wif-id-token"
elif [[ "$1" == "run" && "$2" == "services" && "$3" == "delete" ]]; then
  echo "deleted $4"
fi
"#,
            gcloud_log.display()
        ),
    );

    let fake_curl = workspace.path().join("fake-curl.sh");
    write_executable(
        &fake_curl,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"{}"
last_arg="${{@: -1}}"
if [[ "$last_arg" == *token.actions.githubusercontent.com* ]]; then
  echo '{{"value":"fake-oidc-jwt"}}'
elif [[ "$last_arg" == */readyz ]]; then
  exit 0
elif [[ "$last_arg" == */v1/rpc ]]; then
  if [[ "$*" == *'"method":"daemon.health"'* ]]; then
    echo '{{"jsonrpc":"2.0","id":1,"result":{{"live":true,"ready":true,"unready":[]}}}}'
  elif [[ "$*" == *'"method":"run.start"'* ]]; then
    echo '{{"jsonrpc":"2.0","id":2,"result":{{"run_id":"01jtestrun0000000000000000"}}}}'
  elif [[ "$*" == *'"method":"page.goto"'* ]]; then
    echo '{{"jsonrpc":"2.0","id":3,"result":{{"url":"https://gf-pg-run42.a.run.app/","status":200}}}}'
  elif [[ "$*" == *'"method":"crawl.start"'* ]]; then
    echo '{{"jsonrpc":"2.0","id":4,"result":{{"run_id":"01jcrawl000000000000000000"}}}}'
  else
    exit 22
  fi
else
  exit 22
fi
"#,
            curl_log.display()
        ),
    );

    (fake_gcloud, fake_curl)
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_authenticates_with_wif_drives_real_rpc_and_readyz_and_cleans_up() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let gcloud_log = workspace.path().join("gcloud.log");
    let curl_log = workspace.path().join("curl.log");
    let notes = workspace.path().join("candidate-notes.md");
    let (fake_gcloud, fake_curl) = write_happy_fakes(&workspace, &gcloud_log, &curl_log);

    let output = bash_in(&workspace, &script)
        .env("GCLOUD_BIN", &fake_gcloud)
        .env("CURL_BIN", &fake_curl)
        .env("GCP_PROJECT_ID", "goodfetch-rc-test")
        .env("GCP_REGION", "us-central1")
        .env(
            "GCP_WORKLOAD_IDENTITY_PROVIDER",
            "projects/123/locations/global/workloadIdentityPools/gh/providers/gh",
        )
        .env(
            "GCP_SERVICE_ACCOUNT",
            "rc-deploy@goodfetch-rc-test.iam.gserviceaccount.com",
        )
        .env(
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            "https://token.actions.githubusercontent.com/oidc?api-version=2.0",
        )
        .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "fake-oidc-request-token")
        .env("CANDIDATE_TAG", "v0.1.0-rc.1")
        .env("PROVING_GROUND_SEED", "7")
        .env("RUN_SUFFIX", "run42")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy happy path");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let gcloud_calls = std::fs::read_to_string(&gcloud_log).expect("read gcloud log");
    assert!(
        gcloud_calls.contains("auth login --cred-file="),
        "must authenticate via WIF cred-file:\n{gcloud_calls}"
    );
    assert!(gcloud_calls.contains("run deploy gf-pg-run42"));
    assert!(gcloud_calls.contains(
        "--args serve,--seed=7,--copy=local,--address=0.0.0.0:8080,--network-profile=none"
    ));
    assert!(gcloud_calls.contains("run deploy gf-collie-run42"));
    assert!(gcloud_calls.contains("run deploy gf-foxhound-run42"));
    assert!(gcloud_calls.contains("--args daemon,run"));
    assert!(gcloud_calls.contains("GOODFETCH_DAEMON_ADDRESS=0.0.0.0:8080"));
    assert!(gcloud_calls.contains("GOODFETCH_OPS_ADDRESS=0.0.0.0:8081"));
    assert!(!gcloud_calls.contains("GOODFETCH_DAEMON_BIND"));
    assert!(!gcloud_calls.contains("GOODFETCH_PROVING_GROUND_PORT"));
    assert!(!gcloud_calls.contains("GOODFETCH_PROVING_GROUND_URL"));
    assert!(gcloud_calls.contains("--execution-environment gen2"));
    assert!(gcloud_calls.contains("run services delete gf-pg-run42"));
    assert!(gcloud_calls.contains("run services delete gf-collie-run42"));
    assert!(gcloud_calls.contains("run services delete gf-foxhound-run42"));

    let curl_calls = std::fs::read_to_string(&curl_log).expect("read curl log");
    assert!(curl_calls.contains("https://gf-collie-run42.a.run.app/readyz"));
    assert!(curl_calls.contains("https://gf-foxhound-run42.a.run.app/readyz"));
    assert!(curl_calls.contains("https://gf-collie-run42.a.run.app/v1/rpc"));
    assert!(curl_calls.contains("https://gf-foxhound-run42.a.run.app/v1/rpc"));
    assert!(curl_calls.contains("https://gf-pg-run42.a.run.app/"));
    assert!(!curl_calls.contains("/v1/smoke"));
    assert!(!curl_calls.contains("/v1/health"));

    let notes_text = std::fs::read_to_string(&notes).expect("read candidate notes");
    assert!(
        notes_text.contains("**User namespaces (Chromium sandbox):** supported"),
        "{notes_text}"
    );
    assert!(notes_text.contains("Collie smoke:** pass"), "{notes_text}");
    assert!(
        notes_text.contains("Foxhound smoke:** pass"),
        "{notes_text}"
    );
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_records_unsupported_user_namespaces_on_sandbox_refusal() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let notes = workspace.path().join("candidate-notes.md");

    let fake_gcloud = workspace.path().join("fake-gcloud.sh");
    write_executable(
        &fake_gcloud,
        r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == "run" && "$2" == "deploy" ]]; then
  echo "https://$3.a.run.app"
elif [[ "$1" == "auth" && "$2" == "print-identity-token" ]]; then
  echo "fake-wif-id-token"
fi
"#,
    );

    let fake_curl = workspace.path().join("fake-curl.sh");
    write_executable(
        &fake_curl,
        r#"#!/usr/bin/env bash
set -euo pipefail
last_arg="${@: -1}"
if [[ "$last_arg" == *token.actions.githubusercontent.com* ]]; then
  echo '{"value":"fake-oidc-jwt"}'
elif [[ "$last_arg" == */readyz ]]; then
  exit 0
elif [[ "$last_arg" == */v1/rpc ]]; then
  if [[ "$*" == *'"method":"daemon.health"'* ]]; then
    echo '{"jsonrpc":"2.0","id":1,"result":{"live":true,"ready":true,"unready":[]}}'
  elif [[ "$*" == *'"method":"run.start"'* ]]; then
    echo '{"jsonrpc":"2.0","id":2,"result":{"run_id":"01jtestrun0000000000000001"}}'
  elif [[ "$*" == *'"method":"page.goto"'* ]]; then
    echo '{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"sandbox unavailable","data":{"code":"browser_sandbox_unavailable"}}}'
  elif [[ "$*" == *'"method":"crawl.start"'* ]]; then
    echo '{"jsonrpc":"2.0","id":4,"result":{"run_id":"01jcrawl000000000000000001"}}'
  else
    exit 22
  fi
fi
"#,
    );

    let output = bash_in(&workspace, &script)
        .env("GCLOUD_BIN", &fake_gcloud)
        .env("CURL_BIN", &fake_curl)
        .env("GCP_PROJECT_ID", "goodfetch-rc-test")
        .env(
            "GCP_WORKLOAD_IDENTITY_PROVIDER",
            "projects/123/locations/global/workloadIdentityPools/gh/providers/gh",
        )
        .env(
            "GCP_SERVICE_ACCOUNT",
            "rc-deploy@goodfetch-rc-test.iam.gserviceaccount.com",
        )
        .env(
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            "https://token.actions.githubusercontent.com/oidc?api-version=2.0",
        )
        .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "fake-oidc-request-token")
        .env("RUN_SUFFIX", "userns0")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy sandbox refusal path");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let notes_text = std::fs::read_to_string(&notes).expect("read notes");
    assert!(
        notes_text.contains("**User namespaces (Chromium sandbox):** unsupported"),
        "{notes_text}"
    );
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_cleans_up_every_service_when_smoke_fails() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let gcloud_log = workspace.path().join("gcloud.log");
    let notes = workspace.path().join("candidate-notes.md");

    let fake_gcloud = workspace.path().join("fake-gcloud.sh");
    write_executable(
        &fake_gcloud,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >>"{}"
if [[ "$1" == "run" && "$2" == "deploy" ]]; then
  echo "https://$3.a.run.app"
elif [[ "$1" == "auth" && "$2" == "print-identity-token" ]]; then
  echo "fake-wif-id-token"
fi
"#,
            gcloud_log.display()
        ),
    );

    let failing_curl = workspace.path().join("failing-curl.sh");
    write_executable(
        &failing_curl,
        r#"#!/usr/bin/env bash
last_arg="${@: -1}"
if [[ "$last_arg" == *token.actions.githubusercontent.com* ]]; then
  echo '{"value":"fake-oidc-jwt"}'
  exit 0
fi
exit 22
"#,
    );

    let output = bash_in(&workspace, &script)
        .env("GCLOUD_BIN", &fake_gcloud)
        .env("CURL_BIN", &failing_curl)
        .env("GCP_PROJECT_ID", "goodfetch-rc-test")
        .env(
            "GCP_WORKLOAD_IDENTITY_PROVIDER",
            "projects/123/locations/global/workloadIdentityPools/gh/providers/gh",
        )
        .env(
            "GCP_SERVICE_ACCOUNT",
            "rc-deploy@goodfetch-rc-test.iam.gserviceaccount.com",
        )
        .env(
            "ACTIONS_ID_TOKEN_REQUEST_URL",
            "https://token.actions.githubusercontent.com/oidc?api-version=2.0",
        )
        .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "fake-oidc-request-token")
        .env("RUN_SUFFIX", "fail99")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy failure path");

    assert!(
        !output.status.success(),
        "smoke failure must fail the script"
    );
    let gcloud_calls = std::fs::read_to_string(&gcloud_log).expect("read gcloud log");
    assert!(gcloud_calls.contains("run services delete gf-pg-fail99"));
    assert!(gcloud_calls.contains("run services delete gf-collie-fail99"));
    assert!(gcloud_calls.contains("run services delete gf-foxhound-fail99"));
}

#[test]
fn cloud_run_deploy_workflow_uses_wif_live_tier_junit_and_is_consumed_by_release_notes() {
    let wf = std::fs::read_to_string(repo_root().join(".github/workflows/cloud-run-deploy.yml"))
        .expect("read cloud-run-deploy.yml");
    let release_wf = std::fs::read_to_string(repo_root().join(".github/workflows/release.yml"))
        .expect("read release.yml");

    assert!(wf.contains("id-token: write"));
    assert!(
        !wf.contains("secrets."),
        "Cloud Run deploy must use WIF, never stored keys"
    );
    assert!(wf.contains("v*-rc.*"));
    assert!(wf.contains("cloud-run-deploy.yml#deploy"));
    assert!(wf.contains("junit-cloudrun-live-linux-x64-1"));
    assert!(
        release_wf.contains("cloud-run-candidate-notes"),
        "release.yml must consume cloud-run-candidate-notes into candidate release notes"
    );
}
