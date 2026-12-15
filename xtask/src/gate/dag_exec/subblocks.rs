//! Level 1 sub-block cache lookup, suite Rust and non-Rust scope partitioning,
//! and sub-block recording for `dag_exec`.

use std::collections::BTreeMap;
use std::path::Path;

use super::super::dag::{FatalGateError, NonRustScope};
use super::super::subblock_exec::{
    ReusedTimestamps, SideDestinations, SubblockSession, is_unowned_sentinel, non_rust_kind,
};
use super::super::subblock_key::SubblockKind;
use super::ProcessStepExecutor;
use super::args::{ChunkedPaths, shuffled_all_fallback_packages};
use super::suite::{ChunkedSuiteState, SuiteL1State};
use crate::output;
use crate::runners::Runner;

impl ProcessStepExecutor {
    pub(super) fn has_subblock_session(&self) -> bool {
        self.subblock.lock().is_ok_and(|g| g.is_some())
    }
    pub(super) fn emit_l1_reuse(
        &self,
        step_name: &str,
        entry: &super::super::subblock_cache::SubblockEntry,
    ) {
        let key_short = &entry.content_key.as_str()[..12];
        let origin_short = &entry.origin[..entry.origin.len().min(10)];
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: reused L1 sub-block {} ({key_short}) from {origin_short}",
                entry.subblock_id
            ),
        );
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 nextest sub-block lookup and materialization helper"
    )]
    pub(super) fn try_reuse_nextest_subblock(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        binary: Option<&str>,
        test_records_dest: &Path,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<bool, FatalGateError> {
        let nextest_spec = session.spec_for(
            step_name,
            SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary: binary.map(str::to_owned),
            },
            suite,
            Some(nextest_profile),
        );
        let krate_slug = krate.replace('/', "_");
        let suffix = match binary {
            Some(bin) => format!("{krate_slug}-{}", bin.replace(['/', ':'], "_")),
            None => krate_slug,
        };
        let ev_rel =
            self.next_evidence_dir_rel(step_name, Some(&format!("reused-nextest-{suffix}")));
        let ev_abs = self.root.join(&ev_rel);
        let refs_dest = (step_name == "pre-merge")
            .then(|| paths.t2_refs_dir.join(format!("reused-{suffix}.txt")));
        let sides = SideDestinations {
            insta_refs_dest: refs_dest.as_deref(),
            test_records_dest: (step_name == "pre-merge").then_some(test_records_dest),
            docs_samples_counts_dest: Some(paths.docs_counts_dir),
            docs_samples_run_id: Some(paths.docs_run_id),
        };
        match session.lookup_and_materialize(&nextest_spec, &ev_abs, &sides, now) {
            Ok(Some(mat)) => {
                if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
                    dirs.push(ev_rel);
                }
                let xml_src = ev_abs.join("nextest.xml");
                if xml_src.is_file() {
                    let _ = std::fs::copy(
                        &xml_src,
                        paths.t2_junit_dir.join(format!("reused-{suffix}.xml")),
                    );
                }
                reused_ts.record_member(krate.to_owned(), mat.entry.at);
                self.emit_l1_reuse(step_name, &mat.entry);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => {
                let label = match binary {
                    Some(bin) => format!("nextest:{krate}::{bin}"),
                    None => format!("nextest:{krate}"),
                };
                Err(FatalGateError {
                    exit_code: 1,
                    message: format!("Level 1 sub-block cache lookup failed for {label}: {err:#}"),
                })
            }
        }
    }
    pub(super) fn partition_suite_rust_subblocks(
        &self,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        rust_crates: &[String],
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<(Vec<String>, Vec<String>), FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let test_records_dest = self.root.join("target/test-records");
        let mut missing_nextest = Vec::new();
        let mut missing_doctests = Vec::new();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok((rust_crates.to_vec(), rust_crates.to_vec()));
        };

        for krate in rust_crates {
            if let Some(binaries) = session.split_binaries_for_crate(step_name, suite, krate) {
                let mut missing_bins = Vec::new();
                for bin in &binaries {
                    if !self.try_reuse_nextest_subblock(
                        session,
                        step_name,
                        suite,
                        nextest_profile,
                        krate,
                        Some(bin.as_str()),
                        &test_records_dest,
                        paths,
                        &mut l1_state.reused_ts,
                        now,
                    )? {
                        missing_bins.push(bin.clone());
                    }
                }
                if !missing_bins.is_empty() {
                    if missing_bins.len() < binaries.len() {
                        l1_state
                            .partial_crate_binaries
                            .insert(krate.clone(), missing_bins);
                    }
                    missing_nextest.push(krate.clone());
                }
            } else if !self.try_reuse_nextest_subblock(
                session,
                step_name,
                suite,
                nextest_profile,
                krate,
                None,
                &test_records_dest,
                paths,
                &mut l1_state.reused_ts,
                now,
            )? {
                missing_nextest.push(krate.clone());
            }

            let rustdoc_spec = session.spec_for(
                step_name,
                SubblockKind::Rustdoc {
                    krate: krate.clone(),
                },
                suite,
                Some(nextest_profile),
            );
            let doc_slug = format!("reused-rustdoc-{}", krate.replace('/', "_"));
            let doc_ev_abs = self
                .root
                .join(self.next_evidence_dir_rel(step_name, Some(&doc_slug)));
            let doc_sides = SideDestinations {
                docs_samples_counts_dest: Some(paths.docs_counts_dir),
                docs_samples_run_id: Some(paths.docs_run_id),
                ..SideDestinations::default()
            };
            match session.lookup_and_materialize(&rustdoc_spec, &doc_ev_abs, &doc_sides, now) {
                Ok(Some(mat)) => {
                    l1_state
                        .reused_ts
                        .record_member(krate.clone(), mat.entry.at);
                    self.emit_l1_reuse(step_name, &mat.entry);
                }
                Ok(None) => missing_doctests.push(krate.clone()),
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block cache lookup failed for rustdoc:{krate}: {err:#}"
                        ),
                    });
                }
            }
        }
        Ok((missing_nextest, missing_doctests))
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 non-Rust lookup helper"
    )]
    pub(super) fn try_reuse_non_rust_subblock(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        pkg: Option<&str>,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<bool, FatalGateError> {
        let sides = SideDestinations {
            docs_samples_counts_dest: Some(paths.docs_counts_dir),
            docs_samples_run_id: Some(paths.docs_run_id),
            ..SideDestinations::default()
        };
        let spec = session
            .spec_for(
                step_name,
                non_rust_kind(runner, pkg.map(str::to_owned)),
                suite,
                Some(nextest_profile),
            )
            .with_docs_site_prebuilt(Some(docs_site_prebuilt));
        let pkg_slug = pkg.unwrap_or("unowned").replace(['/', ':'], "_");
        let slug = format!("reused-{}-{pkg_slug}", runner.name());
        let ev_rel = self.next_evidence_dir_rel(step_name, Some(&slug));
        let ev_abs = self.root.join(&ev_rel);
        match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
            Ok(Some(mat)) => {
                if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
                    dirs.push(ev_rel);
                }
                match pkg {
                    Some(p) => reused_ts.record_member(p.to_owned(), mat.entry.at),
                    None => {
                        reused_ts.record_member(crate::affected::UNOWNED.to_owned(), mat.entry.at);
                    }
                }
                self.emit_l1_reuse(step_name, &mat.entry);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => Err(FatalGateError {
                exit_code: 1,
                message: format!(
                    "Level 1 sub-block lookup failed for {}: {err:#}",
                    runner.name()
                ),
            }),
        }
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 non-Rust scope partitioner threads step coordinates, latched docs-site prebuilt flag, and evidence paths"
    )]
    pub(super) fn partition_non_rust_scope(
        &self,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        scope: &NonRustScope,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<NonRustScope, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(scope.clone());
        };
        match scope {
            NonRustScope::Members {
                vitest,
                playwright,
                pytest,
            } => {
                let mut filter_runner =
                    |runner: Runner, members: &[String]| -> Result<Vec<String>, FatalGateError> {
                        let mut missing = Vec::new();
                        for member in members {
                            let pkg = (!is_unowned_sentinel(member)).then_some(member.as_str());
                            if !self.try_reuse_non_rust_subblock(
                                session,
                                step_name,
                                suite,
                                nextest_profile,
                                runner,
                                pkg,
                                docs_site_prebuilt,
                                paths,
                                &mut l1_state.reused_ts,
                                now,
                            )? {
                                missing.push(member.clone());
                            }
                        }
                        Ok(missing)
                    };
                Ok(NonRustScope::Members {
                    vitest: filter_runner(Runner::Vitest, vitest)?,
                    playwright: filter_runner(Runner::Playwright, playwright)?,
                    pytest: filter_runner(Runner::Pytest, pytest)?,
                })
            }
            NonRustScope::ShuffledAll => self.partition_shuffled_all_non_rust(
                session,
                step_name,
                suite,
                nextest_profile,
                docs_site_prebuilt,
                paths,
                &mut l1_state.reused_ts,
                now,
            ),
        }
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 ShuffledAll non-Rust partitioner"
    )]
    fn partition_shuffled_all_non_rust(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<NonRustScope, FatalGateError> {
        let mut missing_by_runner: BTreeMap<Runner, Option<Vec<String>>> = BTreeMap::new();
        let mut any_runner_narrowed = false;
        for runner in [Runner::Vitest, Runner::Playwright, Runner::Pytest] {
            if !self.try_reuse_non_rust_subblock(
                session,
                step_name,
                suite,
                nextest_profile,
                runner,
                None,
                docs_site_prebuilt,
                paths,
                reused_ts,
                now,
            )? {
                missing_by_runner.insert(runner, None);
                continue;
            }
            let mut missing_pkgs = Vec::new();
            for pkg in session.ecosystem_packages(runner) {
                if !self.try_reuse_non_rust_subblock(
                    session,
                    step_name,
                    suite,
                    nextest_profile,
                    runner,
                    Some(pkg.as_str()),
                    docs_site_prebuilt,
                    paths,
                    reused_ts,
                    now,
                )? {
                    missing_pkgs.push(pkg);
                }
            }
            any_runner_narrowed = true;
            missing_by_runner.insert(runner, Some(missing_pkgs));
        }
        if !any_runner_narrowed {
            return Ok(NonRustScope::ShuffledAll);
        }
        let to_vec = |r: Runner| -> Vec<String> {
            match missing_by_runner.get(&r) {
                Some(Some(v)) => v.clone(),
                _ => shuffled_all_fallback_packages(session.ecosystem_packages(r)),
            }
        };
        Ok(NonRustScope::Members {
            vitest: to_vec(Runner::Vitest),
            playwright: to_vec(Runner::Playwright),
            pytest: to_vec(Runner::Pytest),
        })
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 suite recorder threads step coordinates, latched docs-site prebuilt flag, paths, and L1 state"
    )]
    pub(super) fn record_suite_l1_subblocks(
        &self,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        state: &ChunkedSuiteState,
        l1_state: &SuiteL1State,
    ) {
        let Ok(mut guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        if !l1_state.ran_nextest_chunks.is_empty() {
            session.refresh_rust_inputs();
        }
        let now = SubblockSession::current_unix_secs();
        let test_records_dir = self.root.join("target/test-records");
        let records_opt = (step_name == "pre-merge" && test_records_dir.is_dir())
            .then_some(test_records_dir.as_path());
        for chunk in &l1_state.ran_nextest_chunks {
            let chunk_at = super::super::subblock_cache::clamp_reused_at(chunk.reused_at, now);
            if let Err(err) = session.record_passing_nextest_chunk(
                step_name,
                suite,
                nextest_profile,
                &chunk.crates,
                &chunk.only_binaries,
                &self.root.join(&chunk.ev_dir),
                chunk.refs_file.as_deref(),
                records_opt,
                chunk_at,
            ) {
                output::error(&format!(
                    "warning: failed recording Level 1 nextest sub-blocks for {step_name}: {err:#}"
                ));
            }
        }
        if !state.doctests_failed && state.overall == 0 && !l1_state.ran_rustdoc_crates.is_empty() {
            for krate in &l1_state.ran_rustdoc_crates {
                let crate_at = super::super::subblock_cache::clamp_reused_at(
                    l1_state.reused_rustdoc_ats.get(krate).copied(),
                    now,
                );
                if let Err(err) = session.record_passing_rustdoc_crates(
                    step_name,
                    suite,
                    nextest_profile,
                    std::slice::from_ref(krate),
                    paths.docs_counts_dir,
                    crate_at,
                ) {
                    output::error(&format!(
                        "warning: failed recording Level 1 rustdoc sub-blocks for {step_name}: {err:#}"
                    ));
                }
            }
        }
        let non_rust_units = l1_state
            .ran_non_rust
            .lock()
            .map(|g| {
                g.iter()
                    .map(|u| (u.runner, u.packages.clone(), u.ev_dir.clone(), u.reused_at))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for (runner, packages, ev_dir, reused_at) in non_rust_units {
            let unit_at = super::super::subblock_cache::clamp_reused_at(reused_at, now);
            if let Err(err) = session.record_passing_non_rust(
                step_name,
                suite,
                nextest_profile,
                runner,
                packages.as_deref(),
                Some(docs_site_prebuilt),
                &self.root.join(&ev_dir),
                paths.docs_counts_dir,
                unit_at,
            ) {
                output::error(&format!(
                    "warning: failed recording Level 1 {} sub-blocks for {step_name}: {err:#}",
                    runner.name()
                ));
            }
        }
    }
}
