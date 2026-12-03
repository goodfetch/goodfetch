//! Seam A: `xtask`'s command line, run against fixture workspaces copied into
//! a temporary folder per test (spec #130, Testing Decisions).
#![expect(
    clippy::disallowed_methods,
    reason = "the harness copies fixtures with blocking std::fs and runs xtask as a process; it is no async crate"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]

#[cfg(target_os = "linux")]
mod container;
mod github;
mod store;
mod workspace;

mod advisories;
mod affected;
mod all_green;
mod allure;
mod api_check;
mod artifacts;
mod batch_check;
mod browser_releases;
mod budgets;
mod child_cargo_guard;
mod chromium_expectations;
mod chromium_gate;
mod chromium_launch_args;
mod chromium_package;
mod chromium_protocol;
mod chromium_regenerate;
mod chromium_surfaces;
mod clients;
#[cfg(unix)]
mod clippy_excluded;
mod codegen;
mod commit_messages;
mod compat;
#[cfg(unix)]
mod compiler_cache;
mod containment;
#[cfg(unix)]
mod counts;
#[cfg(unix)]
mod cross_compile;
mod dco;
mod deny_products;
mod dependency_direction;
mod deploy_templates;
mod diagnostic;
mod doc_obligations;
mod docs_reference;
mod docs_samples;
mod docs_site;
mod egress;
mod egress_canary;
mod egress_hosts;
mod egress_named;
mod egress_rules;
mod evict_caches;
mod exercise_audit;
mod existing_code;
mod feature_generators;
mod features;
mod features_report;
mod fixture_size;
#[cfg(unix)]
mod flake_check;
mod floor_guard;
mod fuzz_nightly;
mod gate;
mod gate_backstop;
mod gate_hardening;
mod gate_worktree;
mod head_order;
#[cfg(unix)]
mod host_env;
mod ignored_sources;
mod image_pins;
mod ingest;
mod integration_docs;
mod interrupted_locks;
mod journal;
mod journey_selection;
mod journey_variants;
mod journeys;
mod journeys_recipe;
mod journeys_report;
mod junit_summary;
mod kennel_manifest;
mod lazyfs_build;
#[cfg(unix)]
mod lint;
mod live_check;
mod live_run;
mod load_proofs;
mod mask_writers;
mod merge_cap;
mod merge_pr;
mod minute_ceiling;
mod mocking_lockfile;
mod models;
mod modules;
#[cfg(unix)]
mod mutants;
mod mutants_typescript;
mod no_retry;
mod notices;
mod older_engine_recipe;
mod order_seed;
mod os_services;
mod output_scans;
mod package_dependencies;
mod package_readmes;
mod perf;
mod perf_build;
mod perf_ceilings;
mod perf_drift;
#[cfg(unix)]
mod perf_reference;
#[cfg(unix)]
mod perf_run;
mod perf_script;
#[cfg(unix)]
mod pgo;
mod plugin_index_workflows;
mod pre_merge;
mod probes;
mod quarantine;
mod quick;
mod received_requests;
mod recordings;
mod refusals;
mod register;
mod register_coverage;
mod release;
mod release_assets;
mod release_benchmark;
mod release_build;
mod release_ceilings;
mod release_clean_up_pin;
mod release_cloud_run;
mod release_deploy_smoke;
mod release_digests;
#[cfg(unix)]
mod release_line;
mod release_nightly;
mod release_oci_helm;
mod release_package;
mod release_private_fuzz;
mod release_publish;
mod release_python_index;
mod release_rehearsal;
mod release_signing;
mod release_size_ci;
mod release_suite;
mod release_v8;
mod release_workflow;
mod repeat;
mod rss;
mod runtimes;
mod scan;
mod scorecard;
mod screenshots;
mod sdk_api;
mod sdk_exports;
mod sdk_manifests;
mod seccomp;
mod semver_checks;
mod size;
mod skew_jobs;
mod skew_script;
mod static_pie;
mod stress;
mod subblock_resume;
mod sweep_target;
mod t3_triage;
mod targets;
mod telemetry;
mod test_health;
mod test_recipe;
mod test_seams;
mod test_tiers;
mod test_tools;
mod tlc;
#[cfg(unix)]
mod tool_versions;
mod watchlist;
mod wording;
mod workflow_policy;
mod workflow_secrets;
mod workspace_hack;
