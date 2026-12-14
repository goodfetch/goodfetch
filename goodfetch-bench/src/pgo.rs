//! Strictly held-out PGO training workload contract, non-overlap enforcement
//! against all Layer 3 competitive scenario manifests and reserved hosts, and
//! cryptographic binding of PGO disclosure to the committed `manifest.json` and
//! `merged.profdata` SHA-256 digest (spec #4144, ticket #4174; spec #4659,
//! ticket #4453).
//!
//! Replaces legacy in-sample PGO training (which trained on evaluated Layer 3
//! scenarios and `scale.test`) with dedicated held-out training workloads under
//! the reserved `.pgo-train.invalid` host namespace, `/pgo-train/` path prefix,
//! and `PGO_TRAINING_SEED_BASE` seed space, mechanically verified disjoint from
//! every Layer 3 scenario manifest and every entry of
//! [`crate::workloads::LAYER3_RESERVED_HOSTS`].
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench reads committed PGO manifests and profdata archives synchronously (STYLE.md)"
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::competitor::{CompileAxis, PgoPolicy, ProfileMapping, default_workspace_root};
use crate::types::{OptimizationFlag, PgoDisclosure};
use crate::workloads::{LAYER3_RESERVED_HOSTS, LAYER3_RESERVED_PATHS};

/// Reserved seed namespace (`"PGO\0..."`) for held-out PGO training workloads.
pub const PGO_TRAINING_SEED_BASE: u64 = 0x5047_4F00_0000_0000;

/// Reserved RFC 2606 host suffix for held-out PGO training workloads.
pub const PGO_TRAINING_HOST_SUFFIX: &str = ".pgo-train.invalid";

/// Reserved URL path prefix for held-out PGO training workloads.
pub const PGO_TRAINING_PATH_PREFIX: &str = "/pgo-train/";

/// Repository-relative root holding committed per-target PGO profiles.
pub const COMMITTED_PGO_DIR: &str = "ci/pgo";

/// Default shipped musl target whose committed PGO profile is verified.
pub const DEFAULT_PGO_TARGET: &str = "x86_64-unknown-linux-musl";

/// Committed PGO training manifest filename inside `ci/pgo/<target>/`.
pub const PGO_MANIFEST_FILE: &str = "manifest.json";

/// Schema version of [`PgoTrainingManifest`].
pub const PGO_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Descriptor of one strictly held-out PGO training or held-out validation workload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgoTrainingWorkload {
    /// Stable workload identifier.
    pub id: String,
    /// Product trained (`foxhound` or `collie`).
    pub product: String,
    /// Host pattern exercised during PGO training (empty only for IPC-only Collie probes).
    pub host: String,
    /// URL path prefix exercised during PGO training (empty only for IPC-only Collie probes).
    pub path_prefix: String,
    /// Deterministic seed drawn strictly inside [`PGO_TRAINING_SEED_BASE`] for training.
    pub seed: u64,
    /// Workload size/page count.
    pub units: u64,
}

/// Real committed PGO training manifest written by `xtask pgo refresh` alongside
/// `merged.profdata.zst` and verified by [`disclose_profile_pgo`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PgoTrainingManifest {
    /// Manifest schema version (must equal [`PGO_MANIFEST_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Target triple this profile was trained for (for example `x86_64-unknown-linux-musl`).
    pub target: String,
    /// Filename of the committed profile archive inside `ci/pgo/<target>/`
    /// (`merged.profdata.zst` or `merged.profdata`).
    pub profdata_file: String,
    /// Lowercase 64-character hex SHA-256 digest of the uncompressed `merged.profdata`.
    pub profdata_sha256: String,
    /// Actual workloads executed during `xtask pgo train`.
    pub training_workloads: Vec<PgoTrainingWorkload>,
    /// Strictly out-of-sample held-out workloads used by `xtask pgo validate`.
    pub held_out_workloads: Vec<PgoTrainingWorkload>,
}

