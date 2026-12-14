//! Integration tests for Spec `#4667` container-only `AGPL-3.0` HTTP scaffolds:
//! - `#4672`: `firecrawl-local` (standalone zero-DB Rust binary `apps/local`),
//!   `lightpanda` (`docker.io/lightpanda/browser`), reusable multi-container pod
//!   and cgroup `sum(PSS)` + monotonic CPU accounting, omitted-child checks,
//!   workspace lockfile hygiene, and live `validate` verification.
//! - `#4744`: `webclaw` (`ghcr.io/0xmassi/webclaw:v0.7.7`) and full self-hosted
//!   multi-service `firecrawl` (`firecrawl` + `redis` + `nuq-postgres` +
//!   `playwright-service` + `rabbitmq`, distinct from `firecrawl-local`),
//!   `bench/review-windows.toml` entries, hosted-only feature & missing-service
//!   disclosures, and live `validate` + pod accounting verification.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use goodfetch_bench::competitor::{
    COMPETITOR_LICENSES_FILE, CompetitorTier, ContainerScaffoldManifest, ContainerServiceRole,
    ContainerServiceSpec, Ecosystem, GuaranteeAxis, LifecycleKind, discover_competitors,
    load_competitor_dir,
};
use goodfetch_bench::container_pod::{
    BENCH_POD_RUN_LABEL, ContainerPodError, ContainerRuntime, PodContainerInfo,
    PodTelemetryTracker, count_surviving_containers_by_label, detect_container_runtime,
    inspect_pod_containers, teardown_pod, verify_pod_completeness,
};
use goodfetch_bench::publish::{
    HoldStatus, IsoDate, ReviewWindowsRegistry, compute_competitor_config_digest,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

fn cached_container_runtime() -> Option<ContainerRuntime> {
    static RUNTIME: OnceLock<Option<ContainerRuntime>> = OnceLock::new();
    *RUNTIME.get_or_init(detect_container_runtime)
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("goodfetch-bench lives under workspace root")
        .to_path_buf()
}

#[test]
fn agpl_4672_container_scaffolds_discover_and_validate_manifests() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let discovered = discover_competitors(&competitors_dir, &root).expect("discover competitors");

    for (name, expected_shape) in [
        ("firecrawl-local", "standalone-zero-db-local"),
        ("lightpanda", "single-container-cdp"),
    ] {
        let comp = discovered
            .iter()
            .find(|c| c.manifest.name == name)
            .unwrap_or_else(|| panic!("container scaffold `{name}` must be discovered"));
        assert_eq!(
            comp.manifest.tier,
            CompetitorTier::Full,
            "`{name}` must live in tier = full so tier = core stays the exact 8 core arms"
        );
        assert_eq!(comp.manifest.ecosystem, Ecosystem::Http);
        assert_eq!(comp.manifest.lockfile, "stdlib");
        assert!(
            comp.manifest.license.contains("AGPL-3.0"),
            "`{name}` must declare its AGPL-3.0 SPDX license"
        );
        assert!(
            comp.manifest.lifecycles.contains(&LifecycleKind::Cold)
                && comp.manifest.lifecycles.contains(&LifecycleKind::Warm),
            "`{name}` must support both cold and warm lifecycles"
        );
        let container = comp
            .manifest
            .container
            .as_ref()
            .unwrap_or_else(|| panic!("`{name}` must declare a [container] scaffold table"));
        assert_eq!(container.deployment_shape, expected_shape);
        assert_ne!(container.executable, "");
        assert!(container.image_digest.starts_with("sha256:"));
        assert_ne!(container.services.len(), 0);
        assert_ne!(container.effective_options.len(), 0);
        if name == "firecrawl-local" {
            assert!(
                container.distinct_from.iter().any(|s| s == "firecrawl"),
                "firecrawl-local must explicitly declare distinct_from = [\"firecrawl\"]"
            );
        }

        let licenses_path = comp.dir.join(COMPETITOR_LICENSES_FILE);
        assert!(
            licenses_path.is_file(),
            "`{name}` must ship `{COMPETITOR_LICENSES_FILE}`"
        );
        let licenses_raw =
            std::fs::read_to_string(&licenses_path).expect("read scaffold licenses.toml");
        let parsed: toml::Value =
            toml::from_str(&licenses_raw).expect("parse scaffold licenses.toml as TOML");
        assert!(parsed.is_table());
    }
}

