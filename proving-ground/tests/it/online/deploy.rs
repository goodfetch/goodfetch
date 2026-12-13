//! The online copy's deployment (#168; ADR 0032), public in
//! `proving-ground/deploy/`: the workflow deploys only from a release tag,
//! under the protected environment whose reviewer is the owner, and passes
//! the copy each secret its configuration names from that environment; the
//! committed configuration starts the copy on its public origin, and the
//! tunnel brings that origin's requests to the address the copy binds.

use std::path::{Path, PathBuf};

use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::{HOST, challenge_tasks, online_arguments};
use crate::proving_ground::ProvingGround;

/// The protected GitHub environment holding the vendors' keys.
const ENVIRONMENT: &str = "proving-ground-online";

/// A file of `proving-ground/deploy/`.
fn deploy_file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("deploy")
        .join(name)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The deployment's workflow.
fn workflow() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../.github/workflows/proving-ground-online.yml");
    serde_saphyr::from_str(&read(&path)).expect("the workflow is YAML")
}

/// The configuration the deployment serves.
fn deployed_config() -> String {
    read(&deploy_file("online.toml"))
}

/// Every `secret_env` the deployed configuration names.
fn secret_names() -> Vec<String> {
    let config: toml::Table =
        toml::from_str(&deployed_config()).expect("the configuration is TOML");
    config
        .values()
        .filter_map(|section| section.get("secret_env")?.as_str())
        .map(str::to_owned)
        .collect()
}

/// The name of the environment a job runs under, if any.
fn environment(job: &Value) -> Option<&str> {
    job["environment"]
        .as_str()
        .or_else(|| job["environment"]["name"].as_str())
}

/// Covers: story:2-47
#[test]
fn the_online_copy_deploys_only_from_a_release_tag_under_the_protected_environment() {
    let workflow = workflow();

    assert_eq!(
        workflow["on"],
        json!({ "push": { "tags": ["v[0-9]+.[0-9]+.[0-9]+", "v[0-9]+.[0-9]+.[0-9]+-rc.[0-9]+"] } })
    );
    let jobs = workflow["jobs"].as_object().expect("`jobs` is a map");
    assert!(
        jobs.values()
            .any(|job| environment(job) == Some(ENVIRONMENT))
    );
    for (id, job) in jobs {
        let reads_secrets = job.to_string().contains("secrets.");
        assert!(
            !reads_secrets || environment(job) == Some(ENVIRONMENT),
            "the job `{id}` reads secrets outside the protected environment"
        );
    }
}

/// Covers: story:2-47
#[test]
fn every_secret_the_deployed_configuration_names_comes_from_the_protected_environment() {
    let workflow = workflow();
    let passed: Vec<(&str, &str)> = workflow["jobs"]
        .as_object()
        .expect("`jobs` is a map")
        .values()
        .filter(|job| environment(job) == Some(ENVIRONMENT))
        .flat_map(|job| job["steps"].as_array().into_iter().flatten())
        .filter_map(|step| step["env"].as_object())
        .flatten()
        .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
        .collect();
    let names = secret_names();

    assert_ne!(names, Vec::<String>::new());
    for name in &names {
        let from_environment = format!("${{{{ secrets.{name} }}}}");
        assert!(
            passed.contains(&(name.as_str(), from_environment.as_str())),
            "the deploy passes no `{name}` from the environment's secrets"
        );
    }
}

