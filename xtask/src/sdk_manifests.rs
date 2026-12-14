//! `xtask sdk-manifests`, in the Quick suite: every member an SDK's manifest
//! lists serves a catalog operation (or, when explicitly bound by
//! `sdks/doc-obligations.toml`, `entry = "none"`), and never one only a person
//! may call (`reach = "person_only"`, ADR 0041), such as `usage.raise`: no SDK
//! member raises a Limit (ADR 0080). It also fails on:
//!
//! - two members of one receiver listed for the same entry;
//! - a listed member with no entry not spelled from the words and form its line
//!   declares, by its language's rule for a catalog name;
//! - a line naming a member the generator writes on that receiver for that
//!   entry, which is generated instead.
//!
//! Non-operation language plumbing (helpers, types, constructors, base-class
//! methods) does not require `entry = "none"` manifest lines, and cross-language
//! per-receiver parity is not enforced on hand-written members; catalog-operation
//! parity across Rust, TypeScript, and Python is enforced by `xtask sdk-exports`.
//! `xtask sdk-exports` verifies that every listed line names a real hand-written
//! export ([`exports`]), that each listed catalog-operation member carries its
//! entry's doc text and `experimental`/`deprecated` markers, that no public
//! export leaks `_meta`, that `sdks/doc-obligations.toml` holds, and that every
//! catalog operation reaches a public member of every SDK or an `[[unreached]]`
//! line says why it does not.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context as _, Result};
use goodfetch_protocol::catalog::Reach;
use serde::Deserialize;

use crate::check::Finding;
use crate::codegen;
use crate::tree::CATALOG;

pub(crate) mod exports;

/// Each SDK's manifest and its language; an SDK that lists its hand-written
/// members adds its own here.
const MANIFESTS: [(&str, Language); 5] = [
    ("sdks/typescript/manifest.toml", Language::TypeScript),
    (
        "crates/goodfetch-collie-client/manifest.toml",
        Language::Rust,
    ),
    ("crates/goodfetch-collie/manifest.toml", Language::Rust),
    (
        "crates/foxhound/goodfetch-foxhound/manifest.toml",
        Language::Rust,
    ),
    ("sdks/python/manifest.toml", Language::Python),
];
/// The `entry` of a member that serves no catalog entry, with its reason.
const NO_ENTRY: &str = "none";
/// The forms a manifest line declares, as `sdks/typescript/manifest.toml`'s
/// header describes them.
const FORMS: [&str; 7] = [
    "opener",
    "round_trip",
    "read",
    "closer",
    "runtime",
    "type",
    "constant",
];
/// The form spelled as a type or class name.
const TYPE: &str = "type";
/// The form spelled in capitals, its words joined by `_`.
const CONSTANT: &str = "constant";
/// The prefix of a Rust receiver's blocking twin (ADR 0081).
const BLOCKING: &str = "blocking::";
/// The prefix of a Python receiver's async twin (ADR 0081).
const ASYNC: &str = "Async";
/// The prefix of a Python package's import name.
const PYTHON_PREFIX: &str = "goodfetch_";
/// The receiver of a member at a TypeScript module's top level; a Rust
/// crate's root is `(crate)`, which the Rust exports reader writes.
const MODULE: &str = "(module)";
const CRATE: &str = "(crate)";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Language {
    TypeScript,
    Rust,
    Python,
}

impl Language {
    fn name(self) -> &'static str {
        match self {
            Self::TypeScript => "TypeScript",
            Self::Rust => "Rust",
            Self::Python => "Python",
        }
    }
}

#[derive(Deserialize)]
struct Catalog {
    operations: Vec<Operation>,
    #[serde(default)]
    settings: Vec<Setting>,
}

/// A setting of the catalog, whose description the generator copies into
/// each SDK's settings type.
#[derive(Deserialize)]
struct Setting {
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct Operation {
    name: String,
    #[serde(default)]
    reach: Option<String>,
    /// Its doc text, which each member serving it carries.
    #[serde(default)]
    description: String,
    /// `experimental` or `stable`.
    #[serde(default)]
    stability: Option<String>,
    /// Its deprecation, `null` when it is not deprecated.
    #[serde(default)]
    deprecated: Option<serde_json::Value>,
}

impl Operation {
    fn person_only(&self) -> bool {
        self.reach.as_deref() == Some(Reach::PersonOnly.as_str())
    }
}

/// The catalog, read from `root`.
fn catalog(root: &Path) -> Result<Catalog> {
    let path = root.join(CATALOG);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(rename = "member", default)]
    members: Vec<Member>,
    /// The entries no member of the SDK's language serves yet.
    #[serde(default)]
    unreached: Vec<Unreached>,
}