#[test]
fn workspace_lockfiles_contain_zero_agpl_scaffold_packages() {
    let root = workspace_root();
    let cargo_lock =
        std::fs::read_to_string(root.join("Cargo.lock")).expect("read workspace Cargo.lock");
    for forbidden in [
        "name = \"firecrawl-local\"",
        "name = \"firecrawl-core\"",
        "name = \"firecrawl\"",
        "name = \"lightpanda\"",
        "name = \"webclaw\"",
        "name = \"webclaw-core\"",
    ] {
        assert!(
            !cargo_lock.contains(forbidden),
            "workspace Cargo.lock must not contain AGPL scaffold package `{forbidden}`"
        );
    }

    let pnpm_lock = std::fs::read_to_string(root.join("pnpm-lock.yaml"))
        .expect("read workspace pnpm-lock.yaml");
    for forbidden in [
        "@mendable/firecrawl-js@",
        "firecrawl-local@",
        "lightpanda@",
        "webclaw@",
    ] {
        assert!(
            !pnpm_lock.contains(forbidden),
            "workspace pnpm-lock.yaml must not contain AGPL scaffold package `{forbidden}`"
        );
    }

    let uv_lock = std::fs::read_to_string(root.join("uv.lock")).expect("read workspace uv.lock");
    for forbidden in [
        "name = \"firecrawl-py\"",
        "name = \"firecrawl\"",
        "name = \"lightpanda\"",
        "name = \"webclaw\"",
    ] {
        assert!(
            !uv_lock.contains(forbidden),
            "workspace uv.lock must not contain AGPL scaffold package `{forbidden}`"
        );
    }
}

struct PodGuard {
    runtime: ContainerRuntime,
    pod_name: String,
}

impl Drop for PodGuard {
    fn drop(&mut self) {
        let _ = teardown_pod(self.runtime, &self.pod_name);
    }
}

fn multi_container_test_manifest(image: &str) -> ContainerScaffoldManifest {
    let digest = format!("sha256:{}", "7".repeat(64));
    ContainerScaffoldManifest {
        deployment_shape: "multi-container-test-pod".to_owned(),
        distinct_from: Vec::new(),
        executable: "sh".to_owned(),
        image: image.to_owned(),
        image_digest: digest.clone(),
        containerfile: None,
        services: vec![
            ContainerServiceSpec {
                name: "primary".to_owned(),
                role: ContainerServiceRole::Primary,
                image: image.to_owned(),
                image_digest: digest.clone(),
                executable: "sh".to_owned(),
                required: true,
                effective_options: BTreeMap::new(),
            },
            ContainerServiceSpec {
                name: "sidecar".to_owned(),
                role: ContainerServiceRole::Sidecar,
                image: image.to_owned(),
                image_digest: digest,
                executable: "sh".to_owned(),
                required: true,
                effective_options: BTreeMap::new(),
            },
        ],
        effective_options: BTreeMap::new(),
        unavailable_hosted_features: Vec::new(),
    }
}

