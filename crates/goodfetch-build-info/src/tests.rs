//! Unit tests verifying SHA-256 FIPS 180-4 vectors, byte-identical `BuildInfo`
//! JSON formatting, rustflag parsing, and `OUT_DIR` artifact emission.

#![expect(
    clippy::disallowed_methods,
    reason = "unit tests create temporary files to verify build-script file hashing and output"
)]

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Minimal RAII temporary directory using `std` only so `goodfetch-build-info`
/// does not take `tempfile` in `[dev-dependencies]` (which would leak
/// `rustix/default` into host `[build-dependencies]` and recompile
/// `libduckdb-sys` between `--workspace` test runs and `--bin` builds).
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for attempt in 0u64..1024 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(attempt);
            let nonce = hasher.finish();
            let path = base.join(format!(
                "goodfetch-build-info-test-{pid}-{nanos}-{nonce:016x}"
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => panic!("failed to create test temp dir {}: {err}", path.display()),
            }
        }
        panic!("exhausted attempts creating unique test temp dir");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

use crate::emit::{
    BuildEnv, MISSING_DOCS_SAMPLES_STUB, emit_build_info_with, emit_docs_samples_with,
};
use crate::{
    ProductBuildConfig, RawBuildInfo, detect_pgo_profile_path, detect_symbol_ordering,
    effective_rustflags, format_build_info_json, sha256_file, sha256_reader,
};

