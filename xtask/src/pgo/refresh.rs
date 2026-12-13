//! `xtask pgo refresh` and the `train` step it runs: the committed profile
//! and order file of the shipped Linux target, made again from the training
//! workloads (ADR 0057's note of 2026-11-14).
#![cfg_attr(
    not(target_os = "linux"),
    expect(
        unused_imports,
        dead_code,
        reason = "the touch map, and so the refresh, needs Linux"
    )
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, Result, bail};
use clap::Args;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use super::guided;
use super::training::{self, Executables, WorkloadDescriptor};
use super::{MANIFEST, ORDER, PROFILE, committed, order, resolve_supported_target, sha256};
use crate::environment::Environment;
use crate::output;
use crate::test_tools::{Tool, ToolManifest};

#[derive(Args)]
pub(crate) struct Arguments {
    /// The folder the refresh works in: its builds, raw profiles and
    /// manifests.
    #[arg(long, default_value = "target/pgo")]
    work: PathBuf,
    /// Target triple to refresh (`x86_64-unknown-linux-musl` or
    /// `aarch64-unknown-linux-musl`; defaults to the host's shipped target).
    #[arg(long)]
    target: Option<String>,
    /// Only maps the pages the training crawls touch and writes the order
    /// file, on the guided build an earlier refresh left in the work
    /// folder: refused unless that build was made from the merged profile
    /// and hot order there as they are now, so the files written are those
    /// a whole refresh would write.
    #[arg(long)]
    order_only: bool,
}

#[derive(Args)]
pub(crate) struct TrainArguments {
    /// The manifest of the instrumented Products' executables.
    #[arg(long)]
    instrumented: PathBuf,
    /// The manifest that names the Proving ground.
    #[arg(long)]
    proving_ground: PathBuf,
    /// The folder `LLVM_PROFILE_FILE` writes the raw profiles in: each
    /// workload must add one.
    #[arg(long)]
    raw: PathBuf,
}

/// Schema version of the committed `ci/pgo/<target>/manifest.json`
/// (mirrors `goodfetch_bench::pgo::PGO_MANIFEST_SCHEMA_VERSION`).
const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Committed PGO training manifest written alongside `merged.profdata.zst`
/// (mirrors `goodfetch_bench::pgo::PgoTrainingManifest`).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct TrainingManifest {
    pub(crate) schema_version: u32,
    pub(crate) target: String,
    pub(crate) profdata_file: String,
    pub(crate) profdata_sha256: String,
    pub(crate) training_workloads: Vec<WorkloadDescriptor>,
    pub(crate) held_out_workloads: Vec<WorkloadDescriptor>,
}

/// Builds the real PGO training manifest from the canonical training and
/// held-out descriptors plus the SHA-256 digest of the uncompressed
/// `merged.profdata` file.
pub(crate) fn build_training_manifest(
    target: &str,
    profdata_file: &str,
    uncompressed_profile: &Path,
) -> Result<TrainingManifest> {
    training::verify_workload_disjointness()?;
    let profdata_sha256 = sha256(uncompressed_profile)?;
    Ok(TrainingManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        target: target.to_owned(),
        profdata_file: profdata_file.to_owned(),
        profdata_sha256,
        training_workloads: training::TRAINING.iter().map(|w| w.descriptor()).collect(),
        held_out_workloads: training::HELD_OUT.iter().map(|w| w.descriptor()).collect(),
    })
}