fn spawn_burn_pod(pod_name: &str, run_label: &str, image: &str, names: &[&str]) {
    let create = Command::new("podman")
        .args([
            "pod",
            "create",
            "--name",
            pod_name,
            "--network=host",
            "--label",
            "goodfetch.test=1",
            "--label",
            &format!("{BENCH_POD_RUN_LABEL}={run_label}"),
        ])
        .output()
        .expect("podman pod create");
    assert!(
        create.status.success(),
        "pod create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );

    let burn_script = "while true; do i=0; while [ $i -lt 20000 ]; do i=$((i + 1)); done; done";
    for &cname in names {
        let run = Command::new("podman")
            .args([
                "run",
                "-d",
                "--rm",
                "--stop-timeout",
                "1",
                "--pod",
                pod_name,
                "--name",
                cname,
                "--label",
                "goodfetch.test=1",
                "--label",
                &format!("{BENCH_POD_RUN_LABEL}={run_label}"),
                image,
                "sh",
                "-c",
                burn_script,
            ])
            .output()
            .expect("podman run");
        assert!(
            run.status.success(),
            "podman run {cname} failed: {}",
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn multi_container_pod_telemetry_sums_primary_and_sidecar_and_rejects_omitted_child() {
    let Some(runtime) = cached_container_runtime() else {
        crate::skip_or_fail_missing_tool(
            "multi-container pod telemetry integration test",
            "podman/docker not found on PATH",
        );
        return;
    };
    if runtime != ContainerRuntime::Podman {
        crate::skip_or_fail_missing_tool(
            "multi-container pod telemetry integration test",
            "rootless podman required for pod telemetry integration test",
        );
        return;
    }

    let image = "docker.io/library/redis:alpine";
    let has_image = Command::new("podman")
        .args(["image", "exists", image])
        .status()
        .is_ok_and(|s| s.success());
    if !has_image {
        crate::skip_or_fail_missing_tool(
            "multi-container pod telemetry integration test",
            &format!("cached image `{image}` not present in local podman"),
        );
        return;
    }

    let pod_name = format!("gf-it-pod-{}", std::process::id());
    let run_label = format!("it-pod-{}", std::process::id());
    let primary_name = format!("{pod_name}-primary");
    let sidecar_name = format!("{pod_name}-sidecar");
    let manifest = multi_container_test_manifest(image);
    let _guard = PodGuard {
        runtime,
        pod_name: pod_name.clone(),
    };

    spawn_burn_pod(
        &pod_name,
        &run_label,
        image,
        &[&primary_name, &sidecar_name],
    );

    let mut tracker =
        PodTelemetryTracker::attach_pod(runtime, &pod_name, &manifest).expect("attach pod");

    // Verify omitted-child detection directly on the live running pod:
    // reporting only `primary` while `sidecar` is running MUST fail closed.
    let observed = inspect_pod_containers(runtime, &pod_name).expect("inspect pod");
    let primary_only = BTreeSet::from([primary_name]);
    let omitted_err = verify_pod_completeness(&manifest.services, &observed, &primary_only)
        .expect_err("omitting running sidecar container must fail completeness check");
    assert!(
        matches!(
            omitted_err,
            ContainerPodError::OmittedChildContainer { ref omitted }
                if omitted.iter().any(|name| name == &sidecar_name)
        ),
        "expected OmittedChildContainer naming {sidecar_name}, got {omitted_err:?}"
    );

    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(80));
        let pss = tracker.sample(0.08).expect("sample pod");
        assert!(pss > 0, "live pod sum(PSS) must be > 0");
    }

    let evidence = tracker.finish(0.08, 0).expect("finish pod telemetry");
    assert_eq!(evidence.omitted_children, Vec::<String>::new());
    assert_eq!(evidence.missing_required_services, Vec::<String>::new());

    let primary = evidence
        .per_container
        .get("primary")
        .expect("primary container accounted");
    let sidecar = evidence
        .per_container
        .get("sidecar")
        .expect("sidecar container accounted");

    assert!(primary.peak_sum_pss_bytes > 0, "primary PSS must be > 0");
    assert!(sidecar.peak_sum_pss_bytes > 0, "sidecar PSS must be > 0");
    assert!(
        evidence.total_peak_sum_pss_bytes > primary.peak_sum_pss_bytes
            && evidence.total_peak_sum_pss_bytes > sidecar.peak_sum_pss_bytes,
        "pod total sum(PSS) ({}) must exceed both primary ({}) and sidecar ({}) alone",
        evidence.total_peak_sum_pss_bytes,
        primary.peak_sum_pss_bytes,
        sidecar.peak_sum_pss_bytes
    );
    assert!(
        sidecar.cpu_total_seconds > 0.0,
        "sidecar monotonic CPU time must be > 0, got {}",
        sidecar.cpu_total_seconds
    );
    assert!(
        evidence.total_cpu_total_seconds
            >= primary.cpu_total_seconds + sidecar.cpu_total_seconds - 1e-6,
        "pod total CPU ({}) must include both primary ({}) and sidecar ({})",
        evidence.total_cpu_total_seconds,
        primary.cpu_total_seconds,
        sidecar.cpu_total_seconds
    );

    let survivors = teardown_pod(runtime, &pod_name).expect("teardown pod");
    assert_eq!(survivors, 0, "pod teardown must leave 0 pods");
    let labeled = count_surviving_containers_by_label(runtime, BENCH_POD_RUN_LABEL, &run_label)
        .expect("count surviving labeled containers");
    assert_eq!(labeled, 0, "zero containers may survive pod teardown");
}

#[rstest]
#[case::lightpanda("lightpanda")]
#[case::firecrawl_local("firecrawl-local")]
fn agpl_4672_container_scaffold_passes_live_validate_against_proving_ground(
    #[case] competitor: &str,
) {
    let Some(runtime) = cached_container_runtime() else {
        crate::skip_or_fail_missing_tool(
            &format!("container scaffold `{competitor}` validation"),
            "podman/docker not found on PATH",
        );
        return;
    };
    if runtime != ContainerRuntime::Podman {
        crate::skip_or_fail_missing_tool(
            &format!("container scaffold `{competitor}` validation"),
            "rootless podman required for container scaffold validation",
        );
        return;
    }

    let root = workspace_root();
    let dir = root.join("goodfetch-bench/competitors").join(competitor);
    let loaded = load_competitor_dir(&dir, &root)
        .unwrap_or_else(|err| panic!("container scaffold `{competitor}` manifest invalid: {err}"));
    let supported_scenarios = loaded
        .manifest
        .scenarios
        .values()
        .filter(|cap| cap.supported)
        .count();
    let expected_checks = supported_scenarios * loaded.manifest.lifecycles.len();

    for guarantee_axis in [GuaranteeAxis::Matched, GuaranteeAxis::Default] {
        let mut req = ValidateRequest::for_target(competitor);
        req.explicit_dir = Some(dir.clone());
        req.workspace_root = Some(root.clone());
        req.smoke_pages = 5;
        req.guarantee_axis = guarantee_axis;
        req.build_timeout = Duration::from_secs(600);
        req.trial_timeout = Duration::from_secs(90);

        let report = validate_competitor(&req).unwrap_or_else(|err| {
            panic!("validate infrastructure error for `{competitor}` ({guarantee_axis:?}): {err}")
        });
        assert!(
            report.manifest_ok,
            "scaffold `{competitor}` manifest check failed: {:?}",
            report.violations
        );
        assert!(
            report.build_ok,
            "scaffold `{competitor}` build failed: {:?}",
            report.violations
        );
        assert!(
            report.passed,
            "scaffold `{competitor}` ({guarantee_axis:?}) failed validate:\nviolations={:?}\nscenarios={:#?}",
            report.violations, report.scenarios
        );
        assert_eq!(
            report.scenarios.len(),
            expected_checks,
            "expected {expected_checks} checks for `{competitor}`"
        );
        for sc in &report.scenarios {
            assert!(
                sc.same_work_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) same_work failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.oracle_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) oracle failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.guarantees_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) guarantees failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert_eq!(
                sc.surviving_children, 0,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) left orphans",
                sc.scenario, sc.lifecycle
            );
        }
    }
}

