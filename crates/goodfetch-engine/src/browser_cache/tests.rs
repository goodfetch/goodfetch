//! The Browser cache through its interface, on real files in the test's
//! Goodfetch home (spec #213's Seam 4, Quick suite): where it is, the digest
//! every launch checks, a tampered copy refused and removed, the missing
//! build's Error codes, the platform rules, and the clean-up's three
//! conditions on readings of the test clock's start (ADR 0098). Downloads
//! bind a socket, so they are tested in `tests/it`.
#![expect(
    clippy::disallowed_methods,
    reason = "the tests lay out cache entries by hand, as a prepared GOODFETCH_BROWSERS_PATH copy holds them"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};

use goodfetch_protocol::browser_cache::{
    ArtifactId, ArtifactKind, ChromeChannel, DownloadProgress, MissingBrowser, PinnedBy, Pinner,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::json;

use crate::clock::Clock;
use crate::pinned_download::{Digest, Fetching};

use super::{
    Arch, BrowserCache, BrowserChoice, BrowserSource, BuildPlatform, CHROME_FOR_TESTING,
    CHROME_HEADLESS_SHELL, CacheError, CacheLocation, CacheMode, CleanUp, InstalledExecutable,
    MaxUnusedAge, Os, PinnedArtifact, Platform, PlatformNotice, browser_source, content_digest,
    installed_browser, kept_artifacts,
};

/// The digest of [`build_files`]'s tree, worked out by hand from the rule
/// in `artifact`'s header.
const BUILD_DIGEST: &str =
    "sha256:1b084060d413018b4448804bb41c6928bf1c95956cd86fe640535bffed7b0327";

const DAY: Duration = Duration::from_hours(24);

fn build_files(folder: &Path) {
    fs::create_dir_all(folder.join("resources")).unwrap();
    fs::write(folder.join("chrome"), "#!chrome\n").unwrap();
    fs::write(folder.join("resources/locale.pak"), "é\n").unwrap();
}

fn now(env: &TestEnv) -> jiff::Timestamp {
    jiff::Timestamp::try_from(env.start_time()).unwrap()
}

fn days_before(env: &TestEnv, days: u64) -> jiff::Timestamp {
    jiff::Timestamp::try_from(env.start_time() - DAY * u32::try_from(days).unwrap()).unwrap()
}

fn pinned_by() -> PinnedBy {
    PinnedBy {
        product: Product::Collie,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
    }
}

/// What a refusal's details say pins the build `pinned_by()` pins: that
/// Product version alone (ADR 0115).
fn its_pinners() -> Vec<Pinner> {
    vec![Pinner::Product {
        name: Product::Collie,
        version: ProductVersion::parse("1.4.0").unwrap(),
    }]
}

fn artifact(kind: ArtifactKind, name: &str, build: &str) -> ArtifactId {
    ArtifactId {
        kind,
        name: name.to_owned(),
        build: build.to_owned(),
    }
}

fn browser(build: &str) -> ArtifactId {
    artifact(ArtifactKind::Browser, CHROME_FOR_TESTING, build)
}

fn pin(id: ArtifactId) -> PinnedArtifact {
    PinnedArtifact {
        id,
        platform: None,
        url: "https://builds.goodfetch.test/chrome.zip".to_owned(),
        archive_digest: Some(Digest::of(b"no archive is downloaded here")),
        application_settings: std::collections::BTreeMap::new(),
        digest: BUILD_DIGEST.parse().unwrap(),
    }
}

fn inline() -> BlockingThreads {
    TaskOwner::root(BlockingPolicy::Inline).blocking_threads()
}

fn cache_in(env: &TestEnv) -> BrowserCache {
    BrowserCache::new(&CacheLocation::new(env.home(), None), inline())
}

/// Lays out `id`'s entry as `browser install` leaves it, used at `used_at`.
fn lay_out(cache: &BrowserCache, id: &ArtifactId, used_at: jiff::Timestamp) -> PathBuf {
    let folder = cache
        .root()
        .join(id.kind.as_str())
        .join(&id.name)
        .join(&id.build);
    build_files(&folder.join("files"));
    fs::write(folder.join("lock"), "").unwrap();
    let entry = json!({
        "format_version": "0.1",
        "artifact": { "kind": id.kind.as_str(), "name": id.name, "build": id.build },
        "digest": BUILD_DIGEST,
        "installed_at": used_at.to_string(),
        "used_at": used_at.to_string(),
    });
    fs::write(folder.join("entry.json"), entry.to_string()).unwrap();
    folder
}

fn offline() -> Fetching {
    Fetching {
        offline: Some(SettingsLayer::UserConfiguration),
        ..Fetching::new(Clock::system())
    }
}

fn no_progress() -> impl FnMut(DownloadProgress) + Send {
    |progress| panic!("nothing downloads here, yet it reported {progress:?}")
}

fn clean_up_at(env: &TestEnv, kept: BTreeSet<ArtifactId>, dry_run: bool) -> CleanUp {
    CleanUp {
        kept,
        now: now(env),
        max_unused_age: MaxUnusedAge::default_age(),
        dry_run,
    }
}

#[cfg(unix)]
fn make_read_only(folder: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
}

#[cfg(unix)]
fn make_writable(folder: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
}

#[rstest]
#[case::in_goodfetch_home(None, "home/browsers")]
#[case::at_goodfetch_browsers_path(Some("prepared cache"), "prepared cache")]
fn the_cache_sits_in_goodfetch_home_unless_goodfetch_browsers_path_names_a_copy(
    #[case] browsers_path: Option<&str>,
    #[case] expected: &str,
) {
    let env = TestEnv::new();
    let browsers_path = browsers_path.map(|path| env.folder().join(path));

    let location = CacheLocation::new(env.home(), browsers_path);

    assert_eq!(location.root(), env.folder().join(expected));
}

#[test]
fn a_trees_digest_covers_each_files_path_and_bytes() {
    let env = TestEnv::new();
    build_files(&env.folder().join("tree"));

    let digest = content_digest(&env.folder().join("tree")).unwrap();

    assert_eq!(digest.to_string(), BUILD_DIGEST);
}

/// Covers: `row:SDK-08`
#[test]
fn a_build_with_its_pinned_digest_is_held_for_the_launch() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, days_before(&env, 3));

    let prepared = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();

    assert!(!prepared.downloaded);
    assert_eq!(prepared.artifact.files(), folder.join("files"));
}

/// Covers: `row:SDK-08`, `error:artifact_unavailable_offline`
#[test]
fn a_tampered_build_is_refused_and_removed() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, now(&env));
    fs::write(folder.join("files/chrome"), "#!tampered\n").unwrap();

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    assert_eq!(refused.code(), "artifact_unavailable_offline");
    assert!(!folder.exists());
}

