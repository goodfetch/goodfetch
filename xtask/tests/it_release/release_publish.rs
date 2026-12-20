//! `xtask release plan`: both Products' publish as one step per registry and
//! package, in the order ADR 0094 sets, each read from its registry's public
//! interface. What is already out is skipped, so a re-run finishes a partial
//! publish; a name not on its registry yet is flagged, since trusted
//! publishing needs a first publish by hand (spec #130).
//! Covers: story:1-82, story:1-83, story:1-88, story:1-89, story:1-118

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rstest::rstest;

use crate::common::github::{GitHub, Request};
use crate::common::workspace::{Outcome, Workspace, finding, repo_root};
use crate::release_assets::product_files;

/// The Node platforms each Product's npm platform packages are named
/// after (ADR 0090).
const PLATFORMS: [&str; 6] = [
    "darwin-arm64",
    "darwin-x64",
    "linux-arm64",
    "linux-x64",
    "win32-arm64",
    "win32-x64",
];

/// The fixture's crates a release publishes: the three released crates and
/// the internal crate they build on.
const CRATES: [&str; 4] = [
    "goodfetch-collie",
    "goodfetch-collie-client",
    "goodfetch-engine",
    "goodfetch-foxhound",
];

const PYPI_PROJECTS: [&str; 3] = [
    "goodfetch-collie",
    "goodfetch-collie-client",
    "goodfetch-foxhound",
];

/// One GiB, PyPI's unit for a project's storage limit.
const GIB: u64 = 1 << 30;

/// Each Product's image repository on GHCR (ADR 0090).
const IMAGES: [&str; 2] = ["goodfetch/collie", "goodfetch/foxhound"];

/// ADR 0049's tags of each image, after its version.
const VARIANTS: [&str; 5] = ["", "-slim", "-full", "-node", "-python"];

/// The fixture's first-party Plugin's repository (ADR 0033).
const PLUGIN: &str = "goodfetch/goodfetch-plugin-archive";

/// Each Product's formula in the tap (ADR 0090).
const FORMULAS: [&str; 2] = ["goodfetch-collie", "goodfetch-foxhound"];

/// Each Product's installers, under the site's `/install/` (ADR 0090).
const INSTALLERS: [&str; 4] = ["collie.sh", "collie.ps1", "foxhound.sh", "foxhound.ps1"];

/// Every OCI repository of a stable release: each Product's image and
/// chart, and the Plugin.
fn oci_repositories() -> Vec<String> {
    let mut repositories: Vec<String> = IMAGES.iter().map(|image| (*image).to_owned()).collect();
    repositories.extend(
        IMAGES
            .iter()
            .map(|image| image.replace("goodfetch/", "goodfetch/charts/")),
    );
    repositories.push(PLUGIN.to_owned());
    repositories
}

/// Every npm package of both Products.
fn npm_packages() -> Vec<String> {
    let mut names = vec!["@goodfetch/collie-client".to_owned()];
    for product in ["collie", "foxhound"] {
        names.extend(
            PLATFORMS
                .iter()
                .map(|platform| format!("@goodfetch/{product}-{platform}")),
        );
        names.push(format!("@goodfetch/{product}"));
    }
    names
}

/// What the registries hold before the plan reads them: each name's
/// published versions, a name left out being not on its registry yet.
struct Published {
    crates: BTreeMap<String, Vec<String>>,
    npm: BTreeMap<String, Vec<String>>,
    /// Each project's published versions, each with its files' sizes.
    pypi: BTreeMap<String, Vec<(String, Vec<u64>)>>,
    /// Each OCI repository's tags, each with the digest of the manifest it
    /// points at.
    oci: BTreeMap<String, BTreeMap<String, String>>,
    /// `Some(true)` for a draft GitHub Release of the version, `Some(false)`
    /// for a published one.
    release: Option<bool>,
    /// The files on that release, each with its size.
    uploaded: Vec<(String, u64)>,
    tag: bool,
    /// Each formula of the tap, by name, with the version whose archives it
    /// points at; a name left out is not in the tap.
    formulas: BTreeMap<String, String>,
    /// Each installer on the site, by file, likewise.
    installers: BTreeMap<String, String>,
}

impl Published {
    /// Every name out at `1.3.0`, the internal crate at `0.0.0`, and
    /// nothing of `1.4.0`.
    fn previous_release() -> Self {
        let crates = CRATES
            .iter()
            .map(|name| {
                let version = if *name == "goodfetch-engine" {
                    "0.0.0"
                } else {
                    "1.3.0"
                };
                ((*name).to_owned(), vec![version.to_owned()])
            })
            .collect();
        let npm = npm_packages()
            .into_iter()
            .map(|name| (name, vec!["1.3.0".to_owned()]))
            .collect();
        let pypi = PYPI_PROJECTS
            .iter()
            .map(|name| ((*name).to_owned(), vec![("1.3.0".to_owned(), vec![GIB])]))
            .collect();
        let mut published = Self {
            crates,
            npm,
            pypi,
            oci: BTreeMap::new(),
            release: None,
            uploaded: Vec::new(),
            tag: false,
            formulas: BTreeMap::new(),
            installers: BTreeMap::new(),
        };
        published.oci_release("1.3.0");
        published.pointing_at("1.3.0");
        published
    }

    /// Points each formula and installer at `version`'s archives.
    fn pointing_at(&mut self, version: &str) {
        for formula in FORMULAS {
            self.formulas.insert(formula.to_owned(), version.to_owned());
        }
        for installer in INSTALLERS {
            self.installers
                .insert(installer.to_owned(), version.to_owned());
        }
    }

    /// Every step of both Products out at `1.4.0`: a draft GitHub Release
    /// holding their files, and the tag.
    fn every_step_out() -> Self {
        let mut published = Self::previous_release();
        published.release = Some(true);
        published.uploaded = release_files()
            .into_iter()
            .map(|(file, bytes)| (file, bytes.len() as u64))
            .collect();
        for name in [
            "goodfetch-collie",
            "goodfetch-collie-client",
            "goodfetch-foxhound",
        ] {
            published.crate_out(name, "1.4.0");
        }
        for name in npm_packages() {
            published.npm_out(&name, "1.4.0");
        }
        for project in PYPI_PROJECTS {
            published.pypi_out(project, "1.4.0", vec![GIB]);
        }
        published.oci_release("1.4.0");
        published.tag = true;
        published.pointing_at("1.4.0");
        published
    }

