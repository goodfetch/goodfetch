//! Tests for the release-candidate Google Cloud Run gen2 deploy workflow and
//! script (spec #130, issue 209; ADRs 0043, 0049, 0064, 0076 and 0094).

use std::path::Path;
#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
use crate::workspace::{Workspace, write_executable};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[cfg(unix)]
#[test]
fn cloud_run_deploy_is_inconclusive_without_gcp_config_and_refuses_stored_keys() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let notes = workspace.path().join("notes.md");

    // Without GCP WIF config, exits 75 (inconclusive Live check under ADR 0076).
    let output = Command::new("bash")
        .arg(&script)
        .env_remove("GCP_PROJECT_ID")
        .env_remove("GCP_WORKLOAD_IDENTITY_PROVIDER")
        .env_remove("GCP_SERVICE_ACCOUNT")
        .env_remove("GOOGLE_APPLICATION_CREDENTIALS_JSON")
        .env_remove("GCP_SA_KEY")
        .env("CANDIDATE_TAG", "v0.1.0-rc.1")
        .env("NOTES_OUT", &notes)
        .output()
        .expect("run cloud-run-deploy inconclusive");
    assert_eq!(output.status.code(), Some(75));
    let notes_text = std::fs::read_to_string(&notes).expect("read inconclusive notes");
    assert!(notes_text.contains("inconclusive"), "{notes_text}");
    assert!(notes_text.contains("v0.1.0-rc.1"), "{notes_text}");

    // Stored service-account keys are strictly refused (WIF-only).
    let rejected = Command::new("bash")
        .arg(&script)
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
#[test]
fn cloud_run_deploy_smokes_both_products_records_userns_and_cleans_up() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/cloud-run-deploy.sh");
    let gcloud_log = workspace.path().join("gcloud.log");
    let curl_log = workspace.path().join("curl.log");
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
if [[ "$last_arg" == */v1/health ]]; then
  echo '{{"ok":true,"sandbox":{{"user_namespaces":true}}}}'
elif [[ "$last_arg" == */v1/smoke ]]; then
  echo '{{"status":"ok"}}'
else
  exit 22
fi
"#,
            curl_log.display()
        ),
    );

    let output = Command::new("bash")
        .arg(&script)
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
        .env("CANDIDATE_TAG", "v0.1.0-rc.1")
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
    assert!(gcloud_calls.contains("run deploy gf-pg-run42"));
    assert!(gcloud_calls.contains("run deploy gf-collie-run42"));
    assert!(gcloud_calls.contains("run deploy gf-foxhound-run42"));
    assert!(gcloud_calls.contains("--execution-environment gen2"));
    assert!(gcloud_calls.contains("run services delete gf-pg-run42"));
    assert!(gcloud_calls.contains("run services delete gf-collie-run42"));
    assert!(gcloud_calls.contains("run services delete gf-foxhound-run42"));

    let curl_calls = std::fs::read_to_string(&curl_log).expect("read curl log");
    assert!(curl_calls.contains("https://gf-pg-run42.a.run.app/"));
    assert!(curl_calls.contains("https://gf-collie-run42.a.run.app/v1/smoke"));
    assert!(curl_calls.contains("https://gf-foxhound-run42.a.run.app/v1/smoke"));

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
    write_executable(&failing_curl, "#!/usr/bin/env bash\nexit 22\n");

    let output = Command::new("bash")
        .arg(&script)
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
fn cloud_run_deploy_workflow_uses_wif_without_stored_keys() {
    let wf = std::fs::read_to_string(repo_root().join(".github/workflows/cloud-run-deploy.yml"))
        .expect("read cloud-run-deploy.yml");
    assert!(wf.contains("id-token: write"));
    assert!(
        !wf.contains("secrets."),
        "Cloud Run deploy must use WIF, never stored keys"
    );
    assert!(wf.contains("v*-rc.*"));
    assert!(wf.contains("cloud-run-deploy.yml#deploy"));
}
