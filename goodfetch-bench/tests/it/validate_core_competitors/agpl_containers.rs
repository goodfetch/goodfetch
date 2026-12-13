//! Integration tests for Spec `#4667` container-only `AGPL-3.0` HTTP scaffolds:
//! - `#4672`: `firecrawl-local` (standalone zero-DB Rust binary `apps/local`),
//!   `lightpanda` (`docker.io/lightpanda/browser`), reusable multi-container pod
//!   and cgroup `sum(PSS)` + monotonic CPU accounting, omitted-child checks,
//!   workspace lockfile hygiene, and live `validate` verification.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use goodfetch_bench::competitor::{
    COMPETITOR_LICENSES_FILE, CompetitorTier, ContainerScaffoldManifest, ContainerServiceRole,
    ContainerServiceSpec, Ecosystem, GuaranteeAxis, LifecycleKind, discover_competitors,
    load_competitor_dir,
};
use goodfetch_bench::container_pod::{
    BENCH_POD_RUN_LABEL, ContainerPodError, ContainerRuntime, PodTelemetryTracker,
    count_surviving_containers_by_label, detect_container_runtime, inspect_pod_containers,
    teardown_pod, verify_pod_completeness,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use rstest::rstest;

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
            &format!("{BENCH_POD_RUN_LABEL}={run_label}"),
        ])
        .output()
        .expect("podman pod create");
    assert!(
        create.status.success(),
        "pod create failed: {}",
        String::from_utf8_lossy(&create.stderr)
    );

    let burn_script = "i=0; while [ $i -lt 250000 ]; do i=$((i + 1)); done; sleep 15";
    for &cname in names {
        let run = Command::new("podman")
            .args([
                "run",
                "-d",
                "--pod",
                pod_name,
                "--name",
                cname,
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
    let Some(runtime) = detect_container_runtime() else {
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
    let Some(runtime) = detect_container_runtime() else {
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