/// Canonical manifest of one evaluated Layer 3 competitive scenario.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer3ScenarioManifest {
    /// Scenario slug (`raw`, `polite`, `rendered`, `realistic`, `handled`, `auto`, `extraction`, `browser`, `browser-ads`, `scale`).
    pub name: String,
    /// Proving ground host pattern evaluated in this scenario.
    pub host_pattern: String,
    /// URL path prefix evaluated in this scenario.
    pub path_prefix: String,
    /// Proving ground seed range `[seed_min, seed_max]` reserved for Layer 3 evaluation.
    pub seed_min: u64,
    /// Inclusive upper bound of Layer 3 evaluation seeds.
    pub seed_max: u64,
}

/// Returns the canonical held-out PGO training workload set for Foxhound and Collie
/// (matching `xtask pgo train`).
#[must_use]
pub fn held_out_pgo_workloads() -> Vec<PgoTrainingWorkload> {
    vec![
        PgoTrainingWorkload {
            id: "foxhound-pgo-http-mesh".to_owned(),
            product: "foxhound".to_owned(),
            host: format!("mesh-http{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}http-mesh/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0001,
            units: 1_000,
        },
        PgoTrainingWorkload {
            id: "foxhound-pgo-extract-corpus".to_owned(),
            product: "foxhound".to_owned(),
            host: format!("extract-heldout{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}extract/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0003,
            units: 400,
        },
        PgoTrainingWorkload {
            id: "collie-pgo-attached-session".to_owned(),
            product: "collie".to_owned(),
            host: String::new(),
            path_prefix: String::new(),
            seed: PGO_TRAINING_SEED_BASE | 0x0004,
            units: 1,
        },
    ]
}

/// Returns every Layer 3 competitive and scale scenario manifest evaluated on
/// the Proving ground (including `scale.test`).
#[must_use]
pub fn layer3_scenario_manifests() -> Vec<Layer3ScenarioManifest> {
    [
        ("raw", "realistic.localhost", "/sites/"),
        ("polite", "polite-*.localhost", "/sites/"),
        ("rendered", "rendered.localhost", "/sites/"),
        ("realistic", "realistic.localhost", "/sites/"),
        ("handled", "article.localhost", "/sites/"),
        ("auto", "realistic.localhost", "/sites/"),
        ("extraction", "article.localhost", "/sites/"),
        ("browser", "page-load.test", "/plain"),
        ("browser-ads", "page-load.test", "/ads"),
        ("scale", "scale.test", "/sites/"),
        ("w8-antibot", "*.access.test", "/detectors/"),
        ("w8-antibot-bare", "access.test", "/detectors/"),
        ("w8-antibot-localhost", "access.localhost", "/detectors/"),
        ("w8-antibot-probe", "*.access.test", "/probe"),
        ("w8-antibot-cdp-probe", "*.access.test", "/cdp-probe"),
        ("w8-antibot-version", "*.access.test", "/version"),
        ("w8-antibot-consistency", "*.access.test", "/consistency/"),
        ("w8-antibot-corpus", "*.access.test", "/corpus"),
        ("w8-antibot-reports", "*.access.test", "/reports"),
        ("w8-antibot-rung2", "challenges.test", "/turnstile"),
    ]
    .into_iter()
    .map(|(name, host_pattern, path_prefix)| Layer3ScenarioManifest {
        name: name.to_owned(),
        host_pattern: host_pattern.to_owned(),
        path_prefix: path_prefix.to_owned(),
        seed_min: 1,
        seed_max: 0x0000_FFFF_FFFF,
    })
    .collect()
}

/// Mechanically verifies that every PGO training workload is strictly disjoint
/// from every evaluated Layer 3 scenario manifest and every entry of
/// [`LAYER3_RESERVED_HOSTS`] and [`LAYER3_RESERVED_PATHS`] in host, path
/// prefix, and seed.
///
/// # Errors
///
/// Returns a non-empty list of overlap violations if any training workload
/// collides with any Layer 3 scenario or reserved host (preventing in-sample
/// PGO leakage).
pub fn verify_pgo_held_out_disjoint(
    training: &[PgoTrainingWorkload],
    scenarios: &[Layer3ScenarioManifest],
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    if training.is_empty() {
        violations.push("PGO training workload list must not be empty".to_owned());
    }
    let mut seen_ids = HashSet::new();
    let mut http_workloads = 0usize;

    for workload in training {
        if workload.id.trim().is_empty() {
            violations.push("PGO training workload id must not be empty".to_owned());
        } else if !seen_ids.insert(workload.id.as_str()) {
            violations.push(format!(
                "PGO training workload `{}` appears more than once",
                workload.id
            ));
        }

        if (workload.seed & 0xFFFF_FF00_0000_0000) != PGO_TRAINING_SEED_BASE {
            violations.push(format!(
                "PGO workload `{}` seed `{:#x}` falls outside PGO_TRAINING_SEED_BASE",
                workload.id, workload.seed
            ));
        }
        for sc in scenarios {
            if workload.seed >= sc.seed_min && workload.seed <= sc.seed_max {
                violations.push(format!(
                    "PGO workload `{}` seed `{:#x}` overlaps Layer 3 scenario `{}` seed range",
                    workload.id, workload.seed, sc.name
                ));
            }
        }

        if workload.host.is_empty() && workload.path_prefix.is_empty() {
            if workload.product != "collie" {
                violations.push(format!(
                    "PGO workload `{}` (`{}`) must declare a `{PGO_TRAINING_HOST_SUFFIX}` host and `{PGO_TRAINING_PATH_PREFIX}` path",
                    workload.id, workload.product
                ));
            }
            continue;
        }

        http_workloads += 1;
        if !workload.host.ends_with(PGO_TRAINING_HOST_SUFFIX)
            || workload.host.len() <= PGO_TRAINING_HOST_SUFFIX.len()
        {
            violations.push(format!(
                "PGO workload `{}` host `{}` must reside under `{PGO_TRAINING_HOST_SUFFIX}`",
                workload.id, workload.host
            ));
        }
        if !workload.path_prefix.starts_with(PGO_TRAINING_PATH_PREFIX) {
            violations.push(format!(
                "PGO workload `{}` path `{}` must start with `{PGO_TRAINING_PATH_PREFIX}`",
                workload.id, workload.path_prefix
            ));
        }

        for reserved in LAYER3_RESERVED_HOSTS {
            if host_overlaps_reserved(&workload.host, reserved) {
                violations.push(format!(
                    "PGO workload `{}` host `{}` overlaps reserved Layer 3 host `{reserved}`",
                    workload.id, workload.host
                ));
            }
        }
        for reserved_path in LAYER3_RESERVED_PATHS {
            if paths_overlap(&workload.path_prefix, reserved_path) {
                violations.push(format!(
                    "PGO workload `{}` path `{}` overlaps reserved Layer 3 path `{reserved_path}`",
                    workload.id, workload.path_prefix
                ));
            }
        }

        for sc in scenarios {
            let host_overlap = hosts_overlap(&workload.host, &sc.host_pattern);
            let path_overlap = paths_overlap(&workload.path_prefix, &sc.path_prefix);
            if host_overlap {
                violations.push(format!(
                    "PGO workload `{}` host `{}` overlaps Layer 3 scenario `{}` (`{}`)",
                    workload.id, workload.host, sc.name, sc.host_pattern
                ));
            }
            if path_overlap {
                violations.push(format!(
                    "PGO workload `{}` path `{}` overlaps Layer 3 scenario `{}` (`{}`)",
                    workload.id, workload.path_prefix, sc.name, sc.path_prefix
                ));
            }
        }
    }

    if !training.is_empty() && http_workloads == 0 {
        violations.push(
            "PGO training workload list must include at least one HTTP workload under `.pgo-train.invalid`"
                .to_owned(),
        );
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Default committed PGO directory (`<workspace>/ci/pgo/x86_64-unknown-linux-musl`).
#[must_use]
pub fn default_committed_pgo_dir() -> PathBuf {
    default_workspace_root()
        .join(COMMITTED_PGO_DIR)
        .join(DEFAULT_PGO_TARGET)
}

/// Loads `manifest.json` from `pgo_dir`, verifies training-vs-Layer-3 and
/// training-vs-held-out disjointness, decompresses the committed `profdata`
/// archive if `.zst`, and verifies its SHA-256 digest matches
/// `manifest.profdata_sha256`.
///
/// # Errors
///
/// Returns a non-empty list of violations if the manifest is missing, malformed,
/// violates disjointness, or its `profdata_sha256` mismatches the committed
/// `profdata` bytes.
pub fn load_and_verify_pgo_manifest(pgo_dir: &Path) -> Result<PgoTrainingManifest, Vec<String>> {
    let manifest_path = pgo_dir.join(PGO_MANIFEST_FILE);
    let raw = std::fs::read_to_string(&manifest_path).map_err(|err| {
        vec![format!(
            "reading committed PGO manifest `{}`: {err}",
            manifest_path.display()
        )]
    })?;
    let manifest: PgoTrainingManifest = serde_json::from_str(&raw).map_err(|err| {
        vec![format!(
            "parsing committed PGO manifest `{}`: {err}",
            manifest_path.display()
        )]
    })?;

    let mut violations = Vec::new();
    if manifest.schema_version != PGO_MANIFEST_SCHEMA_VERSION {
        violations.push(format!(
            "PGO manifest schema_version {} is unsupported (expected {PGO_MANIFEST_SCHEMA_VERSION})",
            manifest.schema_version
        ));
    }
    if manifest.target.trim().is_empty() {
        violations.push("PGO manifest target must not be empty".to_owned());
    }
    if manifest.profdata_file != "merged.profdata.zst"
        && manifest.profdata_file != "merged.profdata"
    {
        violations.push(format!(
            "PGO manifest profdata_file `{}` must be `merged.profdata.zst` or `merged.profdata`",
            manifest.profdata_file
        ));
    }
    if !is_sha256_hex(&manifest.profdata_sha256) {
        violations.push(format!(
            "PGO manifest profdata_sha256 `{}` must be a 64-character lowercase hex SHA-256 digest",
            manifest.profdata_sha256
        ));
    }

    let scenarios = layer3_scenario_manifests();
    if let Err(errs) = verify_pgo_held_out_disjoint(&manifest.training_workloads, &scenarios) {
        violations.extend(errs);
    }

    verify_manifest_held_out_disjoint(
        &manifest.training_workloads,
        &manifest.held_out_workloads,
        &mut violations,
    );

    if manifest.profdata_file == "merged.profdata.zst"
        || manifest.profdata_file == "merged.profdata"
    {
        let profdata_path = pgo_dir.join(&manifest.profdata_file);
        match compute_profdata_sha256(&profdata_path) {
            Ok((actual_sha256, bytes)) => {
                if bytes == 0 {
                    violations.push(format!(
                        "committed PGO profile `{}` is empty",
                        profdata_path.display()
                    ));
                } else if actual_sha256 != manifest.profdata_sha256 {
                    violations.push(format!(
                        "committed PGO profile `{}` SHA-256 mismatch: manifest declares `{}`, actual uncompressed profdata is `{actual_sha256}`",
                        profdata_path.display(),
                        manifest.profdata_sha256
                    ));
                }
            }
            Err(err) => violations.push(err),
        }
    }

    if violations.is_empty() {
        Ok(manifest)
    } else {
        Err(violations)
    }
}

/// Validates and constructs the [`PgoDisclosure`] and [`OptimizationFlag`] for a
/// 2-axis compile profile (`Base` forbids PGO/ordering; `Peak` reads and
/// verifies the committed `manifest.json` and `profdata` SHA-256 inside
/// `pgo_dir`).
///
/// # Errors
///
/// Returns violations if `Base` enables PGO/ordering or `Peak` fails manifest,
/// disjointness, or `profdata` SHA-256 verification.
pub fn disclose_profile_pgo_from_dir(
    axis: CompileAxis,
    profile: &ProfileMapping,
    pgo_dir: &Path,
) -> Result<(PgoDisclosure, OptimizationFlag), Vec<String>> {
    if axis == CompileAxis::Base {
        let mut errs = Vec::new();
        if profile.pgo != PgoPolicy::None {
            errs.push("Base compile axis forbids PGO".to_owned());
        }
        if profile.symbol_ordering {
            errs.push("Base compile axis forbids linker symbol ordering".to_owned());
        }
        if !errs.is_empty() {
            return Err(errs);
        }
        return Ok((PgoDisclosure::Disabled, OptimizationFlag::Disabled));
    }

    let sym = if profile.symbol_ordering {
        OptimizationFlag::Enabled
    } else {
        OptimizationFlag::Disabled
    };
    match profile.pgo {
        PgoPolicy::None => Ok((PgoDisclosure::Disabled, sym)),
        PgoPolicy::HeldOut => {
            let manifest = load_and_verify_pgo_manifest(pgo_dir)?;
            let ids: Vec<&str> = manifest
                .training_workloads
                .iter()
                .map(|w| w.id.as_str())
                .collect();
            Ok((
                PgoDisclosure::Enabled {
                    training_workloads: format!(
                        "held-out ({}; profdata_sha256={})",
                        ids.join(", "),
                        manifest.profdata_sha256
                    ),
                },
                sym,
            ))
        }
    }
}

/// Validates and constructs the [`PgoDisclosure`] and [`OptimizationFlag`] for a
/// 2-axis compile profile against the repository's committed PGO directory
/// (`ci/pgo/x86_64-unknown-linux-musl`).
///
/// # Errors
///
/// Returns violations if `Base` enables PGO/ordering or `Peak` fails manifest,
/// disjointness, or `profdata` SHA-256 verification.
pub fn disclose_profile_pgo(
    axis: CompileAxis,
    profile: &ProfileMapping,
) -> Result<(PgoDisclosure, OptimizationFlag), Vec<String>> {
    disclose_profile_pgo_from_dir(axis, profile, &default_committed_pgo_dir())
}

fn verify_manifest_held_out_disjoint(
    training: &[PgoTrainingWorkload],
    held_out: &[PgoTrainingWorkload],
    violations: &mut Vec<String>,
) {
    if held_out.is_empty() {
        violations.push("PGO manifest held_out_workloads must not be empty".to_owned());
        return;
    }
    let mut seen_held_out = HashSet::new();
    for ho in held_out {
        if ho.id.trim().is_empty() {
            violations.push("PGO manifest held_out workload id must not be empty".to_owned());
            continue;
        }
        if !seen_held_out.insert(ho.id.as_str()) {
            violations.push(format!(
                "PGO manifest held_out_workloads contains duplicate `{}`",
                ho.id
            ));
        }
        for tr in training {
            if tr.id == ho.id {
                violations.push(format!(
                    "PGO manifest held_out workload `{}` overlaps training_workloads",
                    ho.id
                ));
            }
            if !ho.host.is_empty()
                && !tr.host.is_empty()
                && host_overlaps_reserved(&tr.host, &ho.host)
            {
                violations.push(format!(
                    "PGO manifest training workload `{}` host `{}` overlaps held_out workload `{}` host `{}`",
                    tr.id, tr.host, ho.id, ho.host
                ));
            }
            if !ho.path_prefix.is_empty()
                && !tr.path_prefix.is_empty()
                && paths_overlap(&tr.path_prefix, &ho.path_prefix)
            {
                violations.push(format!(
                    "PGO manifest training workload `{}` path `{}` overlaps held_out workload `{}` path `{}`",
                    tr.id, tr.path_prefix, ho.id, ho.path_prefix
                ));
            }
            if ho.seed != 0 && tr.seed == ho.seed {
                violations.push(format!(
                    "PGO manifest training workload `{}` seed `{:#x}` overlaps held_out workload `{}`",
                    tr.id, tr.seed, ho.id
                ));
            }
        }
    }
}

fn compute_profdata_sha256(path: &Path) -> Result<(String, u64), String> {
    let file = std::fs::File::open(path)
        .map_err(|err| format!("opening committed PGO profile `{}`: {err}", path.display()))?;
    if path.extension().is_some_and(|ext| ext == "zst") {
        let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|err| {
            format!(
                "initializing zstd decoder for committed PGO profile `{}`: {err}",
                path.display()
            )
        })?;
        hash_reader(&mut decoder, path)
    } else {
        let mut file = file;
        hash_reader(&mut file, path)
    }
}

fn hash_reader(reader: &mut impl std::io::Read, path: &Path) -> Result<(String, u64), String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|err| format!("reading committed PGO profile `{}`: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total.saturating_add(u64::try_from(read).unwrap_or(0));
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

fn is_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn hosts_overlap(training_host: &str, scenario_pattern: &str) -> bool {
    let training_lower = training_host.to_ascii_lowercase();
    let pattern_lower = scenario_pattern.to_ascii_lowercase();
    if let Some((prefix, suffix)) = pattern_lower.split_once('*') {
        training_lower.starts_with(prefix) && training_lower.ends_with(suffix)
    } else {
        training_lower == pattern_lower
    }
}

fn host_overlaps_reserved(host: &str, reserved: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    let reserved_lower = reserved.to_ascii_lowercase();
    if let Some((prefix, suffix)) = reserved_lower.split_once('*') {
        host_lower.starts_with(prefix) && host_lower.ends_with(suffix)
    } else {
        host_lower == reserved_lower || host_lower.contains(&reserved_lower)
    }
}

fn paths_overlap(path: &str, reserved: &str) -> bool {
    path.starts_with(reserved) || reserved.starts_with(path)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::competitor::RowClass;

    use super::*;

    fn peak_profile() -> ProfileMapping {
        ProfileMapping {
            allocator: "mimalloc".to_owned(),
            row_class: RowClass::Main,
            pgo: PgoPolicy::HeldOut,
            symbol_ordering: true,
            build_args: Vec::new(),
            run_args: Vec::new(),
            env: BTreeMap::new(),
            notes: None,
        }
    }

    fn write_valid_pgo_dir(dir: &Path, profdata_bytes: &[u8]) -> PgoTrainingManifest {
        let compressed = zstd::stream::encode_all(profdata_bytes, 3).expect("zstd encode");
        std::fs::write(dir.join("merged.profdata.zst"), compressed).expect("write profdata.zst");
        let sha = format!("{:x}", Sha256::digest(profdata_bytes));
        let manifest = PgoTrainingManifest {
            schema_version: PGO_MANIFEST_SCHEMA_VERSION,
            target: DEFAULT_PGO_TARGET.to_owned(),
            profdata_file: "merged.profdata.zst".to_owned(),
            profdata_sha256: sha,
            training_workloads: held_out_pgo_workloads(),
            held_out_workloads: vec![
                PgoTrainingWorkload {
                    id: "foxhound-heldout-crawl-100".to_owned(),
                    product: "foxhound".to_owned(),
                    host: "scale.test".to_owned(),
                    path_prefix: "/sites/".to_owned(),
                    seed: 1574,
                    units: 100,
                },
                PgoTrainingWorkload {
                    id: "collie-heldout-daemon-idle".to_owned(),
                    product: "collie".to_owned(),
                    host: String::new(),
                    path_prefix: String::new(),
                    seed: 0,
                    units: 1,
                },
            ],
        };
        std::fs::write(
            dir.join(PGO_MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
        )
        .expect("write manifest");
        manifest
    }

    #[test]
    fn layer3_manifests_and_disjointness_reject_scale_test_and_reserved_hosts() {
        let scenarios = layer3_scenario_manifests();
        assert!(
            scenarios.iter().any(|s| s.host_pattern == "scale.test"),
            "layer3_scenario_manifests must include scale.test"
        );
        assert_eq!(
            verify_pgo_held_out_disjoint(&held_out_pgo_workloads(), &scenarios),
            Ok(())
        );

        for reserved in LAYER3_RESERVED_HOSTS {
            let direct = PgoTrainingWorkload {
                id: "leaking-direct".to_owned(),
                product: "foxhound".to_owned(),
                host: reserved.to_owned(),
                path_prefix: "/pgo-train/leak/".to_owned(),
                seed: PGO_TRAINING_SEED_BASE | 0x0099,
                units: 100,
            };
            let errs = verify_pgo_held_out_disjoint(&[direct], &scenarios)
                .expect_err("reserved Layer 3 host must fail closed");
            assert!(
                errs.iter().any(|e| e.contains(reserved)),
                "expected violation naming `{reserved}`, got {errs:?}"
            );

            // Even if suffixed with `.pgo-train.invalid`, embedding a reserved host must fail.
            let disguised = PgoTrainingWorkload {
                id: "leaking-disguised".to_owned(),
                product: "foxhound".to_owned(),
                host: format!("{reserved}{PGO_TRAINING_HOST_SUFFIX}"),
                path_prefix: "/pgo-train/leak/".to_owned(),
                seed: PGO_TRAINING_SEED_BASE | 0x009A,
                units: 100,
            };
            let disguised_errs = verify_pgo_held_out_disjoint(&[disguised], &scenarios)
                .expect_err("disguised reserved Layer 3 host must fail closed");
            assert!(
                disguised_errs.iter().any(|e| e.contains(reserved)),
                "expected disguised violation naming `{reserved}`, got {disguised_errs:?}"
            );
        }

        let w8_leak = PgoTrainingWorkload {
            id: "leaking-w8".to_owned(),
            product: "foxhound".to_owned(),
            host: "7.access.test".to_owned(),
            path_prefix: "/detectors/botd".to_owned(),
            seed: PGO_TRAINING_SEED_BASE | 0x009B,
            units: 100,
        };
        let w8_errs = verify_pgo_held_out_disjoint(&[w8_leak], &scenarios)
            .expect_err("W8 anti-bot host/path must fail closed");
        assert!(
            w8_errs.iter().any(|e| e.contains("w8-antibot")),
            "expected w8-antibot violation, got {w8_errs:?}"
        );
    }

    #[test]
    fn pgo_w8_disjointness_rejects_bare_rung1_rung2_reports_and_disguised_hosts() {
        let scenarios = layer3_scenario_manifests();
        assert!(scenarios.iter().any(|s| s.host_pattern == "access.test"));
        assert!(
            scenarios
                .iter()
                .any(|s| s.host_pattern == "access.localhost")
        );
        assert!(
            scenarios
                .iter()
                .any(|s| s.host_pattern == "challenges.test")
        );
        assert!(scenarios.iter().any(|s| s.path_prefix == "/reports"));

        let check_rejected = |id: &str, host: &str, path: &str, needle: &str| {
            let candidate = PgoTrainingWorkload {
                id: id.to_owned(),
                product: "foxhound".to_owned(),
                host: host.to_owned(),
                path_prefix: path.to_owned(),
                seed: PGO_TRAINING_SEED_BASE | 0x009C,
                units: 100,
            };
            let errs = verify_pgo_held_out_disjoint(&[candidate], &scenarios)
                .expect_err("disguised or bare W8 host/path must fail closed");
            assert!(
                errs.iter().any(|e| e.contains(needle)),
                "expected `{needle}` violation for ({host}, {path}), got {errs:?}"
            );
        };

        check_rejected(
            "disguised-access-test",
            "7.access.test.pgo-train.invalid",
            "/pgo-train/leak/",
            "access.test",
        );
        check_rejected(
            "disguised-challenges-test",
            "challenges.test.pgo-train.invalid",
            "/pgo-train/leak/",
            "challenges.test",
        );
        check_rejected(
            "disguised-access-localhost",
            "access.localhost.pgo-train.invalid",
            "/pgo-train/leak/",
            "access.localhost",
        );
        check_rejected(
            "reports-path-leak",
            "clean.pgo-train.invalid",
            "/reports",
            "/reports",
        );
    }

    #[test]
    fn disclose_profile_pgo_from_dir_verifies_real_zstd_manifest_and_sha256() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let manifest = write_valid_pgo_dir(tmp.path(), b"indexed-llvm-profdata-payload-v1");
        let (disclosure, sym) =
            disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), tmp.path())
                .expect("valid manifest and matching profdata digest must pass");

        assert_eq!(disclosure.label(), "enabled");
        assert_eq!(sym, OptimizationFlag::Enabled);
        let label = disclosure.training_workloads_label();
        assert!(label.contains("held-out"), "{label}");
        assert!(label.contains("foxhound-pgo-http-mesh"), "{label}");
        assert!(label.contains("foxhound-pgo-extract-corpus"), "{label}");
        assert!(label.contains("collie-pgo-attached-session"), "{label}");
        assert!(
            label.contains(&manifest.profdata_sha256),
            "disclosure must carry verified profdata SHA-256: {label}"
        );
    }

    #[test]
    fn disclose_profile_pgo_from_dir_rejects_digest_mismatch() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let _ = write_valid_pgo_dir(tmp.path(), b"original-profdata-bytes");
        // Overwrite compressed profdata with different uncompressed payload.
        let tampered = zstd::stream::encode_all(b"tampered-profdata-bytes".as_slice(), 3)
            .expect("zstd encode tampered");
        std::fs::write(tmp.path().join("merged.profdata.zst"), tampered)
            .expect("overwrite profdata");

        let errs = disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), tmp.path())
            .expect_err("digest mismatch must fail closed");
        assert!(
            errs.iter().any(|e| e.contains("SHA-256 mismatch")),
            "expected SHA-256 mismatch error, got {errs:?}"
        );
    }

    #[test]
    fn disclose_profile_pgo_from_dir_rejects_missing_manifest_and_corrupt_archive() {
        let empty = tempfile::TempDir::new().expect("tempdir");
        let missing_errs =
            disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), empty.path())
                .expect_err("missing manifest must fail closed");
        assert!(
            missing_errs
                .iter()
                .any(|e| e.contains("reading committed PGO manifest")),
            "{missing_errs:?}"
        );

        let corrupt = tempfile::TempDir::new().expect("tempdir");
        let _ = write_valid_pgo_dir(corrupt.path(), b"valid-payload");
        std::fs::write(corrupt.path().join("merged.profdata.zst"), b"not-zstd-data")
            .expect("write corrupt zst");
        let corrupt_errs =
            disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), corrupt.path())
                .expect_err("corrupt zstd archive must fail closed");
        assert!(
            corrupt_errs
                .iter()
                .any(|e| e.contains("reading committed PGO profile")),
            "{corrupt_errs:?}"
        );
    }

    #[test]
    fn disclose_profile_pgo_from_dir_rejects_scale_test_or_held_out_overlap_in_manifest() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let mut manifest = write_valid_pgo_dir(tmp.path(), b"profdata-payload");
        manifest.training_workloads[0].host = "scale.test".to_owned();
        std::fs::write(
            tmp.path().join(PGO_MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).expect("serialize"),
        )
        .expect("write bad manifest");

        let errs = disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), tmp.path())
            .expect_err("scale.test inside manifest must fail closed");
        assert!(
            errs.iter().any(|e| e.contains("scale.test")),
            "expected scale.test rejection, got {errs:?}"
        );

        // Also reject overlapping ID between training_workloads and held_out_workloads.
        let mut overlap = write_valid_pgo_dir(tmp.path(), b"profdata-payload");
        overlap
            .held_out_workloads
            .push(overlap.training_workloads[0].clone());
        std::fs::write(
            tmp.path().join(PGO_MANIFEST_FILE),
            serde_json::to_vec_pretty(&overlap).expect("serialize"),
        )
        .expect("write overlapping manifest");
        let overlap_errs =
            disclose_profile_pgo_from_dir(CompileAxis::Peak, &peak_profile(), tmp.path())
                .expect_err("training/held-out overlap in manifest must fail closed");
        assert!(
            overlap_errs
                .iter()
                .any(|e| e.contains("overlaps training_workloads")),
            "expected held-out overlap rejection, got {overlap_errs:?}"
        );
    }
}