/// Writes `manifest.json` into `committed_dir` recording the actual training
/// and held-out workloads plus the uncompressed `merged.profdata` SHA-256.
pub(crate) fn write_training_manifest(
    committed_dir: &Path,
    target: &str,
    uncompressed_profile: &Path,
) -> Result<PathBuf> {
    let manifest =
        build_training_manifest(target, &format!("{PROFILE}.zst"), uncompressed_profile)?;
    let path = committed_dir.join(MANIFEST);
    let mut rendered =
        serde_json::to_string_pretty(&manifest).context("serializing PGO training manifest")?;
    rendered.push('\n');
    std::fs::write(&path, rendered).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Owned deserialization mirror of [`TrainingManifest`] for fail-closed
/// validation of committed `ci/pgo/<target>/manifest.json` files across both
/// `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedManifest {
    schema_version: u32,
    target: String,
    profdata_file: String,
    profdata_sha256: String,
    training_workloads: Vec<CommittedWorkload>,
    held_out_workloads: Vec<CommittedWorkload>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedWorkload {
    id: String,
    #[expect(dead_code, reason = "validated as present in manifest JSON schema")]
    product: String,
    host: String,
    path_prefix: String,
    seed: u64,
    #[expect(dead_code, reason = "validated as present in manifest JSON schema")]
    units: u64,
}

/// Validates a committed `ci/pgo/<target>/manifest.json` against the expected
/// target and Spec #4659 disjoint training/held-out corpus invariants.
pub(crate) fn verify_training_manifest(path: &Path, expected_target: &str) -> Result<()> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading PGO manifest {}", path.display()))?;
    let manifest: CommittedManifest = serde_json::from_str(&raw)
        .with_context(|| format!("parsing PGO manifest {}", path.display()))?;
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        bail!(
            "unsupported PGO manifest schema_version {} (expected {MANIFEST_SCHEMA_VERSION})",
            manifest.schema_version
        );
    }
    if manifest.target != expected_target {
        bail!(
            "PGO manifest target `{}` does not match expected `{expected_target}`",
            manifest.target
        );
    }
    if manifest.profdata_file.trim().is_empty() || manifest.profdata_sha256.len() != 64 {
        bail!("PGO manifest must carry non-empty profdata_file and 64-hex profdata_sha256");
    }
    if manifest.training_workloads.is_empty() {
        bail!("PGO manifest training_workloads must not be empty");
    }

    let mut train_ids = HashSet::new();
    let mut train_seeds = HashSet::new();
    for w in &manifest.training_workloads {
        if !train_ids.insert(w.id.as_str()) {
            bail!("duplicate training workload id `{}`", w.id);
        }
        train_seeds.insert(w.seed);
        if !w.host.is_empty() {
            if !w.host.ends_with(training::PGO_TRAINING_HOST_SUFFIX) {
                bail!(
                    "training workload `{}` host `{}` must end with `{}`",
                    w.id,
                    w.host,
                    training::PGO_TRAINING_HOST_SUFFIX
                );
            }
            if !w
                .path_prefix
                .starts_with(training::PGO_TRAINING_PATH_PREFIX)
            {
                bail!(
                    "training workload `{}` path_prefix `{}` must start with `{}`",
                    w.id,
                    w.path_prefix,
                    training::PGO_TRAINING_PATH_PREFIX
                );
            }
            for reserved in training::LAYER3_RESERVED_HOSTS {
                if w.host == reserved || w.host.contains(reserved) {
                    bail!(
                        "training workload `{}` leaks Layer 3 reserved host `{reserved}`",
                        w.id
                    );
                }
            }
            for reserved_path in training::LAYER3_RESERVED_PATHS {
                if w.path_prefix.starts_with(reserved_path) {
                    bail!(
                        "training workload `{}` leaks Layer 3 reserved path `{reserved_path}`",
                        w.id
                    );
                }
            }
        }
    }
    for w in &manifest.held_out_workloads {
        if train_ids.contains(w.id.as_str()) {
            bail!(
                "held-out workload `{}` overlaps training_workloads (train-on-test leakage)",
                w.id
            );
        }
        if train_seeds.contains(&w.seed) {
            bail!(
                "held-out workload `{}` reuses training seed {}",
                w.id,
                w.seed
            );
        }
    }
    Ok(())
}

/// The Products' executables, which the profile is trained on.
const PRODUCTS: [&str; 4] = ["--tool", "collie", "--tool", "foxhound"];

/// The instrumented build's target folder in the work folder.
const INSTRUMENTED_TARGET: &str = "instrumented-target";

/// The guided build's target folder in the work folder, which keeps it for
/// `--order-only` whatever release builds of the checkout follow: those use
/// the committed files, which the refresh rewrites.
const GUIDED_TARGET: &str = "guided-target";

#[cfg(not(target_os = "linux"))]
pub(crate) fn refresh(_arguments: &Arguments, _environment: &Environment) -> Result<ExitCode> {
    bail!("`xtask pgo refresh` runs on Linux, whose musl build is profile-guided")
}

