//! The handled client emits one bounded NDJSON frame per job. For a cold job,
//! publish the verified reply before waiting for Node to exit.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::process::Child;
use tokio::runtime::Runtime;
use tokio::time::timeout;

use super::shutdown::{self, Budget, StderrTail};
use super::{
    AdapterTrialSpec, BROWSERS_PATH_VARIABLE, ChromeVersionCache, FOXHOUND_ENGINE_PATH_ENV,
    FoxhoundTrial, HOME_VARIABLE, HandledTrialOutput, MicroError, build_runtime,
    is_goodfetch_env_key, isolated_browsers_path, prepare_foxhound_trial,
    resolve_foxhound_engine_bin, resolve_handled_ts_script, verify_handled_delivery,
    write_cold_output,
};
use crate::adapter::MAX_REPLY_BYTES;
use crate::competitor::{GuaranteeAxis, LifecycleKind};

pub(super) fn command(
    engine: &Path,
    home: &Path,
    prep: &super::PreparedFoxhoundTrial,
    spec: &AdapterTrialSpec,
    lifecycle: LifecycleKind,
) -> Result<Command, MicroError> {
    let node = crate::competitor::resolve_executable_on_path("node")
        .unwrap_or_else(|| PathBuf::from("node"));
    let mut cmd = Command::new(node);
    cmd.arg(resolve_handled_ts_script(&prep.label)?)
        .stdout(Stdio::piped());
    match lifecycle {
        LifecycleKind::Cold => cmd.arg("--url").arg(&spec.seed_url),
        LifecycleKind::Warm => cmd.arg("--warm"),
    };
    if spec.guarantee_axis == GuaranteeAxis::Matched {
        cmd.arg(format!("--connect-timeout-ms={}", spec.timeout_ms));
    }
    for (key, _) in std::env::vars_os() {
        if is_goodfetch_env_key(&key) {
            cmd.env_remove(key);
        }
    }
    cmd.env(HOME_VARIABLE, home);
    cmd.env(FOXHOUND_ENGINE_PATH_ENV, engine);
    cmd.env(
        BROWSERS_PATH_VARIABLE,
        isolated_browsers_path(home, prep.browsers_path.as_deref()),
    );
    Ok(cmd)
}

struct ColdClient {
    runtime: Runtime,
    child: Child,
    label: String,
    settings: Value,
    _home: TempDir,
}

impl ColdClient {
    fn start(spec: &AdapterTrialSpec) -> Result<Self, MicroError> {
        let prep = prepare_foxhound_trial(spec, &mut ChromeVersionCache::default())?;
        let home = TempDir::new().map_err(|source| MicroError::Io {
            context: "creating temp home for Foxhound handled trial".to_owned(),
            source,
        })?;
        let engine = resolve_foxhound_engine_bin(prep.shipped_bin.as_deref(), &prep.label)?;
        let mut cmd = command(&engine, home.path(), &prep, spec, LifecycleKind::Cold)?;
        let label = prep.label;
        let settings = prep.settings.crawl.settings_json;
        cmd.arg("--settings")
            .arg(
                serde_json::to_string(&settings).map_err(|source| MicroError::Json {
                    context: "serializing Foxhound handled settings".to_owned(),
                    source,
                })?,
            )
            .args(["--run", "compare-handled", "--dataset", "pages"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        let runtime = build_runtime(&label, 1, 1)?;
        let child = {
            let _guard = runtime.enter();
            tokio::process::Command::from(cmd)
                .kill_on_drop(true)
                .spawn()
                .map_err(|source| MicroError::Io {
                    context: format!("spawning TypeScript handled program for {label}"),
                    source,
                })?
        };
        Ok(Self {
            runtime,
            child,
            label,
            settings,
            _home: home,
        })
    }
}

async fn read(
    child: &mut Child,
    budget: Budget,
    label: &str,
) -> Result<HandledTrialOutput, MicroError> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "handled Node stdout unavailable".to_owned(),
        })?;
    let mut input = BufReader::new(stdout).take(MAX_REPLY_BYTES as u64);
    let mut frame = Vec::new();
    timeout(budget.remaining(), input.read_until(b'\n', &mut frame))
        .await
        .map_err(|_| MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "deadline elapsed before handled reply".to_owned(),
        })?
        .map_err(|source| MicroError::Io {
            context: "reading handled reply".to_owned(),
            source,
        })?;
    if frame.last() != Some(&b'\n') {
        return Err(MicroError::WorkerFailed {
            brick: label.to_owned(),
            detail: "missing, truncated or oversized handled reply".to_owned(),
        });
    }
    serde_json::from_slice(&frame).map_err(|source| MicroError::Json {
        context: "decoding handled reply".to_owned(),
        source,
    })
}

pub(super) fn run_cold(
    spec: &AdapterTrialSpec,
    mut trial: FoxhoundTrial,
    file: &Path,
) -> Result<(), MicroError> {
    let ColdClient {
        runtime,
        mut child,
        label,
        settings,
        _home,
    } = match ColdClient::start(spec) {
        Ok(client) => client,
        Err(error) => return write_cold_output(file, &trial.finish(Err(error.into()))),
    };

    let budget = trial.budget;
    budget.drive(runtime, async {
        let stderr = child.stderr.take().map(StderrTail::start);
        let reply = read(&mut child, budget, &label).await;
        let deadline = budget.exit_deadline();
        let delivered = reply.is_ok();
        let verified = reply.map(|reply| {
            verify_handled_delivery(reply, spec.expected_pages, &settings, &mut trial)
        });
        let mut output = trial.finish(verified.map_err(Into::into));
        let published = if delivered {
            write_cold_output(file, &output)
        } else {
            Ok(())
        };

        // Always reap the worker, even if publishing failed. A completed
        // reply plus a late exit error is distinct from a missing reply.
        let exit = budget.wait_until(&mut child, &label, deadline).await;
        published?;
        if let Err(error) = exit {
            let bytes = match stderr {
                Some(tail) => tail.finish(budget).await,
                None => Vec::new(),
            };
            let tail = String::from_utf8_lossy(&bytes);
            let failure = MicroError::WorkerFailed {
                brick: label,
                detail: format!("TypeScript handled program: {error}: {}", tail.trim()),
            };
            if delivered {
                shutdown::annotate(&mut output, Some(failure));
            } else {
                crate::adapter::append_failed_reason(&mut output.error, &failure.to_string());
            }
        } else if delivered {
            return Ok(());
        }
        write_cold_output(file, &output)
    })
}
