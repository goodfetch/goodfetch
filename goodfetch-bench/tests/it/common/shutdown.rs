//! Real Python crawl with a configurable job reply or driver exit.
use std::fs;
use std::path::Path;

use goodfetch_bench::competitor::{
    CompetitorTier, LifecycleKind, default_scaffolds_dir, default_workspace_root,
    load_competitor_dir,
};

pub(crate) fn install(dir: &Path, python: &Path, shutdown: &str) {
    install_at(dir, python, LifecycleKind::Warm, shutdown, 1);
}

pub(crate) fn install_at(
    dir: &Path,
    python: &Path,
    first: LifecycleKind,
    shutdown: &str,
    job: u32,
) {
    let ws = default_workspace_root();
    let source = default_scaffolds_dir(&ws).join("python");
    let mut manifest = load_competitor_dir(&source, &ws).unwrap().manifest;
    manifest.name = "shutdown".into();
    manifest.tier = CompetitorTier::Core;
    manifest.lifecycles = match first {
        LifecycleKind::Cold => vec![first, LifecycleKind::Warm],
        LifecycleKind::Warm => vec![first, LifecycleKind::Cold],
    };
    manifest.run_cmd.default = vec![
        python.to_str().unwrap().to_owned(),
        "-I".into(),
        "-S".into(),
        "{dir}/driver.py".into(),
        source.join("adapter.py").to_str().unwrap().to_owned(),
        shutdown.to_owned(),
        job.to_string(),
    ];
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("competitor.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("driver.py"),
        include_bytes!("../../fixtures/warm_shutdown.py"),
    )
    .unwrap();
}

pub(crate) const CLEANUP: &str = "job worker exited 17";
pub(crate) const DECLINED: &str = "driver declined the completed work";

/// A runtime seen only by this test's controller and its driver.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Inspection {
    Clean,
    Leaked,
    Failed,
    Unavailable,
}

pub(crate) fn service(dir: &Path, bin: &Path, first: LifecycleKind, outcome: Inspection) {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_bench::competitor::default_registry_dir;

    let ws = default_workspace_root();
    let service = default_registry_dir(&ws).join("firecrawl-local");
    let mut pod = load_competitor_dir(&service, &ws)
        .unwrap()
        .manifest
        .container
        .unwrap();
    pod.containerfile = None;
    let mut manifest = load_competitor_dir(dir, &ws).unwrap().manifest;
    manifest.container = Some(pod);
    if first == LifecycleKind::Cold {
        manifest.lifecycles.reverse();
    }
    fs::write(
        dir.join("competitor.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    fs::create_dir_all(bin).unwrap();
    let action = match outcome {
        Inspection::Unavailable => return,
        Inspection::Failed => "echo inspection-failed >&2; exit 23",
        Inspection::Leaked => "echo leaked-cid",
        Inspection::Clean => "exit 0",
    };
    let runtime = bin.join("podman");
    let script = format!(
        r#"#!/bin/sh
echo "$*" >>"$0.log"
if [ "$1" = ps ]; then
    {action}
fi
"#
    );
    fs::write(&runtime, script).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
}

pub(crate) fn assert_inspection(bin: &Path, outcome: Inspection, detail: Option<&str>) {
    if matches!(outcome, Inspection::Unavailable) {
        assert!(detail.unwrap().contains("no container runtime"));
        return;
    }
    let log = fs::read_to_string(bin.join("podman.log")).unwrap();
    let scans = log.lines().filter(|line| line.starts_with("ps ")).count();
    match outcome {
        Inspection::Clean => {
            assert!(detail.is_none());
            assert_eq!(scans, 2, "{log}");
        }
        Inspection::Leaked => {
            let error = detail.unwrap();
            assert!(error.contains("1 surviving container"), "{error}");
            assert!(error.contains("goodfetch.bench.run="), "{error}");
            assert_eq!(scans, 1, "{log}");
            assert_eq!(
                log.lines()
                    .filter(|line| line.contains("leaked-cid"))
                    .count(),
                1
            );
        }
        Inspection::Failed => {
            let error = detail.unwrap();
            assert!(error.contains("inspection-failed"), "{error}");
            assert!(error.contains("goodfetch.bench.run="), "{error}");
            assert_eq!(scans, 1, "{log}");
        }
        Inspection::Unavailable => unreachable!(),
    }
}