fn assert_webclaw_manifest(webclaw: &goodfetch_bench::competitor::LoadedCompetitor) {
    assert_eq!(webclaw.manifest.tier, CompetitorTier::Full);
    assert_eq!(webclaw.manifest.ecosystem, Ecosystem::Http);
    assert_eq!(webclaw.manifest.lockfile, "stdlib");
    assert!(webclaw.manifest.license.contains("AGPL-3.0"));
    assert!(
        webclaw.manifest.lifecycles.contains(&LifecycleKind::Cold)
            && webclaw.manifest.lifecycles.contains(&LifecycleKind::Warm)
    );
    let wc_container = webclaw
        .manifest
        .container
        .as_ref()
        .expect("webclaw must declare [container]");
    assert_eq!(
        wc_container.deployment_shape,
        "single-container-http-server"
    );
    assert!(wc_container.image_digest.starts_with("sha256:"));
    assert!(
        !wc_container.unavailable_hosted_features.is_empty(),
        "webclaw must mark hosted-only features unavailable to local comparison"
    );
    for scenario in ["raw", "polite", "extraction"] {
        assert!(
            webclaw
                .manifest
                .scenarios
                .get(scenario)
                .is_some_and(|s| s.supported),
            "webclaw must support `{scenario}`"
        );
    }
    let wc_rendered = webclaw
        .manifest
        .scenarios
        .get("rendered")
        .expect("webclaw must explicitly declare rendered capability");
    assert!(
        !wc_rendered.supported,
        "unmodified upstream webclaw v0.7.7 image has no browser feature; rendered must be marked unavailable"
    );
    assert!(
        wc_rendered
            .not_supported_reason
            .as_deref()
            .is_some_and(|r| !r.is_empty()),
        "webclaw rendered must disclose why it is unavailable locally"
    );
}