/// A build whose files cannot be read now, as under a permission change
/// or a process out of file handles, is the cache's failure: it is kept,
/// not taken for a tampered build and removed.
///
/// Covers: `row:SDK-08`
#[cfg(unix)]
#[test]
fn a_build_that_cannot_be_read_is_kept_not_removed_as_tampered() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, now(&env));
    let resources = folder.join("files/resources");
    fs::set_permissions(&resources, fs::Permissions::from_mode(0o000)).unwrap();

    let found = goodfetch_test_support::runtime().block_on(cache.prepare(
        &pin(id),
        &pinned_by(),
        &offline(),
        now(&env),
        &mut no_progress(),
    ));
    if resources.exists() {
        fs::set_permissions(&resources, fs::Permissions::from_mode(0o755)).unwrap();
    }

    assert_eq!(
        (
            found.err().map(|error| error.code()),
            folder.join("files/chrome").exists()
        ),
        (Some("internal_error"), true)
    );
}

/// Covers: `error:artifact_unavailable_offline`
#[test]
fn a_missing_build_under_offline_names_the_build_its_pin_and_the_setting() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    let CacheError::Offline { details, .. } = refused else {
        panic!("expected artifact_unavailable_offline, got {refused:?}");
    };
    assert_eq!(details.artifact, id);
    assert_eq!(details.pinned_by, its_pinners());
    assert_eq!(details.limit.key, "egress.offline");
    assert_eq!(details.limit.layer, SettingsLayer::UserConfiguration);
    assert_eq!(
        details.fix,
        "Run `goodfetch-collie browser install` beforehand where the Browser cache is writable, or lift `egress.offline` where it was set"
    );
}

/// A missing headless shell's fix names it, since a bare `browser install`
/// fetches only the builds a Run launches by default (#3224).
/// Covers: `error:artifact_unavailable_offline`, `setting:browser.headless_shell`
#[test]
fn a_missing_headless_shell_under_offline_names_its_own_install() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = artifact(ArtifactKind::Browser, CHROME_HEADLESS_SHELL, "156.0.8078.4");

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    let CacheError::Offline { details, .. } = refused else {
        panic!("expected artifact_unavailable_offline, got {refused:?}");
    };
    assert_eq!(
        details.fix,
        "Run `goodfetch-collie browser install chrome-headless-shell` beforehand where the Browser cache is writable, or lift `egress.offline` where it was set"
    );
}

/// A pin whose archive digest is not known yet is never downloaded, even
/// into a cache the engine can write: only a cache that holds it serves it.
/// Covers: `error:browser_not_installed`
#[test]
fn a_missing_build_whose_pin_names_no_archive_digest_is_not_installed() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("156.0.8078.4");
    let pinned = PinnedArtifact {
        archive_digest: None,
        application_settings: std::collections::BTreeMap::new(),
        ..pin(id.clone())
    };

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pinned,
            &pinned_by(),
            &Fetching::new(Clock::system()),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    let CacheError::BrowserNotInstalled { details, .. } = refused else {
        panic!("expected browser_not_installed, got {refused:?}");
    };
    assert_eq!(
        (
            details.missing,
            fs::read_dir(cache.root()).map_or(0, Iterator::count),
        ),
        (
            MissingBrowser::Pinned {
                artifact: id,
                pinned_by: its_pinners(),
                cache: cache.root().display().to_string(),
            },
            0
        )
    );
}

/// Covers: `error:browser_not_installed`
#[cfg(unix)]
#[test]
fn a_missing_build_in_a_cache_the_engine_cannot_write_is_not_installed() {
    let env = TestEnv::new();
    let root = env.folder().join("read-only cache");
    fs::create_dir_all(&root).unwrap();
    make_read_only(&root);
    let cache = BrowserCache::new(
        &CacheLocation::new(env.home(), Some(root.clone())),
        inline(),
    );
    let id = browser("141.0.7390.54-linux64");

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &Fetching::new(Clock::system()),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();
    make_writable(&root);

    let CacheError::BrowserNotInstalled { details, .. } = refused else {
        panic!("expected browser_not_installed, got {refused:?}");
    };
    assert_eq!(
        details.missing,
        MissingBrowser::Pinned {
            artifact: id,
            pinned_by: its_pinners(),
            cache: root.display().to_string(),
        }
    );
    assert_eq!(
        details.fix,
        "Run `goodfetch-collie browser install` where the Browser cache is writable, such as in the image's build, or point GOODFETCH_BROWSERS_PATH at a cache that holds it"
    );
}

/// Every path under `root`, `root` itself included, with its kind, length
/// and modification time, symbolic links unfollowed.
fn tree(root: &Path) -> BTreeMap<PathBuf, (bool, u64, SystemTime)> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(next) = pending.pop() {
        let metadata = fs::symlink_metadata(&next).unwrap();
        if metadata.is_dir() {
            for entry in fs::read_dir(&next).unwrap() {
                pending.push(entry.unwrap().path());
            }
        }
        entries.insert(
            next.strip_prefix(root).unwrap().to_owned(),
            (
                metadata.is_dir(),
                metadata.len(),
                metadata.modified().unwrap(),
            ),
        );
    }
    entries
}

/// The use `folder`'s entry records.
fn used_at(folder: &Path) -> jiff::Timestamp {
    let entry: serde_json::Value =
        serde_json::from_slice(&fs::read(folder.join("entry.json")).unwrap()).unwrap();
    entry["used_at"].as_str().unwrap().parse().unwrap()
}

/// Launches of one build hold its entry's shared lock together, so one
/// records its use while another is still writing its own.
#[test]
fn a_launch_leaves_the_entry_another_launch_is_still_writing_alone() {
    use std::io::Write as _;

    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, days_before(&env, 3));
    let staged = folder.join(".entry.json.new");
    let mut other_launch = fs::File::create_new(&staged).unwrap();
    other_launch.write_all(b"unfinished").unwrap();

    let held = goodfetch_test_support::runtime()
        .block_on(cache.find_prepared(&id, now(&env)))
        .unwrap();

    other_launch.write_all(b" entry").unwrap();
    assert!(held.is_some());
    assert_eq!(
        fs::read_to_string(&staged).ok().as_deref(),
        Some("unfinished entry")
    );
    assert_eq!(used_at(&folder), now(&env));
}

/// The new name of an entry survives a power cut only once its folder is
/// synced (ADR 0002), so a sync that fails is the launch's to report.
#[cfg(unix)]
#[test]
fn a_recorded_use_whose_folder_cannot_be_synced_is_reported_and_the_launch_goes_on() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, days_before(&env, 3));
    // Without its read permission a folder takes a new file and a rename,
    // and cannot be opened to be synced.
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o300)).unwrap();
    let open = fs::File::open(&folder);

    let (found, logs) = goodfetch_test_support::logged(|| {
        goodfetch_test_support::runtime().block_on(cache.find_prepared(&id, now(&env)))
    });
    make_writable(&folder);

    assert_eq!(
        open.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let logs = String::from_utf8(logs).unwrap();
    let entry = folder.display().to_string();
    let warnings = logs
        .lines()
        .filter(|line| line.contains(" WARN ") && line.contains(&entry))
        .count();
    assert!(found.unwrap().is_some());
    assert_eq!((used_at(&folder), warnings), (now(&env), 1));
}