/// An `[[unreached]]` line: entries no public member of the language's SDK
/// serves, and why.
#[derive(Deserialize)]
struct Unreached {
    entries: Vec<String>,
    #[expect(
        dead_code,
        reason = "required, so a line without its reason fails to parse; no check reads it"
    )]
    reason: String,
}

/// The catalog entry or entries a manifest member serves: `"none"`, a single
/// operation name, or a list of operation names (such as `run.effect`, which
/// serves `effect.open` and `effect.close`, ADR 0106).
#[derive(Deserialize)]
#[serde(untagged)]
enum MemberEntry {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Member {
    /// The npm package, or the crate as `crate`.
    #[serde(alias = "crate")]
    package: String,
    receiver: String,
    #[serde(rename = "member")]
    name: String,
    entry: MemberEntry,
    words: Vec<String>,
    form: String,
}

impl Member {
    /// Whether this member declares `entry = "none"`.
    fn is_no_entry(&self) -> bool {
        matches!(&self.entry, MemberEntry::One(entry) if entry == NO_ENTRY)
    }

    /// The catalog entries this member serves; empty when `entry = "none"`.
    fn entries(&self) -> &[String] {
        match &self.entry {
            MemberEntry::One(entry) if entry == NO_ENTRY => &[],
            MemberEntry::One(entry) => std::slice::from_ref(entry),
            MemberEntry::Many(entries) => entries.as_slice(),
        }
    }

    /// Its words joined as a catalog name's, `start_crawl`.
    fn joined(&self) -> String {
        self.words.join("_")
    }

