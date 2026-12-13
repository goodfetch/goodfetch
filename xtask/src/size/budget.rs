//! Each Product's and Kennel's Size budget as constants: the ceilings and the
//! increase thresholds of ADR 0057 (Foxhound's), ADR 0087 (Collie's), ADR 0141
//! (Kennel's <= 6 MB stripped LTO binary), and Spec #4669 (Kennel `.zip`,
//! OCI image tags, and Goodfetch Chromium release archive hard ceilings).
//! Only the owner moves a ceiling, by changing the ADR or spec that sets it.

use std::fmt;

use anyhow::{Result, bail};
use goodfetch_protocol::catalog::Product;
use serde::{Deserialize, Serialize};

/// What a measured artifact belongs to: one of the two Products or Kennel
/// (ADR 0141, published apart from the Products).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Subject {
    Collie,
    Foxhound,
    Kennel,
}

impl Subject {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Collie => "collie",
            Self::Foxhound => "foxhound",
            Self::Kennel => "kennel",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Collie => "Collie",
            Self::Foxhound => "Foxhound",
            Self::Kennel => "Kennel",
        }
    }

    pub(crate) fn product(self) -> Option<Product> {
        match self {
            Self::Collie => Some(Product::Collie),
            Self::Foxhound => Some(Product::Foxhound),
            Self::Kennel => None,
        }
    }
}

impl From<Product> for Subject {
    fn from(product: Product) -> Self {
        match product {
            Product::Collie => Self::Collie,
            Product::Foxhound => Self::Foxhound,
        }
    }
}

/// One of the five OCI container image tags published by `packaging/oci/Containerfile`
/// (ADR 0049, Spec #4669). `latest` aliases `default`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OciTag {
    Slim,
    Default,
    Full,
    Node,
    Python,
}

impl OciTag {
    /// Parses the OCI tag from an artifact name such as `collie-slim`,
    /// `foxhound-default`, `foxhound-latest`, `collie:python`, or bare `full`.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        let candidate = name
            .rsplit_once(['-', ':'])
            .map_or(name, |(_, suffix)| suffix);
        match candidate {
            "slim" => Some(Self::Slim),
            "default" | "latest" => Some(Self::Default),
            "full" => Some(Self::Full),
            "node" => Some(Self::Node),
            "python" => Some(Self::Python),
            _ => None,
        }
    }

    pub(crate) fn ceiling(self) -> Bytes {
        match self {
            Self::Slim => OCI_SLIM_CEILING,
            Self::Default => OCI_DEFAULT_CEILING,
            Self::Full => OCI_FULL_CEILING,
            Self::Node => OCI_NODE_CEILING,
            Self::Python => OCI_PYTHON_CEILING,
        }
    }
}

/// A size in bytes. The ADRs' "MB" is 1,000,000 bytes and "MiB" 1,048,576.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Bytes(pub(crate) u64);

const MB: u64 = 1_000_000;
const MIB: u64 = 1_048_576;