/// A cache one user prepares serves others, such as an image's build and
/// the user its containers run as (ADR 0098): the entry keeps the mode the
/// umask gives any file of the cache.
#[cfg(unix)]
#[test]
fn an_entry_stays_readable_by_the_users_who_could_read_it_once_a_launch_records_its_use() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, days_before(&env, 3));
    let mode = || {
        let entry = fs::metadata(folder.join("entry.json")).unwrap();
        entry.permissions().mode() & 0o777
    };
    let laid_out = mode();

    let held = goodfetch_test_support::runtime()
        .block_on(cache.find_prepared(&id, now(&env)))
        .unwrap();

    assert!(held.is_some());
    assert_eq!((used_at(&folder), mode()), (now(&env), laid_out));
}

/// A launch records its build's use in a cache it can write, and none in
/// [`CacheMode::ReadOnly`].
///
/// Covers: `setting:browser_cache.read_only`
#[rstest]
#[case::read_write(CacheMode::ReadWrite, 0)]
#[case::read_only(CacheMode::ReadOnly, 3)]
fn a_held_build_s_use_is_recorded_unless_the_cache_is_read_only(
    #[case] mode: CacheMode,
    #[case] days_since_use: u64,
) {
    let env = TestEnv::new();
    let cache = cache_in(&env).in_mode(mode);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, days_before(&env, 3));

    let prepared = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();

    assert_eq!(prepared.artifact.files(), folder.join("files"));
    assert_eq!(used_at(&folder), days_before(&env, days_since_use));
}

/// Covers: `setting:browser_cache.read_only`
#[test]
fn a_read_only_cache_that_holds_the_pinned_build_is_left_as_it_was() {
    let env = TestEnv::new();
    let cache = cache_in(&env).in_mode(CacheMode::ReadOnly);
    let id = browser("141.0.7390.54-linux64");
    lay_out(&cache, &id, days_before(&env, 3));
    let before = tree(cache.root());

    let prepared = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();
    drop(prepared);

    assert_eq!(tree(cache.root()), before);
}

/// Covers: `setting:browser_cache.read_only`, `error:browser_not_installed`
#[rstest]
#[case::offline(offline())]
#[case::online(Fetching::new(Clock::system()))]
fn a_read_only_cache_refuses_a_build_of_the_wrong_digest_and_leaves_it_in_place(
    #[case] fetching: Fetching,
) {
    let env = TestEnv::new();
    let cache = cache_in(&env).in_mode(CacheMode::ReadOnly);
    let id = browser("141.0.7390.54-linux64");
    let folder = lay_out(&cache, &id, now(&env));
    fs::write(folder.join("files/chrome"), "#!tampered\n").unwrap();
    let before = tree(cache.root());

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(id),
            &pinned_by(),
            &fetching,
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    let CacheError::BrowserNotInstalled { message, details } = refused else {
        panic!("expected browser_not_installed, got {refused:?}");
    };
    assert_eq!(
        (
            message.ends_with("which `browser_cache.read_only` keeps this engine from writing"),
            details.fix.as_str()
        ),
        (
            true,
            "Run `goodfetch-collie browser install` beforehand, or lift `browser_cache.read_only` where it was set"
        )
    );
    assert_eq!(tree(cache.root()), before);
}

/// A missing build is never downloaded into a read-only cache, nor its
/// root created by the write check.
///
/// Covers: `setting:browser_cache.read_only`, `error:artifact_unavailable_offline`, `error:browser_not_installed`
#[rstest]
#[case::offline(offline(), "artifact_unavailable_offline")]
#[case::online(Fetching::new(Clock::system()), "browser_not_installed")]
fn a_read_only_cache_downloads_no_missing_build(#[case] fetching: Fetching, #[case] code: &str) {
    let env = TestEnv::new();
    let root = env.folder().join("absent cache");
    let cache = BrowserCache::new(
        &CacheLocation::new(env.home(), Some(root.clone())),
        inline(),
    )
    .in_mode(CacheMode::ReadOnly);

    let refused = goodfetch_test_support::runtime()
        .block_on(cache.prepare(
            &pin(browser("141.0.7390.54-linux64")),
            &pinned_by(),
            &fetching,
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();

    assert_eq!((refused.code(), root.exists()), (code, false));
}

/// Covers: `error:browser_not_installed`
#[test]
fn a_chrome_channel_that_is_not_installed_names_where_it_was_looked_for() {
    let env = TestEnv::new();
    let candidates = vec![env.folder().join("Google Chrome Beta")];

    let refused = goodfetch_test_support::runtime()
        .block_on(installed_browser(
            &inline(),
            &BrowserChoice::Channel(ChromeChannel::Beta),
            &candidates,
            Product::Collie,
        ))
        .err()
        .unwrap();

    let CacheError::BrowserNotInstalled { details, .. } = refused else {
        panic!("expected browser_not_installed, got {refused:?}");
    };
    assert_eq!(
        details.missing,
        MissingBrowser::Channel {
            channel: ChromeChannel::Beta,
            looked_in: vec![candidates[0].display().to_string()],
        }
    );
}

#[test]
fn a_browser_named_by_its_path_is_used_when_it_is_there() {
    let env = TestEnv::new();
    let path = env.folder().join("my chrome");
    fs::write(&path, "#!chrome\n").unwrap();

    let found = goodfetch_test_support::runtime()
        .block_on(installed_browser(
            &inline(),
            &BrowserChoice::Path(path.clone()),
            std::slice::from_ref(&path),
            Product::Collie,
        ))
        .unwrap();

    assert_eq!(found, path);
}

fn pinned(platform: BuildPlatform, notice: Option<PlatformNotice>) -> BrowserSource {
    BrowserSource::Pinned {
        name: CHROME_FOR_TESTING,
        platform,
        notice,
    }
}

fn distribution() -> BrowserSource {
    BrowserSource::Installed {
        candidates: vec![
            "/usr/bin/chromium".into(),
            "/usr/bin/chromium-browser".into(),
            "/usr/lib/chromium/chromium".into(),
        ],
        notice: Some(PlatformNotice::DistributionChromium),
    }
}

#[rstest]
#[case::linux_x64(Os::LinuxGnu, Arch::X64, pinned(BuildPlatform::LinuxX64, None))]
#[case::mac_arm64(Os::Mac, Arch::Arm64, pinned(BuildPlatform::MacArm64, None))]
#[case::mac_x64(Os::Mac, Arch::X64, pinned(BuildPlatform::MacX64, None))]
#[case::windows_x64(Os::Windows, Arch::X64, pinned(BuildPlatform::WindowsX64, None))]
#[case::windows_arm64_under_emulation(
    Os::Windows,
    Arch::Arm64,
    pinned(BuildPlatform::WindowsX64, Some(PlatformNotice::WindowsArm64Emulation))
)]
#[case::musl_x64(Os::LinuxMusl, Arch::X64, distribution())]
#[case::musl_arm64(Os::LinuxMusl, Arch::Arm64, distribution())]
#[case::linux_arm64(Os::LinuxGnu, Arch::Arm64, distribution())]
fn chrome_for_testing_is_the_default_where_it_has_a_build(
    #[case] os: Os,
    #[case] arch: Arch,
    #[case] expected: BrowserSource,
) {
    let source = browser_source(
        Platform { os, arch },
        &BrowserChoice::Default,
        &BTreeMap::new(),
    );

    assert_eq!(source, expected);
}

