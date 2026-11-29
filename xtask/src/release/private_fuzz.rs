//! Private fuzzing crash reporting and private gates App reader (spec #130,
//! issue 320; ADR 0067).

use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::Args;
use serde::{Deserialize, Serialize};

use crate::output;

/// Arguments for `xtask release fuzz-report`.
#[derive(Args)]
pub(crate) struct FuzzReportArguments {
    /// GitHub API base URL (injectable for local stand-in tests).
    #[arg(long, default_value = "https://api.github.com")]
    pub(crate) api_url: String,
    /// Target repository (`owner/repo`), e.g. `goodfetch/goodfetch-fuzz`.
    #[arg(long)]
    pub(crate) repository: String,
    /// Fuzz target name.
    #[arg(long)]
    pub(crate) target: String,
    /// Stable crash deduplication signature (e.g. stack-trace hash).
    #[arg(long)]
    pub(crate) signature: String,
    /// Human-readable crash summary / stack excerpt.
    #[arg(long)]
    pub(crate) summary: String,
    /// When set, the Product is published: file/join a repository security
    /// advisory draft instead of a private issue (ADR 0067).
    #[arg(long)]
    pub(crate) published: bool,
    /// Bearer token (falls back to `GITHUB_TOKEN` env var).
    #[arg(long)]
    pub(crate) token: Option<String>,
}

/// Arguments for `xtask release private-gates`.
#[derive(Args)]
pub(crate) struct PrivateGatesArguments {
    /// Private gates App base URL (stand-in or deployed App).
    #[arg(long)]
    pub(crate) app_url: String,
    /// Commit SHA to evaluate.
    #[arg(long)]
    pub(crate) commit: String,
    /// Bearer token for the private gates App (falls back to
    /// `GOODFETCH_PRIVATE_GATES_TOKEN`).
    #[arg(long)]
    pub(crate) token: Option<String>,
}

#[derive(Deserialize)]
struct ExistingIssue {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Serialize)]
struct NewIssueRequest<'a> {
    title: String,
    body: String,
    labels: [&'a str; 1],
}

#[derive(Deserialize)]
struct CreatedIssue {
    number: u64,
}

#[derive(Serialize)]
struct CommentRequest {
    body: String,
}

#[derive(Deserialize)]
struct ExistingAdvisory {
    ghsa_id: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    description: String,
}

#[derive(Serialize)]
struct NewAdvisoryRequest<'a> {
    summary: String,
    description: String,
    severity: &'a str,
}

#[derive(Deserialize)]
struct CreatedAdvisory {
    ghsa_id: String,
}

#[derive(Deserialize)]
struct PrivateGateResponse {
    decision: String,
    #[serde(default)]
    reasons: Vec<String>,
}

pub(crate) fn report_crash(args: &FuzzReportArguments) -> Result<ExitCode> {
    let base = args.api_url.trim_end_matches('/');
    let marker = format!("[fuzz-sig:{}]", args.signature);
    let token = match &args.token {
        Some(t) => t.clone(),
        None => std::env::var("GITHUB_TOKEN")
            .context("pass --token or set GITHUB_TOKEN for fuzz-report")?,
    };

    if args.published {
        return report_advisory(base, args, &token, &marker);
    }
    report_private_issue(base, args, &token, &marker)
}

