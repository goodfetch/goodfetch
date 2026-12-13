//! Deterministic benchmark scenarios for `goodfetch-confinement` (ADR 0071):
//! fixed deny-list path checks, seccomp rule list generation, and macOS
//! Seatbelt profile rendering.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use goodfetch_confinement::deny_list::{self, Host, Places};
use goodfetch_confinement::macos;
use goodfetch_confinement::policy::Policy;
use goodfetch_confinement::seccomp;
use goodfetch_protocol::plugin::{Limits, NetworkLevel};

const PATHS: [&str; 8] = [
    "/home/bench/.ssh/id_ed25519",
    "/home/bench/.aws/credentials",
    "/home/bench/work/project/.env.local",
    "/home/bench/.local/share/goodfetch/plugins/other",
    "/opt/plugins/demo/bundle/index.js",
    "/tmp/instance-01/scratch/data.json",
    "/home/bench/work/repo/.git/hooks/pre-commit",
    "/var/cache/goodfetch/runtime/node",
];

pub(crate) fn places() -> Places {
    Places {
        home: PathBuf::from("/home/bench"),
        goodfetch_home: PathBuf::from("/home/bench/.local/share/goodfetch"),
        app_data: None,
        local_app_data: None,
    }
}

pub(crate) fn check_deny_list(places: &Places, repeats: usize) -> usize {
    let entries: Vec<_> = deny_list::on(Host::Linux).collect();
    let mut denied = 0usize;
    let mut allowed = 0usize;
    for idx in 0..repeats {
        let candidate = Path::new(PATHS[idx % PATHS.len()]);
        if entries.iter().any(|entry| entry.covers(candidate, places)) {
            denied += 1;
        } else {
            allowed += 1;
        }
    }
    assert!(
        denied > 0 && allowed > 0,
        "deny list corpus must hit both denied ({denied}) and allowed ({allowed}) paths"
    );
    denied * 1_000 + allowed
}

pub(crate) fn build_rules_and_profiles(repeats: usize) -> usize {
    let policy = Policy {
        network_level: NetworkLevel::ProxyTcp,
        reads: vec![
            PathBuf::from("/opt/plugins/demo/bundle"),
            PathBuf::from("/opt/runtimes/node-22"),
        ],
        writes: vec![PathBuf::from("/tmp/instance-01")],
        executables: vec![PathBuf::from("/opt/runtimes/node-22/bin/node")],
        env: BTreeMap::from([("GOODFETCH_PLUGIN".to_owned(), "demo".to_owned())]),
        limits: Limits::default(),
    };
    let mut total = 0usize;
    for idx in 0..repeats {
        let level = match idx % 3 {
            0 => NetworkLevel::None,
            1 => NetworkLevel::ProxyTcp,
            _ => NetworkLevel::Direct,
        };
        total += seccomp::rules(level).len();
        total += macos::rules(level).len();
        let rendered = macos::profile(&policy, Some(8_080))
            .expect("invariant: valid policy renders Seatbelt profile");
        total += rendered.len();
    }
    assert!(total > 0, "rule and profile generation must emit entries");
    total
}