#[rstest]
#[case::linux_beta(Os::LinuxGnu, ChromeChannel::Beta, vec!["/opt/google/chrome-beta/chrome".into()])]
#[case::mac_stable(
    Os::Mac,
    ChromeChannel::Stable,
    vec!["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into()]
)]
#[case::windows_canary(
    Os::Windows,
    ChromeChannel::Canary,
    vec![
        ["C:\\Users\\é\\AppData\\Local", "Google", "Chrome SxS", "Application", "chrome.exe"]
            .iter()
            .collect()
    ]
)]
fn an_installed_chrome_is_named_by_its_channel(
    #[case] os: Os,
    #[case] channel: ChromeChannel,
    #[case] expected: Vec<PathBuf>,
) {
    let environment = BTreeMap::from([(
        OsString::from("LOCALAPPDATA"),
        OsString::from("C:\\Users\\é\\AppData\\Local"),
    )]);

    let source = browser_source(
        Platform {
            os,
            arch: Arch::X64,
        },
        &BrowserChoice::Channel(channel),
        &environment,
    );

    let BrowserSource::Installed { candidates, notice } = source else {
        panic!("a channel is an installed browser, got {source:?}");
    };
    assert_eq!(candidates, expected);
    assert_eq!(notice, None);
}

/// Covers: `story:3-140`, `setting:browser_cache.max_unused_age`
#[test]
fn an_entry_counts_as_installed_while_at_its_path_or_seen_within_the_age() {
    let env = TestEnv::new();
    let entry = |still_at_path, seen_days_ago, build: &str| InstalledExecutable {
        still_at_path,
        last_seen: SystemTime::from(days_before(&env, seen_days_ago)),
        pins: vec![browser(build)],
    };
    let installed = [
        entry(true, 400, "at-its-path"),
        entry(false, 29, "gone-but-seen-within-the-age"),
        entry(false, 31, "gone-and-unseen"),
    ];
    let declared = [artifact(
        ArtifactKind::Browser,
        "camoufox",
        "declared-by-a-plugin",
    )];

    let kept = kept_artifacts(&installed, &declared, now(&env), MaxUnusedAge::default());

    assert_eq!(
        kept,
        BTreeSet::from([
            browser("at-its-path"),
            browser("gone-but-seen-within-the-age"),
            artifact(ArtifactKind::Browser, "camoufox", "declared-by-a-plugin"),
        ])
    );
}

/// Covers: `setting:browser_cache.max_unused_age`
#[test]
fn a_null_max_unused_age_turns_the_automatic_run_off_and_counts_with_thirty_days() {
    let null = MaxUnusedAge::new(None);

    assert_eq!(null.automatic(), None);
    assert_eq!(null.counting(), Duration::from_hours(30 * 24));
}

/// Covers: `story:3-140`
#[test]
fn the_clean_up_deletes_only_what_nothing_pins_uses_or_holds() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let pinned_by_counting_entry = browser("pinned-by-a-counting-entry");
    let declared_by_plugin = artifact(ArtifactKind::Browser, "camoufox", "declared-by-a-plugin");
    let used_within_the_age = browser("used-29-days-ago");
    let held = browser("held-by-a-running-browser");
    let old_driver = artifact(ArtifactKind::Driver, "playwright", "unpinned-and-unused");
    let old_browser = browser("unpinned-and-unused");
    for id in [
        &pinned_by_counting_entry,
        &declared_by_plugin,
        &held,
        &old_driver,
        &old_browser,
    ] {
        lay_out(&cache, id, days_before(&env, 31));
    }
    lay_out(&cache, &used_within_the_age, days_before(&env, 29));
    let runtime = goodfetch_test_support::runtime();
    let running = runtime
        .block_on(cache.prepare(
            &pin(held.clone()),
            &pinned_by(),
            &offline(),
            days_before(&env, 31),
            &mut no_progress(),
        ))
        .unwrap();
    let kept = kept_artifacts(
        &[InstalledExecutable {
            still_at_path: false,
            last_seen: SystemTime::from(days_before(&env, 2)),
            pins: vec![pinned_by_counting_entry.clone()],
        }],
        std::slice::from_ref(&declared_by_plugin),
        now(&env),
        MaxUnusedAge::default(),
    );

    let report = runtime
        .block_on(cache.clean_up(&clean_up_at(&env, kept, false)))
        .unwrap();

    assert_eq!(report.deleted, [old_browser.clone(), old_driver.clone()]);
    assert_eq!(report.not_cleaned, None);
    for id in [
        &pinned_by_counting_entry,
        &declared_by_plugin,
        &used_within_the_age,
        &held,
    ] {
        assert!(entry_exists(&cache, id), "{id:?} was deleted");
    }
    for id in [&old_browser, &old_driver] {
        assert!(!entry_exists(&cache, id), "{id:?} was kept");
    }
    drop(running);
}

fn entry_exists(cache: &BrowserCache, id: &ArtifactId) -> bool {
    cache
        .root()
        .join(id.kind.as_str())
        .join(&id.name)
        .join(&id.build)
        .join("entry.json")
        .exists()
}

/// Covers: `story:3-140`, `format:browser-cache`
#[rstest]
#[case::newer_minor(json!({ "format_version": "0.2", "artifact": { "kind": "browser", "name": "chrome-for-testing", "build": "b" }, "digest": BUILD_DIGEST, "installed_at": "2025-01-01T00:00:00Z", "used_at": "2025-01-01T00:00:00Z" }))]
#[case::newer_minor_with_a_field_it_adds(json!({ "format_version": "0.2", "artifact": { "kind": "browser", "name": "chrome-for-testing", "build": "b" }, "digest": BUILD_DIGEST, "installed_at": "2025-01-01T00:00:00Z", "used_at": "2025-01-01T00:00:00Z", "declared_by": "a Plugin" }))]
#[case::newer_major(json!({ "format_version": "1.0", "artifact": { "kind": "browser", "name": "chrome-for-testing", "build": "b" }, "digest": BUILD_DIGEST, "installed_at": "2025-01-01T00:00:00Z", "used_at": "2025-01-01T00:00:00Z" }))]
#[case::unknown_kind_named_in_it(json!({ "format_version": "0.1", "artifact": { "kind": "lightpanda", "name": "chrome-for-testing", "build": "b" }, "digest": BUILD_DIGEST, "installed_at": "2025-01-01T00:00:00Z", "used_at": "2025-01-01T00:00:00Z" }))]
#[case::not_json(json!("garbled"))]
fn the_clean_up_never_deletes_an_entry_it_cannot_read(#[case] entry: serde_json::Value) {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let id = browser("b");
    let folder = lay_out(&cache, &id, days_before(&env, 400));
    let text = match &entry {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    fs::write(folder.join("entry.json"), text).unwrap();

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), false)))
        .unwrap();

    assert_eq!(report.deleted, []);
    assert!(folder.join("entry.json").exists());
}