fn assert_firecrawl_manifest_and_missing_service(
    firecrawl: &goodfetch_bench::competitor::LoadedCompetitor,
) {
    assert_eq!(firecrawl.manifest.tier, CompetitorTier::Full);
    assert_eq!(firecrawl.manifest.ecosystem, Ecosystem::Http);
    assert_eq!(firecrawl.manifest.lockfile, "stdlib");
    assert!(firecrawl.manifest.license.contains("AGPL-3.0"));
    assert!(
        firecrawl.manifest.lifecycles.contains(&LifecycleKind::Cold)
            && firecrawl.manifest.lifecycles.contains(&LifecycleKind::Warm)
    );
    let fc_container = firecrawl
        .manifest
        .container
        .as_ref()
        .expect("firecrawl must declare [container]");
    assert_eq!(
        fc_container.deployment_shape,
        "self-hosted-multi-service-pod"
    );
    assert!(
        fc_container
            .distinct_from
            .iter()
            .any(|s| s == "firecrawl-local"),
        "full self-hosted firecrawl must declare distinct_from = [\"firecrawl-local\"]"
    );
    assert!(
        !fc_container.unavailable_hosted_features.is_empty(),
        "full self-hosted firecrawl must mark hosted-only features unavailable"
    );
    let svc_names: BTreeSet<&str> = fc_container
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    for expected_svc in [
        "firecrawl",
        "redis",
        "nuq-postgres",
        "playwright-service",
        "rabbitmq",
    ] {
        assert!(
            svc_names.contains(expected_svc),
            "full self-hosted firecrawl must declare required service `{expected_svc}`, got {svc_names:?}"
        );
    }
    for svc in &fc_container.services {
        assert!(
            svc.image_digest.starts_with("sha256:"),
            "service `{}` must pin a sha256 digest",
            svc.name
        );
    }
    for scenario in ["raw", "polite", "extraction", "rendered"] {
        assert!(
            firecrawl
                .manifest
                .scenarios
                .get(scenario)
                .is_some_and(|s| s.supported),
            "full self-hosted firecrawl must support `{scenario}`"
        );
    }

    // Disclosing a missing required service fails closed on full self-hosted firecrawl.
    let partial_observed: Vec<PodContainerInfo> = fc_container
        .services
        .iter()
        .filter(|s| s.name != "nuq-postgres")
        .enumerate()
        .map(|(idx, s)| PodContainerInfo {
            id: format!("cid-{idx}"),
            name: format!("pod-{}", s.name),
            state: "running".to_owned(),
            pid: 1000 + u32::try_from(idx).expect("service index fits in u32"),
            cgroup_path: None,
            is_infra: false,
            image_digest: Some(s.image_digest.clone()),
        })
        .collect();
    let accounted: BTreeSet<String> = partial_observed.iter().map(|c| c.name.clone()).collect();
    let missing_err =
        verify_pod_completeness(&fc_container.services, &partial_observed, &accounted)
            .expect_err("missing required nuq-postgres sidecar must fail completeness check");
    assert!(
        matches!(
            missing_err,
            ContainerPodError::MissingRequiredService { ref missing }
                if missing.iter().any(|s| s == "nuq-postgres")
        ),
        "expected MissingRequiredService naming nuq-postgres, got {missing_err:?}"
    );
}

#[test]
fn agpl_4744_webclaw_and_firecrawl_scaffolds_discover_distinct_manifests_and_review_windows() {
    let root = workspace_root();
    let competitors_dir = root.join("goodfetch-bench/competitors");
    let discovered = discover_competitors(&competitors_dir, &root).expect("discover competitors");
    let registry = ReviewWindowsRegistry::load(&root).expect("load bench/review-windows.toml");
    let check_date = IsoDate::parse("2026-12-13").expect("valid ISO date");

    let webclaw = discovered
        .iter()
        .find(|c| c.manifest.name == "webclaw")
        .expect("container scaffold `webclaw` must be discovered");
    assert_webclaw_manifest(webclaw);

    let firecrawl = discovered
        .iter()
        .find(|c| c.manifest.name == "firecrawl")
        .expect("container scaffold `firecrawl` must be discovered");
    assert_firecrawl_manifest_and_missing_service(firecrawl);

    // Keep firecrawl-local independent from full self-hosted firecrawl.
    let fc_local = discovered
        .iter()
        .find(|c| c.manifest.name == "firecrawl-local")
        .expect("firecrawl-local must stay discovered and independent");
    assert_eq!(
        fc_local
            .manifest
            .container
            .as_ref()
            .expect("firecrawl-local container")
            .deployment_shape,
        "standalone-zero-db-local"
    );

    // Complete licenses.toml and bench/review-windows.toml registration for both scaffolds.
    for comp in [webclaw, firecrawl] {
        let licenses_path = comp.dir.join(COMPETITOR_LICENSES_FILE);
        assert!(
            licenses_path.is_file(),
            "`{}` must ship `{COMPETITOR_LICENSES_FILE}`",
            comp.manifest.name
        );
        let licenses_raw =
            std::fs::read_to_string(&licenses_path).expect("read scaffold licenses.toml");
        let parsed: toml::Value =
            toml::from_str(&licenses_raw).expect("parse scaffold licenses.toml as TOML");
        assert!(parsed.is_table());

        let expected_digest =
            compute_competitor_config_digest(&comp.dir).expect("compute config digest");
        let entry = registry
            .competitors
            .iter()
            .find(|e| e.name == comp.manifest.name)
            .unwrap_or_else(|| {
                panic!(
                    "bench/review-windows.toml must register an entry for `{}`",
                    comp.manifest.name
                )
            });
        assert_eq!(
            entry.config_digest, expected_digest,
            "bench/review-windows.toml config_digest for `{}` must match canonical digest",
            comp.manifest.name
        );
        assert_eq!(
            registry.evaluate(&comp.manifest.name, &expected_digest, check_date),
            HoldStatus::HeldNotAnnounced,
            "`{}` must remain HeldNotAnnounced until human checkpoint #4676 announces it",
            comp.manifest.name
        );
    }
}