/// Asserts that starting the online copy with `config` and `secrets` yields at
/// least one task and that every task's `start_url` uses its vendor section's
/// configured `origin` when present, falling back to the top-level `origin`.
fn assert_tasks_start_on_configured_origins(config: &str, secrets: &[(&str, &str)]) {
    let env = TestEnv::new();
    let table: toml::Table = toml::from_str(config).expect("the configuration is TOML");
    let default_origin = table["origin"]
        .as_str()
        .expect("the configuration names its public origin");
    let per_vendor_origins: std::collections::HashMap<String, String> = table
        .iter()
        .filter_map(|(section, value)| {
            let origin = value.as_table()?.get("origin")?.as_str()?;
            Some((section.clone(), origin.to_owned()))
        })
        .collect();
    let proving_ground = ProvingGround::start_with_env(&online_arguments(&env, config), secrets);

    let tasks = challenge_tasks(&proving_ground);

    assert!(default_origin.starts_with("https://"), "{default_origin}");
    assert_ne!(tasks, Vec::<(String, String)>::new());
    for (id, start_url) in tasks {
        let vendor = start_url
            .rsplit('/')
            .next()
            .expect("a challenge task URL ends with `/<vendor>`");
        let expected_origin = per_vendor_origins
            .get(vendor)
            .map_or(default_origin, String::as_str);
        assert_eq!(
            start_url,
            format!("{expected_origin}/{vendor}"),
            "{id}: expected start_url on `{expected_origin}`, got `{start_url}`"
        );
    }
}

/// Covers: story:2-38, story:2-48
#[test]
fn the_deployed_configuration_starts_every_task_on_the_public_origin() {
    let config = deployed_config();
    let names = secret_names();
    let secrets: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), "a-secret"))
        .collect();

    assert_tasks_start_on_configured_origins(&config, &secrets);
}

#[test]
fn multi_origin_configuration_uses_per_vendor_edge_origin_for_botid_and_top_level_origin_otherwise()
{
    let config = format!(
        "{}\n[edge]\nsecret_env = \"PROVING_GROUND_EDGE_SECRET\"\n\n[botid]\norigin = \"https://botid.goodfetch.dev\"\n",
        deployed_config()
    );
    let mut names = secret_names();
    names.push("PROVING_GROUND_EDGE_SECRET".to_owned());
    let secrets: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), "a-secret"))
        .collect();

    assert_tasks_start_on_configured_origins(&config, &secrets);

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start_with_env(&online_arguments(&env, &config), &secrets);
    let tasks = challenge_tasks(&proving_ground);
    assert!(
        tasks
            .iter()
            .any(|(_, url)| url == "https://botid.goodfetch.dev/botid"),
        "expected BotID task on its DNS-Only edge origin, got {tasks:?}"
    );
    assert!(
        tasks
            .iter()
            .any(|(_, url)| url == "https://challenges.goodfetch.dev/altcha"),
        "expected non-edge task on the top-level origin, got {tasks:?}"
    );
}

/// The value of `argument` in the `ExecStart` of the systemd unit `unit`.
fn unit_argument(unit: &str, argument: &str) -> String {
    let text = read(&deploy_file(unit));
    let command = text
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))
        .expect("the unit has an ExecStart");
    let mut words = command.split_whitespace();
    words.find(|word| *word == argument);
    words.next().expect("the argument has a value").to_owned()
}

/// The value of `variable` in an `Environment=` line of the systemd unit
/// `unit`.
fn unit_environment(unit: &str, variable: &str) -> String {
    read(&deploy_file(unit))
        .lines()
        .filter_map(|line| line.strip_prefix("Environment="))
        .find_map(|setting| setting.strip_prefix(&format!("{variable}=")))
        .expect("the unit sets the variable")
        .to_owned()
}

/// Covers: story:2-48
#[test]
fn the_tunnel_brings_the_public_host_to_the_copy_and_anubiss_paths_through_anubis() {
    let tunnel: Value =
        serde_saphyr::from_str(&read(&deploy_file("cloudflared.yml"))).expect("the tunnel is YAML");
    let copy = format!(
        "http://{}",
        unit_argument("goodfetch-proving-ground.service", "--address")
    );
    let anubis = format!(
        "http://{}",
        unit_environment("goodfetch-anubis.service", "BIND")
    );

    assert_eq!(
        tunnel["ingress"],
        json!([
            {
                "hostname": "challenges.goodfetch.dev",
                "path": "^/(anubis|\\.within\\.website/)",
                "service": anubis,
                "originRequest": { "httpHostHeader": HOST },
            },
            {
                "hostname": "challenges.goodfetch.dev",
                "service": copy,
                "originRequest": { "httpHostHeader": HOST },
            },
            {
                "hostname": "cap.goodfetch.dev",
                "service": "http://127.0.0.1:8924",
            },
            { "service": "http_status:404" },
        ])
    );
    let ingress_hosts: Vec<&str> = tunnel["ingress"]
        .as_array()
        .expect("`ingress` is a sequence")
        .iter()
        .filter_map(|rule| rule.get("hostname")?.as_str())
        .collect();
    for dns_only_host in ["botid.goodfetch.dev", "aws.challenges.goodfetch.dev"] {
        assert!(
            !ingress_hosts.contains(&dns_only_host),
            "DNS-Only edge host `{dns_only_host}` must stay outside Cloudflare Tunnel ingress"
        );
    }
    assert_eq!(unit_environment("goodfetch-anubis.service", "TARGET"), copy);
}