/// Covers: `story:3-140`
#[test]
fn the_clean_up_never_enters_a_folder_of_a_kind_it_does_not_know() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let unknown = cache
        .root()
        .join("lightpanda")
        .join("lightpanda")
        .join("old");
    build_files(&unknown);

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), false)))
        .unwrap();

    assert_eq!(report.deleted, []);
    assert!(unknown.join("chrome").exists());
}

/// Covers: `story:3-140`
#[test]
fn a_dry_run_lists_what_it_would_delete_and_deletes_nothing() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let old = browser("unpinned-and-unused");
    lay_out(&cache, &old, days_before(&env, 31));

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), true)))
        .unwrap();

    assert_eq!(report.deleted, std::slice::from_ref(&old));
    assert!(entry_exists(&cache, &old));
}

/// Each entry the clean-up deletes, or would delete, comes with the bytes
/// its folder takes, which `browser clean` reports as freed (spec #608).
///
/// Covers: `story:11-296`
#[rstest]
#[case::deleting(false)]
#[case::dry_run(true)]
fn the_clean_up_reports_the_bytes_each_entry_it_deletes_takes(#[case] dry_run: bool) {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let old = browser("unpinned-and-unused");
    lay_out(&cache, &old, days_before(&env, 31));

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), dry_run)))
        .unwrap();

    // 12 bytes of build files (`#!chrome\n` and `é\n`), an empty lock and a
    // 266-byte entry.json.
    assert_eq!(
        (report.deleted.clone(), report.bytes_of(&old)),
        (vec![old.clone()], Some(278))
    );
}

/// Covers: `story:3-140`
#[cfg(unix)]
#[test]
fn a_cache_the_engine_cannot_write_is_never_cleaned() {
    use goodfetch_protocol::browser_cache::NotCleaned;

    let env = TestEnv::new();
    let root = env.folder().join("read-only cache");
    let cache = BrowserCache::new(
        &CacheLocation::new(env.home(), Some(root.clone())),
        inline(),
    );
    let old = browser("unpinned-and-unused");
    lay_out(&cache, &old, days_before(&env, 31));
    make_read_only(&root);

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), false)))
        .unwrap();
    make_writable(&root);

    assert_eq!(report.deleted, []);
    assert_eq!(report.not_cleaned, Some(NotCleaned::CacheNotWritable));
    assert!(entry_exists(&cache, &old));
}

/// Covers: `story:3-140`
#[test]
fn a_deletion_cut_off_after_its_rename_finishes_on_the_next_run() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let cut_off = cache.root().join(".deleting").join("entry-cut-off");
    build_files(&cut_off.join("files"));

    goodfetch_test_support::runtime()
        .block_on(cache.clean_up(&clean_up_at(&env, BTreeSet::new(), false)))
        .unwrap();

    assert!(!cut_off.exists());
}

/// Covers: `story:3-140`, `setting:browser_cache.max_unused_age`
#[test]
fn the_automatic_clean_up_runs_at_most_once_a_day() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let runtime = goodfetch_test_support::runtime();
    let first = runtime
        .block_on(cache.clean_up_daily(
            BTreeSet::new(),
            days_before(&env, 1),
            MaxUnusedAge::default(),
        ))
        .unwrap();
    let old = browser("unpinned-and-unused");
    lay_out(&cache, &old, days_before(&env, 40));
    let an_hour_short_of_a_day = days_before(&env, 1) + jiff::SignedDuration::from_hours(23);

    let within_the_day = runtime
        .block_on(cache.clean_up_daily(
            BTreeSet::new(),
            an_hour_short_of_a_day,
            MaxUnusedAge::default(),
        ))
        .unwrap();
    let a_day_later = runtime
        .block_on(cache.clean_up_daily(BTreeSet::new(), now(&env), MaxUnusedAge::default()))
        .unwrap();

    assert!(first.is_some());
    assert_eq!(within_the_day, None);
    assert_eq!(a_day_later.map(|report| report.deleted), Some(vec![old]));
}

/// Covers: `setting:browser_cache.max_unused_age`
#[test]
fn a_null_max_unused_age_never_runs_the_automatic_clean_up() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let old = browser("unpinned-and-unused");
    lay_out(&cache, &old, days_before(&env, 400));

    let report = goodfetch_test_support::runtime()
        .block_on(cache.clean_up_daily(BTreeSet::new(), now(&env), MaxUnusedAge::new(None)))
        .unwrap();

    assert_eq!(report, None);
    assert!(entry_exists(&cache, &old));
}

#[rstest]
#[case::windows_arm64_runs_x64_builds(Os::Windows, Arch::Arm64, Some(BuildPlatform::WindowsX64))]
#[case::linux_arm64(Os::LinuxGnu, Arch::Arm64, Some(BuildPlatform::LinuxArm64))]
#[case::musl_has_no_builds(Os::LinuxMusl, Arch::X64, None)]
fn browsers_install_fetches_the_builds_of_the_platform_a_host_runs(
    #[case] os: Os,
    #[case] arch: Arch,
    #[case] expected: Option<BuildPlatform>,
) {
    let platform = Platform { os, arch };

    assert_eq!(platform.build_platform(), expected);
}

const GLIBC_LDD: &[u8] = b"#! /bin/bash\n# This file is part of the GNU C Library.\n";
const ALPINE_LDD: &[u8] = b"#!/bin/sh\nexec /lib/ld-musl-x86_64.so.1 --list \"$@\"\n";

/// A static musl executable runs on any Linux, so the host's C library,
/// not the build's, decides whether Chrome for Testing runs there. The
/// host's `ldd` names it, as Node's `detect-libc` reads it (glibc's loader
/// does not: Alpine's `gcompat` installs it). An `ldd` that is missing,
/// unreadable or names neither leaves the musl build's own answer, musl.
#[rstest]
#[case::glibc_host(Some(GLIBC_LDD), Os::LinuxGnu)]
#[case::alpine_host(Some(ALPINE_LDD), Os::LinuxMusl)]
#[case::missing_or_unreadable_ldd(None, Os::LinuxMusl)]
#[case::ldd_naming_neither(Some(b"#!/bin/sh\n".as_slice()), Os::LinuxMusl)]
fn a_musl_executable_reads_the_c_library_of_the_linux_host_it_runs_on(
    #[case] ldd: Option<&[u8]>,
    #[case] expected: Os,
) {
    assert_eq!(super::platform::linux_os(ldd), expected);
}

/// Each platform Chrome for Testing builds has its name, which reads back as
/// it, and its executable's place in the folder its archive unpacks to;
/// Linux on arm64, which it builds nothing for, has neither.
#[rstest]
#[case::linux(
    BuildPlatform::LinuxX64,
    Some(("linux64", "chrome-linux64/chrome", "chrome-headless-shell-linux64/chrome-headless-shell"))
)]
#[case::mac_arm(
    BuildPlatform::MacArm64,
    Some((
        "mac-arm64",
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
    ))
)]
#[case::mac_intel(
    BuildPlatform::MacX64,
    Some((
        "mac-x64",
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
    ))
)]
#[case::windows(
    BuildPlatform::WindowsX64,
    Some(("win64", "chrome-win64/chrome.exe", "chrome-headless-shell-win64/chrome-headless-shell.exe"))
)]
#[case::linux_arm(BuildPlatform::LinuxArm64, None)]
fn each_chrome_for_testing_platform_has_its_name_and_its_executables(
    #[case] platform: BuildPlatform,
    #[case] expected: Option<(&str, &str, &str)>,
) {
    let named = platform.chrome_for_testing_name();
    let executables = platform
        .chrome_for_testing_executable()
        .zip(platform.chrome_headless_shell_executable());

    assert_eq!(
        (
            named
                .zip(executables)
                .map(|(name, (full, shell))| (name, full, shell)),
            named.and_then(BuildPlatform::of_chrome_for_testing_name),
        ),
        (expected, expected.map(|_| platform))
    );
}