    /// Its package and receiver as every SDK names them, the line being
    /// `language`'s: `collie-client` for `@goodfetch/collie-client`,
    /// `goodfetch-collie-client` and `goodfetch_collie_client`, and
    /// `collie/testing` for `goodfetch_collie.testing`; `Run` for Rust's
    /// `blocking::Run` and Python's `AsyncRun` (ADR 0081).
    fn shared_receiver(&self, language: Language) -> (String, &str) {
        let package = match language {
            Language::Python => {
                let module = self
                    .package
                    .strip_prefix(PYTHON_PREFIX)
                    .unwrap_or(&self.package);
                let mut path = module.split('.');
                let first = path.next().unwrap_or_default().replace('_', "-");
                std::iter::once(first)
                    .chain(path.map(str::to_owned))
                    .collect::<Vec<_>>()
                    .join("/")
            }
            Language::TypeScript | Language::Rust => self
                .package
                .strip_prefix("@goodfetch/")
                .or_else(|| self.package.strip_prefix("goodfetch-"))
                .unwrap_or(&self.package)
                .to_owned(),
        };
        let receiver = match language {
            Language::Rust => self.receiver.strip_prefix(BLOCKING),
            Language::Python => self
                .receiver
                .strip_prefix(ASYNC)
                .filter(|name| name.starts_with(|first: char| first.is_ascii_uppercase())),
            Language::TypeScript => None,
        }
        .unwrap_or(&self.receiver);
        let receiver = if receiver == CRATE { MODULE } else { receiver };
        (package, receiver)
    }
}

struct Listed {
    path: &'static str,
    language: Language,
    members: Vec<Member>,
}

/// The manifest at `manifest`, relative to `root`.
fn read(root: &Path, manifest: &str) -> Result<Manifest> {
    let path = root.join(manifest);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn subject(path: &str, member: &Member) -> String {
    format!("{path} {}.{}", member.receiver, member.name)
}

/// How `language` spells `member` from its words and form, or `None` when
/// the language cannot spell them.
fn spelling(language: Language, member: &Member) -> Option<String> {
    let words = member.joined();
    if member.form == CONSTANT {
        return Some(words.to_uppercase());
    }
    match (language, member.form == TYPE) {
        (Language::TypeScript | Language::Python, true) => Some(codegen::pascal(&words)),
        (Language::TypeScript, false) => Some(codegen::camel(&words)),
        (Language::Rust, true) => codegen::rust_type(&words),
        (Language::Rust, false) => codegen::rust_snake(&words),
        (Language::Python, false) => Some(codegen::snake(&words)),
    }
}

/// Whether `member`, which serves no entry, is spelled from its words:
/// TypeScript's constructor from its receiver's, as `new Crawl(…)` is, its
/// disposal from `close`, as ADR 0078's scoped form is, and another
/// well-known symbol's member from that symbol's words, as
/// `[Symbol.asyncIterator]` is from `async iterator`.
fn spelled(language: Language, member: &Member) -> bool {
    match (language, member.name.as_str()) {
        (Language::TypeScript, "constructor") => {
            codegen::pascal(&member.joined()) == member.receiver
        }
        (Language::TypeScript, "[Symbol.asyncDispose]" | "[Symbol.dispose]") => {
            member.words == ["close"]
        }
        (Language::TypeScript, name) if name.starts_with("[Symbol.") => {
            name == format!("[Symbol.{}]", codegen::camel(&member.joined()))
        }
        _ => spelling(language, member).as_deref() == Some(member.name.as_str()),
    }
}

/// The member a generator writes, as `language` spells it.
fn generated_name(language: Language, words: &str) -> Option<String> {
    match language {
        Language::TypeScript => Some(codegen::camel(words)),
        Language::Rust => codegen::rust_snake(words),
        Language::Python => Some(codegen::snake(words)),
    }
}

pub(crate) fn check(root: &Path) -> Result<Vec<Finding>> {
    let catalog = catalog(root)?;
    let reach: BTreeMap<&str, Option<&str>> = catalog
        .operations
        .iter()
        .map(|operation| (operation.name.as_str(), operation.reach.as_deref()))
        .collect();
    let generated = codegen::handle_members(root)?;
    let mut listed = Vec::new();
    for (manifest, language) in MANIFESTS {
        listed.push(Listed {
            path: manifest,
            language,
            members: read(root, manifest)?.members,
        });
    }
    let mut findings = Vec::new();
    for manifest in &listed {
        check_entries(manifest, &reach, &generated, &mut findings);
    }
    Ok(findings)
}

/// The checks of one manifest's own lines: each entry, each spelling and
/// each receiver's entries.
fn check_entries(
    manifest: &Listed,
    reach: &BTreeMap<&str, Option<&str>>,
    generated: &[codegen::HandleMember],
    findings: &mut Vec<Finding>,
) {
    let mut served: BTreeSet<(&str, &str, &str)> = BTreeSet::new();
    for member in &manifest.members {
        let subject = subject(manifest.path, member);
        if !FORMS.contains(&member.form.as_str()) {
            findings.push(Finding::new(
                "unknown-form",
                subject,
                format!(
                    "`{}` is no form; a line declares one of {}",
                    member.form,
                    FORMS.join(", ")
                ),
            ));
            continue;
        }
        if member.is_no_entry() {
            if !spelled(manifest.language, member) {
                findings.push(Finding::new(
                    "misspelled",
                    subject,
                    format!(
                        "its words {:?} and form `{}` spell `{}` (ADR 0099)",
                        member.words,
                        member.form,
                        spelling(manifest.language, member).unwrap_or_default()
                    ),
                ));
            }
            continue;
        }
        let entries = member.entries();
        if entries.is_empty() {
            findings.push(Finding::new(
                "unknown-entry",
                subject,
                "`entry = []` names no operation; use `entry = \"none\"` when the member serves none"
                    .to_owned(),
            ));
            continue;
        }
        let (_, receiver) = member.shared_receiver(manifest.language);
        for entry in entries {
            match reach.get(entry.as_str()) {
                None => findings.push(Finding::new(
                    "unknown-entry",
                    subject.clone(),
                    format!("`{entry}` is no operation of the catalog"),
                )),
                Some(Some(reach)) if *reach == Reach::PersonOnly.as_str() => {
                    findings.push(Finding::new(
                        "person-only",
                        subject.clone(),
                        format!(
                            "`{entry}` is only a person's to call (ADR 0041); no SDK member serves it"
                        ),
                    ));
                }
                Some(_) => {}
            }
            if !served.insert((&member.package, &member.receiver, entry.as_str())) {
                findings.push(Finding::new(
                    "duplicate-entry",
                    subject.clone(),
                    format!(
                        "`{}` already lists a member for `{entry}`; a receiver has one member per entry (ADR 0099)",
                        member.receiver
                    ),
                ));
            }
            let written = generated.iter().any(|written| {
                written.receiver == receiver
                    && written.entry == *entry
                    && generated_name(manifest.language, &written.words).as_deref()
                        == Some(member.name.as_str())
            });
            if written {
                findings.push(Finding::new(
                    "generated",
                    subject.clone(),
                    format!(
                        "the generator writes `{}` on `{receiver}` for `{entry}`; remove the hand-written member and its line (ADR 0099)",
                        member.name
                    ),
                ));
            }
        }
    }
}