#[test]
fn deploy_manifests_pin_cloudflared_2026_12_0_and_botid_1_5_14() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert!(
        deploy_sh.contains("CLOUDFLARED_VERSION=2026.12.0\n"),
        "deploy.sh must pin CLOUDFLARED_VERSION=2026.12.0"
    );
    assert!(
        deploy_sh.contains(
            "CLOUDFLARED_SHA256=55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef\n"
        ),
        "deploy.sh must pin the verified SHA-256 digest for cloudflared 2026.12.0"
    );

    let package_json: Value = serde_json::from_str(&read(&deploy_file("botid/package.json")))
        .expect("botid/package.json is JSON");
    assert_eq!(package_json["dependencies"]["botid"], json!("1.5.14"));

    let botid_html = read(&deploy_file("botid/botid.html"));
    assert!(
        botid_html.contains("https://cdn.jsdelivr.net/npm/botid@1.5.14/dist/client/core/index.mjs"),
        "botid/botid.html must import botid@1.5.14"
    );
    assert!(
        botid_html.contains("/botid/verify?trial="),
        "botid/botid.html must preserve ?trial=<id> propagation"
    );
}

#[rstest]
#[case::bypassed_wins_over_verified_bot(
    r#"{"bypassed":true,"isHuman":false,"isBot":true,"isVerifiedBot":true}"#,
    "bypassed",
    "https://botid.example/botid/verify",
    "https://challenges.example/botid/verify"
)]
#[case::verified_bot_distinct_from_bot(
    r#"{"bypassed":false,"isHuman":false,"isBot":true,"isVerifiedBot":true}"#,
    "verified_bot",
    "https://botid.example/botid/verify?trial=t-vb-1",
    "https://challenges.example/botid/verify?trial=t-vb-1"
)]
#[case::human(
    r#"{"bypassed":false,"isHuman":true,"isBot":false,"isVerifiedBot":false}"#,
    "human",
    "https://botid.example/botid/verify",
    "https://challenges.example/botid/verify"
)]
#[case::unverified_bot(
    r#"{"bypassed":false,"isHuman":false,"isBot":true,"isVerifiedBot":false}"#,
    "bot",
    "https://botid.example/botid/verify",
    "https://challenges.example/botid/verify"
)]
fn botid_serverless_verifier_distinguishes_verified_bot_from_human_bot_and_bypassed(
    #[case] verification_json: &str,
    #[case] expected_verdict: &str,
    #[case] request_url: &str,
    #[case] expected_upstream_url: &str,
) {
    let env = TestEnv::new();
    let verify_js = deploy_file("botid/api/verify.js");
    let script = r#"
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { pathToFileURL } from "node:url";

const [verifyPath, verificationJson, expectedVerdict, requestUrl, expectedUpstreamUrl] =
  process.argv.slice(1);
const verification = JSON.parse(verificationJson);
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "botid/server") {
      return { shortCircuit: true, url: "botid-stub:server" };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url === "botid-stub:server") {
      return {
        shortCircuit: true,
        format: "module",
        source: "export async function checkBotId() { return globalThis.__botidNext(); }",
      };
    }
    return nextLoad(url, context);
  },
});
globalThis.__botidNext = () => verification;

