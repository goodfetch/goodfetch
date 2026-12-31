use std::path::PathBuf;
use std::sync::Arc;

use goodfetch_protocol::catalog::{Product, ProtocolVersion, SharedType, SharedTypeValue};
use goodfetch_protocol::ops::ADDRESS;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::storage::{SampledFolder, StorageLevel};
use serde_json::{Value, json};

use super::storage_metrics::{collect_storage_metrics, resolve_configured_folders};
use super::{EngineFolders, SampledFolderResolver, StorageHolds};
use crate::governor::{Filesystem, StorageSample};
use crate::metrics::FolderStorage;
use crate::settings::{Layers, Values, resolve};

const EXTRA_SAMPLED_FOLDER: SharedTypeValue = SharedTypeValue {
    shared_type: SharedType::SampledFolder,
    name: "extra",
    description: "Test extra sampled folder.",
    arrived_in: ProtocolVersion { major: 0, minor: 1 },
};

fn engine_folders() -> EngineFolders {
    EngineFolders {
        run_state: PathBuf::from("/disk/run_state"),
        runs: PathBuf::from("/disk/runs"),
        home: PathBuf::from("/disk/home"),
        temporary: PathBuf::from("/disk/temp"),
    }
}

fn filesystem(
    folders: &[&str],
    level: StorageLevel,
    free: u64,
    free_inodes: Option<u64>,
) -> Filesystem {
    Filesystem {
        folders: folders.iter().map(PathBuf::from).collect(),
        level,
        free,
        free_inodes,
        limit: None,
    }
}

fn by_holds(metrics: Vec<FolderStorage>) -> Vec<(&'static str, StorageLevel, u64, Option<u64>)> {
    metrics
        .into_iter()
        .map(|entry| {
            (
                entry.holds.as_str(),
                entry.level,
                entry.free,
                entry.free_inodes,
            )
        })
        .collect()
}

#[test]
fn collect_storage_metrics_picks_worst_level_and_lowest_free_bytes_per_holds() {
    let folders = engine_folders();
    let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
    let run_state = StorageHolds::from(SampledFolder::RunState);
    let sample = StorageSample {
        number: 1,
        filesystems: vec![
            filesystem(
                &["/disk/run_state", "/disk/home", "/disk/temp"],
                StorageLevel::Normal,
                10_000,
                Some(100),
            ),
            filesystem(&["/extra/a"], StorageLevel::Low, 500, Some(50)),
            filesystem(&["/extra/b"], StorageLevel::Critical, 1_000, Some(80)),
            filesystem(&["/extra/c"], StorageLevel::Low, 200, Some(20)),
            filesystem(&["/extra/run_state"], StorageLevel::Low, 300, Some(30)),
        ],
    };

    // Worst level beats lower free bytes (Critical@1000 beats Low@500), and
    // extra folder sharing a built-in holds deduplicates into one series.
    let reported = by_holds(collect_storage_metrics(
        &folders,
        [
            (extra, PathBuf::from("/extra/a").as_path()),
            (extra, PathBuf::from("/extra/b").as_path()),
            (run_state, PathBuf::from("/extra/run_state").as_path()),
        ],
        &sample,
    ));
    assert_eq!(
        reported,
        vec![
            ("extra", StorageLevel::Critical, 1_000, Some(80)),
            ("home", StorageLevel::Normal, 10_000, Some(100)),
            ("run_state", StorageLevel::Low, 300, Some(30)),
            ("temp", StorageLevel::Normal, 10_000, Some(100)),
        ]
    );

    // Equal worst level breaks ties by lowest free bytes (Low@200 beats Low@500).
    let tied = by_holds(collect_storage_metrics(
        &folders,
        [
            (extra, PathBuf::from("/extra/a").as_path()),
            (extra, PathBuf::from("/extra/c").as_path()),
        ],
        &sample,
    ));
    assert_eq!(
        tied,
        vec![
            ("extra", StorageLevel::Low, 200, Some(20)),
            ("home", StorageLevel::Normal, 10_000, Some(100)),
            ("run_state", StorageLevel::Normal, 10_000, Some(100)),
            ("temp", StorageLevel::Normal, 10_000, Some(100)),
        ]
    );
}

#[test]
fn collect_storage_metrics_reports_live_run_extra_without_configured_folder() {
    let folders = engine_folders();
    let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
    let sample = StorageSample {
        number: 1,
        filesystems: vec![
            filesystem(
                &["/disk/run_state", "/disk/home", "/disk/temp"],
                StorageLevel::Normal,
                10_000,
                Some(100),
            ),
            filesystem(&["/runs/r1/extra"], StorageLevel::Critical, 64, Some(4)),
        ],
    };

    let reported = by_holds(collect_storage_metrics(
        &folders,
        [(extra, PathBuf::from("/runs/r1/extra").as_path())],
        &sample,
    ));
    assert_eq!(
        reported,
        vec![
            ("extra", StorageLevel::Critical, 64, Some(4)),
            ("home", StorageLevel::Normal, 10_000, Some(100)),
            ("run_state", StorageLevel::Normal, 10_000, Some(100)),
            ("temp", StorageLevel::Normal, 10_000, Some(100)),
        ]
    );
}

#[test]
fn resolve_configured_folders_tracks_set_change_and_clear() {
    let extra = StorageHolds::from_shared_type(&EXTRA_SAMPLED_FOLDER);
    let resolver: SampledFolderResolver = Arc::new(|settings| {
        settings
            .get::<Option<&str>>(&ADDRESS)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    let resolvers = vec![(extra, resolver)];
    let mut last = Vec::new();

    let resolve_with = |address: Option<&str>| {
        let value = match address {
            Some(addr) => json!({ "ops": { "address": addr } }),
            None => json!({}),
        };
        let Value::Object(set) = value else {
            panic!("settings are a table");
        };
        let layers = Layers {
            user_configuration: Values::read(
                SettingsLayer::UserConfiguration,
                &set,
                Product::Collie,
            )
            .unwrap(),
            ..Layers::default()
        };
        resolve(&layers, Product::Collie, Product::Collie).unwrap()
    };

    // Initially unset: no change from empty `last`.
    assert_eq!(
        resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
        None
    );

    // Set at runtime.
    assert_eq!(
        resolve_configured_folders(&resolve_with(Some("127.0.0.1:9001")), &resolvers, &mut last),
        Some(vec![(extra, PathBuf::from("127.0.0.1:9001"))])
    );

    // Unchanged on next sample: no re-registration.
    assert_eq!(
        resolve_configured_folders(&resolve_with(Some("127.0.0.1:9001")), &resolvers, &mut last),
        None
    );

    // Changed to a different value.
    assert_eq!(
        resolve_configured_folders(&resolve_with(Some("127.0.0.1:9002")), &resolvers, &mut last),
        Some(vec![(extra, PathBuf::from("127.0.0.1:9002"))])
    );

    // Cleared back to unset: returns `Some(vec![])` so old watch is dropped.
    assert_eq!(
        resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
        Some(vec![])
    );
    assert_eq!(last, Vec::new());

    // Still unset: no further update.
    assert_eq!(
        resolve_configured_folders(&resolve_with(None), &resolvers, &mut last),
        None
    );
}
