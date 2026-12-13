//! Shared binary resolution and summary statistics helpers for
//! `goodfetch-collie`'s on-demand `[[example]]` benchmarks (`cold-cache-startup`
//! and `live-view-delivery`, Spec #4662 / ticket #4701).
#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::disallowed_methods,
    reason = "on-demand benchmark helpers inspect current_exe/env and compute f64 percentile summaries (ADR 0071)"
)]

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub(crate) fn resolve_collie_binary(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Some(path) = std::env::var_os("GOODFETCH_COLLIE_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return path;
    }
    let exe = std::env::current_exe().expect("invariant: current_exe resolves");
    let target_dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("invariant: example binary lives under target/<profile>/examples/");
    let bin_name = if cfg!(windows) {
        "goodfetch-collie.exe"
    } else {
        "goodfetch-collie"
    };
    let candidate = target_dir.join(bin_name);
    assert!(
        candidate.is_file(),
        "Collie executable not found at {}; build it first with `cargo build -p goodfetch-collie --features executable --bin goodfetch-collie` or pass `--bin <path>`",
        candidate.display()
    );
    candidate
}

pub(crate) fn summarize_unit(mut samples: Vec<f64>, unit_key: &str) -> Value {
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    let pct = |p: f64| -> f64 {
        let idx = ((p / 100.0) * ((n - 1) as f64)).round() as usize;
        samples[idx.min(n - 1)]
    };
    let mean = samples.iter().sum::<f64>() / (n as f64);
    let mut map = serde_json::Map::new();
    map.insert("samples".to_owned(), json!(n));
    map.insert(format!("min_{unit_key}"), json!(samples[0]));
    map.insert(format!("p50_{unit_key}"), json!(pct(50.0)));
    map.insert(format!("p95_{unit_key}"), json!(pct(95.0)));
    map.insert(format!("p99_{unit_key}"), json!(pct(99.0)));
    map.insert(format!("max_{unit_key}"), json!(samples[n - 1]));
    map.insert(format!("mean_{unit_key}"), json!(mean));
    Value::Object(map)
}