#[test]
fn find_prepared_returns_held_entry_for_valid_cache_and_rejects_corrupt_or_locked() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let runtime = goodfetch_test_support::runtime();

    // 1. Valid self-consistent entry is returned and its `used_at` is updated.
    let valid = artifact(ArtifactKind::ProvingGround, super::PROVING_GROUND, "valid");
    let valid_folder = lay_out(&cache, &valid, days_before(&env, 10));
    let held = runtime
        .block_on(cache.find_prepared(&valid, now(&env)))
        .unwrap()
        .expect("valid prepared entry must be found");
    assert_eq!(held.files(), valid_folder.join("files"));
    let updated: serde_json::Value =
        serde_json::from_slice(&fs::read(valid_folder.join("entry.json")).unwrap()).unwrap();
    assert_ne!(
        updated["used_at"],
        serde_json::json!("2025-01-01T00:00:00Z"),
        "find_prepared must update used_at on a writable cache"
    );
    drop(held);

    // 2. Digest mismatch returns None.
    let mismatched = artifact(
        ArtifactKind::ProvingGround,
        super::PROVING_GROUND,
        "mismatch",
    );
    let mismatched_folder = lay_out(&cache, &mismatched, days_before(&env, 1));
    fs::write(mismatched_folder.join("files/chrome"), b"tampered\n").unwrap();
    assert!(
        runtime
            .block_on(cache.find_prepared(&mismatched, now(&env)))
            .unwrap()
            .is_none(),
        "digest mismatch must return None"
    );

    // 3. Malformed entry.json returns None.
    let malformed = artifact(
        ArtifactKind::ProvingGround,
        super::PROVING_GROUND,
        "malformed",
    );
    let malformed_folder = lay_out(&cache, &malformed, days_before(&env, 1));
    fs::write(malformed_folder.join("entry.json"), b"{not valid json").unwrap();
    assert!(
        runtime
            .block_on(cache.find_prepared(&malformed, now(&env)))
            .unwrap()
            .is_none(),
        "malformed entry.json must return None"
    );

    // 4. Held exclusive lock (deletion in progress) returns None.
    let locked = artifact(ArtifactKind::ProvingGround, super::PROVING_GROUND, "locked");
    let locked_folder = lay_out(&cache, &locked, days_before(&env, 1));
    let exclusive = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(locked_folder.join("lock"))
        .unwrap();
    exclusive.try_lock().unwrap();
    assert!(
        runtime
            .block_on(cache.find_prepared(&locked, now(&env)))
            .unwrap()
            .is_none(),
        "exclusively locked entry must return None"
    );
    drop(exclusive);
}

