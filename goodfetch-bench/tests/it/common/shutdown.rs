//! Real Python crawl with a configurable job reply or driver exit.
mod inspection;

use std::fs;
use std::path::Path;

use goodfetch_bench::competitor::{
    CompetitorTier, LifecycleKind, default_scaffolds_dir, default_workspace_root,
    load_competitor_dir,
};
use goodfetch_bench::container_pod::ContainerRuntime;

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
    install_driver(
        dir,
        python,
        first,
        shutdown,
        job,
        include_bytes!("../../fixtures/warm_shutdown.py"),
    );
}

fn install_driver(
    dir: &Path,
    python: &Path,
    first: LifecycleKind,
    shutdown: &str,
    job: u32,
    script: &[u8],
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
    fs::write(dir.join("driver.py"), script).unwrap();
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
    let responses = match outcome {
        Inspection::Unavailable => None,
        Inspection::Failed => Some(serde_json::json!({"containers": "inspection-failed"})),
        Inspection::Leaked => Some(serde_json::json!({"containers": ["aaaaaaaaaaaa"]})),
        Inspection::Clean => Some(serde_json::json!({})),
    };
    service_with_responses(dir, bin, first, responses);
}

fn service_with_responses(
    dir: &Path,
    bin: &Path,
    first: LifecycleKind,
    responses: Option<serde_json::Value>,
) {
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
    manifest.lifecycles.sort_by_key(|life| *life != first);
    fs::write(
        dir.join("competitor.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    fs::create_dir_all(bin).unwrap();
    let Some(responses) = responses else {
        return;
    };
    install_runtime(
        bin,
        Path::new(&manifest.run_cmd.default[0]),
        ContainerRuntime::Podman,
        &responses,
    );
}

fn install_runtime(
    bin: &Path,
    python: &Path,
    runtime: ContainerRuntime,
    responses: &serde_json::Value,
) {
    use std::os::unix::fs::PermissionsExt as _;

    std::os::unix::fs::symlink(python, bin.join("python3")).unwrap();
    let runtime = bin.join(runtime.binary());
    fs::write(runtime.with_extension("json"), responses.to_string()).unwrap();
    fs::write(
        &runtime,
        r#"#!/usr/bin/env python3
import json
import sys
from pathlib import Path

runtime = Path(__file__)
args = sys.argv[1:]
with runtime.with_suffix(".log").open("a", encoding="utf-8") as log:
    print(*args, file=log)
responses = json.loads(runtime.with_suffix(".json").read_text(encoding="utf-8"))
if "--filter" in args:
    key = args[args.index("--filter") + 1]
    if key.startswith("label=goodfetch.bench.run="):
        key = {"ps": "containers", "pod": "pods", "network": "networks"}[args[0]]
    response = responses.get(key, [])
    if isinstance(response, str):
        sys.exit(response)
    if isinstance(response, dict):
        sys.stdout.buffer.write(response["stdout"].encode() + bytes(response.get("tail", [])))
        print(response["stderr"], file=sys.stderr)
        sys.exit(19)
    for member in response:
        print(member)
elif args[1] == "inspect":
    response = responses.get(" ".join(args), [])
    if isinstance(response, str):
        sys.exit(response)
    print(json.dumps(response))
elif "rm" in args:
    sys.exit(responses.get(" ".join(args), 0))
"#,
    )
    .unwrap();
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
                    .filter(|line| line.contains("aaaaaaaaaaaa"))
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