    /// Each OCI repository's tags of the stable `version`, `latest` moved to
    /// each image's and Helm chart's `version`.
    fn oci_release(&mut self, version: &str) {
        for repository in oci_repositories() {
            let variants = if IMAGES.contains(&repository.as_str()) {
                &VARIANTS[..]
            } else {
                &VARIANTS[..1]
            };
            for variant in variants {
                self.oci_out(&repository, &format!("{version}{variant}"));
            }
        }
        for image in IMAGES {
            self.oci_moved(image, "latest", version);
            self.oci_moved(
                &image.replace("goodfetch/", "goodfetch/charts/"),
                "latest",
                version,
            );
        }
    }

    /// Adds `tag` to the repository, at a manifest of its own.
    fn oci_out(&mut self, repository: &str, tag: &str) {
        self.oci
            .entry(repository.to_owned())
            .or_default()
            .insert(tag.to_owned(), manifest_digest(repository, tag));
    }

    /// Points the moving tag at the manifest `tag` points at.
    fn oci_moved(&mut self, repository: &str, moving: &str, tag: &str) {
        self.oci
            .entry(repository.to_owned())
            .or_default()
            .insert(moving.to_owned(), manifest_digest(repository, tag));
    }

    /// Adds `version` to the crate's published versions.
    fn crate_out(&mut self, name: &str, version: &str) {
        self.crates
            .entry(name.to_owned())
            .or_default()
            .push(version.to_owned());
    }

    fn npm_out(&mut self, name: &str, version: &str) {
        self.npm
            .entry(name.to_owned())
            .or_default()
            .push(version.to_owned());
    }

    fn pypi_out(&mut self, project: &str, version: &str, sizes: Vec<u64>) {
        self.pypi
            .entry(project.to_owned())
            .or_default()
            .push((version.to_owned(), sizes));
    }
}

/// The GitHub Release's files, as `xtask release assets` leaves them: each
/// Product file, its name's bytes, and the digest table that lists them.
fn release_files() -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = product_files()
        .into_iter()
        .map(|file| {
            let bytes = file.clone().into_bytes();
            (file, bytes)
        })
        .collect();
    let table = files
        .iter()
        .map(|(file, bytes)| format!("{:064}  {file}\n", bytes.len()))
        .collect::<Vec<_>>()
        .concat();
    files.push(("SHA256SUMS".to_owned(), table.into_bytes()));
    files
}

/// A digest of its own for each tag's manifest, as a registry would answer.
fn manifest_digest(repository: &str, tag: &str) -> String {
    format!("sha256:{}-{tag}", repository.replace('/', "-"))
}

/// The registries' stand-ins, serving what [`Published`] holds: a static
/// sparse Cargo index served from a temporary folder, npm's and PyPI's JSON
/// documents, an OCI registry's tag lists and manifest digests, and GitHub.
struct Registries {
    _index: tempfile::TempDir,
    cargo: GitHub,
    npm: GitHub,
    pypi: GitHub,
    oci: GitHub,
    github: GitHub,
    /// The site, serving each installer.
    site: GitHub,
}