#[cfg(target_os = "linux")]
pub(crate) fn refresh(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    training::verify_workload_disjointness()?;
    let target = resolve_supported_target(arguments.target.as_deref())?;
    let work = std::path::absolute(environment.path(&arguments.work))
        .context("finding the work folder's absolute path")?;
    let proving_ground = work.join("proving-ground.json");
    let guided_tools = work.join("guided.json");
    let hot = if arguments.order_only {
        let tools = ToolManifest::read(&guided_tools)?;
        guided::recorded_hot(&work, tools.path(Tool::Foxhound)?)?
    } else {
        build_guided(environment, &target, &work, &proving_ground, &guided_tools)?
    };
    let profile = work.join("guided").join(PROFILE);
    let guided_tools = ToolManifest::read(&guided_tools)?;
    let foxhound = guided_tools.path(Tool::Foxhound)?;
    let Some(map) = super::link_map(foxhound)? else {
        bail!(
            "the guided build of {} wrote no link map",
            foxhound.display()
        );
    };
    let placed = order::placed(
        &std::fs::read_to_string(&map).with_context(|| format!("reading {}", map.display()))?,
    );

    output::line("pgo: mapping the pages a crawl touches");
    let proving_ground = ToolManifest::read(&proving_ground)?;
    let browser = training::browser();
    let touched = super::touch::touched_pages(&Executables {
        proving_ground: proving_ground.path(Tool::ProvingGround)?,
        foxhound,
        collie: guided_tools.path(Tool::Collie)?,
        browser: &browser,
        goodfetch_variables: &environment.goodfetch_variables,
    })?;
    let order = order::order_file(
        &hot,
        &order::touched_sections(&placed, &touched, super::touch::PAGE),
    );

    let committed = committed(&environment.root, &target);
    std::fs::create_dir_all(&committed)
        .with_context(|| format!("creating {}", committed.display()))?;
    commit(&profile, &committed, PROFILE)?;
    let ordered = work.join(ORDER);
    write_lines(&ordered, &order)?;
    commit(&ordered, &committed, ORDER)?;
    let manifest_path = write_training_manifest(&committed, &target, &profile)?;
    output::line(&format!(
        "pgo: {} profiled functions; the crawls touched {:.1} MiB of Foxhound's image; {} entries ordered in {}; manifest {}",
        hot.len(),
        super::touch::mebibytes(&touched),
        order.len(),
        committed.join(format!("{ORDER}.zst")).display(),
        manifest_path.display()
    ));
    Ok(ExitCode::SUCCESS)
}