#[rstest]
#[case::webclaw("webclaw")]
#[case::firecrawl("firecrawl")]
fn agpl_4744_container_scaffold_passes_live_validate_against_proving_ground(
    #[case] competitor: &str,
) {
    let Some(runtime) = cached_container_runtime() else {
        crate::skip_or_fail_missing_tool(
            &format!("container scaffold `{competitor}` validation"),
            "podman/docker not found on PATH",
        );
        return;
    };
    if runtime != ContainerRuntime::Podman {
        crate::skip_or_fail_missing_tool(
            &format!("container scaffold `{competitor}` validation"),
            "rootless podman required for container scaffold validation",
        );
        return;
    }

    let root = workspace_root();
    let dir = root.join("goodfetch-bench/competitors").join(competitor);
    let loaded = load_competitor_dir(&dir, &root)
        .unwrap_or_else(|err| panic!("container scaffold `{competitor}` manifest invalid: {err}"));
    let supported_scenarios = loaded
        .manifest
        .scenarios
        .values()
        .filter(|cap| cap.supported)
        .count();
    let expected_checks = supported_scenarios * loaded.manifest.lifecycles.len();

    for guarantee_axis in [GuaranteeAxis::Matched, GuaranteeAxis::Default] {
        let mut req = ValidateRequest::for_target(competitor);
        req.explicit_dir = Some(dir.clone());
        req.workspace_root = Some(root.clone());
        req.smoke_pages = 5;
        req.guarantee_axis = guarantee_axis;
        req.build_timeout = Duration::from_secs(600);
        req.trial_timeout = Duration::from_secs(120);

        let report = validate_competitor(&req).unwrap_or_else(|err| {
            panic!("validate infrastructure error for `{competitor}` ({guarantee_axis:?}): {err}")
        });
        assert!(
            report.manifest_ok,
            "scaffold `{competitor}` manifest check failed: {:?}",
            report.violations
        );
        assert!(
            report.build_ok,
            "scaffold `{competitor}` build failed: {:?}",
            report.violations
        );
        assert!(
            report.passed,
            "scaffold `{competitor}` ({guarantee_axis:?}) failed validate:\nviolations={:?}\nscenarios={:#?}",
            report.violations, report.scenarios
        );
        assert_eq!(
            report.scenarios.len(),
            expected_checks,
            "expected {expected_checks} checks for `{competitor}`"
        );
        for sc in &report.scenarios {
            assert!(
                sc.same_work_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) same_work failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.oracle_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) oracle failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert!(
                sc.guarantees_ok,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) guarantees failed: {:?}",
                sc.scenario, sc.lifecycle, sc.violations
            );
            assert_eq!(
                sc.surviving_children, 0,
                "{competitor}/{}/{:?} ({guarantee_axis:?}) left orphans",
                sc.scenario, sc.lifecycle
            );
        }
    }
}