/// ADRs 0057 and 0087: +1 MB per compressed release file, for both Products.
const COMPRESSED_INCREASE: Bytes = Bytes(MB);
/// ADRs 0057 and 0087: +3 MB compressed per OCI image tag, for both Products.
const OCI_IMAGE_INCREASE: Bytes = Bytes(3 * MB);
/// ADRs 0057 and 0087: 8 MiB per published crate's tarball, 2 MiB under
/// crates.io's limit.
const CRATE_CEILING: Bytes = Bytes(8 * MIB);
/// ADR 0057: Foxhound's compressed release file per platform.
const FOXHOUND_COMPRESSED_CEILING: Bytes = Bytes(60 * MB);
/// ADR 0057: Foxhound's raw executable per platform.
const FOXHOUND_EXECUTABLE_CEILING: Bytes = Bytes(160 * MB);
/// ADR 0087: Collie's compressed release file per platform.
const COLLIE_COMPRESSED_CEILING: Bytes = Bytes(50 * MB);
/// ADR 0087: Collie's raw executable per platform.
const COLLIE_EXECUTABLE_CEILING: Bytes = Bytes(120 * MB);
/// ADR 0141 & Spec #4669: stripped LTO `goodfetch-kennel` executable (`<= 6 MB`).
const KENNEL_EXECUTABLE_CEILING: Bytes = Bytes(6 * MB);
/// Spec #4669: compressed `goodfetch-kennel-<version>-<target>.zip` macOS `.app` release archive.
const KENNEL_ARCHIVE_CEILING: Bytes = Bytes(4 * MB);
/// Spec #4669: compressed OCI `slim` tag (`debian:trixie-slim` + Clean-up rules + Product executable).
const OCI_SLIM_CEILING: Bytes = Bytes(150 * MB);
/// Spec #4669: compressed OCI `default` (and `latest`) tag (`slim` + browser libs + default browsers).
const OCI_DEFAULT_CEILING: Bytes = Bytes(600 * MB);
/// Spec #4669: compressed OCI `node` tag (`default` + Node.js runtime + npm + Product Node SDK).
const OCI_NODE_CEILING: Bytes = Bytes(700 * MB);
/// Spec #4669: compressed OCI `python` tag (`default` + Python 3 runtime + pip + Product Python SDK).
const OCI_PYTHON_CEILING: Bytes = Bytes(700 * MB);
/// Spec #4669: compressed OCI `full` tag (`default` + Camoufox + Firefox + WebKit).
const OCI_FULL_CEILING: Bytes = Bytes(1_100 * MB);
/// Spec #4669: compressed Goodfetch Chromium release bundle archive (`goodfetch-chromium-<target>.tar.xz`).
const BROWSER_ARCHIVE_CEILING: Bytes = Bytes(250 * MB);

/// What a built file is, which decides the rule it is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Kind {
    /// A compressed release file: an npm platform package.
    NpmPackage,
    /// A compressed release file: a wheel.
    Wheel,
    /// A compressed release file: a GitHub Release archive (including Kennel `.zip`).
    ReleaseArchive,
    /// The raw executable.
    Executable,
    /// A published crate's `.crate` tarball, which has no target.
    Crate,
    /// An OCI image tag, measured as the compressed sizes its manifest lists.
    OciImage,
    /// A Goodfetch Chromium release bundle archive (ADR 0074, ADR 0097, Spec #4669).
    BrowserArchive,
}

/// What a file is held to in one mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    /// Growth over `main`'s figure that trips the increase check.
    Increase(Bytes),
    /// The largest size the file may reach.
    Ceiling(Bytes),
    /// Measured and reported only.
    None,
}

/// What each file is held to in the increase check: a compressed release
/// file and an OCI image tag to their threshold over `main`, a crate tarball
/// to its ceiling, which has no threshold (ADR 0057).
pub(crate) fn increase(kind: Kind) -> Limit {
    match kind {
        Kind::NpmPackage | Kind::Wheel | Kind::ReleaseArchive => {
            Limit::Increase(COMPRESSED_INCREASE)
        }
        Kind::OciImage => Limit::Increase(OCI_IMAGE_INCREASE),
        Kind::Crate => Limit::Ceiling(CRATE_CEILING),
        Kind::Executable | Kind::BrowserArchive => Limit::None,
    }
}