/// A launch with a matching digest record — including from a brand-new
/// `BrowserCache` instance (simulating a new engine process) — verifies the
/// build by walking metadata alone and runs zero content digests (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[test]
fn a_launch_with_a_matching_record_skips_content_digest_across_processes() {
    use goodfetch_counted_work::{CountedWork, Row};

    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let id = browser("141.0.7390.54-linux64");

    // First process: laid-out build has no digest-record.json yet, so the
    // first launch digests once and writes digest-record.json beside entry.json.
    let first_work = CountedWork::default();
    let first_cache = cache_in(&env).with_work(first_work.clone());
    let folder = lay_out(&first_cache, &id, days_before(&env, 1));
    assert!(!folder.join(super::record::DIGEST_RECORD).exists());

    let held = runtime
        .block_on(first_cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();
    drop(held);
    assert_eq!(first_work.read(Row::CacheDigests), 1);
    assert!(folder.join(super::record::DIGEST_RECORD).is_file());

    // entry.json keeps its exact schema without any stat-record fields.
    let entry: serde_json::Value =
        serde_json::from_slice(&fs::read(folder.join("entry.json")).unwrap()).unwrap();
    assert!(entry.get("entries").is_none());
    assert!(entry.get("digest_record").is_none());

    // Second process: brand-new BrowserCache instance reads the saved record
    // and runs zero content digests.
    let second_work = CountedWork::default();
    let second_cache = cache_in(&env).with_work(second_work.clone());
    let held = runtime
        .block_on(second_cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();
    drop(held);
    assert_eq!(second_work.read(Row::CacheDigests), 0);

    // `keep` also writes a matching digest record before install, so a launch
    // right after `keep` skips content digesting too.
    let keep_work = CountedWork::default();
    let keep_cache = cache_in(&env).with_work(keep_work.clone());
    let (digest, held) = keep_cache
        .keep(
            ArtifactKind::Browser,
            "kept-build",
            &[("chrome".to_owned(), b"#!kept\n".to_vec())],
            now(&env),
        )
        .unwrap();
    drop(held);
    assert_eq!(keep_work.read(Row::CacheDigests), 0);
    let kept_id = ArtifactId {
        kind: ArtifactKind::Browser,
        name: "kept-build".to_owned(),
        build: digest.hex(),
    };
    assert!(
        keep_cache
            .find(&kept_id, digest, now(&env))
            .unwrap()
            .is_some()
    );
    assert_eq!(keep_work.read(Row::CacheDigests), 0);
}

/// On Unix (when not running as root), proves at the OS level that a launch
/// with a matching stat record never opens a file's contents: even a file
/// whose permissions forbid reading (`0o000`) succeeds when the record matches
/// its current metadata, whereas `every_launch` attempts to read it and fails
/// with `internal_error` while keeping the build (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[cfg(unix)]
#[test]
fn a_matching_record_reads_no_file_content_and_unreadable_file_keeps_build() {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_counted_work::{CountedWork, Row};

    // Root bypasses mode 0o000 read checks on Unix.
    #[expect(unsafe_code, reason = "geteuid has no invariants")]
    // SAFETY: `libc::geteuid` is always safe to call and has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if euid == 0 {
        return;
    }

    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let id = browser("141.0.7390.54-linux64");
    let cache = cache_in(&env);
    let folder = lay_out(&cache, &id, now(&env));
    let chrome = folder.join("files/chrome");
    let expected = pin(id.clone()).digest.to_string();

    // Remove all read bits, then synthesize a matching stat record for that
    // exact post-chmod metadata. A launch under `changed` must NOT open the
    // file (otherwise it would hit EACCES).
    fs::set_permissions(&chrome, fs::Permissions::from_mode(0o000)).unwrap();
    let stats = super::record::walk_stats(&folder.join("files")).unwrap();
    super::record::write(&folder, &expected, stats).unwrap();

    let work = CountedWork::default();
    let changed_cache = cache_in(&env).with_work(work.clone());
    let held = runtime
        .block_on(changed_cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .unwrap();
    drop(held);
    assert_eq!(work.read(Row::CacheDigests), 0);

    // Under `every_launch`, digesting attempts to open the unreadable file and
    // fails with `CacheError::Cache` (`internal_error`) while keeping the build.
    let every_work = CountedWork::default();
    let every_cache = cache_in(&env)
        .with_verify(super::VerifyMode::EveryLaunch)
        .with_work(every_work.clone());
    let error = runtime
        .block_on(every_cache.prepare(
            &pin(id.clone()),
            &pinned_by(),
            &offline(),
            now(&env),
            &mut no_progress(),
        ))
        .err()
        .unwrap();
    assert_eq!(error.code(), "internal_error");
    assert_eq!(every_work.read(Row::CacheDigests), 1);
    assert!(folder.exists(), "an unreadable build must be kept");

    // Restore permissions so TempDir cleanup succeeds everywhere.
    fs::set_permissions(&chrome, fs::Permissions::from_mode(0o644)).unwrap();
}

fn prepare_digests(
    env: &TestEnv,
    runtime: &tokio::runtime::Runtime,
    pinned: &PinnedArtifact,
    mode: CacheMode,
    verify: super::VerifyMode,
) -> (Result<(), CacheError>, u64) {
    use goodfetch_counted_work::{CountedWork, Row};

    let work = CountedWork::default();
    let cache = cache_in(env)
        .in_mode(mode)
        .with_verify(verify)
        .with_work(work.clone());
    let outcome = runtime
        .block_on(cache.prepare(
            pinned,
            &pinned_by(),
            &offline(),
            now(env),
            &mut no_progress(),
        ))
        .map(|_| ());
    (outcome, work.read(Row::CacheDigests))
}

/// Missing or corrupt digest records and `browser_cache.verify: every_launch`
/// all trigger a content digest (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[test]
fn missing_corrupt_record_and_every_launch_trigger_redigest() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let id = browser("141.0.7390.54-linux64");
    let cache = cache_in(&env);
    let folder = lay_out(&cache, &id, now(&env));
    let pinned = pin(id);
    let record_path = folder.join(super::record::DIGEST_RECORD);

    let (ok, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    ok.unwrap();
    assert_eq!(digests, 1);

    // 1. Missing record digests again and recreates it.
    fs::remove_file(&record_path).unwrap();
    let (ok, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    ok.unwrap();
    assert_eq!(digests, 1);
    assert!(record_path.is_file());

    // 2. Corrupt record digests again.
    fs::write(&record_path, b"{corrupt").unwrap();
    let (ok, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    ok.unwrap();
    assert_eq!(digests, 1);

    // 3. `VerifyMode::EveryLaunch` digests even with a fresh matching record.
    let (ok, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::EveryLaunch,
    );
    ok.unwrap();
    assert_eq!(digests, 1);
}

/// Changed mtime, ctime, size, or file identity triggers a re-digest; added,
/// removed, or tampered files fail with mismatch errors (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[test]
fn stat_field_identity_and_tree_changes_trigger_redigest_and_catch_tampering() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let id = browser("141.0.7390.54-linux64");
    let cache = cache_in(&env);
    let folder = lay_out(&cache, &id, now(&env));
    let pinned = pin(id.clone());
    let record_path = folder.join(super::record::DIGEST_RECORD);

    prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    )
    .0
    .unwrap();
    let original: serde_json::Value =
        serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();

    // Mutate mtime, ctime, and size in the saved record: each triggers a re-digest.
    for mutate in [
        |v: &mut serde_json::Value| v["entries"][0]["mtime"]["secs"] = serde_json::json!(1234),
        |v: &mut serde_json::Value| v["entries"][0]["ctime"]["secs"] = serde_json::json!(1234),
        |v: &mut serde_json::Value| v["entries"][0]["size"] = serde_json::json!(999_999),
    ] {
        let mut altered = original.clone();
        mutate(&mut altered);
        fs::write(&record_path, serde_json::to_vec(&altered).unwrap()).unwrap();
        let (ok, digests) = prepare_digests(
            &env,
            &runtime,
            &pinned,
            CacheMode::ReadWrite,
            super::VerifyMode::Changed,
        );
        ok.unwrap();
        assert_eq!(digests, 1);
    }

    // Replace file with a new inode holding the same bytes -> identity change re-digests.
    let chrome = folder.join("files/chrome");
    let bytes = fs::read(&chrome).unwrap();
    let replacement = folder.join("files/chrome.tmp");
    fs::write(&replacement, &bytes).unwrap();
    fs::rename(&replacement, &chrome).unwrap();
    let (ok, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    ok.unwrap();
    assert_eq!(digests, 1);
}

/// Added, removed, or tampered files fail with mismatch errors (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[test]
fn tree_and_byte_changes_fail_with_mismatch() {
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let id = browser("141.0.7390.54-linux64");
    let cache = cache_in(&env);
    let pinned = pin(id.clone());

    // Added file triggers re-digest and fails with mismatch, removing the build.
    let folder = lay_out(&cache, &id, now(&env));
    prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    )
    .0
    .unwrap();
    fs::write(folder.join("files/extra"), b"extra").unwrap();
    let (err, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    assert_eq!(err.unwrap_err().code(), "artifact_unavailable_offline");
    assert_eq!(digests, 1);
    assert!(
        !folder.exists(),
        "mismatched build must be removed when writable"
    );

    // Removed file triggers re-digest and fails with mismatch.
    let folder = lay_out(&cache, &id, now(&env));
    prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    )
    .0
    .unwrap();
    fs::remove_file(folder.join("files/chrome")).unwrap();
    let (err, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    );
    assert_eq!(err.unwrap_err().code(), "artifact_unavailable_offline");
    assert_eq!(digests, 1);

    // Changed byte under changed time fails with `browser_not_installed` in read-only mode.
    let folder = lay_out(&cache, &id, now(&env));
    prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadWrite,
        super::VerifyMode::Changed,
    )
    .0
    .unwrap();
    fs::write(folder.join("files/chrome"), b"#!tampered\n").unwrap();
    let (err, digests) = prepare_digests(
        &env,
        &runtime,
        &pinned,
        CacheMode::ReadOnly,
        super::VerifyMode::Changed,
    );
    assert_eq!(err.unwrap_err().code(), "browser_not_installed");
    assert_eq!(digests, 1);
}

#[test]
fn daily_clean_up_cadence_scales_with_shortened_max_unused_age() {
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let runtime = goodfetch_test_support::runtime();
    let short_age = MaxUnusedAge::new(Some(Duration::from_secs(30)));
    let start = now(&env) - jiff::SignedDuration::from_secs(120);

    let first = runtime
        .block_on(cache.clean_up_daily(BTreeSet::new(), start, short_age))
        .unwrap();
    let old = browser("unpinned-short-age");
    lay_out(&cache, &old, start - jiff::SignedDuration::from_secs(60));

    let within_cadence = runtime
        .block_on(cache.clean_up_daily(
            BTreeSet::new(),
            start + jiff::SignedDuration::from_millis(500),
            short_age,
        ))
        .unwrap();
    let after_cadence = runtime
        .block_on(cache.clean_up_daily(
            BTreeSet::new(),
            start + jiff::SignedDuration::from_secs(2),
            short_age,
        ))
        .unwrap();

    assert!(first.is_some());
    assert_eq!(within_cadence, None);
    assert_eq!(after_cadence.map(|report| report.deleted), Some(vec![old]));
}

/// A deletion keeps its exclusive lock until the entry has left its cache
/// path, so a launch never takes the shared lock of an entry that is then
/// moved into `.deleting/` and removed under it. Windows releases the lock
/// before the move and is not covered here. The lock is released between
/// two system calls, so each round races a reader spinning on the shared
/// lock against one deletion; a correct deletion never loses a round.
#[cfg(not(windows))]
#[test]
fn a_launch_never_takes_the_lock_of_an_entry_a_deletion_is_still_moving_out() {
    use super::store::{self, Locking};

    const ROUNDS: u32 = 300;
    let env = TestEnv::new();
    let cache = cache_in(&env);
    let mut held_at_cache_path = Vec::new();
    for round in 0..ROUNDS {
        let folder = lay_out(&cache, &browser(&format!("race-{round}")), now(&env));
        let Locking::Taken(lock) = store::lock_exclusive(&folder).unwrap() else {
            panic!("a fresh entry's exclusive lock is free");
        };
        let (waiting, waits) = std::sync::mpsc::channel();
        let reader_saw_its_folder = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut waiting = Some(waiting);
                loop {
                    match store::lock_shared(&folder).unwrap() {
                        Locking::Taken(_held) => return folder.exists(),
                        Locking::Held => {
                            if let Some(waiting) = waiting.take() {
                                waiting.send(()).unwrap();
                            }
                        }
                        Locking::Missing => return false,
                    }
                }
            });
            waits.recv().unwrap();
            assert_eq!(
                store::delete(cache.root(), &folder, Some(lock)).unwrap(),
                store::Deleted::Gone
            );
            reader.join().unwrap()
        });
        if reader_saw_its_folder {
            held_at_cache_path.push(round);
        }
        assert!(!folder.exists());
    }
    assert_eq!(
        held_at_cache_path,
        Vec::<u32>::new(),
        "rounds where a launch took the shared lock while the entry was still at its cache path"
    );
}