fn report_private_issue(
    base: &str,
    args: &FuzzReportArguments,
    token: &str,
    marker: &str,
) -> Result<ExitCode> {
    let list_url = format!("{base}/repos/{}/issues?state=open", args.repository);
    let existing: Vec<ExistingIssue> = ureq::get(&list_url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("listing open issues at {list_url}"))?
        .body_mut()
        .read_json()
        .context("parsing open issues list")?;

    if let Some(found) = existing.iter().find(|issue| {
        issue.title.contains(marker)
            || issue
                .body
                .as_deref()
                .is_some_and(|body| body.contains(marker))
    }) {
        let comment_url = format!(
            "{base}/repos/{}/issues/{}/comments",
            args.repository, found.number
        );
        let payload = CommentRequest {
            body: format!(
                "Known crash reproduced in `{}` {marker}.\n\n{}",
                args.target, args.summary
            ),
        };
        ureq::post(&comment_url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .send_json(&payload)
            .with_context(|| format!("commenting on existing issue #{}", found.number))?;
        output::line(&format!(
            "joined private issue {}#{} for {}",
            args.repository, found.number, marker
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let create_url = format!("{base}/repos/{}/issues", args.repository);
    let payload = NewIssueRequest {
        title: format!("Crash in {} {marker}", args.target),
        body: format!(
            "Automated fuzzing crash report {marker}.\n\n- Target: `{}`\n- Signature: `{}`\n\n{}",
            args.target, args.signature, args.summary
        ),
        labels: ["fuzz-crash"],
    };
    let created: CreatedIssue = ureq::post(&create_url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .send_json(&payload)
        .with_context(|| format!("creating private issue at {create_url}"))?
        .body_mut()
        .read_json()
        .context("parsing created issue response")?;
    output::line(&format!(
        "opened private issue {}#{} for {}",
        args.repository, created.number, marker
    ));
    Ok(ExitCode::SUCCESS)
}

fn report_advisory(
    base: &str,
    args: &FuzzReportArguments,
    token: &str,
    marker: &str,
) -> Result<ExitCode> {
    let list_url = format!(
        "{base}/repos/{}/security-advisories?state=triage",
        args.repository
    );
    let existing: Vec<ExistingAdvisory> = ureq::get(&list_url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("listing draft security advisories at {list_url}"))?
        .body_mut()
        .read_json()
        .context("parsing draft security advisories")?;

    if let Some(found) = existing
        .iter()
        .find(|adv| adv.summary.contains(marker) || adv.description.contains(marker))
    {
        output::line(&format!(
            "joined advisory draft {} in {} for {}",
            found.ghsa_id, args.repository, marker
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let create_url = format!("{base}/repos/{}/security-advisories", args.repository);
    let payload = NewAdvisoryRequest {
        summary: format!("Fuzz crash in {} {marker}", args.target),
        description: format!(
            "Automated fuzzing crash report {marker}.\n\n- Target: `{}`\n- Signature: `{}`\n\n{}",
            args.target, args.signature, args.summary
        ),
        severity: "high",
    };
    let created: CreatedAdvisory = ureq::post(&create_url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .send_json(&payload)
        .with_context(|| format!("creating security advisory draft at {create_url}"))?
        .body_mut()
        .read_json()
        .context("parsing created security advisory response")?;
    output::line(&format!(
        "opened advisory draft {} in {} for {}",
        created.ghsa_id, args.repository, marker
    ));
    Ok(ExitCode::SUCCESS)
}

/// Queries the private gates App strictly read-only (`GET` only; never posts a
/// status or check on public commits, ADR 0067).
pub(crate) fn read_private_gates(args: &PrivateGatesArguments) -> Result<ExitCode> {
    let base = args.app_url.trim_end_matches('/');
    let url = format!("{base}/v1/gates?commit={}", args.commit);
    let token = args
        .token
        .clone()
        .or_else(|| std::env::var("GOODFETCH_PRIVATE_GATES_TOKEN").ok())
        .unwrap_or_default();
    let mut request = ureq::get(&url).header("Accept", "application/json");
    if !token.is_empty() {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let response: PrivateGateResponse = request
        .call()
        .with_context(|| format!("querying private gates App at {url}"))?
        .body_mut()
        .read_json()
        .context("parsing private gates App response")?;

    match response.decision.as_str() {
        "pass" => {
            output::line(&format!("PASS: private gates allow commit {}", args.commit));
            Ok(ExitCode::SUCCESS)
        }
        "hold" => {
            let detail = if response.reasons.is_empty() {
                "unspecified hold".to_owned()
            } else {
                response.reasons.join("; ")
            };
            output::line(&format!(
                "HOLD: private gates hold commit {}: {detail}",
                args.commit
            ));
            Ok(ExitCode::FAILURE)
        }
        other => bail!("private gates App returned unknown decision `{other}`"),
    }
}