/// The ceiling of each file on its release-profile build.
/// Fails closed if an OCI image tag cannot be identified or an invalid Kennel package kind is passed.
pub(crate) fn ceiling(subject: Subject, kind: Kind, name: &str) -> Result<Limit> {
    match (kind, subject) {
        (Kind::NpmPackage | Kind::Wheel | Kind::ReleaseArchive, Subject::Collie) => {
            Ok(Limit::Ceiling(COLLIE_COMPRESSED_CEILING))
        }
        (Kind::NpmPackage | Kind::Wheel | Kind::ReleaseArchive, Subject::Foxhound) => {
            Ok(Limit::Ceiling(FOXHOUND_COMPRESSED_CEILING))
        }
        (Kind::ReleaseArchive, Subject::Kennel) => Ok(Limit::Ceiling(KENNEL_ARCHIVE_CEILING)),
        (Kind::NpmPackage | Kind::Wheel, Subject::Kennel) => {
            bail!("kennel does not publish npm packages or Python wheels (`{name}`)")
        }
        (Kind::Executable, Subject::Collie) => Ok(Limit::Ceiling(COLLIE_EXECUTABLE_CEILING)),
        (Kind::Executable, Subject::Foxhound) => Ok(Limit::Ceiling(FOXHOUND_EXECUTABLE_CEILING)),
        (Kind::Executable, Subject::Kennel) => Ok(Limit::Ceiling(KENNEL_EXECUTABLE_CEILING)),
        (Kind::Crate, _) => Ok(Limit::Ceiling(CRATE_CEILING)),
        (Kind::OciImage, _) => {
            let Some(tag) = OciTag::from_name(name) else {
                bail!(
                    "unknown OCI image tag `{name}`; expected one of slim, default (or latest), full, node, python"
                );
            };
            Ok(Limit::Ceiling(tag.ceiling()))
        }
        (Kind::BrowserArchive, _) => Ok(Limit::Ceiling(BROWSER_ARCHIVE_CEILING)),
    }
}

impl Bytes {
    /// In MB with two decimals, rounded to the nearest hundredth.
    pub(crate) fn megabytes(self) -> String {
        let hundredths = (self.0 + MB / 200) / (MB / 100);
        format!("{}.{:02} MB", hundredths / 100, hundredths % 100)
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Increase(bytes) => write!(formatter, "+{}", whole(*bytes)),
            Self::Ceiling(bytes) => formatter.write_str(&whole(*bytes)),
            Self::None => formatter.write_str("—"),
        }
    }
}

/// A limit as the ADRs write it: whole MiB or MB.
fn whole(bytes: Bytes) -> String {
    if bytes.0.is_multiple_of(MIB) {
        format!("{} MiB", bytes.0 / MIB)
    } else if bytes.0.is_multiple_of(MB) {
        format!("{} MB", bytes.0 / MB)
    } else {
        bytes.megabytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_tag_parses_all_five_tags_and_rejects_unknown() {
        assert_eq!(OciTag::from_name("collie-slim"), Some(OciTag::Slim));
        assert_eq!(OciTag::from_name("foxhound-default"), Some(OciTag::Default));
        assert_eq!(OciTag::from_name("foxhound-latest"), Some(OciTag::Default));
        assert_eq!(OciTag::from_name("collie-full"), Some(OciTag::Full));
        assert_eq!(OciTag::from_name("foxhound-node"), Some(OciTag::Node));
        assert_eq!(OciTag::from_name("collie:python"), Some(OciTag::Python));
        assert_eq!(OciTag::from_name("slim"), Some(OciTag::Slim));
        assert_eq!(OciTag::from_name("foxhound-unknown"), None);
    }

    #[test]
    fn ceilings_match_kennel_oci_and_chromium_contracts() {
        assert_eq!(
            ceiling(Subject::Kennel, Kind::Executable, "goodfetch-kennel").unwrap(),
            Limit::Ceiling(Bytes(6 * MB))
        );
        assert_eq!(
            ceiling(
                Subject::Kennel,
                Kind::ReleaseArchive,
                "goodfetch-kennel-0.1.0-aarch64-apple-darwin.zip"
            )
            .unwrap(),
            Limit::Ceiling(Bytes(4 * MB))
        );
        assert_eq!(
            ceiling(
                Subject::Collie,
                Kind::BrowserArchive,
                "goodfetch-chromium-linux-x64.tar.xz"
            )
            .unwrap(),
            Limit::Ceiling(Bytes(250 * MB))
        );
        assert!(ceiling(Subject::Collie, Kind::OciImage, "collie-mystery").is_err());
    }
}
