//! Per-attempt executable page-cache policy for ADR 0134's direct HTTP crawl.

use std::io::{self, Read, Seek};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{
    AdapterTrialSpec, CompareRequest, HostBackend, HostError, LifecycleKind, LoadedCompetitor,
    MicroError, PageCacheMode, VerifiedShippedBinary,
};
use crate::adapter::resolve_competitor_run_command;
use crate::competitor::{Ecosystem, ProfileMapping};
use crate::types::{ExecutableCacheEvidence, RenderedLifetimeEvidence, TrialProvenance};

pub(crate) const CONTROL: &str = "executable_page_cache";
pub(crate) const METHOD: &str = "posix_fadvise_dontneed";

#[derive(Clone)]
pub(super) enum CachePlan {
    Unchanged,
    Cold { auxiliary: Option<PathBuf> },
}

impl CachePlan {
    pub(super) fn for_trial(
        req: &CompareRequest,
        comp: &LoadedCompetitor,
        profile: &ProfileMapping,
        spec: &mut AdapterTrialSpec,
        shipped: Option<&VerifiedShippedBinary>,
    ) -> Result<Self, MicroError> {
        let manifest = &comp.manifest;
        if !cfg!(target_os = "linux")
            || req.allow_dev_slot
            || req.lifecycle != LifecycleKind::Cold
            || spec.scenario != "raw"
            || manifest.container.is_some()
            || manifest.ecosystem == Ecosystem::Http
        {
            return Ok(Self::Unchanged);
        }
        let auxiliary = if manifest.ecosystem == Ecosystem::Python {
            python_interpreter(comp, profile)?
        } else {
            shipped.map(|bin| bin.path.clone())
        };
        spec.extra
            .insert(CONTROL.to_owned(), PageCacheMode::Cold.label().into());
        Ok(Self::Cold { auxiliary })
    }

    /// The Linux backend conditions the launcher at `run_workload`. Prepare
    /// any executable the launcher starts before handing it the job.
    pub(super) fn prepare(&self, backend: &dyn HostBackend) -> Result<PageCacheMode, HostError> {
        let Self::Cold { auxiliary } = self else {
            return Ok(PageCacheMode::Unchanged);
        };
        if let Some(bin) = auxiliary {
            backend.prepare_page_cache(bin, PageCacheMode::Cold)?;
        }
        Ok(PageCacheMode::Cold)
    }

    /// Reached only when `run_workload` has accepted the cache request.
    /// The kernel advisory call cannot establish physical residency.
    pub(super) fn record(&self, proof: &mut TrialProvenance) {
        if matches!(self, Self::Cold { .. }) {
            proof.requested_executable_cache = Some(PageCacheMode::Cold);
            proof.executable_cache_evidence = ExecutableCacheEvidence::Verified {
                applied: PageCacheMode::Cold,
                method: METHOD.to_owned(),
            };
        }
    }
}

/// An advisory is evidence of conditioning only when the request, actual
/// mode and Linux method agree with the launcher contract.
pub(super) fn verified_cold(proof: &TrialProvenance) -> bool {
    proof.requested_executable_cache == Some(PageCacheMode::Cold)
        && matches!(
            &proof.executable_cache_evidence,
            ExecutableCacheEvidence::Verified { applied: PageCacheMode::Cold, method } if method == METHOD
        )
}

/// A host setting alone cannot verify per-trial conditioning.
pub(super) fn probe_evidence(
    host_mode: PageCacheMode,
    rendered: Option<&RenderedLifetimeEvidence>,
) -> (PageCacheMode, ExecutableCacheEvidence) {
    let requested = rendered.map_or(host_mode, |lt| lt.requested_page_cache);
    let evidence = match rendered {
        _ if requested == PageCacheMode::Unchanged => ExecutableCacheEvidence::NotRequired,
        Some(lt) if lt.applied_page_cache == requested => ExecutableCacheEvidence::Verified {
            applied: lt.applied_page_cache,
            method: "rendered_lifetime_probe".to_owned(),
        },
        Some(lt) => ExecutableCacheEvidence::Mismatched {
            requested,
            applied: lt.applied_page_cache,
        },
        None => ExecutableCacheEvidence::Missing {
            reason: "no per-trial evidence that the requested cache mode was applied".to_owned(),
        },
    };
    (requested, evidence)
}

/// Ask the same uv project the trial will run, including its declared
/// environment. Condition the resolved interpreter, not just the uv launcher.
fn python_interpreter(
    comp: &LoadedCompetitor,
    profile: &ProfileMapping,
) -> Result<Option<PathBuf>, MicroError> {
    let (os, program, args) = resolve_competitor_run_command(comp, profile)
        .map_err(|error| MicroError::InvalidArgument(error.to_string()))?;
    if program.ends_with("python") || program.ends_with("python3") {
        return Ok(None); // The launcher itself is the interpreter.
    }
    let name = &comp.manifest.name;
    if !program.ends_with("uv")
        || !matches!(args.as_slice(), [run, project, _, no_sync, python, ..]
            if run == "run" && project == "--project" && no_sync == "--no-sync" && python == "python")
    {
        return Err(MicroError::InvalidArgument(format!(
            "cannot identify the Python interpreter for {name}'s cold crawl"
        )));
    }
    let run = &comp.manifest.run_cmd;
    let mut command = Command::new(program);
    command
        .args(args.into_iter().take(5))
        .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
        .current_dir(run.resolve_cwd(os, &comp.dir, &comp.workspace_root))
        .envs(run.resolve_env(os, &comp.dir, &comp.workspace_root))
        .envs(&profile.env)
        .env("UV_OFFLINE", "1")
        .env("UV_PYTHON_DOWNLOADS", "never");
    probe_interpreter(command).map(Some).map_err(|error| {
        MicroError::InvalidArgument(format!(
            "cannot resolve {name}'s cold crawl interpreter: {error}"
        ))
    })
}

/// Bound the preflight outside the trial. A temporary file avoids a blocked
/// pipe or waiting for EOF from an inherited descriptor on a failed launch.
fn probe_interpreter(mut command: Command) -> io::Result<PathBuf> {
    let mut output = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(io::Error::other(format!("uv exited with {status}"))),
            Ok(None) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result
                    .err()
                    .unwrap_or_else(|| io::ErrorKind::TimedOut.into()));
            }
        }
    }
    output.rewind()?;
    let mut path = String::new();
    output.take(4097).read_to_string(&mut path)?;
    let interpreter = PathBuf::from(path.trim_end_matches('\n'));
    if !interpreter.is_absolute() || !interpreter.is_file() {
        return Err(io::Error::other("uv returned no absolute interpreter file"));
    }
    Ok(interpreter)
}