#[test]
fn sha256_matches_fips_180_4_empty_input_vector() {
    let digest = sha256_reader(Cursor::new(b"")).unwrap();
    assert_eq!(
        digest,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}

#[test]
fn sha256_matches_fips_180_4_short_and_two_block_vectors() {
    let abc = sha256_reader(Cursor::new(b"abc")).unwrap();
    assert_eq!(
        abc,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );

    let two_block = sha256_reader(Cursor::new(
        b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
    ))
    .unwrap();
    assert_eq!(
        two_block,
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn sha256_matches_reference_digests_across_block_boundaries() {
    let large: Vec<u8> = (0..100_000u32)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let cases: [(&[u8], &str); 5] = [
        (
            &[b'a'; 55],
            "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
        ),
        (
            &[b'b'; 56],
            "a5fc6e203a4c2b657d0d153885932414b2ffc6a93f0f8bf8b3183315e5a7212c",
        ),
        (
            &[b'c'; 63],
            "93378fdea13e1d912d953fedf1155adf0c184626216bf333f9b4f50b704bff63",
        ),
        (
            &[b'd'; 64],
            "d91323a5298f3b9f814db29efaa271f24fbdccedfdd062491b8abc8e07b7fb69",
        ),
        (
            &large,
            "cd2df694e424bc7968cc37f47751019e5ca0cd1bdf2e479ea537c3a1c32ee1aa",
        ),
    ];
    for (bytes, expected) in cases {
        assert_eq!(sha256_reader(Cursor::new(bytes)).unwrap(), expected);
    }

    let dir = TempDir::new();
    let profdata = dir.path().join("large.profdata");
    std::fs::write(&profdata, &large).unwrap();
    assert_eq!(
        sha256_file(&profdata).unwrap(),
        "cd2df694e424bc7968cc37f47751019e5ca0cd1bdf2e479ea537c3a1c32ee1aa"
    );
}

#[test]
fn sha256_matches_fips_180_4_one_million_a_streaming_vector() {
    let million_a = vec![b'a'; 1_000_000];
    let digest = sha256_reader(Cursor::new(&million_a)).unwrap();
    assert_eq!(
        digest,
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn sha256_file_hashes_disk_file_and_errors_when_missing() {
    let dir = TempDir::new();
    let sample = dir.path().join("merged.profdata");
    std::fs::write(&sample, b"abc").unwrap();

    assert_eq!(
        sha256_file(&sample).unwrap(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(sha256_file(&dir.path().join("does-not-exist.profdata")).is_err());
}

#[test]
fn format_build_info_json_is_byte_identical_with_pgo_digest() {
    let digest = "a".repeat(64);
    let json = format_build_info_json(&RawBuildInfo {
        allocator: "mimalloc".to_owned(),
        profile: "release".to_owned(),
        pgo_corpus_sha256: Some(digest.clone()),
        symbol_ordering: true,
        target_triple: "x86_64-unknown-linux-musl".to_owned(),
        commit_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tree_dirty: false,
    });

    let expected = format!(
        "{{\"allocator\":\"mimalloc\",\"profile\":\"release\",\"pgo_corpus_sha256\":\"{digest}\",\"symbol_ordering\":true,\"target_triple\":\"x86_64-unknown-linux-musl\",\"commit_sha\":\"0123456789abcdef0123456789abcdef01234567\",\"tree_dirty\":false}}"
    );
    assert_eq!(json, expected);

    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["allocator"], "mimalloc");
    assert_eq!(parsed["pgo_corpus_sha256"], digest);
    assert_eq!(parsed["symbol_ordering"], true);
    assert_eq!(parsed["tree_dirty"], false);
}

#[test]
fn format_build_info_json_is_byte_identical_without_pgo_and_escapes_control_chars() {
    let json = format_build_info_json(&RawBuildInfo {
        allocator: "mi\"\\malloc".to_owned(),
        profile: "debug\n\r\t\x08\x0c\x00\x1f".to_owned(),
        pgo_corpus_sha256: None,
        symbol_ordering: false,
        target_triple: "aarch64-apple-darwin".to_owned(),
        commit_sha: "unknown".to_owned(),
        tree_dirty: true,
    });

    assert_eq!(
        json,
        "{\"allocator\":\"mi\\\"\\\\malloc\",\"profile\":\"debug\\n\\r\\t\\b\\f\\u0000\\u001f\",\"pgo_corpus_sha256\":null,\"symbol_ordering\":false,\"target_triple\":\"aarch64-apple-darwin\",\"commit_sha\":\"unknown\",\"tree_dirty\":true}"
    );
    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["allocator"], "mi\"\\malloc");
    assert_eq!(parsed["profile"], "debug\n\r\t\x08\x0c\x00\x1f");
    assert!(parsed["pgo_corpus_sha256"].is_null());
}

#[test]
fn rustflags_parsing_detects_all_pgo_spellings_and_symbol_ordering() {
    let hyphen = effective_rustflags(
        Some("-Copt-level=3\x1f-Cprofile-use=/cache/merged.profdata"),
        Some("-Cprofile-use=/ignored/fallback.profdata"),
    );
    assert_eq!(
        detect_pgo_profile_path(&hyphen).as_deref(),
        Some("/cache/merged.profdata")
    );

    let underscore = effective_rustflags(
        Some("-Cmetadata=stable\x1f-Cprofile_use=/cache/pgo/merged.profdata"),
        None,
    );
    assert_eq!(
        detect_pgo_profile_path(&underscore).as_deref(),
        Some("/cache/pgo/merged.profdata")
    );

    let two_token = effective_rustflags(None, Some("-C profile_use=/tmp/two-token.profdata"));
    assert_eq!(
        detect_pgo_profile_path(&two_token).as_deref(),
        Some("/tmp/two-token.profdata")
    );

    let codegen_long = effective_rustflags(
        Some(
            "--codegen=profile-use=/tmp/first.profdata\x1f--codegen\x1fprofile_use=/tmp/last.profdata",
        ),
        None,
    );
    assert_eq!(
        detect_pgo_profile_path(&codegen_long).as_deref(),
        Some("/tmp/last.profdata")
    );

    let generate_only = effective_rustflags(Some("-Cprofile-generate=/tmp/raw"), None);
    assert_eq!(detect_pgo_profile_path(&generate_only), None);

    assert!(detect_symbol_ordering(&underscore, true));
    assert!(!detect_symbol_ordering(&underscore, false));
    let ordered = effective_rustflags(
        Some("-Clink-arg=-Wl,--symbol-ordering-file=/cache/order.txt"),
        None,
    );
    assert!(detect_symbol_ordering(&ordered, false));
}

#[test]
fn emit_docs_samples_writes_stub_when_absent_and_copies_when_present() {
    let dir = TempDir::new();
    let manifest_dir = dir.path().join("crate");
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    let config = ProductBuildConfig {
        allocator: "mimalloc",
        docs_samples_subpath: "rust/foxhound/include.rs",
        workspace_rel: "../../..",
    };

    let absent_env = BuildEnv {
        manifest_dir: manifest_dir.clone(),
        out_dir: out_dir.clone(),
        profile: "debug".to_owned(),
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
        docs_samples_dir: None,
        encoded_rustflags: None,
        rustflags: None,
        musl_order_file: None,
    };
    let mut directives = Vec::new();
    emit_docs_samples_with(&config, &absent_env, |line| {
        directives.push(line.to_owned());
    });
    assert_eq!(
        std::fs::read_to_string(out_dir.join("docs_samples.rs")).unwrap(),
        MISSING_DOCS_SAMPLES_STUB
    );
    assert!(
        directives
            .iter()
            .any(|d| d == "cargo::rerun-if-changed=build.rs")
    );

    let samples_dir = dir.path().join("samples");
    let include_file = samples_dir.join("rust/foxhound/include.rs");
    std::fs::create_dir_all(include_file.parent().unwrap()).unwrap();
    std::fs::write(&include_file, "pub const SAMPLE: usize = 1;\n").unwrap();

    let present_env = BuildEnv {
        docs_samples_dir: Some(samples_dir.clone()),
        ..absent_env
    };
    directives.clear();
    emit_docs_samples_with(&config, &present_env, |line| {
        directives.push(line.to_owned());
    });
    assert_eq!(
        std::fs::read_to_string(out_dir.join("docs_samples.rs")).unwrap(),
        "pub const SAMPLE: usize = 1;\n"
    );
    assert!(directives.iter().any(|d| {
        d == &format!(
            "cargo::rustc-env=GOODFETCH_DOCS_SAMPLES_DIR={}",
            samples_dir.display()
        )
    }));
}

#[test]
fn emit_build_info_hashes_pgo_file_and_falls_back_outside_workspace() {
    let dir = TempDir::new();
    let manifest_dir = dir.path().join("crate");
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();

    let profdata = manifest_dir.join("corpus.profdata");
    std::fs::write(&profdata, b"abc").unwrap();
    let order_file = dir.path().join("symbols.order");
    std::fs::write(&order_file, b"main\n").unwrap();

    let config = ProductBuildConfig {
        allocator: "mimalloc",
        docs_samples_subpath: "rust/foxhound/include.rs",
        workspace_rel: "../../..",
    };
    let env = BuildEnv {
        manifest_dir,
        out_dir: out_dir.clone(),
        profile: "release".to_owned(),
        target_triple: "x86_64-unknown-linux-musl".to_owned(),
        docs_samples_dir: None,
        encoded_rustflags: Some("-Cprofile_use=corpus.profdata".to_owned()),
        rustflags: None,
        musl_order_file: Some(order_file.clone()),
    };

    let mut directives = Vec::new();
    emit_build_info_with(&config, &env, |line| {
        directives.push(line.to_owned());
    });

    let written = std::fs::read_to_string(out_dir.join("build_info.json")).unwrap();
    assert_eq!(
        written,
        "{\"allocator\":\"mimalloc\",\"profile\":\"release\",\"pgo_corpus_sha256\":\"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\",\"symbol_ordering\":true,\"target_triple\":\"x86_64-unknown-linux-musl\",\"commit_sha\":\"unknown\",\"tree_dirty\":true}"
    );
    assert!(
        directives
            .iter()
            .any(|d| d == &format!("cargo::rerun-if-changed={}", profdata.display()))
    );
    assert!(
        directives
            .iter()
            .any(|d| d == &format!("cargo::rerun-if-changed={}", order_file.display()))
    );
}

#[test]
fn emit_build_info_does_not_mutate_git_index_mtime_when_stat_cache_is_stale() {
    use std::process::Command;
    use std::time::Duration;

    let dir = TempDir::new();
    let repo = dir.path().join("repo");
    let manifest_dir = repo.join("crates/foxhound/goodfetch-foxhound");
    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&manifest_dir).unwrap();
    std::fs::create_dir_all(repo.join("xtask")).unwrap();
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::write(
        repo.join("xtask/Cargo.toml"),
        "[package]\nname = \"xtask\"\n",
    )
    .unwrap();
    let tracked = repo.join("tracked.txt");
    std::fs::write(&tracked, "hello\n").unwrap();

    let git_in = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(&repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args);
        for var in crate::emit::SCRUBBED_GIT_VARS {
            cmd.env_remove(var);
        }
        let output = cmd.output().expect("git command should execute");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };

    git_in(&["init", "--quiet"]);
    git_in(&["add", "xtask/Cargo.toml", "tracked.txt"]);
    git_in(&["commit", "--quiet", "-m", "initial"]);
    let head_sha = git_in(&["rev-parse", "HEAD"]);
    let index_path = repo.join(git_in(&["rev-parse", "--git-path", "index"]));

    // Pin `.git/index` to an old timestamp and skew the tracked file's mtime
    // (same contents) so a plain `git status --porcelain` would refresh the
    // stat cache and rewrite `.git/index`.
    let pinned_index_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let skewed_file_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_120);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tracked)
        .unwrap()
        .set_modified(skewed_file_mtime)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&index_path)
        .unwrap()
        .set_modified(pinned_index_mtime)
        .unwrap();

    let config = ProductBuildConfig {
        allocator: "mimalloc",
        docs_samples_subpath: "rust/foxhound/include.rs",
        workspace_rel: "../../..",
    };
    let env = BuildEnv {
        manifest_dir,
        out_dir: out_dir.clone(),
        profile: "release".to_owned(),
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
        docs_samples_dir: None,
        encoded_rustflags: None,
        rustflags: None,
        musl_order_file: None,
    };

    let mut directives = Vec::new();
    emit_build_info_with(&config, &env, |line| directives.push(line.to_owned()));

    let mtime_after = std::fs::metadata(&index_path).unwrap().modified().unwrap();
    assert_eq!(
        mtime_after, pinned_index_mtime,
        "emit_build_info_with must not refresh or rewrite .git/index during build.rs"
    );
    let parsed: Value =
        serde_json::from_str(&std::fs::read_to_string(out_dir.join("build_info.json")).unwrap())
            .unwrap();
    assert_eq!(parsed["commit_sha"], head_sha);
    assert_eq!(parsed["tree_dirty"], false);

    // Modifying a tracked file must be reported as dirty while still leaving
    // `.git/index` untouched.
    std::fs::write(&tracked, "modified\n").unwrap();
    directives.clear();
    emit_build_info_with(&config, &env, |line| directives.push(line.to_owned()));

    let mtime_after_dirty = std::fs::metadata(&index_path).unwrap().modified().unwrap();
    assert_eq!(
        mtime_after_dirty, pinned_index_mtime,
        "emit_build_info_with must not rewrite .git/index when the working tree is dirty"
    );
    let parsed_dirty: Value =
        serde_json::from_str(&std::fs::read_to_string(out_dir.join("build_info.json")).unwrap())
            .unwrap();
    assert_eq!(parsed_dirty["commit_sha"], head_sha);
    assert_eq!(parsed_dirty["tree_dirty"], true);
}