/// Trains the profile and builds the Products guided by it, the build's
/// manifest written to `guided_tools` and recorded against the profile:
/// the profile's functions, hottest first.
#[cfg(target_os = "linux")]
fn build_guided(
    environment: &Environment,
    target: &str,
    work: &Path,
    proving_ground: &Path,
    guided_tools: &Path,
) -> Result<Vec<String>> {
    let guided = work.join("guided");
    for folder in [&work.join("raw"), &guided] {
        if folder.exists() {
            std::fs::remove_dir_all(folder)
                .with_context(|| format!("removing {}", folder.display()))?;
        }
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    let hot = profile(environment, target, work, proving_ground)?;
    // The instrumented build is the largest; the next refresh builds it
    // again from sccache.
    let instrumented_target = work.join(INSTRUMENTED_TARGET);
    std::fs::remove_dir_all(&instrumented_target)
        .with_context(|| format!("removing {}", instrumented_target.display()))?;

    output::line("pgo: building the Products guided by the profile");
    build(
        environment,
        target,
        guided_tools,
        &PRODUCTS,
        &[
            ("CARGO_TARGET_DIR", work.join(GUIDED_TARGET).as_os_str()),
            (
                "GOODFETCH_PGO",
                format!("use={}", guided.display()).as_ref(),
            ),
        ],
    )?;
    guided::record(
        work,
        ToolManifest::read(guided_tools)?.path(Tool::Foxhound)?,
    )?;
    Ok(hot)
}

/// The instrumented build's profile of the training workloads, merged into
/// `<work>/guided`, and its functions hottest first, which that folder's
/// order file lists; the Proving ground's manifest written to
/// `proving_ground`.
#[cfg(target_os = "linux")]
fn profile(
    environment: &Environment,
    target: &str,
    work: &Path,
    proving_ground: &Path,
) -> Result<Vec<String>> {
    let (raw, guided) = (work.join("raw"), work.join("guided"));
    let instrumented_target = work.join(INSTRUMENTED_TARGET);

    output::line("pgo: building the instrumented Products");
    let instrumented = work.join("instrumented.json");
    build(
        environment,
        target,
        &instrumented,
        &PRODUCTS,
        &[
            ("CARGO_TARGET_DIR", instrumented_target.as_os_str()),
            (
                "GOODFETCH_PGO",
                format!("generate={}", raw.display()).as_ref(),
            ),
        ],
    )?;
    // As `just targets` and `just compare` build it.
    build(
        environment,
        target,
        proving_ground,
        &["--tool", "proving_ground"],
        &[],
    )?;

    output::line("pgo: training");
    let status = Command::new(std::env::current_exe().context("finding xtask's own executable")?)
        .args(["pgo", "train", "--instrumented"])
        .arg(&instrumented)
        .arg("--proving-ground")
        .arg(proving_ground)
        .arg("--raw")
        .arg(&raw)
        .env("LLVM_PROFILE_FILE", raw.join("%p-%m.profraw"))
        .status()
        .context("running xtask pgo train")?;
    if !status.success() {
        bail!("the training failed");
    }

    output::line("pgo: merging the profiles");
    let profile = guided.join(PROFILE);
    let mut merge = llvm_tool("llvm-profdata")?;
    merge.args(["merge", "--output"]).arg(&profile);
    merge.args(profraws(&raw)?);
    run(&mut merge, "llvm-profdata merge")?;
    let shown = llvm_tool("llvm-profdata")?
        .args(["show", "--all-functions", "--counts"])
        .arg(&profile)
        .stderr(Stdio::inherit())
        .output()
        .context("running llvm-profdata show")?;
    if !shown.status.success() {
        bail!("llvm-profdata show failed");
    }
    let hot = order::hot_functions(&String::from_utf8_lossy(&shown.stdout));
    write_lines(&guided.join(ORDER), &hot)?;
    Ok(hot)
}

/// Runs every training workload once on the instrumented executables,
/// failing on one that wrote no raw profile.
pub(crate) fn train(arguments: &TrainArguments, environment: &Environment) -> Result<ExitCode> {
    training::verify_workload_disjointness()?;
    let instrumented = ToolManifest::read(&environment.path(&arguments.instrumented))?;
    let proving_ground = ToolManifest::read(&environment.path(&arguments.proving_ground))?;
    let raw = environment.path(&arguments.raw);
    let browser = training::browser();
    let executables = Executables {
        proving_ground: proving_ground.path(Tool::ProvingGround)?,
        foxhound: instrumented.path(Tool::Foxhound)?,
        collie: instrumented.path(Tool::Collie)?,
        browser: &browser,
        goodfetch_variables: &environment.goodfetch_variables,
    };
    for workload in training::TRAINING {
        let before = profraws(&raw)?.len();
        let seconds = workload
            .run(&executables)
            .with_context(|| format!("running {}", workload.name()))?;
        if profraws(&raw)?.len() == before {
            bail!(
                "{} wrote no raw profile in {}: is the executable instrumented?",
                workload.name(),
                raw.display()
            );
        }
        output::line(&format!("pgo: {} in {seconds:.2} s", workload.name()));
    }
    Ok(ExitCode::SUCCESS)
}

/// Builds `tools` for `target` with the release profile, the
/// manifest written to `out`, Cargo's environment changed by `variables`.
#[cfg(target_os = "linux")]
fn build(
    environment: &Environment,
    target: &str,
    out: &Path,
    tools: &[&str],
    variables: &[(&str, &std::ffi::OsStr)],
) -> Result<()> {
    let mut command =
        Command::new(std::env::current_exe().context("finding xtask's own executable")?);
    command
        .args(["test-tools", "build", "--cargo-profile", "release"])
        .args(["--target", target, "--out"])
        .arg(out)
        .args(tools)
        .current_dir(&environment.root)
        .env_remove("GOODFETCH_PGO");
    for (name, value) in variables {
        command.env(name, value);
    }
    run(&mut command, "xtask test-tools build")
}

/// The raw profiles in `folder`.
fn profraws(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in
        std::fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))?
    {
        let path = entry
            .with_context(|| format!("reading {}", folder.display()))?
            .path();
        if path
            .extension()
            .is_some_and(|extension| extension == "profraw")
        {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

/// An LLVM tool of rustup's `llvm-tools` component (rust-toolchain.toml).
#[cfg(target_os = "linux")]
fn llvm_tool(name: &str) -> Result<Command> {
    let print = |what: &str| -> Result<String> {
        let output = Command::new("rustc")
            .args(["--print", what])
            .output()
            .with_context(|| format!("running rustc --print {what}"))?;
        if !output.status.success() {
            bail!("rustc --print {what} failed");
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let tool = Path::new(&print("sysroot")?)
        .join("lib/rustlib")
        .join(print("host-tuple")?)
        .join("bin")
        .join(name);
    if !tool.is_file() {
        bail!(
            "{} is missing: rustup's llvm-tools component is",
            tool.display()
        );
    }
    Ok(Command::new(tool))
}

#[cfg(target_os = "linux")]
fn run(command: &mut Command, what: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("running {what}"))?;
    if !status.success() {
        bail!("{what} failed");
    }
    Ok(())
}

/// Commits `source` as `<name>.zst` in the folder `committed`, compressed
/// with zstd, and removes a plain `<name>` there: ci/musl/cargo and
/// `xtask pgo check` read either.
#[cfg(target_os = "linux")]
fn commit(source: &Path, committed: &Path, name: &str) -> Result<()> {
    run(
        Command::new("zstd")
            .args(["-q", "-19", "-f", "-o"])
            .arg(committed.join(format!("{name}.zst")))
            .arg(source),
        "zstd",
    )?;
    let plain = committed.join(name);
    if plain.exists() {
        std::fs::remove_file(&plain).with_context(|| format!("removing {}", plain.display()))?;
    }
    Ok(())
}

/// Writes `lines` to `path`, each ended by a newline.
#[cfg(target_os = "linux")]
fn write_lines(path: &Path, lines: &[String]) -> Result<()> {
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_training_manifest_records_real_workloads_and_profdata_sha256() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let profile_path = dir.path().join("merged.profdata");
        // Known SHA-256 of ASCII "test".
        std::fs::write(&profile_path, b"test").expect("write profdata");

        let manifest_path =
            write_training_manifest(dir.path(), "x86_64-unknown-linux-musl", &profile_path)
                .expect("write manifest");
        assert_eq!(manifest_path, dir.path().join("manifest.json"));

        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).expect("read manifest"))
                .expect("parse manifest json");
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["target"], "x86_64-unknown-linux-musl");
        assert_eq!(parsed["profdata_file"], "merged.profdata.zst");
        assert_eq!(
            parsed["profdata_sha256"],
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );

        let training = parsed["training_workloads"]
            .as_array()
            .expect("training_workloads array");
        assert_eq!(training.len(), training::TRAINING.len());
        for entry in training {
            let host = entry["host"].as_str().expect("host string");
            assert_ne!(host, "scale.test");
            if !host.is_empty() {
                assert!(host.ends_with(training::PGO_TRAINING_HOST_SUFFIX), "{host}");
                assert!(
                    entry["path_prefix"]
                        .as_str()
                        .expect("path_prefix")
                        .starts_with(training::PGO_TRAINING_PATH_PREFIX)
                );
            }
        }

        let held_out = parsed["held_out_workloads"]
            .as_array()
            .expect("held_out_workloads array");
        assert_eq!(held_out.len(), training::HELD_OUT.len());

        // Also validate round-trip for aarch64-unknown-linux-musl.
        let arm_dir = tempfile::TempDir::new().expect("arm tempdir");
        let arm_manifest =
            write_training_manifest(arm_dir.path(), "aarch64-unknown-linux-musl", &profile_path)
                .expect("write arm manifest");
        verify_training_manifest(&arm_manifest, "aarch64-unknown-linux-musl")
            .expect("aarch64-musl manifest must pass disjointness verification");
        assert!(
            verify_training_manifest(&arm_manifest, "x86_64-unknown-linux-musl").is_err(),
            "target mismatch must fail closed"
        );
    }
}