#[test]
fn place_executable_copy_streams_records_digest_reuses_valid_entry_and_replaces_tampered_copy() {
    let env = TestEnv::new();
    let cache_root = env.home().join("browsers");
    let source = env.folder().join("goodfetch-collie");
    let payload = b"#!/bin/sh\necho collie\n".repeat(4096);
    fs::write(&source, &payload).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let version = ProductVersion::parse("1.2.3").unwrap();

    let placed =
        super::place_executable_copy(&cache_root, &source, Product::Collie, &version, now(&env))
            .unwrap();
    let folder = super::store::entry_folder(&cache_root, &placed.id);
    let expected_tree = content_digest(&folder.join("files")).unwrap();
    let entry: serde_json::Value =
        serde_json::from_slice(&fs::read(folder.join("entry.json")).unwrap()).unwrap();
    assert_eq!(entry["digest"], json!(expected_tree.to_string()));
    assert!(folder.join(super::record::DIGEST_RECORD).is_file());
    assert_eq!(fs::read(&placed.executable).unwrap(), payload);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&placed.executable)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }

    // Second call hits the verified cache entry without reinstalling it.
    let marker = folder.join("reuse-marker");
    fs::write(&marker, b"kept").unwrap();
    let reused =
        super::place_executable_copy(&cache_root, &source, Product::Collie, &version, now(&env))
            .unwrap();
    assert_eq!(reused, placed);
    assert!(
        marker.is_file(),
        "cache hit should reuse the existing entry folder"
    );

    // Tampering with the copied executable triggers re-verification and replaces it.
    fs::write(&placed.executable, b"tampered").unwrap();
    let repaired =
        super::place_executable_copy(&cache_root, &source, Product::Collie, &version, now(&env))
            .unwrap();
    assert_eq!(repaired, placed);
    assert_eq!(fs::read(&repaired.executable).unwrap(), payload);
    assert!(
        !marker.exists(),
        "tampered entry folder should have been replaced"
    );

    // An unreadable entry at the same path is refused without being deleted.
    fs::write(folder.join("entry.json"), b"{not valid json").unwrap();
    let err =
        super::place_executable_copy(&cache_root, &source, Product::Collie, &version, now(&env))
            .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(folder.join("entry.json").is_file());
}

#[cfg(unix)]
#[test]
fn place_executable_copy_follows_symlinked_source_binary() {
    let env = TestEnv::new();
    let cache_root = env.home().join("browsers");
    let target = env.folder().join("real-collie");
    let link = env.folder().join("goodfetch-collie");
    let payload = b"collie-binary-bytes";
    fs::write(&target, payload).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let version = ProductVersion::parse("1.2.3").unwrap();

    let placed =
        super::place_executable_copy(&cache_root, &link, Product::Collie, &version, now(&env))
            .unwrap();
    assert_eq!(fs::read(&placed.executable).unwrap(), payload);
    let folder = super::store::entry_folder(&cache_root, &placed.id);
    let entry: serde_json::Value =
        serde_json::from_slice(&fs::read(folder.join("entry.json")).unwrap()).unwrap();
    assert_eq!(
        entry["digest"],
        json!(content_digest(&folder.join("files")).unwrap().to_string())
    );
}

#[test]
fn place_executable_copy_reuses_entry_staged_by_test_support_without_copying() {
    let env = TestEnv::new();
    let cache_root = env.home().join("browsers");
    let source = env.folder().join("goodfetch-collie");
    let payload = b"#!/bin/sh\necho staged-collie\n".repeat(1024);
    fs::write(&source, &payload).unwrap();
    let version = ProductVersion::parse("1.2.3").unwrap();

    let staged_dir = goodfetch_test_support::stage_executable_copy_in_home(
        &env,
        &source,
        Product::Collie.executable_name(),
        &version.to_string(),
    )
    .unwrap();
    assert!(!staged_dir.join(super::record::DIGEST_RECORD).exists());
    let marker = staged_dir.join("staged-marker");
    fs::write(&marker, b"kept").unwrap();
    #[cfg(unix)]
    let staged_inode = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(staged_dir.join("files").join("goodfetch-collie")).unwrap();
        (meta.dev(), meta.ino())
    };

    let placed =
        super::place_executable_copy(&cache_root, &source, Product::Collie, &version, now(&env))
            .unwrap();
    assert_eq!(
        super::store::entry_folder(&cache_root, &placed.id),
        staged_dir
    );
    assert!(
        marker.is_file(),
        "place_executable_copy must reuse the staged entry without replacing it"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = fs::metadata(&placed.executable).unwrap();
        assert_eq!((meta.dev(), meta.ino()), staged_inode);
    }
}
