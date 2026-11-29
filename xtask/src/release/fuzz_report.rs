//! Private fuzzing crash reporter: opens or joins a private issue
//! (pre-publication) or a repository security advisory draft (post-publication)
//! through GitHub's REST API (spec #130, issue 320; ADR 0067).

use std::process::ExitCode;

use anyhow::Result;
use clap::Args;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::github::{self, Api, List, Write};
use crate::output;

/// Default Rust package name recorded in new repository security advisories.
const DEFAULT_ADVISORY_PACKAGE: &str = "goodfetch-engine";

/// Arguments for `xtask release fuzz-report`.
#[derive(Args)]
pub(crate) struct FuzzReportArguments {
    /// GitHub repository (`owner/repo`) and API base URL.
    #[command(flatten)]
    pub(crate) github: github::Arguments,
    /// Fuzz target name.
    #[arg(long)]
    pub(crate) target: String,
    /// Stable crash deduplication signature (e.g. stack-trace hash).
    #[arg(long)]
    pub(crate) signature: String,
    /// Human-readable crash summary / stack excerpt.
    #[arg(long)]
    pub(crate) summary: String,
    /// Package name recorded in `vulnerabilities` when creating a security
    /// advisory draft.
    #[arg(long, default_value = DEFAULT_ADVISORY_PACKAGE)]
    pub(crate) package: String,
    /// When set, the Product is published: file or join a repository security
    /// advisory draft instead of a private issue (ADR 0067).
    #[arg(long)]
    pub(crate) published: bool,
}

#[derive(Deserialize)]
struct ExistingIssue {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    pull_request: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct CreatedIssue {
    number: u64,
}

#[derive(Deserialize)]
struct ExistingAdvisory {
    ghsa_id: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct CreatedAdvisory {
    ghsa_id: String,
}

pub(crate) fn report_crash(args: &FuzzReportArguments, token: Option<&str>) -> Result<ExitCode> {
    let api = args.github.authenticated(token)?;
    let marker = format!("[fuzz-sig:{}]", args.signature);
    if args.published {
        return report_advisory(api, args, &marker);
    }
    report_private_issue(api, args, &marker)
}

fn report_private_issue(
    api: Api<'_>,
    args: &FuzzReportArguments,
    marker: &str,
) -> Result<ExitCode> {
    let repository = &args.github.repository;
    let existing: Vec<ExistingIssue> = api.get_all(
        &format!("/repos/{repository}/issues?state=open"),
        List::Array,
    )?;

    if let Some(found) = existing.iter().find(|issue| {
        issue.pull_request.is_none()
            && (issue.title.contains(marker)
                || issue
                    .body
                    .as_deref()
                    .is_some_and(|body| body.contains(marker)))
    }) {
        let payload = serde_json::json!({
            "body": format!(
                "Known crash reproduced in `{}` {marker}.\n\n{}",
                args.target, args.summary
            ),
        });
        let _: serde_json::Value = api.send(
            Write::Post,
            &format!("/repos/{repository}/issues/{}/comments", found.number),
            &payload,
        )?;
        output::line(&format!(
            "joined private issue {repository}#{} for {marker}",
            found.number
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let payload = serde_json::json!({
        "title": format!("Crash in {} {marker}", args.target),
        "body": format!(
            "Automated fuzzing crash report {marker}.\n\n- Target: `{}`\n- Signature: `{}`\n\n{}",
            args.target, args.signature, args.summary
        ),
        "labels": ["fuzz-crash"],
    });
    let created: CreatedIssue = api.send(
        Write::Post,
        &format!("/repos/{repository}/issues"),
        &payload,
    )?;
    output::line(&format!(
        "opened private issue {repository}#{} for {marker}",
        created.number
    ));
    Ok(ExitCode::SUCCESS)
}

fn report_advisory(api: Api<'_>, args: &FuzzReportArguments, marker: &str) -> Result<ExitCode> {
    let repository = &args.github.repository;
    let existing: Vec<ExistingAdvisory> = api.get_all(
        &format!("/repos/{repository}/security-advisories?state=draft"),
        List::Array,
    )?;

    if let Some(found) = existing
        .iter()
        .find(|adv| adv.summary.contains(marker) || adv.description.contains(marker))
    {
        let updated_description = if found.description.trim().is_empty() {
            format!(
                "Known crash reproduced in `{}` {marker}.\n\n{}",
                args.target, args.summary
            )
        } else {
            format!(
                "{}\n\nKnown crash reproduced in `{}` {marker}.\n\n{}",
                found.description.trim_end(),
                args.target,
                args.summary
            )
        };
        let payload = serde_json::json!({
            "description": updated_description,
        });
        let _: serde_json::Value = api.send(
            Write::Patch,
            &format!("/repos/{repository}/security-advisories/{}", found.ghsa_id),
            &payload,
        )?;
        output::line(&format!(
            "joined advisory draft {} in {repository} for {marker}",
            found.ghsa_id
        ));
        return Ok(ExitCode::SUCCESS);
    }

    let payload = serde_json::json!({
        "summary": format!("Fuzz crash in {} {marker}", args.target),
        "description": format!(
            "Automated fuzzing crash report {marker}.\n\n- Target: `{}`\n- Signature: `{}`\n\n{}",
            args.target, args.signature, args.summary
        ),
        "severity": "high",
        "vulnerabilities": [
            {
                "package": {
                    "ecosystem": "rust",
                    "name": args.package,
                }
            }
        ],
    });
    let created: CreatedAdvisory = api.send(
        Write::Post,
        &format!("/repos/{repository}/security-advisories"),
        &payload,
    )?;
    output::line(&format!(
        "opened advisory draft {} in {repository} for {marker}",
        created.ghsa_id
    ));
    Ok(ExitCode::SUCCESS)
}