impl Registries {
    fn serving(published: &Published) -> Self {
        let index = tempfile::tempdir().unwrap();
        for (name, versions) in &published.crates {
            // Cargo's index keeps a name of four characters or more at its
            // first two, then its next two: every fixture crate's is
            // `goodfetch-…`.
            let path = index.path().join("go/od").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let lines: Vec<String> = versions
                .iter()
                .map(|version| {
                    format!(r#"{{"name":"{name}","vers":"{version}","deps":[],"cksum":"0","features":{{}},"yanked":false}}"#)
                })
                .collect();
            std::fs::write(path, lines.join("\n") + "\n").unwrap();
        }
        let cargo = serve_folder(index.path());

        let npm: Vec<(String, String)> = published
            .npm
            .iter()
            .map(|(name, versions)| {
                let listed: Vec<String> = versions
                    .iter()
                    .map(|version| {
                        format!(r#""{version}":{{"name":"{name}","version":"{version}"}}"#)
                    })
                    .collect();
                (
                    format!("/{}", name.replace('/', "%2f")),
                    format!(r#"{{"name":"{name}","versions":{{{}}}}}"#, listed.join(",")),
                )
            })
            .collect();

        let pypi: Vec<(String, String)> = published
            .pypi
            .iter()
            .map(|(project, releases)| {
                let listed: Vec<String> = releases
                    .iter()
                    .map(|(version, sizes)| {
                        let files: Vec<String> = sizes
                            .iter()
                            .map(|size| {
                                format!(r#"{{"filename":"{project}-{version}.whl","size":{size}}}"#)
                            })
                            .collect();
                        format!(r#""{version}":[{}]"#, files.join(","))
                    })
                    .collect();
                (
                    format!("/{project}/json"),
                    format!(
                        r#"{{"info":{{"name":"{project}"}},"releases":{{{}}}}}"#,
                        listed.join(",")
                    ),
                )
            })
            .collect();

        let mut oci = Vec::new();
        let mut digests = Vec::new();
        for (repository, tags) in &published.oci {
            let names: Vec<String> = tags.keys().map(|tag| format!(r#""{tag}""#)).collect();
            oci.push((
                format!("/v2/{repository}/tags/list"),
                format!(r#"{{"name":"{repository}","tags":[{}]}}"#, names.join(",")),
            ));
            for (tag, digest) in tags {
                let path = format!("/v2/{repository}/manifests/{tag}");
                oci.push((path.clone(), "{}".to_owned()));
                digests.push((path, format!("docker-content-digest: {digest}")));
            }
        }
        let oci_routes: Vec<(&str, &str)> = oci
            .iter()
            .map(|(path, body)| (path.as_str(), body.as_str()))
            .collect();
        let digest_headers: Vec<(&str, &str)> = digests
            .iter()
            .map(|(path, header)| (path.as_str(), header.as_str()))
            .collect();

        Self {
            _index: index,
            cargo,
            npm: serve(&npm),
            pypi: serve(&pypi),
            oci: GitHub::serving_with_headers(&oci_routes, &digest_headers),
            github: serve(&github_routes(published)),
            site: serve(&site_routes(published)),
        }
    }
}

/// Where a formula or an installer of `product` fetches its executable:
/// its archive on the GitHub Release of `version`.
fn archive_url(product: &str, version: &str) -> String {
    format!(
        "https://github.com/goodfetch/goodfetch/releases/download/v{version}/goodfetch-{product}-x86_64-unknown-linux-gnu.tar.xz"
    )
}

/// The site's answers: each installer, fetching its Product's archive.
fn site_routes(published: &Published) -> Vec<(String, String)> {
    published
        .installers
        .iter()
        .map(|(file, version)| {
            let product = file.split_once('.').unwrap().0;
            (
                format!("/install/{file}"),
                format!("url=\"{}\"\n", archive_url(product, version)),
            )
        })
        .collect()
}

/// GitHub's answers: the version's release with its files, and its tag.
fn github_routes(published: &Published) -> Vec<(String, String)> {
    let uploaded: Vec<String> = published
        .uploaded
        .iter()
        .map(|(name, size)| format!(r#"{{"name":"{name}","size":{size},"state":"uploaded"}}"#))
        .collect();
    let mut github = vec![(
        "/repos/goodfetch/goodfetch/releases?per_page=100&page=1".to_owned(),
        match published.release {
            None => "[]".to_owned(),
            Some(draft) => format!(
                r#"[{{"tag_name":"v1.4.0","draft":{draft},"assets":[{}]}}]"#,
                uploaded.join(",")
            ),
        },
    )];
    if published.tag {
        github.push((
            "/repos/goodfetch/goodfetch/git/ref/tags/v1.4.0".to_owned(),
            r#"{"ref":"refs/tags/v1.4.0"}"#.to_owned(),
        ));
    }
    for (formula, version) in &published.formulas {
        let product = formula.trim_start_matches("goodfetch-");
        let ruby = format!(
            "class Goodfetch < Formula\n  url \"{}\"\nend\n",
            archive_url(product, version)
        );
        // GitHub's contents answer holds the file in base64, broken into
        // lines.
        let encoded = data_encoding::BASE64.encode(ruby.as_bytes());
        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(60)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect();
        github.push((
            format!("/repos/goodfetch/homebrew-tap/contents/Formula/{formula}.rb"),
            format!(
                r#"{{"name":"{formula}.rb","encoding":"base64","content":"{}\n"}}"#,
                lines.join("\\n")
            ),
        ));
    }
    github
}

fn serve(routes: &[(String, String)]) -> GitHub {
    let routes: Vec<(&str, &str)> = routes
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    GitHub::serving(&routes)
}

/// Serves each file under `folder` at its path from it, as a static web
/// server does.
fn serve_folder(folder: &Path) -> GitHub {
    let mut routes = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path
                    .strip_prefix(folder)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                routes.push((
                    format!("/{relative}"),
                    std::fs::read_to_string(&path).unwrap(),
                ));
            }
        }
    }
    serve(&routes)
}

/// The fixture with `version` prepared in its released manifests and
/// committed, as the release job runs the plan: the release's files in
/// [`ASSETS`], and each Product crate's digest table of them.
fn prepared(version: &str) -> Workspace {
    let workspace = Workspace::from_fixture("release");
    workspace.commit_all();
    let mut parts = version.split('.');
    let minor = format!("{}.{}", parts.next().unwrap(), parts.next().unwrap());
    workspace.git(&["tag", &format!("{minor}-branch")]);
    let outcome = workspace.xtask(&["release", "prepare", "--version", version]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    workspace.commit_all();
    for (file, bytes) in release_files() {
        workspace.write(&format!("{ASSETS}/{file}"), &bytes);
    }
    let outcome = workspace.xtask(&[
        "release",
        "digests",
        "--assets",
        ASSETS,
        "--version",
        version,
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    workspace
}

/// The folder of the release's files, in the workspace.
const ASSETS: &str = "dist";

fn plan(workspace: &Workspace, version: &str, registries: &Registries) -> Outcome {
    plan_with(workspace, version, registries, &[])
}

/// The plan, reading each registry its option names in `instead` at the
/// address beside it, such as Verdaccio's for `--npm-registry`, and every
/// other at its stand-in in `registries`.
fn plan_with(
    workspace: &Workspace,
    version: &str,
    registries: &Registries,
    instead: &[(&str, &str)],
) -> Outcome {
    let mut arguments = vec!["release", "plan", "--version", version];
    for (option, stand_in) in [
        ("--assets", ASSETS),
        ("--cargo-index", registries.cargo.url()),
        ("--npm-registry", registries.npm.url()),
        ("--pypi", registries.pypi.url()),
        ("--oci-registry", registries.oci.url()),
        ("--api-url", registries.github.url()),
        ("--site", registries.site.url()),
    ] {
        let address = instead
            .iter()
            .find(|(name, _)| *name == option)
            .map_or(stand_in, |(_, address)| *address);
        arguments.extend([option, address]);
    }
    workspace.xtask_with_env(&arguments, &[("GITHUB_TOKEN", "a-read-token".as_ref())])
}

/// Each step's state, by the step it names.
fn states(stdout: &str) -> BTreeMap<&str, &str> {
    stdout
        .lines()
        .filter(|line| !line.starts_with("error[") && !line.starts_with("note["))
        .filter_map(|line| line.split_once(": "))
        .collect()
}

// Both downloads must work on their own under curl | sh or irm | iex.
// Match the complete scripts so a change to extraction, verification or
// installation always reaches both Products.
#[rstest]
#[case::shell("sh")]
#[case::powershell("ps1")]
fn standalone_installers_differ_only_in_product_name(#[case] extension: &str) {
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../install");
    let read = |product: &str| {
        std::fs::read_to_string(scripts.join(format!("{product}.{extension}"))).unwrap()
    };
    let collie = read("collie");
    let foxhound = read("foxhound");

    // Check both directions so neither script can contain the other Product's name.
    assert_eq!(
        foxhound,
        collie
            .replace("Collie", "Foxhound")
            .replace("collie", "foxhound")
    );
    assert_eq!(
        collie,
        foxhound
            .replace("Foxhound", "Collie")
            .replace("foxhound", "collie")
    );
}

#[test]
fn plan_orders_every_step_of_both_products_for_publishing() {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    insta::assert_snapshot!(outcome.stdout);
    for registry in [
        &registries.github,
        &registries.npm,
        &registries.pypi,
        &registries.cargo,
        &registries.oci,
        &registries.site,
    ] {
        assert_eq!(registry.writes(), Vec::<Request>::new());
    }
}

/// Each formula and installer fetches its archive from the GitHub Release,
/// so it moves to the version only once the release is published; one
/// still at the previous version, or not there yet, is left to update.
#[test]
fn plan_updates_each_formula_and_installer_once_the_release_is_published() {
    let workspace = prepared("1.4.0");
    let mut published = Published::every_step_out();
    published.release = Some(false);
    published
        .formulas
        .insert("goodfetch-foxhound".to_owned(), "1.3.0".to_owned());
    published
        .installers
        .insert("collie.sh".to_owned(), "1.3.0".to_owned());
    published.installers.remove("foxhound.ps1");
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    for (step, state) in [
        ("homebrew goodfetch/tap/goodfetch-collie 1.4.0", "published"),
        ("homebrew goodfetch/tap/goodfetch-foxhound 1.4.0", "publish"),
        ("installer install/collie.sh 1.4.0", "publish"),
        ("installer install/collie.ps1 1.4.0", "published"),
        ("installer install/foxhound.sh 1.4.0", "published"),
        ("installer install/foxhound.ps1 1.4.0", "publish"),
    ] {
        assert_eq!(states.get(step), Some(&state), "{step}\n{}", outcome.stdout);
    }
}

/// Homebrew and the installers carry stable versions only (ADR 0030); a
/// nightly's steps are `plan_publishes_neither_crates_nor_wheels_for_a_nightly`'s.
#[test]
fn plan_leaves_formulas_and_installers_at_the_stable_version_for_a_candidate() {
    let version = "1.5.0-rc.1";
    let workspace = prepared(version);
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, version, &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        states(&outcome.stdout)
            .keys()
            .all(|step| !step.starts_with("homebrew ") && !step.starts_with("installer ")),
        "{}",
        outcome.stdout
    );
    assert_eq!(registries.site.requests(), Vec::<Request>::new());
}

#[test]
fn plan_skips_each_step_a_partial_publish_finished() {
    let workspace = prepared("1.4.0");
    let mut published = Published::previous_release();
    published.release = Some(true);
    published.crate_out("goodfetch-collie-client", "1.4.0");
    published.npm_out("@goodfetch/collie-client", "1.4.0");
    for platform in PLATFORMS {
        published.npm_out(&format!("@goodfetch/collie-{platform}"), "1.4.0");
    }
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    for (step, state) in [
        ("github draft v1.4.0", "exists"),
        ("crates.io goodfetch-engine 0.0.0", "published"),
        ("crates.io goodfetch-collie-client 1.4.0", "published"),
        ("crates.io goodfetch-collie 1.4.0", "publish"),
        ("npm @goodfetch/collie-client 1.4.0", "published"),
        ("npm @goodfetch/collie-win32-x64 1.4.0", "published"),
        ("npm @goodfetch/collie 1.4.0", "publish"),
        ("npm @goodfetch/foxhound-darwin-arm64 1.4.0", "publish"),
        ("github tag v1.4.0", "held"),
        ("pypi goodfetch-collie 1.4.0", "publish"),
        ("github release v1.4.0", "held"),
    ] {
        assert_eq!(states.get(step), Some(&state), "{step}\n{}", outcome.stdout);
    }
}

/// Every step of both Products out but `left`, whose registry still lacks
/// it.
fn published_but(left: &str) -> Published {
    let mut published = Published::every_step_out();
    match left.split_once(' ') {
        Some(("npm", name)) => {
            published
                .npm
                .get_mut(name)
                .unwrap()
                .retain(|v| v != "1.4.0");
            published.tag = false;
        }
        Some(("pypi", name)) => {
            published
                .pypi
                .get_mut(name)
                .unwrap()
                .retain(|(v, _)| v != "1.4.0");
        }
        Some(("crates.io", name)) => {
            published
                .crates
                .get_mut(name)
                .unwrap()
                .retain(|v| v != "1.4.0");
        }
        Some(("oci", step)) => {
            let (repository, tag) = step.split_once(' ').unwrap();
            published
                .oci
                .get_mut(repository)
                .unwrap()
                .remove(tag)
                .unwrap();
        }
        Some(("github", "tag")) => published.tag = false,
        Some(("github", step)) if step.starts_with("asset ") => {
            let file = &step["asset ".len()..];
            published.uploaded.retain(|(name, _)| name != file);
        }
        _ => unreachable!("{left}"),
    }
    published
}

/// A step of either Product left holds what waits on both: the tag waits
/// on every npm package of both Products, the GitHub Release's publishing
/// on every other step (ADR 0094).
#[rstest]
#[case::foxhound_npm_root("npm @goodfetch/foxhound", "held", "held")]
#[case::collie_platform_package("npm @goodfetch/collie-linux-arm64", "held", "held")]
#[case::collie_wheel("pypi goodfetch-collie", "pushed", "held")]
#[case::foxhound_crate("crates.io goodfetch-foxhound", "pushed", "held")]
#[case::collie_image_tag("oci goodfetch/collie 1.4.0-python", "pushed", "held")]
#[case::foxhound_chart("oci goodfetch/charts/foxhound 1.4.0", "pushed", "held")]
#[case::plugin("oci goodfetch/goodfetch-plugin-archive 1.4.0", "pushed", "held")]
#[case::foxhound_latest("oci goodfetch/foxhound latest", "pushed", "held")]
#[case::foxhound_sbom("github asset goodfetch-foxhound.cdx.json", "pushed", "held")]
#[case::tag_alone("github tag", "push", "held")]
fn plan_holds_what_waits_on_a_step_either_product_left(
    #[case] left: &str,
    #[case] tag: &str,
    #[case] release: &str,
) {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&published_but(left));

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    assert_eq!(
        states.get("github tag v1.4.0"),
        Some(&tag),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        states.get("github release v1.4.0"),
        Some(&release),
        "{}",
        outcome.stdout
    );
}

#[test]
fn plan_publishes_the_release_once_every_other_step_is_out() {
    let workspace = prepared("1.4.0");
    let mut published = published_but("github tag");
    published.tag = true;
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        states(&outcome.stdout).get("github release v1.4.0"),
        Some(&"publish"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn plan_leaves_nothing_to_do_once_the_release_is_published() {
    let workspace = prepared("1.4.0");
    let mut published = Published::every_step_out();
    published.release = Some(false);
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    let left: Vec<_> = states
        .iter()
        .filter(|(_, state)| !matches!(**state, "published" | "uploaded" | "pushed"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // Each image's six tags and its chart's two tags, and the Plugin.
    let oci = 2 * (6 + 2) + 1;
    let assets = release_files().len();
    assert_eq!(
        states.len(),
        1 + assets + CRATES.len() + 15 + 1 + 3 + oci + 1 + FORMULAS.len() + INSTALLERS.len()
    );
}

/// A re-run uploads each file the draft lacks, or holds at another size,
/// such as one whose upload was cut short.
#[test]
fn plan_uploads_each_file_the_draft_lacks() {
    let workspace = prepared("1.4.0");
    let mut published = Published::every_step_out();
    published
        .uploaded
        .retain(|(name, _)| name != "goodfetch-collie-x86_64-pc-windows-msvc.tar.xz");
    for (name, size) in &mut published.uploaded {
        if name == "goodfetch-foxhound-aarch64-apple-darwin-debug.tar.xz" {
            *size -= 1;
        }
    }
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    for (step, state) in [
        (
            "github asset goodfetch-collie-x86_64-pc-windows-msvc.tar.xz",
            "upload",
        ),
        (
            "github asset goodfetch-foxhound-aarch64-apple-darwin-debug.tar.xz",
            "upload",
        ),
        ("github asset goodfetch-collie.cdx.json", "uploaded"),
        ("github asset SHA256SUMS", "uploaded"),
        ("github release v1.4.0", "held"),
    ] {
        assert_eq!(states.get(step), Some(&state), "{step}\n{}", outcome.stdout);
    }
}

/// The plan uploads only a folder `xtask release assets` made ready: each
/// file listed in its digest table, so none is over GitHub's limit.
#[rstest]
#[case::a_file_added_since("chromedriver-linux-x64.zip", "chromedriver-linux-x64.zip")]
#[case::no_table("SHA256SUMS", "SHA256SUMS")]
fn plan_refuses_a_file_the_digest_table_does_not_list(
    #[case] changed: &str,
    #[case] unlisted: &str,
) {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&Published::previous_release());
    let path = format!("{ASSETS}/{changed}");
    if workspace.read(&path).is_some() {
        workspace.remove(&path);
    } else {
        workspace.write(&path, b"a driver");
    }

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), [finding("unlisted", unlisted)]);
    assert_eq!(registries.github.requests(), Vec::<Request>::new());
}

/// Each Product's crate carries its archives' digests at the version's
/// URLs, beside a `[package.metadata.binstall]` that points at the archive
/// of the same version (ADR 0094); the plan publishes no crate otherwise.
#[test]
fn plan_refuses_a_product_crate_whose_digest_table_is_not_the_archives() {
    let workspace = prepared("1.4.0");
    let archive = "goodfetch-collie-aarch64-apple-darwin.tar.xz";
    workspace.edit(
        &format!("{ASSETS}/SHA256SUMS"),
        &format!("{:064}  {archive}", archive.len()),
        &format!("{:064}  {archive}", 1),
    );
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(
        outcome.findings(),
        [finding("undigested", "crates/goodfetch-collie/Cargo.toml")]
    );
    assert_eq!(registries.github.requests(), Vec::<Request>::new());
}

#[test]
fn plan_refuses_a_product_crate_binstall_does_not_point_at_its_archive() {
    let workspace = prepared("1.4.0");
    let manifest = "crates/foxhound/goodfetch-foxhound/Cargo.toml";
    workspace.edit(
        manifest,
        "/releases/download/v{ version }/",
        "/releases/latest/download/",
    );
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), [finding("binstall", manifest)]);
    assert_eq!(registries.github.requests(), Vec::<Request>::new());
}

#[test]
fn plan_flags_each_name_not_on_its_registry() {
    let workspace = prepared("1.4.0");
    let mut published = Published::previous_release();
    published.crates.remove("goodfetch-foxhound");
    published.npm.remove("@goodfetch/foxhound-linux-x64");
    published.pypi.remove("goodfetch-foxhound");
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(
        outcome.findings(),
        [
            finding("new-name", "crates.io goodfetch-foxhound"),
            finding("new-name", "npm @goodfetch/foxhound-linux-x64"),
            finding("new-name", "pypi goodfetch-foxhound"),
        ]
    );
}

/// The fixture records 10 GiB for Collie's project and 20 GiB for
/// Foxhound's, so a project read against the other's limit shows.
#[rstest]
#[case::collie_under("goodfetch-collie", 10, 69, false)]
#[case::collie_past("goodfetch-collie", 10, 71, true)]
#[case::foxhound_under("goodfetch-foxhound", 20, 69, false)]
#[case::foxhound_past("goodfetch-foxhound", 20, 71, true)]
fn plan_warns_when_a_pypi_project_passes_70_percent_of_its_quota(
    #[case] project: &str,
    #[case] limit_gib: u64,
    #[case] percent: u64,
    #[case] warned: bool,
) {
    let workspace = prepared("1.4.0");
    let mut published = Published::previous_release();
    // The sizes of every file of every version count, the previous
    // release's 1 GiB with them.
    let used = limit_gib * GIB * percent / 100;
    published.pypi_out(project, "1.2.0", vec![used / 2, used / 2 - GIB]);
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let expected = if warned {
        vec![finding("pypi-quota", project)]
    } else {
        Vec::new()
    };
    assert_eq!(outcome.notes(), expected);
}

/// A nightly publishes npm packages and each image's version and `nightly`
/// tags: no crates, wheels, image variants, charts or Plugins (ADRs 0030,
/// 0057, 0094).
#[test]
fn plan_publishes_neither_crates_nor_wheels_for_a_nightly() {
    let workspace = prepared("1.5.0-dev.7");
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, "1.5.0-dev.7", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    assert!(
        states.keys().all(|step| step.starts_with("npm ")
            || step.starts_with("github ")
            || step.starts_with("oci ")),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        states.get("npm @goodfetch/foxhound 1.5.0-dev.7"),
        Some(&"publish")
    );
    let oci: Vec<&str> = states
        .keys()
        .copied()
        .filter(|step| step.starts_with("oci "))
        .collect();
    assert_eq!(
        oci,
        [
            "oci goodfetch/charts/collie 1.5.0-dev.7",
            "oci goodfetch/charts/collie nightly",
            "oci goodfetch/charts/foxhound 1.5.0-dev.7",
            "oci goodfetch/charts/foxhound nightly",
            "oci goodfetch/collie 1.5.0-dev.7",
            "oci goodfetch/collie 1.5.0-dev.7-full",
            "oci goodfetch/collie 1.5.0-dev.7-node",
            "oci goodfetch/collie 1.5.0-dev.7-python",
            "oci goodfetch/collie 1.5.0-dev.7-slim",
            "oci goodfetch/collie nightly",
            "oci goodfetch/collie nightly-full",
            "oci goodfetch/collie nightly-node",
            "oci goodfetch/collie nightly-python",
            "oci goodfetch/collie nightly-slim",
            "oci goodfetch/foxhound 1.5.0-dev.7",
            "oci goodfetch/foxhound 1.5.0-dev.7-full",
            "oci goodfetch/foxhound 1.5.0-dev.7-node",
            "oci goodfetch/foxhound 1.5.0-dev.7-python",
            "oci goodfetch/foxhound 1.5.0-dev.7-slim",
            "oci goodfetch/foxhound nightly",
            "oci goodfetch/foxhound nightly-full",
            "oci goodfetch/foxhound nightly-node",
            "oci goodfetch/foxhound nightly-python",
            "oci goodfetch/foxhound nightly-slim",
            "oci goodfetch/goodfetch-plugin-archive 1.5.0-dev.7",
            "oci goodfetch/goodfetch-plugin-archive nightly",
        ]
    );
    assert_eq!(registries.pypi.requests(), Vec::<Request>::new());
    assert_eq!(registries.cargo.requests(), Vec::<Request>::new());
}

/// `latest` moves to a stable version no stable tag of the image passes; a
/// release candidate never moves it (ADR 0049).
#[rstest]
#[case::above_every_stable("1.4.0", "1.3.1", Some("publish"))]
#[case::below_a_newer_stable("1.4.0", "1.5.0", None)]
#[case::below_a_newer_candidate("1.4.0", "1.5.0-rc.1", Some("publish"))]
#[case::a_candidate("1.5.0-rc.1", "1.4.1", None)]
fn plan_moves_latest_to_a_stable_version_no_stable_tag_passes(
    #[case] version: &str,
    #[case] other: &str,
    #[case] latest: Option<&str>,
) {
    let workspace = prepared(version);
    let mut published = Published::previous_release();
    for image in IMAGES {
        published.oci_out(image, other);
    }
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, version, &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    for image in IMAGES {
        assert_eq!(
            states.get(format!("oci {image} latest").as_str()).copied(),
            latest,
            "{}",
            outcome.stdout
        );
    }
}

/// A moving tag is out only once it points at the version's manifest.
#[test]
fn plan_moves_latest_still_at_the_previous_version() {
    let workspace = prepared("1.4.0");
    let mut published = Published::every_step_out();
    published.oci_moved("goodfetch/foxhound", "latest", "1.3.0");
    let registries = Registries::serving(&published);

    let outcome = plan(&workspace, "1.4.0", &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    assert_eq!(
        states.get("oci goodfetch/foxhound latest"),
        Some(&"publish")
    );
    assert_eq!(
        states.get("oci goodfetch/collie latest"),
        Some(&"published")
    );
    assert_eq!(states.get("github release v1.4.0"), Some(&"held"));
}

#[test]
fn plan_refuses_a_version_the_released_crates_were_not_prepared_at() {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, "1.4.1", &registries);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(
        outcome.findings(),
        [
            finding("unprepared", "crates/goodfetch-collie-client/Cargo.toml"),
            finding("unprepared", "crates/goodfetch-collie/Cargo.toml"),
            finding(
                "unprepared",
                "crates/foxhound/goodfetch-foxhound/Cargo.toml"
            ),
        ]
    );
}

/// Verdaccio, the npm registry the TypeScript tests install from, run on a
/// free local port with anonymous publishing and no uplink.
struct Verdaccio {
    child: Child,
    url: String,
    _folder: tempfile::TempDir,
}

impl Verdaccio {
    fn start() -> Self {
        Self::start_on(free_port)
    }

    /// Starts Verdaccio on the port `pick` gives. Another program may take
    /// that port between the pick and Verdaccio's bind: Verdaccio then exits
    /// with `EADDRINUSE`, and the start is tried again on the next port
    /// `pick` gives, up to `STARTS` times.
    fn start_on(mut pick: impl FnMut() -> u16) -> Self {
        /// How many times a start is tried, each on a port picked again.
        const STARTS: usize = 3;
        // Launch Verdaccio directly via `node` rather than `.bin/verdaccio.cmd`
        // so `self.child` is the `node` process itself (not a `cmd.exe` shim
        // whose kill would leave `node.exe` alive and leaking handles on
        // Windows under cargo-nextest).
        let cli = repo_root()
            .join("test-support")
            .join("typescript")
            .join("node_modules")
            .join("verdaccio")
            .join("bin")
            .join("verdaccio");
        assert!(
            cli.is_file(),
            "{} is missing: run `pnpm install` at the repository's root",
            cli.display()
        );
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("config.yaml");
        std::fs::write(
            &config,
            format!(
                "storage: {storage}\nauth:\n  htpasswd:\n    file: {storage}/htpasswd\npackages:\n  '**':\n    access: $all\n    publish: $all\nlog: {{ type: stdout, format: pretty, level: warn }}\n",
                storage = folder.path().display()
            ),
        )
        .unwrap();
        let log = folder.path().join("verdaccio.log");
        let mut tries = 0;
        loop {
            tries += 1;
            let port = pick();
            let output = std::fs::File::create(&log).unwrap();
            let mut child = Command::new("node")
                .arg(&cli)
                .arg("--config")
                .arg(&config)
                .arg("--listen")
                .arg(format!("127.0.0.1:{port}"))
                .stdin(Stdio::null())
                .stdout(output.try_clone().unwrap())
                .stderr(output)
                .spawn()
                .unwrap();
            let url = format!("http://127.0.0.1:{port}");
            let deadline = Instant::now() + Duration::from_secs(30);
            let exited = loop {
                // Whatever holds a port taken from under Verdaccio may
                // accept a connection and never answer it: the ping has a
                // bound, and an exit is read before it.
                let exited = child.try_wait().unwrap();
                if exited.is_some() {
                    break exited;
                }
                let ping = ureq::get(&format!("{url}/-/ping"))
                    .config()
                    .timeout_global(Some(Duration::from_secs(1)))
                    .build()
                    .call();
                if ping.is_ok() {
                    return Self {
                        child,
                        url,
                        _folder: folder,
                    };
                }
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            if exited.is_none() {
                terminate_child(&mut child);
            }
            let written = std::fs::read_to_string(&log).unwrap_or_default();
            assert!(
                exited.is_some() && written.contains("EADDRINUSE") && tries < STARTS,
                "Verdaccio did not start ({exited:?}):\n{written}"
            );
        }
    }

    /// Publishes `name` at `version` through npm's publish interface.
    fn publish(&self, name: &str, version: &str) {
        let tarball = package_tarball(name, version);
        let body = serde_json::json!({
            "_id": name,
            "name": name,
            "dist-tags": { "latest": version },
            "versions": { version: { "name": name, "version": version, "dist": {
                "tarball": format!("{}/{name}/-/package-{version}.tgz", self.url),
            } } },
            "_attachments": { format!("package-{version}.tgz"): {
                "content_type": "application/octet-stream",
                "data": data_encoding::BASE64.encode(&tarball),
                "length": tarball.len(),
            } },
        });
        ureq::put(&format!("{}/{}", self.url, name.replace('/', "%2f")))
            .send_json(body)
            .unwrap();
    }
}

/// A loopback port free when asked, for Verdaccio to listen on.
#[expect(
    clippy::disallowed_types,
    reason = "a test asks its loopback for a free port for a stand-in; ADR 0060's sockets govern product code"
)]
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn terminate_child(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for Verdaccio {
    fn drop(&mut self) {
        terminate_child(&mut self.child);
    }
}

/// A package's gzipped tarball holding its `package/package.json`.
fn package_tarball(name: &str, version: &str) -> Vec<u8> {
    let manifest = format!(r#"{{"name":"{name}","version":"{version}"}}"#);
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    archive
        .append_data(&mut header, "package/package.json", manifest.as_bytes())
        .unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

#[test]
fn plan_reads_npm_packages_through_verdaccio() {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&Published::previous_release());
    let verdaccio = Verdaccio::start();
    verdaccio.publish("@goodfetch/collie-client", "1.4.0");
    for name in npm_packages().iter().skip(1) {
        verdaccio.publish(name, "1.3.0");
    }

    let outcome = plan_with(
        &workspace,
        "1.4.0",
        &registries,
        &[("--npm-registry", &verdaccio.url)],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    assert_eq!(
        states.get("npm @goodfetch/collie-client 1.4.0"),
        Some(&"published")
    );
    assert_eq!(
        states.get("npm @goodfetch/collie-linux-x64 1.4.0"),
        Some(&"publish")
    );
    assert_eq!(
        states.get("npm @goodfetch/foxhound 1.4.0"),
        Some(&"publish")
    );
}

#[test]
fn plan_flags_an_npm_package_verdaccio_has_never_seen() {
    let workspace = prepared("1.4.0");
    let registries = Registries::serving(&Published::previous_release());
    let verdaccio = Verdaccio::start();
    for name in npm_packages()
        .iter()
        .filter(|name| *name != "@goodfetch/foxhound")
    {
        verdaccio.publish(name, "1.3.0");
    }

    let outcome = plan_with(
        &workspace,
        "1.4.0",
        &registries,
        &[("--npm-registry", &verdaccio.url)],
    );

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    assert_eq!(
        outcome.findings(),
        [finding("new-name", "npm @goodfetch/foxhound")]
    );
}

/// Distribution's `registry:2` (`ci/registry/image.toml`), the reference
/// implementation of the OCI Distribution interface GHCR serves, run where
/// the tests run images.
#[cfg(target_os = "linux")]
mod distribution {
    use sha2::{Digest as _, Sha256};

    use super::{Published, Registries, VARIANTS, plan_with, prepared, states};
    use crate::common::container::Container;

    const PIN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ci/registry/image.toml"
    ));

    /// Pushes one image manifest, with no layers and a config blob of
    /// `content`, and tags it with each of `tags`, as `docker push` does.
    fn push(url: &str, repository: &str, content: &str, tags: &[&str]) {
        let config = format!(r#"{{"goodfetch":"{content}"}}"#);
        let digest = format!(
            "sha256:{}",
            data_encoding::HEXLOWER.encode(&Sha256::digest(config.as_bytes()))
        );
        let started = ureq::post(&format!("{url}/v2/{repository}/blobs/uploads/"))
            .send_empty()
            .unwrap();
        let location = started
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let location = if location.starts_with("http") {
            location
        } else {
            format!("{url}{location}")
        };
        let separator = if location.contains('?') { '&' } else { '?' };
        ureq::put(&format!("{location}{separator}digest={digest}"))
            .header("Content-Type", "application/octet-stream")
            .send(config.as_bytes())
            .unwrap();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{digest}","size":{}}},"layers":[]}}"#,
            config.len()
        );
        for tag in tags {
            ureq::put(&format!("{url}/v2/{repository}/manifests/{tag}"))
                .header("Content-Type", "application/vnd.oci.image.manifest.v1+json")
                .send(manifest.as_bytes())
                .unwrap();
        }
    }

    /// The plan reads each repository's tags and compares `latest`'s
    /// manifest with the version's; a repository the registry lacks is to
    /// publish. One registry serves every case, as starting one is the
    /// test's cost.
    #[test]
    fn plan_reads_oci_tags_through_distribution() {
        let workspace = prepared("1.4.0");
        let registries = Registries::serving(&Published::previous_release());
        let registry = Container::start(PIN, 5000, "/v2/", &[]);
        let url = registry.url();
        for variant in VARIANTS {
            let tag = format!("1.4.0{variant}");
            push(url, "goodfetch/collie", &tag, &[&tag]);
        }
        push(url, "goodfetch/collie", "1.3.0", &["1.3.0", "latest"]);
        push(url, "goodfetch/foxhound", "1.4.0", &["1.4.0", "latest"]);
        push(url, "goodfetch/charts/collie", "1.4.0", &["1.4.0"]);

        let outcome = plan_with(&workspace, "1.4.0", &registries, &[("--oci-registry", url)]);

        assert_eq!(outcome.code, 0, "{}", outcome.stderr);
        let states = states(&outcome.stdout);
        let read: Vec<(&str, &str)> = [
            "oci goodfetch/collie 1.4.0-python",
            "oci goodfetch/collie latest",
            "oci goodfetch/foxhound 1.4.0",
            "oci goodfetch/foxhound 1.4.0-slim",
            "oci goodfetch/foxhound latest",
            "oci goodfetch/charts/collie 1.4.0",
            "oci goodfetch/charts/foxhound 1.4.0",
            "oci goodfetch/goodfetch-plugin-archive 1.4.0",
        ]
        .into_iter()
        .map(|step| (step, states.get(step).copied().unwrap_or("absent")))
        .collect();
        assert_eq!(
            read,
            [
                ("oci goodfetch/collie 1.4.0-python", "published"),
                // At 1.3.0's manifest.
                ("oci goodfetch/collie latest", "publish"),
                ("oci goodfetch/foxhound 1.4.0", "published"),
                ("oci goodfetch/foxhound 1.4.0-slim", "publish"),
                ("oci goodfetch/foxhound latest", "published"),
                ("oci goodfetch/charts/collie 1.4.0", "published"),
                // Repositories the registry never saw.
                ("oci goodfetch/charts/foxhound 1.4.0", "publish"),
                ("oci goodfetch/goodfetch-plugin-archive 1.4.0", "publish"),
            ],
            "{}",
            outcome.stdout
        );
    }
}

/// A port another program takes between the pick and Verdaccio's bind
/// fails that start alone: Verdaccio starts again on a port picked again.
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "the test holds a loopback port as another program would; ADR 0060's sockets govern product code"
)]
fn verdaccio_starts_again_on_a_port_picked_again_when_its_first_was_taken() {
    let other_program = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = other_program.local_addr().unwrap().port();
    let mut picks = vec![taken];

    let verdaccio = Verdaccio::start_on(|| picks.pop().unwrap_or_else(free_port));

    assert_ne!(verdaccio.url, format!("http://127.0.0.1:{taken}"));
    ureq::get(&format!("{}/-/ping", verdaccio.url))
        .call()
        .unwrap();
}

/// pypiserver (`ci/pypiserver/image.toml`), whose root serves the
/// `<project>/json` document PyPI serves under `https://pypi.org/pypi`, run
/// where the tests run images. It lists no file sizes: the quota's sums are
/// read from PyPI's own documents, served statically above.
#[cfg(target_os = "linux")]
mod pypiserver {
    use super::{Published, Registries, plan_with, prepared, states};
    use crate::common::container::Container;
    use crate::common::workspace::finding;

    const PIN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ci/pypiserver/image.toml"
    ));

    /// Uploads a wheel of `project` at `version` through the legacy upload
    /// form `twine upload` posts, which pypiserver takes with no password
    /// when started with `-a . -P .`.
    fn upload(url: &str, project: &str, version: &str) {
        let boundary = "goodfetch-upload-boundary";
        let file = format!("{}-{version}-py3-none-any.whl", project.replace('-', "_"));
        let mut parts: Vec<String> = [
            (":action", "file_upload"),
            ("name", project),
            ("version", version),
        ]
        .into_iter()
        .map(|(name, value)| {
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
        })
        .collect();
        parts.push(format!(
            "Content-Disposition: form-data; name=\"content\"; filename=\"{file}\"\r\nContent-Type: application/octet-stream\r\n\r\nnot a real wheel\r\n"
        ));
        let body: String = parts
            .iter()
            .map(|part| format!("--{boundary}\r\n{part}"))
            .chain([format!("--{boundary}--\r\n")])
            .collect();
        ureq::post(&format!("{url}/"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(body.as_bytes())
            .unwrap();
    }

    #[test]
    fn plan_reads_pypi_projects_through_pypiserver() {
        let workspace = prepared("1.4.0");
        let registries = Registries::serving(&Published::previous_release());
        let pypiserver = Container::start(
            PIN,
            8080,
            "/",
            &["run", "-a", ".", "-P", ".", "/data/packages"],
        );
        let url = pypiserver.url();
        upload(url, "goodfetch-collie-client", "1.4.0");
        upload(url, "goodfetch-collie", "1.3.0");

        let outcome = plan_with(&workspace, "1.4.0", &registries, &[("--pypi", url)]);

        assert_eq!(outcome.code, 1, "{}", outcome.stderr);
        let states = states(&outcome.stdout);
        assert_eq!(
            (
                states.get("pypi goodfetch-collie-client 1.4.0"),
                states.get("pypi goodfetch-collie 1.4.0"),
            ),
            (Some(&"published"), Some(&"publish")),
            "{}",
            outcome.stdout
        );
        assert_eq!(
            outcome.findings(),
            [finding("new-name", "pypi goodfetch-foxhound")]
        );
        // pypiserver lists no sizes, so the use of the limit is not summed.
        assert_eq!(outcome.notes(), [finding("pypi-quota", "goodfetch-collie")]);
    }
}

/// Issue 1662: the release plan lists `goodfetch-catalog.json` among the
/// GitHub Release's files for a stable release, a release candidate, and a
/// `0.y` preview, and holds publication until it is uploaded.
#[rstest]
#[case::stable("1.4.0")]
#[case::release_candidate("1.4.0-rc.1")]
#[case::preview("0.2.0")]
fn plan_lists_the_published_catalog_for_stable_rc_and_preview(#[case] version: &str) {
    let workspace = prepared(version);
    let registries = Registries::serving(&Published::previous_release());

    let outcome = plan(&workspace, version, &registries);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let states = states(&outcome.stdout);
    assert_eq!(
        states.get("github asset goodfetch-catalog.json"),
        Some(&"upload"),
        "{}",
        outcome.stdout
    );
    assert_eq!(
        states.get(format!("github release v{version}").as_str()),
        Some(&"held"),
        "{}",
        outcome.stdout
    );
}
