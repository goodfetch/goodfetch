//! Strictly held-out PGO training workload contract and non-overlap enforcement
//! against all Layer 3 competitive scenario manifests (spec #4144, ticket #4174).
//!
//! Replaces legacy in-sample PGO training (which trained on evaluated Layer 3
//! `Raw`, `Extraction`, `Defaults`, and `Collie` scenarios) with dedicated
//! held-out training workloads under the reserved `.pgo-train.invalid` host
//! namespace, `/pgo-train/` path prefix, and `PGO_TRAINING_SEED_BASE` seed
//! space, mechanically verified disjoint from every Layer 3 scenario manifest.

use serde::{Deserialize, Serialize};

use crate::competitor::{CompileAxis, PgoPolicy, ProfileMapping};
use crate::types::{OptimizationFlag, PgoDisclosure};

/// Reserved seed namespace (`"PGO\0..."`) for held-out PGO training workloads.
pub const PGO_TRAINING_SEED_BASE: u64 = 0x5047_4F00_0000_0000;

/// Reserved RFC 2606 host suffix for held-out PGO training workloads.
pub const PGO_TRAINING_HOST_SUFFIX: &str = ".pgo-train.invalid";

/// Reserved URL path prefix for held-out PGO training workloads.
pub const PGO_TRAINING_PATH_PREFIX: &str = "/pgo-train/";

/// Descriptor of one strictly held-out PGO training workload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgoTrainingWorkload {
    /// Stable workload identifier.
    pub id: String,
    /// Product trained (`foxhound` or `collie`).
    pub product: String,
    /// Host pattern exercised during PGO training.
    pub host: String,
    /// URL path prefix exercised during PGO training.
    pub path_prefix: String,
    /// Deterministic seed drawn strictly inside [`PGO_TRAINING_SEED_BASE`].
    pub seed: u64,
    /// Workload size/page count.
    pub units: u64,
}

/// Canonical manifest of one evaluated Layer 3 competitive scenario.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer3ScenarioManifest {
    /// Scenario slug (`raw`, `polite`, `rendered`, `realistic`, `handled`, `auto`, `extraction`, `browser`).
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

/// Returns the canonical held-out PGO training workload set for Foxhound and Collie.
#[must_use]
pub fn held_out_pgo_workloads() -> Vec<PgoTrainingWorkload> {
    vec![
        PgoTrainingWorkload {
            id: "foxhound-pgo-http-mesh".to_owned(),
            product: "foxhound".to_owned(),
            host: format!("mesh-http{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}http-mesh/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0001,
            units: 1_500,
        },
        PgoTrainingWorkload {
            id: "foxhound-pgo-polite-shards".to_owned(),
            product: "foxhound".to_owned(),
            host: format!("shards-polite{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}polite-shards/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0002,
            units: 1_200,
        },
        PgoTrainingWorkload {
            id: "foxhound-pgo-extract-corpus".to_owned(),
            product: "foxhound".to_owned(),
            host: format!("extract-heldout{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}extract/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0003,
            units: 800,
        },
        PgoTrainingWorkload {
            id: "collie-pgo-dom-navigation".to_owned(),
            product: "collie".to_owned(),
            host: format!("dom-nav{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}dom/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0004,
            units: 64,
        },
        PgoTrainingWorkload {
            id: "collie-pgo-form-session".to_owned(),
            product: "collie".to_owned(),
            host: format!("forms-heldout{PGO_TRAINING_HOST_SUFFIX}"),
            path_prefix: format!("{PGO_TRAINING_PATH_PREFIX}forms/"),
            seed: PGO_TRAINING_SEED_BASE | 0x0005,
            units: 32,
        },
    ]
}

/// Returns every Layer 3 competitive scenario manifest evaluated on the Proving ground.
#[must_use]
pub fn layer3_scenario_manifests() -> Vec<Layer3ScenarioManifest> {
    vec![
        Layer3ScenarioManifest {
            name: "raw".to_owned(),
            host_pattern: "realistic.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "polite".to_owned(),
            host_pattern: "polite-*.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "rendered".to_owned(),
            host_pattern: "rendered.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "realistic".to_owned(),
            host_pattern: "realistic.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "handled".to_owned(),
            host_pattern: "realistic.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "auto".to_owned(),
            host_pattern: "realistic.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "extraction".to_owned(),
            host_pattern: "article.localhost".to_owned(),
            path_prefix: "/sites/".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "browser".to_owned(),
            host_pattern: "page-load.test".to_owned(),
            path_prefix: "/plain".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
        Layer3ScenarioManifest {
            name: "browser-ads".to_owned(),
            host_pattern: "page-load.test".to_owned(),
            path_prefix: "/ads".to_owned(),
            seed_min: 1,
            seed_max: 0x0000_FFFF_FFFF,
        },
    ]
}

/// Mechanically verifies that every PGO training workload is strictly disjoint
/// from every evaluated Layer 3 scenario manifest in host, path prefix, and seed.
///
/// # Errors
///
/// Returns a non-empty list of overlap violations if any training workload
/// collides with any Layer 3 scenario (preventing in-sample PGO leakage).
pub fn verify_pgo_held_out_disjoint(
    training: &[PgoTrainingWorkload],
    scenarios: &[Layer3ScenarioManifest],
) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    if training.is_empty() {
        violations.push("PGO training workload list must not be empty".to_owned());
    }
    for workload in training {
        if !workload.host.ends_with(PGO_TRAINING_HOST_SUFFIX) {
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
        if (workload.seed & 0xFFFF_FF00_0000_0000) != PGO_TRAINING_SEED_BASE {
            violations.push(format!(
                "PGO workload `{}` seed `{:#x}` falls outside PGO_TRAINING_SEED_BASE",
                workload.id, workload.seed
            ));
        }

        for sc in scenarios {
            let host_overlap = hosts_overlap(&workload.host, &sc.host_pattern);
            let path_overlap = workload.path_prefix.starts_with(&sc.path_prefix)
                || sc.path_prefix.starts_with(&workload.path_prefix);
            let seed_overlap = workload.seed >= sc.seed_min && workload.seed <= sc.seed_max;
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
            if seed_overlap {
                violations.push(format!(
                    "PGO workload `{}` seed `{:#x}` overlaps Layer 3 scenario `{}` seed range",
                    workload.id, workload.seed, sc.name
                ));
            }
        }
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

/// Validates and constructs the [`PgoDisclosure`] and [`OptimizationFlag`] for a
/// 2-axis compile profile (`Base` forbids PGO/ordering; `Peak` enforces held-out
/// PGO disjointness).
///
/// # Errors
///
/// Returns violations if `Base` enables PGO/ordering or `Peak` fails held-out disjointness.
pub fn disclose_profile_pgo(
    axis: CompileAxis,
    profile: &ProfileMapping,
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
            let training = held_out_pgo_workloads();
            let scenarios = layer3_scenario_manifests();
            verify_pgo_held_out_disjoint(&training, &scenarios)?;
            let ids: Vec<&str> = training.iter().map(|w| w.id.as_str()).collect();
            Ok((
                PgoDisclosure::Enabled {
                    training_workloads: format!("held-out ({})", ids.join(", ")),
                },
                sym,
            ))
        }
    }
}

fn hosts_overlap(training_host: &str, scenario_pattern: &str) -> bool {
    if let Some((prefix, suffix)) = scenario_pattern.split_once('*') {
        training_host.starts_with(prefix) && training_host.ends_with(suffix)
    } else {
        training_host.eq_ignore_ascii_case(scenario_pattern)
    }
}
