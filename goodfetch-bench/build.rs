//! Build script for `goodfetch-bench` capturing real compile-time build
//! metadata (Cargo profile, opt-level, allocator, PGO profile-use flag, and
//! linker symbol-ordering flag) so `ActiveHostSession` and `HostIdentityHard`
//! record authentic build provenance instead of hardcoded disabled defaults
//! (ADR 0025; #4697).
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and inspects Cargo environment variables"
)]

use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=PROFILE");
    println!("cargo::rerun-if-env-changed=OPT_LEVEL");
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    println!("cargo::rerun-if-env-changed=RUSTFLAGS");
    println!("cargo::rerun-if-env-changed=GOODFETCH_BENCH_ALLOCATOR");
    println!("cargo::rerun-if-env-changed=GOODFETCH_MUSL_ORDER_FILE");

    let profile = detect_profile();
    let opt_level = std::env::var("OPT_LEVEL").unwrap_or_else(|_| "0".to_owned());
    let rustflags = collect_rustflags();
    let allocator = detect_allocator();
    let pgo_profile = extract_pgo_profile(&rustflags).unwrap_or_default();
    let musl_order_file =
        std::env::var("GOODFETCH_MUSL_ORDER_FILE").is_ok_and(|v| !v.trim().is_empty());
    let symbol_ordering = if has_symbol_ordering_flag(&rustflags) || musl_order_file {
        "enabled"
    } else {
        "disabled"
    };

    println!("cargo::rustc-env=GOODFETCH_BENCH_BUILD_PROFILE={profile}");
    println!("cargo::rustc-env=GOODFETCH_BENCH_OPT_LEVEL={opt_level}");
    println!("cargo::rustc-env=GOODFETCH_BENCH_COMPILED_ALLOCATOR={allocator}");
    println!("cargo::rustc-env=GOODFETCH_BENCH_COMPILED_PGO_PROFILE={pgo_profile}");
    println!("cargo::rustc-env=GOODFETCH_BENCH_COMPILED_SYMBOL_ORDERING={symbol_ordering}");
}

fn detect_profile() -> String {
    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        // OUT_DIR ends with `<target_dir>/<triple?>/<profile>/build/<pkg>-<hash>/out`.
        let components: Vec<&str> = Path::new(&out_dir)
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        if let Some(build_idx) = components.iter().rposition(|&c| c == "build")
            && build_idx > 0
        {
            let candidate = components[build_idx - 1];
            if !candidate.is_empty() {
                return candidate.to_owned();
            }
        }
    }
    std::env::var("PROFILE").unwrap_or_else(|_| "unknown".to_owned())
}

fn collect_rustflags() -> Vec<String> {
    if let Ok(encoded) = std::env::var("CARGO_ENCODED_RUSTFLAGS")
        && !encoded.is_empty()
    {
        return encoded.split('\x1f').map(str::to_owned).collect();
    }
    std::env::var("RUSTFLAGS")
        .map(|raw| raw.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn detect_allocator() -> String {
    if let Ok(explicit) = std::env::var("GOODFETCH_BENCH_ALLOCATOR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if std::env::var_os("CARGO_FEATURE_JEMALLOC").is_some() {
        "jemalloc".to_owned()
    } else {
        // `goodfetch-bench` links Goodfetch's production `MiMalloc` allocator
        // for wall-time trials while DHAT uses the dedicated `System`-allocated
        // `goodfetch-bench-dhat-worker` binary (#4717).
        "mimalloc".to_owned()
    }
}

fn extract_pgo_profile(flags: &[String]) -> Option<String> {
    for (idx, flag) in flags.iter().enumerate() {
        if let Some(path) = flag
            .strip_prefix("-Cprofile-use=")
            .or_else(|| flag.strip_prefix("-Cprofile_use="))
            && !path.is_empty()
        {
            return Some(path.to_owned());
        }
        if flag == "-C"
            && let Some(next) = flags.get(idx + 1)
            && let Some(path) = next
                .strip_prefix("profile-use=")
                .or_else(|| next.strip_prefix("profile_use="))
            && !path.is_empty()
        {
            return Some(path.to_owned());
        }
    }
    None
}

fn has_symbol_ordering_flag(flags: &[String]) -> bool {
    flags.iter().any(|flag| {
        flag.contains("--symbol-ordering-file")
            || flag.contains("-order_file")
            || flag.contains("/ORDER:")
    })
}