#[cfg(unix)]
fn run_fake_runtime_teardown(
    helper: &Path,
    fake_bin: &Path,
    log_path: &Path,
    script: &str,
    pod_name: &str,
) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(fake_bin, script).expect("write fake runtime");
    std::fs::set_permissions(fake_bin, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake runtime");
    let py_code = format!(
        "import importlib.util\n\
         spec = importlib.util.spec_from_file_location('cpod', {})\n\
         mod = importlib.util.module_from_spec(spec)\n\
         spec.loader.exec_module(mod)\n\
         survivors = mod.teardown_pod({}, {})\n\
         assert survivors == 0, f'expected 0 survivors, got {{survivors}}'\n",
        serde_json::to_string(&helper.to_string_lossy().as_ref()).expect("encode helper"),
        serde_json::to_string(&fake_bin.to_string_lossy().as_ref()).expect("encode runtime"),
        serde_json::to_string(pod_name).expect("encode pod name"),
    );
    let out = Command::new("python3")
        .args(["-c", &py_code])
        .output()
        .expect("run python3 teardown_pod test");
    assert!(
        out.status.success(),
        "python teardown_pod ({pod_name}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read_to_string(log_path)
        .expect("read runtime call log")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
#[test]
fn python_container_pod_teardown_removes_volumes_and_handles_docker() {
    let root = workspace_root();
    let helper = root.join("goodfetch-bench/scaffolds/http/container_pod.py");
    assert!(helper.is_file(), "container_pod.py must exist");

    let tmp = tempfile::tempdir().expect("tempdir for container_pod.py test");
    let log_path = tmp.path().join("podman.log");
    let fake_podman_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "import pathlib, sys\n",
            "log = pathlib.Path({})\n",
            "args = sys.argv[1:]\n",
            "with log.open('a', encoding='utf-8') as f:\n",
            "    f.write(' '.join(args) + '\\n')\n",
            "if args[:2] == ['ps', '-a']:\n",
            "    if any('rm -f --volumes' in line for line in log.read_text(encoding='utf-8').splitlines()):\n",
            "        sys.exit(0)\n",
            "    print('cid-primary\\ncid-postgres')\n",
            "    sys.exit(0)\n",
            "if args[:2] == ['pod', 'exists']:\n",
            "    sys.exit(1)\n",
            "sys.exit(0)\n",
        ),
        serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
    );
    let calls = run_fake_runtime_teardown(
        &helper,
        &tmp.path().join("podman"),
        &log_path,
        &fake_podman_script,
        "gf-test-pod",
    );
    let rm_idx = calls
        .iter()
        .position(|line| {
            line.starts_with("rm -f --volumes -t 0 ")
                && line.contains("cid-primary")
                && line.contains("cid-postgres")
        })
        .unwrap_or_else(|| {
            panic!("teardown_pod must run `rm -f --volumes -t 0 <cids>` before `pod rm`; calls={calls:?}")
        });
    let pod_rm_idx = calls
        .iter()
        .position(|line| line == "pod rm -f -t 0 gf-test-pod")
        .unwrap_or_else(|| {
            panic!("teardown_pod must run `pod rm -f -t 0 gf-test-pod`; calls={calls:?}")
        });
    assert!(
        rm_idx < pod_rm_idx,
        "container `rm -f --volumes -t 0` must execute before `pod rm -f -t 0`; calls={calls:?}"
    );

    let docker_log = tmp.path().join("docker.log");
    let fake_docker_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "import pathlib, sys\n",
            "log = pathlib.Path({})\n",
            "args = sys.argv[1:]\n",
            "with log.open('a', encoding='utf-8') as f:\n",
            "    f.write(' '.join(args) + '\\n')\n",
            "if args[:2] == ['ps', '-a']:\n",
            "    removed = any(line.startswith('rm -f --volumes ') for line in log.read_text(encoding='utf-8').splitlines())\n",
            "    if not removed and 'label=' in ' '.join(args):\n",
            "        print('docker-cid-1')\n",
            "    sys.exit(0)\n",
            "sys.exit(0)\n",
        ),
        serde_json::to_string(&docker_log.to_string_lossy().as_ref()).expect("encode docker log")
    );
    let docker_calls = run_fake_runtime_teardown(
        &helper,
        &tmp.path().join("docker"),
        &docker_log,
        &fake_docker_script,
        "gf-docker-pod",
    );
    assert!(
        docker_calls
            .iter()
            .any(|line| line == "rm -f --volumes docker-cid-1"),
        "docker teardown_pod must remove labeled containers with --volumes; calls={docker_calls:?}"
    );
    assert!(
        docker_calls
            .iter()
            .any(|line| line == "network rm gf-docker-pod"),
        "docker teardown_pod must remove pod network; calls={docker_calls:?}"
    );
}

