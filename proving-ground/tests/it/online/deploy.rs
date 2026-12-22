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

/// Every `secret_env` named by `config`.
fn secret_names_in(config: &str) -> Vec<String> {
    let table: toml::Table = toml::from_str(config).expect("the configuration is TOML");
    table
        .values()
        .filter_map(|section| section.get("secret_env")?.as_str())
        .map(str::to_owned)
        .collect()
}

/// Every `secret_env` the deployed configuration names.
fn secret_names() -> Vec<String> {
    secret_names_in(&deployed_config())
}

/// Returns `online.toml` with every commented `[section]` template block
/// uncommented once (keeping double-commented optional lines like `# # key`
/// commented), so tests parse the actual committed activation templates.
fn uncomment_online_templates(config: &str) -> String {
    let mut out = String::new();
    let mut in_template_section = false;
    for line in config.lines() {
        if let Some(rest) = line.strip_prefix("# ") {
            let trimmed = rest.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_template_section = true;
            }
            if in_template_section {
                out.push_str(rest);
                out.push('\n');
                continue;
            }
        } else if line.trim() == "#" || line.trim().is_empty() {
            in_template_section = false;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Every `(name, value)` environment pair passed by jobs running under the
/// protected [`ENVIRONMENT`].
fn protected_environment_env(workflow: &Value) -> Vec<(&str, &str)> {
    workflow["jobs"]
        .as_object()
        .expect("`jobs` is a map")
        .values()
        .filter(|job| environment(job) == Some(ENVIRONMENT))
        .flat_map(|job| job["steps"].as_array().into_iter().flatten())
        .filter_map(|step| step["env"].as_object())
        .flatten()
        .filter_map(|(name, value)| Some((name.as_str(), value.as_str()?)))
        .collect()
}

/// The value assigned to `name=` on its own line in `script`.
fn shell_assignment<'a>(script: &'a str, name: &str) -> &'a str {
    let prefix = format!("{name}=");
    script
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("deploy.sh sets `{name}=`"))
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
    let passed = protected_environment_env(&workflow);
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
    let goaway = format!(
        "http://{}",
        unit_environment("goodfetch-goaway.service", "GOAWAY_BIND")
    );
    let xcaddy = format!(
        "http://{}",
        unit_environment("goodfetch-xcaddy.service", "XCADDY_BIND")
    );
    let bunkerweb = format!(
        "http://{}",
        unit_environment("goodfetch-bunkerweb.service", "BUNKERWEB_BIND")
    );

    assert_eq!(
        tunnel["ingress"],
        json!([
            {
                "hostname": "challenges.goodfetch.dev",
                "path": "^/(anubis(_metarefresh|_preact)?|\\.within\\.website/)",
                "service": anubis,
                "originRequest": { "httpHostHeader": HOST },
            },
            {
                "hostname": "challenges.goodfetch.dev",
                "path": "^/(goaway(/|$)|\\.well-known/\\.go-away(/|$))",
                "service": goaway,
                "originRequest": { "httpHostHeader": HOST },
            },
            {
                "hostname": "challenges.goodfetch.dev",
                "path": "^/(coraza|cerberus|caddy_defender|crowdsec)(/|$)",
                "service": xcaddy,
                "originRequest": { "httpHostHeader": HOST },
            },
            {
                "hostname": "challenges.goodfetch.dev",
                "path": "^/bunkerweb(/|$)",
                "service": bunkerweb,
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
fn deploy_script_pins_cloudflared_version_and_sha256_digest() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    let version = shell_assignment(&deploy_sh, "CLOUDFLARED_VERSION");
    let sha256 = shell_assignment(&deploy_sh, "CLOUDFLARED_SHA256");

    assert!(
        !version.is_empty() && version != "latest" && version.contains('.'),
        "deploy.sh must pin an explicit CLOUDFLARED_VERSION, got `{version}`"
    );
    assert!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "deploy.sh must pin a 64-hex lowercase SHA-256 digest for CLOUDFLARED_SHA256, got `{sha256}`"
    );
}

#[test]
fn botid_manifests_pin_matching_version_and_propagate_trial_query() {
    let package_json: Value = serde_json::from_str(&read(&deploy_file("botid/package.json")))
        .expect("botid/package.json is JSON");
    let version = package_json["dependencies"]["botid"]
        .as_str()
        .expect("botid/package.json pins dependencies.botid");
    let botid_html = read(&deploy_file("botid/botid.html"));
    let expected_import =
        format!("https://cdn.jsdelivr.net/npm/botid@{version}/dist/client/core/index.mjs");

    assert!(
        !version.is_empty() && !version.starts_with(['^', '~', '*', '>', '<', '=']),
        "botid/package.json must use an exact version pin, got `{version}`"
    );
    assert!(
        botid_html.contains(&expected_import),
        "botid/botid.html must import the same pinned version as botid/package.json (`{expected_import}`)"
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
fn commented_activation_templates_in_online_toml_parse_and_start_on_configured_origins() {
    let uncommented = uncomment_online_templates(&deployed_config());
    let table: toml::Table =
        toml::from_str(&uncommented).expect("uncommented online.toml templates are valid TOML");
    for section in [
        "turnstile",
        "recaptcha",
        "edge",
        "botid",
        "hcaptcha",
        "castle",
        "ai_labyrinth",
        "friendly_captcha",
        "altcha_his",
        "cap",
        "anubis_metarefresh",
        "anubis_preact",
        "goaway",
        "coraza",
        "cerberus",
        "caddy_defender",
        "iocaine",
        "hellpot",
        "crowdsec",
        "bunkerweb",
    ] {
        assert!(
            table.contains_key(section),
            "proving-ground/deploy/online.toml must include commented `[{section}]` activation template"
        );
    }
    assert_eq!(table["hcaptcha"]["usage"].as_str(), Some("qa_only"));
    assert_eq!(
        table["botid"]["origin"].as_str(),
        Some("https://botid.goodfetch.dev")
    );
    let names = secret_names_in(&uncommented);
    let secrets: Vec<(&str, &str)> = names
        .iter()
        .map(|name| (name.as_str(), "0x4AAAAAAA_template_secret"))
        .collect();

    assert_tasks_start_on_configured_origins(&uncommented, &secrets);
}

#[test]
fn every_activation_template_secret_is_wired_in_workflow_and_allowlisted() {
    let uncommented = uncomment_online_templates(&deployed_config());
    let mut names = secret_names_in(&uncommented);
    names.extend([
        "CLOUDFLARE_API_TOKEN".to_owned(),
        "CLOUDFLARE_ACCOUNT_ID".to_owned(),
        "VERCEL_TOKEN".to_owned(),
        "VERCEL_ORG_ID".to_owned(),
        "VERCEL_PROJECT_ID".to_owned(),
    ]);
    let workflow = workflow();
    let passed = protected_environment_env(&workflow);
    let allowlisted = allowlisted_deploy_secrets();

    assert_ne!(names, Vec::<String>::new());
    for name in &names {
        let from_environment = format!("${{{{ secrets.{name} }}}}");
        assert!(
            passed.contains(&(name.as_str(), from_environment.as_str())),
            "workflow must pass `{name}` from the protected `{ENVIRONMENT}` environment"
        );
        assert!(
            allowlisted.iter().any(|allowed| allowed == name),
            "ci/secrets.toml must allowlist `{name}` for proving-ground-online.yml#deploy"
        );
    }
}

#[test]
fn tier_a2_secrets_are_scoped_to_proving_ground_online_and_allowlisted_for_deploy_only() {
    let workflow = workflow();
    let passed = protected_environment_env(&workflow);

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

const CAP_WORKER_TEST_SCRIPT: &str = r#"
import assert from "node:assert/strict";
import crypto from "node:crypto";
import { pathToFileURL } from "node:url";

const [workerPath] = process.argv.slice(1);
const { default: worker } = await import(pathToFileURL(workerPath).href);

// Reproduces @cap.js/server's deterministic FNV-1a PRNG to solve real SHA-256 PoW.
function prng(seed, length) {
  let hash = 2166136261;
  for (let i = 0; i < seed.length; i += 1) {
    hash ^= seed.charCodeAt(i);
    hash += (hash << 1) + (hash << 4) + (hash << 7) + (hash << 8) + (hash << 24);
  }
  let state = hash >>> 0;
  let result = "";
  while (result.length < length) {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    state >>>= 0;
    result += state.toString(16).padStart(8, "0");
  }
  return result.substring(0, length);
}

function solve(salt, target) {
  for (let nonce = 0; nonce < 1_000_000; nonce += 1) {
    const digest = crypto.createHash("sha256").update(salt + nonce).digest("hex");
    if (digest.startsWith(target)) return nonce;
  }
  throw new Error("no solution found");
}

const baseEnv = {
  CAP_SITE_KEY: "proving-ground-cap",
  PROVING_GROUND_CAP_SECRET: "cap-sec-1",
  CAP_CHALLENGE_COUNT: "2",
  CAP_CHALLENGE_SIZE: "16",
  CAP_CHALLENGE_DIFFICULTY: "2",
};

const post = (path, body, env = baseEnv) =>
  worker.fetch(
    new Request(`https://cap.goodfetch.dev/proving-ground-cap/${path}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    }),
    env,
    {},
  );

// 1. Issue a real challenge from @cap.js/server@4.0.5.
const chResp = await post("challenge", {});
assert.equal(chResp.status, 200);
const ch = await chResp.json();
assert.equal(ch.challenge.c, 2);
assert.ok(typeof ch.token === "string" && ch.token.length > 0);

// 2. Solve all real SHA-256 sub-challenges and redeem for a verification token.
const solutions = Array.from({ length: ch.challenge.c }, (_, idx) => {
  const i = idx + 1;
  return solve(prng(`${ch.token}${i}`, ch.challenge.s), prng(`${ch.token}${i}d`, ch.challenge.d));
});
const redeemResp = await post("redeem", { token: ch.token, solutions });
assert.equal(redeemResp.status, 200);
const redeemed = await redeemResp.json();
assert.equal(redeemed.success, true);
assert.ok(typeof redeemed.token === "string" && redeemed.token.includes(":"));

// 3. Real siteverify accepts valid secret + real redeemed token once.
const ok = await post("siteverify", { secret: "cap-sec-1", response: redeemed.token });
assert.equal(ok.status, 200);
assert.deepEqual(await ok.json(), { success: true });

// 4. Replay of the redeemed token fails closed.
const replay = await post("siteverify", { secret: "cap-sec-1", response: redeemed.token });
assert.equal(replay.status, 200);
assert.deepEqual(await replay.json(), { success: false, "error-codes": ["invalid-input-response"] });

// 5. Wrong secret is rejected with 403.
const badSecret = await post("siteverify", { secret: "wrong", response: redeemed.token });
assert.equal(badSecret.status, 403);
assert.deepEqual(await badSecret.json(), { success: false, "error-codes": ["invalid-input-secret"] });

// 6. Forged token is rejected.
const badToken = await post("siteverify", { secret: "cap-sec-1", response: "forged:token" });
assert.equal(badToken.status, 200);
assert.deepEqual(await badToken.json(), { success: false, "error-codes": ["invalid-input-response"] });

// 7. Missing secret env fails closed with 500.
const missingEnv = await post("siteverify", {}, { CAP_SITE_KEY: "proving-ground-cap" });
assert.equal(missingEnv.status, 500);
"#;

/// Returns whether `root` or any descendant contains an entry named `target`.
fn contains_file_named(root: &Path, target: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_name() == target {
            return true;
        }
        let path = entry.path();
        if path.is_dir() && contains_file_named(&path, target) {
            return true;
        }
    }
    false
}

#[test]
fn cap_workers_bundle_installs_real_cap_server_and_verifies_end_to_end() {
    let package_json: Value = serde_json::from_str(&read(&deploy_file("cap/package.json")))
        .expect("cap/package.json is JSON");
    assert_eq!(
        package_json["dependencies"]["@cap.js/server"].as_str(),
        Some("file:./vendor/server-4.0.5.tgz")
    );
    let lockfile: Value = serde_json::from_str(&read(&deploy_file("cap/package-lock.json")))
        .expect("cap/package-lock.json is JSON");
    assert_eq!(
        lockfile["packages"]["node_modules/@cap.js/server"]["version"].as_str(),
        Some("4.0.5")
    );
    let wrangler = read(&deploy_file("cap/wrangler.toml"));
    assert!(
        wrangler.contains("cap.goodfetch.dev"),
        "cap/wrangler.toml must bind cap.goodfetch.dev custom domain"
    );
    assert!(
        wrangler.contains("main = \"worker.mjs\""),
        "cap/wrangler.toml must point at worker.mjs"
    );

    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert!(
        deploy_sh.contains("npm ci --omit=dev --offline --no-audit --no-fund --no-update-notifier"),
        "deploy.sh must run offline npm ci without update-notifier in deploy/cap/ before wrangler deploy"
    );
    assert!(
        deploy_sh.contains("PROVING_GROUND_CAPD_BIN"),
        "deploy.sh must fail closed when mode=loopback lacks PROVING_GROUND_CAPD_BIN"
    );
    let cap_unit = read(&deploy_file("goodfetch-cap.service"));
    assert!(
        cap_unit.contains("Environment=SERVER_HOSTNAME=127.0.0.1")
            && cap_unit.contains("Environment=SERVER_PORT=8924"),
        "goodfetch-cap.service must use capd's SERVER_HOSTNAME/SERVER_PORT env vars"
    );

    // Stage deploy/cap/ into a clean temp dir and run real offline `npm ci` + `worker.mjs`
    // against the real `@cap.js/server@4.0.5` package (zero `registerHooks` stubs).
    let env = TestEnv::new();
    let stage = env.folder().join("cap-stage");
    std::fs::create_dir_all(stage.join("vendor")).expect("create cap stage");
    for rel in [
        "package.json",
        "package-lock.json",
        "worker.mjs",
        "vendor/server-4.0.5.tgz",
    ] {
        std::fs::copy(deploy_file(&format!("cap/{rel}")), stage.join(rel))
            .expect("copy cap bundle file");
    }
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let npm_out = env
        .process_command(npm)
        .args([
            "ci",
            "--omit=dev",
            "--offline",
            "--no-audit",
            "--no-fund",
            "--no-update-notifier",
        ])
        .current_dir(&stage)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .env("npm_config_update_notifier", "false")
        .env("NO_UPDATE_NOTIFIER", "1")
        .output()
        .expect("npm ci installs real @cap.js/server@4.0.5 offline");
    assert!(
        npm_out.status.success(),
        "offline npm ci failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&npm_out.stdout),
        String::from_utf8_lossy(&npm_out.stderr)
    );
    assert!(
        !contains_file_named(env.folder(), "_update-notifier-last-checked"),
        "offline npm ci must not invoke update-notifier or write _update-notifier-last-checked"
    );

    let output = env
        .process_command("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(CAP_WORKER_TEST_SCRIPT)
        .arg(stage.join("worker.mjs"))
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("node executes real cap worker end-to-end");
    assert!(
        output.status.success(),
        "cap worker end-to-end test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn anubis_v1_29_0_pin_policy_routes_and_ed25519_keypair_derivation_align() {
    use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
    use ed25519_dalek::{Signer as _, SigningKey};

    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert_eq!(shell_assignment(&deploy_sh, "ANUBIS_VERSION"), "1.29.0");
    let sha256 = shell_assignment(&deploy_sh, "ANUBIS_SHA256");
    assert!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "ANUBIS_SHA256 must be 64 lowercase hex digits, got `{sha256}`"
    );
    assert_eq!(
        unit_environment("goodfetch-anubis.service", "POLICY_FNAME"),
        "/opt/goodfetch-proving-ground/anubis-policies.yaml"
    );
    let policies = read(&deploy_file("anubis-policies.yaml"));
    for required in [
        "^/anubis($|\\?)",
        "^/anubis_metarefresh($|\\?)",
        "^/anubis_preact($|\\?)",
        "algorithm: metarefresh",
        "algorithm: preact",
    ] {
        assert!(
            policies.contains(required),
            "anubis-policies.yaml missing `{required}`"
        );
    }

    // Prove `deploy.sh --derive-ed25519-pub` derives the exact Ed25519 public key
    // that `goodfetch-proving-ground` verifies against an Anubis-signed EdDSA JWT.
    let env = TestEnv::new();
    let seed = [7_u8; 32];
    let seed_hex = HEXLOWER.encode(&seed);
    let signing_key = SigningKey::from_bytes(&seed);
    let expected_pub = HEXLOWER.encode(signing_key.verifying_key().as_bytes());
    let derived = env
        .process_command("bash")
        .arg(deploy_file("deploy.sh"))
        .arg("--derive-ed25519-pub")
        .arg(&seed_hex)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("deploy.sh --derive-ed25519-pub executes");
    assert!(
        derived.status.success(),
        "derive failed: {}",
        String::from_utf8_lossy(&derived.stderr)
    );
    let derived_pub = String::from_utf8_lossy(&derived.stdout).trim().to_owned();
    assert_eq!(derived_pub, expected_pub);

    let pg = super::online(
        &env,
        "[anubis]\nsecret_env = \"ANUBIS_KEY\"\nalgorithm = \"ed25519\"\n",
        ("ANUBIS_KEY", &derived_pub),
    );
    let now = i64::try_from(super::unix_seconds()).expect("unix seconds");
    let header = BASE64URL_NOPAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
    let payload = BASE64URL_NOPAD.encode(
        serde_json::json!({ "challenge": "c", "method": "fast", "iat": now, "nbf": now - 60, "exp": now + 3600 })
            .to_string()
            .as_bytes(),
    );
    let signing_input = format!("{header}.{payload}");
    let sig = BASE64URL_NOPAD.encode(&signing_key.sign(signing_input.as_bytes()).to_bytes());
    let token = format!("{signing_input}.{sig}");
    pg.get_with_cookie(
        &pg.url(super::HOST, "/anubis"),
        Some(&format!("techaro.lol-anubis-auth={token}")),
    );
    assert_eq!(super::verdicts(&pg)[0]["outcome"], "passed");

    // Prove `deploy.sh --validate-anubis` accepts consistent sections and refuses
    // mismatched algorithms or secret_env names across enabled Anubis sections.
    let consistent = env.folder().join("anubis-ok.toml");
    std::fs::write(
        &consistent,
        "[anubis]\nsecret_env = \"K\"\nalgorithm = \"ed25519\"\n[anubis_preact]\nsecret_env = \"K\"\nalgorithm = \"eddsa\"\n",
    )
    .expect("write consistent toml");
    let ok_val = env
        .process_command("bash")
        .arg(deploy_file("deploy.sh"))
        .arg("--validate-anubis")
        .arg(&consistent)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("validate consistent anubis");
    assert!(ok_val.status.success());
    assert_eq!(String::from_utf8_lossy(&ok_val.stdout).trim(), "ed25519 K");

    let mismatch = env.folder().join("anubis-bad.toml");
    std::fs::write(
        &mismatch,
        "[anubis]\nsecret_env = \"K\"\nalgorithm = \"hs512\"\n[anubis_preact]\nsecret_env = \"K\"\nalgorithm = \"ed25519\"\n",
    )
    .expect("write mismatch toml");
    let bad_val = env
        .process_command("bash")
        .arg(deploy_file("deploy.sh"))
        .arg("--validate-anubis")
        .arg(&mismatch)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("validate mismatch anubis");
    assert!(!bad_val.status.success());
}

#[test]
fn goaway_and_xcaddy_units_configs_and_workflow_align_with_pinned_versions() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert_eq!(shell_assignment(&deploy_sh, "GOAWAY_VERSION"), "0.7.0");
    assert_eq!(
        shell_assignment(&deploy_sh, "CORAZA_CADDY_VERSION"),
        "v2.6.2"
    );
    assert_eq!(shell_assignment(&deploy_sh, "OWASP_CRS_VERSION"), "4.31.0");
    let crs_sha = shell_assignment(&deploy_sh, "OWASP_CRS_SHA256");
    assert!(
        crs_sha.len() == 64
            && crs_sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "OWASP_CRS_SHA256 must be 64 lowercase hex digits, got `{crs_sha}`"
    );
    assert_eq!(shell_assignment(&deploy_sh, "CERBERUS_VERSION"), "v0.5.0");
    assert_eq!(
        shell_assignment(&deploy_sh, "CADDY_DEFENDER_VERSION"),
        "v0.10.2"
    );

    assert_goaway_unit_and_yaml_schema();
    assert_non_crowdsec_caddyfile_and_workflow_pins();
}

fn assert_goaway_unit_and_yaml_schema() {
    let goaway_unit = read(&deploy_file("goodfetch-goaway.service"));
    let xcaddy_unit = read(&deploy_file("goodfetch-xcaddy.service"));
    for (name, unit) in [
        ("goodfetch-goaway.service", &goaway_unit),
        ("goodfetch-xcaddy.service", &xcaddy_unit),
    ] {
        for directive in [
            "DynamicUser=yes",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "CapabilityBoundingSet=",
        ] {
            assert!(
                unit.contains(directive),
                "{name} missing hardened directive `{directive}`"
            );
        }
    }
    assert!(
        xcaddy_unit.contains("EnvironmentFile=/etc/goodfetch-proving-ground/edge.env"),
        "goodfetch-xcaddy.service must load edge.env"
    );
    assert!(
        goaway_unit.contains("--config /opt/goodfetch-proving-ground/goaway-config.yaml")
            && goaway_unit.contains("--policy /opt/goodfetch-proving-ground/goaway-policy.yaml"),
        "goodfetch-goaway.service must pass both --config and --policy: {goaway_unit}"
    );
    assert_eq!(
        unit_environment("goodfetch-goaway.service", "GOAWAY_BIND"),
        "127.0.0.1:8925"
    );
    assert_eq!(
        unit_environment("goodfetch-xcaddy.service", "XCADDY_BIND"),
        "127.0.0.1:8926"
    );

    let goaway_config: Value =
        serde_saphyr::from_str(&read(&deploy_file("goaway-config.yaml"))).expect("valid YAML");
    assert_eq!(goaway_config["bind"]["address"], "127.0.0.1:8925");
    assert_eq!(
        goaway_config["backends"]["challenges.test"]["url"],
        "http://127.0.0.1:8929"
    );
    assert!(
        goaway_config["backends"]["challenges.test"]["headers"].is_null(),
        "GoAway v0.7.0 Backend has no `headers:` field"
    );

    let goaway_policy: Value =
        serde_saphyr::from_str(&read(&deploy_file("goaway-policy.yaml"))).expect("valid YAML");
    assert!(
        goaway_policy["bind"].is_null() && goaway_policy["backends"].is_null(),
        "bind/backends belong in goaway-config.yaml, not goaway-policy.yaml"
    );
    assert_eq!(
        goaway_policy["challenges"]["js-pow-sha256"]["runtime"],
        "js"
    );
    assert_eq!(
        goaway_policy["challenges"]["meta-refresh"]["runtime"],
        "refresh"
    );
    assert_eq!(goaway_policy["challenges"]["cookie"]["runtime"], "cookie");
    let rules = goaway_policy["rules"].as_array().expect("rules list");
    assert_eq!(rules.len(), 3);
    for rule in rules {
        assert!(
            rule["children"].is_null(),
            "GoAway v0.7.0 CHALLENGE rules use settings.challenges, not children: {rule}"
        );
        assert!(
            !rule["settings"]["challenges"]
                .as_array()
                .expect("settings.challenges")
                .is_empty(),
            "rule missing settings.challenges: {rule}"
        );
    }
}

fn assert_non_crowdsec_caddyfile_and_workflow_pins() {
    let env = TestEnv::new();
    let without_cs = env.folder().join("Caddyfile.no-cs");
    let with_cs = env.folder().join("Caddyfile.with-cs");
    for (flag, out) in [("false", &without_cs), ("true", &with_cs)] {
        let rendered = env
            .process_command("bash")
            .arg(deploy_file("deploy.sh"))
            .arg("--render-caddyfile")
            .arg(flag)
            .arg(out)
            .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
            .output()
            .expect("render_caddyfile runs");
        assert!(
            rendered.status.success(),
            "render_caddyfile {flag} failed: {}",
            String::from_utf8_lossy(&rendered.stderr)
        );
    }
    let caddyfile_no_cs = read(&without_cs);
    assert!(
        !caddyfile_no_cs.contains("CROWDSEC_BOUNCER_API_KEY")
            && !caddyfile_no_cs.contains("handle /crowdsec*"),
        "non-CrowdSec Caddyfile must omit crowdsec global app and handler: {caddyfile_no_cs}"
    );
    for required in [
        "127.0.0.1:8926",
        "127.0.0.1:8929",
        "coraza_waf",
        "crs-setup.conf",
        "cerberus",
        "defender",
        "/coraza*",
        "/cerberus*",
        "/caddy_defender*",
        "/goaway*",
        "X-Proving-Ground-Edge",
        "X-Proving-Ground-Goaway passed",
        "X-Proving-Ground-Coraza",
        "X-Proving-Ground-Cerberus",
        "X-Proving-Ground-Caddy-Defender",
        "http://127.0.0.1:8920",
    ] {
        assert!(
            caddyfile_no_cs.contains(required),
            "Caddyfile missing `{required}`"
        );
    }

    let workflow_text = read(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/workflows/proving-ground-online.yml"),
    );
    for pinned in [
        "816d0fef904ecfac9c2d26c7d1ca5c27beeb2f9b",
        "coraza-caddy/v2@v2.6.2",
        "cerberus@v0.5.0",
        "caddy-defender@v0.10.2",
    ] {
        assert!(
            workflow_text.contains(pinned),
            "proving-ground-online.yml must pin `{pinned}`"
        );
    }
    assert!(
        !workflow_text.contains("--branch v0.7.0") && !workflow_text.contains("--branch v0.5.4"),
        "workflow must pin go-away and HellPot by immutable commit SHA, not mutable git tags"
    );
}

#[test]
fn iocaine_and_hellpot_units_and_pins_align() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert_eq!(shell_assignment(&deploy_sh, "IOCAINE_VERSION"), "3.6.0");
    assert_eq!(shell_assignment(&deploy_sh, "HELLPOT_VERSION"), "0.5.4");

    for (name, var, expected_bind) in [
        (
            "goodfetch-iocaine.service",
            "IOCAINE_BIND",
            "127.0.0.1:8927",
        ),
        (
            "goodfetch-hellpot.service",
            "HELLPOT_BIND",
            "127.0.0.1:8928",
        ),
    ] {
        let unit = read(&deploy_file(name));
        for directive in [
            "DynamicUser=yes",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "CapabilityBoundingSet=",
        ] {
            assert!(
                unit.contains(directive),
                "{name} missing hardened directive `{directive}`"
            );
        }
        assert_eq!(unit_environment(name, var), expected_bind);
    }

    let iocaine_unit = read(&deploy_file("goodfetch-iocaine.service"));
    assert!(
        iocaine_unit
            .contains("--config-path /opt/goodfetch-proving-ground/iocaine-config.kdl start")
            && iocaine_unit.contains("StateDirectory=goodfetch-iocaine"),
        "goodfetch-iocaine.service must invoke `iocaine --config-path ... start` with StateDirectory"
    );
    let iocaine_kdl = read(&deploy_file("iocaine-config.kdl"));
    for required in [
        "http-server default",
        "bind \"127.0.0.1:8927\"",
        "use handler-from=default",
        "declare-handler default language=roto",
        "state-directory \"/var/lib/goodfetch-iocaine\"",
    ] {
        assert!(
            iocaine_kdl.contains(required),
            "iocaine-config.kdl missing valid v3.6.0 directive `{required}`"
        );
    }
    assert!(
        !iocaine_kdl.contains("server main") && !iocaine_kdl.contains("generator markov"),
        "iocaine-config.kdl must not use invalid pre-v3 KDL schema"
    );

    // cloudflared.yml must NOT bypass goodfetch-proving-ground (127.0.0.1:8920)
    // directly to Iocaine (8927) or HellPot (8928).
    let tunnel: Value =
        serde_saphyr::from_str(&read(&deploy_file("cloudflared.yml"))).expect("valid tunnel YAML");
    for entry in tunnel["ingress"].as_array().expect("ingress list") {
        let service = entry["service"].as_str().unwrap_or_default();
        assert!(
            service != "http://127.0.0.1:8927" && service != "http://127.0.0.1:8928",
            "cloudflared.yml must route /iocaine/trap/* and /hellpot/trap/* through 127.0.0.1:8920, not {service}"
        );
    }

    let workflow_text = read(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/workflows/proving-ground-online.yml"),
    );
    for pinned in [
        "iocaine",
        "3.6.0",
        "87b1e6579e1f7be0362699bdcc5f2aaa56df61c1",
    ] {
        assert!(
            workflow_text.contains(pinned),
            "proving-ground-online.yml must pin `{pinned}`"
        );
    }
}

#[test]
fn crowdsec_local_lapi_appsec_unit_and_caddy_bouncer_align() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert_eq!(shell_assignment(&deploy_sh, "CROWDSEC_VERSION"), "1.8.3");
    assert_eq!(
        shell_assignment(&deploy_sh, "CADDY_CROWDSEC_VERSION"),
        "v0.15.1"
    );
    let crowdsec_sha = shell_assignment(&deploy_sh, "CROWDSEC_SHA256");
    assert!(
        crowdsec_sha.len() == 64
            && crowdsec_sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "CROWDSEC_SHA256 must be 64 lowercase hex digits, got `{crowdsec_sha}`"
    );

    let crowdsec_unit = read(&deploy_file("goodfetch-crowdsec.service"));
    let crowdsec_active: String = crowdsec_unit
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !crowdsec_active.contains("-no-cs"),
        "goodfetch-crowdsec.service must not pass -no-cs (disables local AppSec listener)"
    );
    for directive in [
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "PrivateDevices=yes",
        "CapabilityBoundingSet=",
        "ReadWritePaths=/etc/crowdsec /var/lib/crowdsec",
    ] {
        assert!(
            crowdsec_unit.contains(directive),
            "goodfetch-crowdsec.service missing `{directive}`"
        );
    }

    let crowdsec_config = read(&deploy_file("crowdsec-config.yaml"));
    assert!(
        crowdsec_config.contains("127.0.0.1:8080"),
        "crowdsec-config.yaml must bind local LAPI on 127.0.0.1:8080"
    );
    assert!(
        crowdsec_config.contains("online_client: null")
            || crowdsec_config.contains("enable: false"),
        "crowdsec-config.yaml must explicitly disable CAPI / external telemetry"
    );
    let crowdsec_appsec: Value =
        serde_saphyr::from_str(&read(&deploy_file("crowdsec-appsec.yaml")))
            .expect("valid crowdsec-appsec YAML");
    assert_eq!(crowdsec_appsec["listen_addr"], "127.0.0.1:7422");
    assert!(
        crowdsec_appsec["appsec_config"].is_null(),
        "crowdsec-appsec.yaml must not set duplicate singular appsec_config"
    );
    assert_eq!(
        crowdsec_appsec["appsec_configs"],
        serde_json::json!(["crowdsecurity/appsec-default"]),
        "crowdsec-appsec.yaml must reference appsec-config name crowdsecurity/appsec-default, not Hub collection names"
    );
    for required in [
        "cscli -c /etc/crowdsec/config.yaml hub update",
        "cscli -c /etc/crowdsec/config.yaml machines add -a --force",
        "cscli -c /etc/crowdsec/config.yaml bouncers delete goodfetch-xcaddy",
        "cscli -c /etc/crowdsec/config.yaml collections install crowdsecurity/appsec-virtual-patching crowdsecurity/appsec-generic-rules --force",
    ] {
        assert!(
            deploy_sh.contains(required),
            "deploy.sh missing CrowdSec provisioning step `{required}`"
        );
    }

    assert_crowdsec_caddy_bouncer_and_workflow();
}

fn assert_crowdsec_caddy_bouncer_and_workflow() {
    let env = TestEnv::new();
    let rendered_path = env.folder().join("Caddyfile.crowdsec");
    let rendered = env
        .process_command("bash")
        .arg(deploy_file("deploy.sh"))
        .arg("--render-caddyfile")
        .arg("true")
        .arg(&rendered_path)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("render_caddyfile true executes");
    assert!(rendered.status.success());
    let caddyfile = read(&rendered_path);
    for required in [
        "api_url http://127.0.0.1:8080",
        "appsec_url http://127.0.0.1:7422",
        "appsec_fail_open false",
        "handle /crowdsec*",
        "X-Proving-Ground-Crowdsec passed",
    ] {
        assert!(
            caddyfile.contains(required),
            "rendered CrowdSec Caddyfile missing `{required}`"
        );
    }

    let workflow_text = read(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/workflows/proving-ground-online.yml"),
    );
    for pinned in [
        "caddy-crowdsec-bouncer/http@v0.15.1",
        "caddy-crowdsec-bouncer/appsec@v0.15.1",
    ] {
        assert!(
            workflow_text.contains(pinned),
            "proving-ground-online.yml must pin `{pinned}`"
        );
    }
}

#[test]
fn dual_arch_amd64_and_arm64_checksums_and_workflow_parameterization_align() {
    let deploy_sh = read(&deploy_file("deploy.sh"));
    for var in [
        "CLOUDFLARED_SHA256",
        "CLOUDFLARED_SHA256_ARM64",
        "ANUBIS_SHA256",
        "ANUBIS_SHA256_ARM64",
        "CROWDSEC_SHA256",
        "CROWDSEC_SHA256_ARM64",
    ] {
        let digest = shell_assignment(&deploy_sh, var);
        assert!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "deploy.sh `{var}` must be 64 lowercase hex digits, got `{digest}`"
        );
    }
    assert_ne!(
        shell_assignment(&deploy_sh, "CLOUDFLARED_SHA256"),
        shell_assignment(&deploy_sh, "CLOUDFLARED_SHA256_ARM64"),
        "amd64 and arm64 cloudflared digests must differ"
    );
    assert_ne!(
        shell_assignment(&deploy_sh, "ANUBIS_SHA256"),
        shell_assignment(&deploy_sh, "ANUBIS_SHA256_ARM64"),
        "amd64 and arm64 anubis digests must differ"
    );

    let env = TestEnv::new();
    for (input, expected_ok) in [
        ("amd64", true),
        ("x86_64", true),
        ("arm64", true),
        ("aarch64", true),
        ("s390x", false),
    ] {
        let output = env
            .process_command("bash")
            .arg(deploy_file("deploy.sh"))
            .arg("--check-arch")
            .arg(input)
            .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
            .output()
            .expect("deploy.sh --check-arch executes");
        assert_eq!(
            output.status.success(),
            expected_ok,
            "deploy.sh --check-arch {input}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let workflow_text = read(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.github/workflows/proving-ground-online.yml"),
    );
    for required in [
        "PROVING_GROUND_DEPLOY_ARCH",
        "aarch64-unknown-linux-gnu",
        "arm64",
        "amd64",
    ] {
        assert!(
            workflow_text.contains(required),
            "proving-ground-online.yml missing multi-arch support `{required}`"
        );
    }
}

#[rstest]
#[case::one_gib_with_swap("1024", "4096", false)]
#[case::two_gib_with_swap("2048", "4096", false)]
#[case::three_gib_with_swap("3072", "4096", false)]
#[case::four_gib_no_swap("4096", "0", false)]
#[case::six_gib_no_swap("6144", "0", false)]
#[case::four_gib_with_swap("4096", "2048", true)]
#[case::eight_gib_no_swap("8192", "0", true)]
#[case::twelve_gib_oci_arm64("12288", "0", true)]
fn bunkerweb_ram_gate_refuses_under_floor_and_allows_compliant_hosts(
    #[case] ram_mib: &str,
    #[case] swap_mib: &str,
    #[case] expected_allowed: bool,
) {
    let env = TestEnv::new();
    let output = env
        .process_command("bash")
        .arg(deploy_file("deploy.sh"))
        .arg("--check-bunkerweb-ram")
        .arg(ram_mib)
        .arg(swap_mib)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("deploy.sh --check-bunkerweb-ram executes");
    assert_eq!(
        output.status.success(),
        expected_allowed,
        "ram={ram_mib}MiB swap={swap_mib}MiB: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn bunkerweb_unit_enforces_rootless_podman_agpl_isolation_and_hard_exclusions() {
    let unit = read(&deploy_file("goodfetch-bunkerweb.service"));
    assert_eq!(
        unit_environment("goodfetch-bunkerweb.service", "BUNKERWEB_BIND"),
        "127.0.0.1:8930"
    );
    for required in [
        "podman run",
        "bunkerity/bunkerweb-all-in-one:1.6.19",
        "127.0.0.1:8930:8080",
        "USE_MODSECURITY_GLOBAL_CRS=yes",
        "SERVICE_UI=no",
        "SERVICE_API=no",
        "USE_REDIS=no",
        "User=goodfetch-bunkerweb",
        "--user 101:101",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges:true",
        "REVERSE_PROXY_HEADERS=Host challenges.test;X-Proving-Ground-Edge ${PROVING_GROUND_EDGE_SECRET};X-Proving-Ground-Bunkerweb passed",
        "EnvironmentFile=/etc/goodfetch-proving-ground/edge.env",
    ] {
        assert!(
            unit.contains(required),
            "goodfetch-bunkerweb.service missing `{required}`"
        );
    }
    let active_unit: String = unit
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    for incompatible in [
        "NoNewPrivileges=yes",
        "ProtectHome=yes",
        "ProtectSystem=strict",
    ] {
        assert!(
            !active_unit.contains(incompatible),
            "goodfetch-bunkerweb.service must omit host-level `{incompatible}` for rootless Podman userns/storage"
        );
    }

    let deploy_sh = read(&deploy_file("deploy.sh"));
    assert!(
        !deploy_sh.contains("apt-get install nginx") && !deploy_sh.contains("apt install nginx"),
        "deploy.sh must never install or modify host nginx for BunkerWeb"
    );

    let readme = read(&deploy_file("README.md"));
    for required in [
        "linux-arm64",
        "VM.Standard.A1.Flex",
        "bunkerity/bunkerweb-all-in-one:1.6.19",
        "AGPL-3.0",
        "8 GiB",
        "4 GiB",
        "SafeLine",
        "Private Captcha",
        "PolyForm-Noncommercial-1.0.0",
        "JA4+",
        "BSD-3 JA4",
    ] {
        assert!(
            readme.contains(required),
            "proving-ground/deploy/README.md missing required documentation `{required}`"
        );
    }

    // Hard exclusions must never appear as enabled vendor sections in online.toml.
    let uncommented = uncomment_online_templates(&deployed_config());
    let table: toml::Table = toml::from_str(&uncommented).expect("valid TOML");
    for excluded in ["safeline", "private_captcha", "ja4_plus", "ja4plus"] {
        assert!(
            !table.contains_key(excluded),
            "online.toml must unconditionally exclude `{excluded}`"
        );
    }
}
