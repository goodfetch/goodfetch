//! The Rust install docs (story 11-280; ADRs 0094 and 0124): the crate's
//! README and the docs' Install page, `docs/install.md`, each list the
//! tools a build from source needs, which `source_build` removes one at a
//! time from a clean container, with the Debian line that installs exactly
//! the clean container's packages, and each says that `cargo install`
//! builds an unsigned executable from source and gives the way to the
//! release's signed archive: the crate's `cargo binstall` metadata and the
//! archive's attestation on its GitHub Release.

use std::collections::BTreeSet;

use rstest::rstest;

const README: &str = include_str!("../../README.md");
const PAGE: &str = include_str!("../../../../docs/install.md");
const MANIFEST: &str = include_str!("../../Cargo.toml");
const WORKSPACE_MANIFEST: &str = include_str!("../../../../Cargo.toml");
pub(crate) const CONTAINERFILE: &str = include_str!("../../../../ci/source-build/Containerfile");

/// A tool a build from source needs: its name as the docs list it, the
/// Debian package their `apt install` line names for it, and the `dpkg`
/// package pattern that removes it from the clean container (a
/// metapackage's removal would leave the tool there).
pub(crate) struct Prerequisite {
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")),
        expect(
            dead_code,
            reason = "only `source_build` names a removed tool, on Linux x86-64 glibc"
        )
    )]
    pub(crate) name: &'static str,
    pub(crate) package: &'static str,
    #[cfg_attr(
        not(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")),
        expect(
            dead_code,
            reason = "only `source_build` removes a tool, on Linux x86-64 glibc"
        )
    )]
    pub(crate) installed_as: &'static str,
}

/// Every tool a build from source needs, matching `ci/source-build/Containerfile`.
pub(crate) const PREREQUISITES: [Prerequisite; 5] = [
    Prerequisite {
        name: "CMake",
        package: "cmake",
        installed_as: "cmake",
    },
    Prerequisite {
        name: "make",
        package: "make",
        installed_as: "make",
    },
    Prerequisite {
        name: "a C and C++ compiler",
        package: "g++",
        installed_as: "g++*",
    },
    Prerequisite {
        name: "libclang",
        package: "libclang-dev",
        installed_as: "libclang*",
    },
    Prerequisite {
        name: "git",
        package: "git",
        installed_as: "git",
    },
];

/// A document verified for install commands and prerequisite packages.
struct Doc {
    name: &'static str,
    text: &'static str,
}

const README_DOC: Doc = Doc {
    name: "README.md",
    text: README,
};

const PAGE_DOC: Doc = Doc {
    name: "docs/install.md",
    text: PAGE,
};

/// The lines of every fenced `sh` block in `text`.
fn shell_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        match (inside, line.trim()) {
            (false, "```sh") => inside = true,
            (true, "```") => inside = false,
            (true, _) => lines.push(line.trim()),
            (false, _) => {}
        }
    }
    lines
}

/// The packages the clean container's `apt-get install` installs.
fn container_packages() -> BTreeSet<&'static str> {
    let line = CONTAINERFILE
        .lines()
        .find_map(|line| line.split_once("apt-get install -y --no-install-recommends "))
        .expect("the Containerfile installs its packages with apt-get")
        .1;
    line.trim_end_matches('\\').split_whitespace().collect()
}

fn manifest(text: &str) -> toml::Table {
    text.parse().expect("the manifest is TOML")
}

/// The docs' Debian `apt install` command installs the exact package set
/// `ci/source-build/Containerfile` installs and `source_build` removes one by
/// one.
///
/// Covers: story:11-280
#[rstest]
#[case::readme(README_DOC)]
#[case::page(PAGE_DOC)]
fn the_docs_list_the_tools_a_build_from_source_needs_and_the_line_that_installs_them(
    #[case] doc: Doc,
) {
    let expected: BTreeSet<&str> = PREREQUISITES.iter().map(|tool| tool.package).collect();
    assert_eq!(container_packages(), expected);

    let apt_lines: Vec<&str> = shell_lines(doc.text)
        .into_iter()
        .filter_map(|line| line.strip_prefix("apt install "))
        .collect();
    assert_eq!(
        apt_lines.len(),
        1,
        "{} must document exactly one `apt install` line",
        doc.name
    );
    let documented: BTreeSet<&str> = apt_lines[0].split_whitespace().collect();
    assert_eq!(documented, expected, "{}", doc.name);
}

/// The docs give the exact source-build command (matching the executable's
/// `required-features`), `cargo binstall` (matching the crate's `binstall`
/// metadata), and the `gh release download` + `gh attestation verify` commands
/// for the signed release archive.
///
/// Covers: story:11-280
#[rstest]
#[case::readme(README_DOC)]
#[case::page(PAGE_DOC)]
fn the_docs_say_the_source_build_is_unsigned_and_give_the_signed_archive_s_way(#[case] doc: Doc) {
    let crate_manifest = manifest(MANIFEST);
    let name = crate_manifest["package"]["name"]
        .as_str()
        .expect("the crate has a name");
    let bin = crate_manifest["bin"]
        .as_array()
        .and_then(|bins| bins.iter().find(|bin| bin["name"].as_str() == Some(name)))
        .expect("the crate has its executable");
    let features: Vec<&str> = bin["required-features"]
        .as_array()
        .expect("the executable requires features")
        .iter()
        .filter_map(toml::Value::as_str)
        .collect();
    let binstall = crate_manifest["package"]["metadata"]["binstall"]["pkg-url"]
        .as_str()
        .expect("the crate has `cargo binstall` metadata");
    let repository = manifest(WORKSPACE_MANIFEST)["workspace"]["package"]["repository"]
        .as_str()
        .expect("the workspace names its repository")
        .trim_start_matches("https://github.com/")
        .to_owned();
    let archive = binstall
        .rsplit('/')
        .next()
        .expect("the URL names a file")
        .replace("{ name }", name)
        .replace("{ target }", "<target>");
    assert_eq!(
        binstall, "{ repo }/releases/download/v{ version }/{ name }-{ target }.tar.xz",
        "the docs' download line follows this URL",
    );

    let commands = shell_lines(doc.text);
    let expected_commands = [
        format!(
            "cargo install {name} --locked --features {}",
            features.join(",")
        ),
        format!("cargo binstall {name}"),
        format!("gh release download v<version> --repo {repository} --pattern '{archive}'"),
        format!("gh attestation verify {archive} --repo {repository}"),
    ];
    for expected in &expected_commands {
        assert!(
            commands.iter().any(|line| *line == expected),
            "{} is missing command {expected:?} in its `sh` blocks (found {commands:?})",
            doc.name,
        );
    }
}
