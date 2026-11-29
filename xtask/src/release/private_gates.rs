//! Private gates App reader: evaluates private workflow runs and open fuzz
//! crashes strictly read-only through GitHub's REST API without leaking hold
//! reasons or posting any status or check on public commits (spec #130,
//! issue 320; ADR 0067).

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::github::{self, Api, List};
use crate::output;

/// Default private repository carrying the Private component workflow runs.
const DEFAULT_PRIVATE_COMPONENT_REPO: &str = "goodfetch/goodfetch-private";

/// Default private fuzzing repository carrying open fuzz crash issues (ADR 0067).
const DEFAULT_FUZZ_REPOSITORY: &str = "goodfetch/goodfetch-fuzzing";

/// Which release stage is being gated (ADR 0067).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum ReleaseStage {
    /// Release candidate (`x.y.0-rc.N`): checks the Private component run for
    /// the commit.
    Candidate,
    /// Patch release (`x.y.z`, z >= 1): checks the Private component run for
    /// the commit; patches are not held by open fuzz crashes so fixes can ship.
    Patch,
    /// Promotion to `x.y.0`: checks the Private component run and that no fuzz
    /// crash (private issue or repository security advisory draft) is open.
    MinorPromotion,
}

/// Arguments for `xtask release private-gates`.
#[derive(Args)]
pub(crate) struct PrivateGatesArguments {
    /// Main repository (`owner/repo`) for draft security advisories and GitHub
    /// API base URL.
    #[command(flatten)]
    pub(crate) github: github::Arguments,
    /// Commit SHA to evaluate.
    #[arg(long)]
    pub(crate) commit: String,
    /// Release stage governing which private checks apply (ADR 0067).
    #[arg(long, value_enum)]
    pub(crate) stage: ReleaseStage,
    /// Private repository whose workflow runs verify the Private component for
    /// `--commit` (ADR 0032).
    #[arg(long, default_value = DEFAULT_PRIVATE_COMPONENT_REPO)]
    pub(crate) private_component_repo: String,
    /// Private fuzzing repository whose open `Crash in …` issues hold minor
    /// promotion (ADR 0067).
    #[arg(long, default_value = DEFAULT_FUZZ_REPOSITORY)]
    pub(crate) fuzz_repository: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunStatus {
    Completed,
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunConclusion {
    Success,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WorkflowRun {
    status: RunStatus,
    conclusion: Option<RunConclusion>,
}

#[derive(Deserialize)]
struct IssueLabel {
    name: String,
}

#[derive(Deserialize)]
struct FuzzIssue {
    title: String,
    #[serde(default)]
    labels: Vec<IssueLabel>,
    pull_request: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct DraftAdvisory {
    #[serde(rename = "ghsa_id")]
    _ghsa_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateDecision {
    Pass,
    Hold,
}

/// Evaluates ADR 0067's private gates strictly read-only (`GET` only; never
/// posts a status or check on public commits, and never prints hold reasons to
/// public logs).
pub(crate) fn read_private_gates(
    args: &PrivateGatesArguments,
    token: Option<&str>,
) -> Result<ExitCode> {
    let Some(token) = token else {
        bail!(
            "no private gates token: set GOODFETCH_PRIVATE_GATES_TOKEN to the private gates App's read-only installation token (ADR 0067)"
        );
    };
    let api = args.github.api(Some(token));
    let decision = evaluate(api, args)?;

    match decision {
        GateDecision::Pass => {
            output::line(&format!("PASS: private gates allow commit {}", args.commit));
            Ok(ExitCode::SUCCESS)
        }
        GateDecision::Hold => {
            // ADR 0067: public logs state only that a private gate holds the
            // step, never naming the crash, target, issue, advisory or run.
            output::line(&format!("HOLD: private gates hold commit {}", args.commit));
            Ok(ExitCode::FAILURE)
        }
    }
}

fn evaluate(api: Api<'_>, args: &PrivateGatesArguments) -> Result<GateDecision> {
    if !private_component_passed(api, &args.private_component_repo, &args.commit)? {
        return Ok(GateDecision::Hold);
    }
    if args.stage == ReleaseStage::MinorPromotion
        && has_open_fuzz_crash(api, &args.fuzz_repository, &args.github.repository)?
    {
        return Ok(GateDecision::Hold);
    }
    Ok(GateDecision::Pass)
}

fn private_component_passed(api: Api<'_>, repository: &str, commit: &str) -> Result<bool> {
    let runs: Vec<WorkflowRun> = api.get_all(
        &format!("/repos/{repository}/actions/runs?head_sha={commit}"),
        List::In("workflow_runs"),
    )?;
    Ok(!runs.is_empty()
        && runs.iter().all(|run| {
            run.status == RunStatus::Completed && run.conclusion == Some(RunConclusion::Success)
        }))
}

fn has_open_fuzz_crash(api: Api<'_>, fuzz_repository: &str, main_repository: &str) -> Result<bool> {
    let open_issues: Vec<FuzzIssue> = api.get_all(
        &format!("/repos/{fuzz_repository}/issues?state=open"),
        List::Array,
    )?;
    let has_crash_issue = open_issues.iter().any(|issue| {
        issue.pull_request.is_none()
            && (issue.title.starts_with("Crash in ")
                || issue.labels.iter().any(|label| label.name == "fuzz-crash"))
    });
    if has_crash_issue {
        return Ok(true);
    }

    let draft_advisories: Vec<DraftAdvisory> = api.get_all(
        &format!("/repos/{main_repository}/security-advisories?state=draft"),
        List::Array,
    )?;
    Ok(!draft_advisories.is_empty())
}