const calls = [];
globalThis.fetch = async (url, init) => {
  calls.push({ url: String(url), headers: init.headers });
  return new Response("<p>ok</p>", { status: 200 });
};
process.env.PROVING_GROUND_ORIGIN = "https://challenges.example";
process.env.PROVING_GROUND_EDGE_SECRET = "edge-secret-1";

const { POST } = await import(pathToFileURL(verifyPath).href);
const response = await POST(new Request(requestUrl, { method: "POST" }));
assert.equal(response.status, 200);
assert.equal(calls.length, 1);
assert.equal(calls[0].headers["x-proving-ground-edge"], "edge-secret-1");
assert.equal(calls[0].headers["x-proving-ground-botid"], expectedVerdict);
assert.equal(calls[0].url, expectedUpstreamUrl);
"#;
    let output = env
        .process_command("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .arg(&verify_js)
        .arg(verification_json)
        .arg(expected_verdict)
        .arg(request_url)
        .arg(expected_upstream_url)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("node executes BotID verifier unit test");
    assert!(
        output.status.success(),
        "BotID JS unit test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Every secret allowlisted in `ci/secrets.toml` for `proving-ground-online.yml#deploy`.
fn allowlisted_deploy_secrets() -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/secrets.toml");
    let table: toml::Table = toml::from_str(&read(&path)).expect("ci/secrets.toml is TOML");
    table["secret"]
        .as_array()
        .expect("`secret` is an array")
        .iter()
        .filter_map(|entry| {
            let jobs = entry.get("jobs")?.as_array()?;
            let allowed = jobs
                .iter()
                .any(|job| job.as_str() == Some("proving-ground-online.yml#deploy"));
            allowed.then(|| entry.get("name")?.as_str().map(str::to_owned))?
        })
        .collect()
}

#[test]
fn tier_a1_activation_template_parses_and_every_secret_is_wired_and_allowlisted() {
    let template = r#"
origin = "https://challenges.goodfetch.dev"

[turnstile]
site_key = "0x4AAAAAAA_tier_a1_prod_key"
secret_env = "PROVING_GROUND_TURNSTILE_SECRET"

[recaptcha]
site_key = "6Lc_tier_a1_recaptcha_key"
project_id = "goodfetch-proving-ground"
secret_env = "PROVING_GROUND_RECAPTCHA_SECRET"
mode = "score"
min_score = 0.5
expected_action = "proving_ground_verify"

[hcaptcha]
site_key = "hcaptcha-tier-a1-site-key"
secret_env = "PROVING_GROUND_HCAPTCHA_SECRET"
usage = "qa_only"

[edge]
secret_env = "PROVING_GROUND_EDGE_SECRET"

[botid]
origin = "https://botid.goodfetch.dev"
"#;

    let secrets = [
        ("PROVING_GROUND_TURNSTILE_SECRET", "0x4AAAAAAA_prod_secret"),
        ("PROVING_GROUND_RECAPTCHA_SECRET", "gcp-api-key-placeholder"),
        ("PROVING_GROUND_HCAPTCHA_SECRET", "hcaptcha-secret"),
        ("PROVING_GROUND_EDGE_SECRET", "edge-secret"),
    ];
    assert_tasks_start_on_configured_origins(template, &secrets);

    // Also verify checkbox mode for Google reCAPTCHA Essentials.
    let checkbox_template = r#"
origin = "https://challenges.goodfetch.dev"

[recaptcha]
site_key = "6Lc_tier_a1_checkbox_key"
project_id = "goodfetch-proving-ground"
secret_env = "PROVING_GROUND_RECAPTCHA_SECRET"
mode = "checkbox"
"#;
    assert_tasks_start_on_configured_origins(
        checkbox_template,
        &[("PROVING_GROUND_RECAPTCHA_SECRET", "gcp-api-key-placeholder")],
    );

    let workflow = workflow();
    let passed: Vec<(&str, &str)> = workflow["jobs"]
        .as_object()
        .expect("`jobs` is a map")
        .values()
        .filter(|job| environment(job) == Some(ENVIRONMENT))
        .flat_map(|job| job["steps"].as_array().into_iter().flatten())
        .filter_map(|step| step["env"].as_object())
        .flatten()
        .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
        .collect();
    let allowlisted = allowlisted_deploy_secrets();

    for name in [
        "PROVING_GROUND_TURNSTILE_SECRET",
        "PROVING_GROUND_RECAPTCHA_SECRET",
        "PROVING_GROUND_HCAPTCHA_SECRET",
        "PROVING_GROUND_EDGE_SECRET",
        "VERCEL_TOKEN",
        "VERCEL_ORG_ID",
        "VERCEL_PROJECT_ID",
    ] {
        let from_environment = format!("${{{{ secrets.{name} }}}}");
        assert!(
            passed.contains(&(name, from_environment.as_str())),
            "workflow must pass `{name}` from the protected `{ENVIRONMENT}` environment"
        );
        assert!(
            allowlisted.iter().any(|allowed| allowed == name),
            "ci/secrets.toml must allowlist `{name}` for proving-ground-online.yml#deploy"
        );
    }

    let online_toml = deployed_config();
    for marker in [
        "PROVING_GROUND_TURNSTILE_SECRET",
        "PROVING_GROUND_RECAPTCHA_SECRET",
        "PROVING_GROUND_HCAPTCHA_SECRET",
        "PROVING_GROUND_EDGE_SECRET",
        "botid.goodfetch.dev",
        "qa_only",
    ] {
        assert!(
            online_toml.contains(marker),
            "proving-ground/deploy/online.toml must include commented Tier A1 template mentioning `{marker}`"
        );
    }
}

#[test]
fn tier_a2_secrets_are_scoped_to_proving_ground_online_and_allowlisted_for_deploy_only() {
    let workflow = workflow();
    let passed: Vec<(&str, &str)> = workflow["jobs"]
        .as_object()
        .expect("`jobs` is a map")
        .values()
        .filter(|job| environment(job) == Some(ENVIRONMENT))
        .flat_map(|job| job["steps"].as_array().into_iter().flatten())
        .filter_map(|step| step["env"].as_object())
        .flatten()
        .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
        .collect();

    let secrets_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/secrets.toml");
    let secrets_table: toml::Table =
        toml::from_str(&read(&secrets_path)).expect("ci/secrets.toml is TOML");
    let entries = secrets_table["secret"]
        .as_array()
        .expect("`secret` is an array");

    for name in [
        "PROVING_GROUND_CASTLE_SECRET",
        "PROVING_GROUND_FRIENDLY_CAPTCHA_SECRET",
    ] {
        let from_environment = format!("${{{{ secrets.{name} }}}}");
        assert!(
            passed.contains(&(name, from_environment.as_str())),
            "workflow must pass `{name}` inside the protected `{ENVIRONMENT}` job"
        );
        let entry = entries
            .iter()
            .find(|entry| entry.get("name").and_then(toml::Value::as_str) == Some(name))
            .unwrap_or_else(|| panic!("ci/secrets.toml must register `{name}`"));
        let jobs: Vec<&str> = entry["jobs"]
            .as_array()
            .expect("`jobs` is an array")
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(
            jobs,
            vec!["proving-ground-online.yml#deploy"],
            "ci/secrets.toml must scope `{name}` to proving-ground-online.yml#deploy alone"
        );
    }
}

#[test]
fn tier_b_aws_waf_single_switch_config_uses_dns_only_edge_origin_with_zero_code_changes() {
    let config = r#"
origin = "https://challenges.goodfetch.dev"

[edge]
secret_env = "PROVING_GROUND_EDGE_SECRET"

[aws_waf]
origin = "https://aws.challenges.goodfetch.dev"
"#;
    assert_tasks_start_on_configured_origins(
        config,
        &[("PROVING_GROUND_EDGE_SECRET", "edge-secret")],
    );

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start_with_env(
        &online_arguments(&env, config),
        &[("PROVING_GROUND_EDGE_SECRET", "edge-secret")],
    );
    let tasks = challenge_tasks(&proving_ground);
    assert_eq!(
        tasks,
        vec![(
            "challenges/8".to_owned(),
            "https://aws.challenges.goodfetch.dev/aws_waf".to_owned(),
        )]
    );
}