#[cfg(unix)]
#[test]
fn python_container_pod_sigterm_closes_active_pods() {
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Stdio;

    let root = workspace_root();
    let helper = root.join("goodfetch-bench/scaffolds/http/container_pod.py");

    let tmp = tempfile::tempdir().expect("tempdir for sigterm test");
    let log_path = tmp.path().join("sigterm-podman.log");
    let fake_podman = tmp.path().join("podman");
    let fake_script = format!(
        concat!(
            "#!/usr/bin/env python3\n",
            "import pathlib, sys\n",
            "log = pathlib.Path({})\n",
            "args = sys.argv[1:]\n",
            "with log.open('a', encoding='utf-8') as f:\n",
            "    f.write(' '.join(args) + '\\n')\n",
            "if args[:2] == ['ps', '-a']:\n",
            "    if any('rm -f --volumes' in line for line in log.read_text(encoding='utf-8').splitlines()):\n",
            "        sys.exit(0)\n",
            "    print('cid-sigterm-1')\n",
            "    sys.exit(0)\n",
            "if args[:2] == ['pod', 'exists']:\n",
            "    sys.exit(1)\n",
            "sys.exit(0)\n",
        ),
        serde_json::to_string(&log_path.to_string_lossy().as_ref()).expect("encode log path")
    );
    std::fs::write(&fake_podman, fake_script).expect("write fake podman");
    std::fs::set_permissions(&fake_podman, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake podman");

    let driver = r#"
import importlib.util, sys, time
helper_path, runtime_bin = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("container_pod", helper_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
mod.create_pod(runtime_bin, "gf-sigterm-pod", network="host")
print("READY", flush=True)
time.sleep(30)
"#;
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(driver)
        .arg(&helper)
        .arg(&fake_podman)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python3 sigterm driver");

    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut ready_line = String::new();
    stdout.read_line(&mut ready_line).expect("read READY line");
    assert_eq!(ready_line.trim(), "READY", "driver must print READY");

    let pid = child.id().to_string();
    let kill_status = Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .expect("send SIGTERM");
    assert!(kill_status.success(), "kill -TERM must succeed");
    let _ = child.wait().expect("wait for sigterm driver");

    let calls: Vec<String> = std::fs::read_to_string(&log_path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(
        calls
            .iter()
            .any(|line| line == "rm -f --volumes -t 0 cid-sigterm-1"),
        "SIGTERM handler must remove active pod containers with --volumes; calls={calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|line| line == "pod rm -f -t 0 gf-sigterm-pod"),
        "SIGTERM handler must remove active pod on SIGTERM; calls={calls:?}"
    );
}

#[test]
fn python_container_pod_firecrawl_ports_are_bounded() {
    let root = workspace_root();
    let firecrawl_adapter = root.join("goodfetch-bench/competitors/firecrawl/adapter.py");

    // Firecrawl port hygiene: _pick_distinct_ports bounds attempts and __init__ reserves proxy + pg ports.
    let port_check = r#"
import importlib.util, sys
adapter_path = sys.argv[1]
spec = importlib.util.spec_from_file_location("firecrawl_adapter", adapter_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

# 1. Bounded attempts when pick_free_port only returns >= 58000.
orig_pick = mod.container_pod.pick_free_port
attempts = 0
def _high_port():
    global attempts
    attempts += 1
    return 60000
try:
    mod.container_pod.pick_free_port = _high_port
    try:
        mod._pick_distinct_ports(2, set(), max_attempts=8)
    except RuntimeError:
        assert attempts == 8, f"expected 8 bounded attempts, got {attempts}"
    else:
        raise AssertionError("_pick_distinct_ports must raise RuntimeError after max_attempts")
finally:
    mod.container_pod.pick_free_port = orig_pick

# 2. _FirecrawlFullPodSession.__init__ reserves both self.proxy.port and pg_port at runtime.
class _FakeProxy:
    def __init__(self, host, port):
        self.host = host
        self.pg_port = port
        self.port = 41234
        self.url = f"http://127.0.0.1:{self.port}"

seen_distinct = []
seen_contiguous = []

def _fake_pick_distinct(count, reserved, max_attempts=256):
    seen_distinct.append((count, set(reserved)))
    allocated = [20000 + i * 10 for i in range(count)]
    reserved.update(allocated)
    return allocated

def _fake_pick_contiguous(width, reserved, max_attempts=256):
    seen_contiguous.append((width, set(reserved)))
    return 30000

orig_detect = mod.container_pod.detect_runtime
orig_proxy = mod.container_pod.LocalForwardProxy
orig_distinct = mod._pick_distinct_ports
orig_contiguous = mod._pick_contiguous_port_block
orig_start = mod._FirecrawlFullPodSession._start
try:
    mod.container_pod.detect_runtime = lambda: "podman"
    mod.container_pod.LocalForwardProxy = _FakeProxy
    mod._pick_distinct_ports = _fake_pick_distinct
    mod._pick_contiguous_port_block = _fake_pick_contiguous
    mod._FirecrawlFullPodSession._start = lambda self: None
    session = mod._FirecrawlFullPodSession("127.0.0.1", 45678)
finally:
    mod.container_pod.detect_runtime = orig_detect
    mod.container_pod.LocalForwardProxy = orig_proxy
    mod._pick_distinct_ports = orig_distinct
    mod._pick_contiguous_port_block = orig_contiguous
    mod._FirecrawlFullPodSession._start = orig_start

assert seen_distinct == [(11, {41234, 45678})], f"unexpected distinct call: {seen_distinct}"
assert len(seen_contiguous) == 1 and seen_contiguous[0][0] == 3, f"unexpected contiguous call: {seen_contiguous}"
assert {41234, 45678}.issubset(seen_contiguous[0][1]), f"missing reserved ports in contiguous call: {seen_contiguous}"
assert session.proxy.port == 41234 and session.nuq_worker_start_port == 30000
"#;
    let out = Command::new("python3")
        .arg("-c")
        .arg(port_check)
        .arg(&firecrawl_adapter)
        .output()
        .expect("run firecrawl port check");
    assert!(
        out.status.success(),
        "firecrawl port hygiene check failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
