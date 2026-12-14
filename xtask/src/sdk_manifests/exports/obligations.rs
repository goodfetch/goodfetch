//! The doc obligations (ADRs 0117, 0119, 0121): the rules users missed,
//! each listed once in [`OBLIGATIONS`] with the texts that state it. An
//! obligation's text is in each text it binds, however that text wraps its
//! lines, and at its start when it `opens` it:
//! - `members`: hand-written members across SDKs, each with the doc text
//!   [`super::exports`] reads: selectors with `entry` choose manifest members
//!   serving that catalog operation, while non-operation selectors (`entry`
//!   omitted) match hand-written public exports directly by normalized receiver
//!   and member name across every SDK exporting that receiver;
//! - `operations` and `settings`: the catalog's description, which the
//!   generator copies into every SDK's doc text and an MCP tool's
//!   description (ADR 0038);
//! - `schemas`: a protocol type's description in the JSON Schema bundle,
//!   which the generator copies the same way;
//! - `pages`: a docs page.
//!
//! A `pending` obligation names operations and settings that do not exist
//! yet, and fails once one does, so that it binds it from then on. Each
//! obligation's text, each text it binds and each operation's description
//! is English only (ADR 0073), and an operation's description holds at most
//! 2,048 characters.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::{Exported, LANGUAGES, flattened, listed_export};
use crate::check::Finding;
use crate::codegen;
use crate::sdk_manifests::{Catalog, Language, Member, shared_receiver};
use crate::tree::{BUNDLE, CATALOG};

/// Where the obligations are listed.
const OBLIGATIONS: &str = "sdks/doc-obligations.toml";
/// The most characters an operation's description holds, so that an MCP
/// tool's description, which copies it, stays whole in every client.
const LONGEST: usize = 2_048;

/// The members one SDK's manifest lists, and what its packages export.
pub(super) struct Sdk<'a> {
    pub(super) manifest: &'a str,
    pub(super) language: Language,
    pub(super) members: &'a [Member],
    pub(super) exported: &'a [Exported],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Obligations {
    #[serde(rename = "obligation")]
    obligations: Vec<Obligation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Obligation {
    text: String,
    /// Whether each text it binds starts with it.
    #[serde(default)]
    opens: bool,
    #[serde(default)]
    members: Vec<Selector>,
    #[serde(default)]
    operations: Vec<String>,
    #[serde(default)]
    settings: Vec<String>,
    #[serde(default)]
    schemas: Vec<String>,
    #[serde(default)]
    pages: Vec<String>,
    /// Why the operations and settings it names do not exist yet.
    #[serde(default)]
    pending: Option<String>,
}

/// The manifest lines an obligation binds: each that matches every field
/// given.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selector {
    entry: Option<String>,
    /// As every SDK names it: `Run` for Rust's `blocking::Run` and Python's
    /// `AsyncRun`.
    receiver: Option<String>,
    /// Its words joined by `_`, `aria_snapshot` for TypeScript's
    /// `ariaSnapshot`.
    member: Option<String>,
}

impl Selector {
    fn chooses(&self, language: Language, member: &Member) -> bool {
        let receiver = member.shared_receiver(language);
        self.entry
            .as_deref()
            .is_none_or(|entry| member.entries().iter().any(|e| e == entry))
            && self.receiver.as_deref().is_none_or(|name| name == receiver)
            && self
                .member
                .as_deref()
                .is_none_or(|name| name == member.joined())
    }

    fn chooses_export(&self, language: Language, found: &Exported) -> bool {
        let receiver = shared_receiver(language, &found.receiver);
        self.receiver.as_deref().is_none_or(|name| name == receiver)
            && self
                .member
                .as_deref()
                .is_none_or(|name| matches_member_name(language, &found.member, name))
    }
}

/// Whether `exported`, a hand-written public member name in `language`, spells
/// the canonical `snake_case` `canonical` words joined by `_` under ADR 0099.
fn matches_member_name(language: Language, exported: &str, canonical: &str) -> bool {
    if exported == canonical.to_uppercase() {
        return true;
    }
    match language {
        Language::TypeScript => {
            exported == codegen::camel(canonical) || exported == codegen::pascal(canonical)
        }
        Language::Rust => {
            codegen::rust_snake(canonical).as_deref() == Some(exported)
                || codegen::rust_type(canonical).as_deref() == Some(exported)
        }
        Language::Python => {
            exported == codegen::snake(canonical) || exported == codegen::pascal(canonical)
        }
    }
}

/// Whether `sdk` publicly exports any member on `receiver` (normalized across
/// `blocking::` and `Async` twins).
fn exports_receiver(sdk: &Sdk<'_>, receiver: &str) -> bool {
    sdk.exported
        .iter()
        .any(|found| !found.library && shared_receiver(sdk.language, &found.receiver) == receiver)
}

impl fmt::Display for Selector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if let Some(entry) = &self.entry {
            parts.push(format!("entry {entry}"));
        }
        match (&self.receiver, &self.member) {
            (Some(receiver), Some(member)) => parts.push(format!("{receiver}.{member}")),
            (Some(receiver), None) => parts.push(format!("{receiver}.*")),
            (None, Some(member)) => parts.push(format!("*.{member}")),
            (None, None) => {}
        }
        formatter.write_str(&parts.join(" "))
    }
}

pub(super) fn check(
    root: &Path,
    catalog: &Catalog,
    sdks: &[Sdk<'_>],
    findings: &mut Vec<Finding>,
) -> Result<()> {
    let obligations = read(root)?;
    let operations: BTreeMap<&str, &str> = catalog
        .operations
        .iter()
        .map(|operation| (operation.name.as_str(), operation.description.as_str()))
        .collect();
    let settings: BTreeMap<&str, &str> = catalog
        .settings
        .iter()
        .map(|setting| (setting.name.as_str(), setting.description.as_str()))
        .collect();
    let schemas = schemas(root)?;
    let schemas: BTreeMap<&str, &str> = schemas
        .iter()
        .map(|(name, description)| (name.as_str(), description.as_str()))
        .collect();
    let mut read_once = BTreeSet::new();
    for (index, obligation) in obligations.iter().enumerate() {
        let name = format!("obligation {}", index + 1);
        let text = flattened(&obligation.text);
        english(
            &format!("{OBLIGATIONS} {name}"),
            &text,
            &mut read_once,
            findings,
        );
        if obligation.pending.is_some() {
            pending(obligation, &text, &operations, &settings, findings);
            continue;
        }
        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        bind(
            &obligation.operations,
            &operations,
            CATALOG,
            &mut texts,
            &mut unbound,
        );
        bind(
            &obligation.settings,
            &settings,
            CATALOG,
            &mut texts,
            &mut unbound,
        );
        bind(
            &obligation.schemas,
            &schemas,
            BUNDLE,
            &mut texts,
            &mut unbound,
        );
        for page in &obligation.pages {
            match std::fs::read_to_string(root.join(page)) {
                Ok(doc) => texts.push((page.clone(), doc)),
                Err(error) if error.kind() == ErrorKind::NotFound => unbound.push(page.clone()),
                Err(error) => return Err(error).with_context(|| format!("reading {page}")),
            }
        }
        members(&obligation.members, sdks, &mut texts, &mut unbound);
        if texts.is_empty() && unbound.is_empty() {
            unbound.push(name);
        }
        for bound in unbound {
            findings.push(Finding::new(
                "unbound",
                format!("{OBLIGATIONS} {bound}"),
                format!(
                    "the obligation \"{text}\" binds `{bound}`, which does not exist; correct it, or make the obligation `pending` with its reason"
                ),
            ));
        }
        for (subject, doc) in texts {
            let doc = flattened(&doc);
            let (holds, how) = if obligation.opens {
                (doc.starts_with(&text), "does not open with")
            } else {
                (doc.contains(&text), "lacks")
            };
            if !holds {
                findings.push(Finding::new(
                    "missing-obligation",
                    subject.clone(),
                    format!("its doc {how} \"{text}\" ({OBLIGATIONS}; ADRs 0117, 0121)"),
                ));
            }
            english(&subject, &doc, &mut read_once, findings);
        }
    }
    descriptions(catalog, &mut read_once, findings);
    Ok(())
}

/// Fails each operation or setting a pending obligation names that exists
/// now.
fn pending(
    obligation: &Obligation,
    text: &str,
    operations: &BTreeMap<&str, &str>,
    settings: &BTreeMap<&str, &str>,
    findings: &mut Vec<Finding>,
) {
    let existing = obligation
        .operations
        .iter()
        .filter(|entry| operations.contains_key(entry.as_str()))
        .chain(
            obligation
                .settings
                .iter()
                .filter(|entry| settings.contains_key(entry.as_str())),
        );
    for entry in existing {
        findings.push(Finding::new(
            "pending-bound",
            format!("{OBLIGATIONS} {entry}"),
            format!(
                "`{entry}` exists now; remove the obligation's `pending`, so that it binds it, and give its description \"{text}\""
            ),
        ));
    }
}

/// The doc of each member a selector chooses, in every SDK, as a text to read,
/// or the selector as unbound when it chooses none (or misses an SDK exporting
/// its receiver).
fn members(
    selectors: &[Selector],
    sdks: &[Sdk<'_>],
    texts: &mut Vec<(String, String)>,
    unbound: &mut Vec<String>,
) {
    for selector in selectors {
        if selector.entry.is_none() {
            exported_members(selector, sdks, texts, unbound);
            continue;
        }
        let mut chosen = false;
        let mut languages = BTreeSet::new();
        for sdk in sdks {
            for member in sdk
                .members
                .iter()
                .filter(|member| selector.chooses(sdk.language, member))
            {
                chosen = true;
                languages.insert(sdk.language);
                if let Some(found) = listed_export(member, sdk.exported) {
                    texts.push((
                        crate::sdk_manifests::subject(sdk.manifest, member),
                        found.doc.clone(),
                    ));
                }
            }
        }
        if !chosen {
            unbound.push(selector.to_string());
        } else if selector.member.is_some() {
            for language in LANGUAGES {
                if sdks.iter().any(|sdk| sdk.language == language) && !languages.contains(&language)
                {
                    unbound.push(format!("{} {selector}", language.name()));
                }
            }
        }
    }
}

/// Binds a non-operation selector (`entry` omitted) directly against every
/// SDK's real hand-written exports, deduplicated by declaration `id` per SDK.
/// Every SDK exporting the selector's receiver must bind at least one matching
/// member.
fn exported_members(
    selector: &Selector,
    sdks: &[Sdk<'_>],
    texts: &mut Vec<(String, String)>,
    unbound: &mut Vec<String>,
) {
    let mut chosen = false;
    let mut missing_in_sdk = false;
    for sdk in sdks {
        let mut seen = BTreeSet::new();
        let mut sdk_chosen = false;
        for found in sdk.exported.iter().filter(|found| {
            !found.generated && !found.library && selector.chooses_export(sdk.language, found)
        }) {
            if !seen.insert(found.id.as_str()) {
                continue;
            }
            sdk_chosen = true;
            chosen = true;
            texts.push((
                format!("{} {}.{}", sdk.manifest, found.receiver, found.member),
                found.doc.clone(),
            ));
        }
        if !sdk_chosen
            && selector
                .receiver
                .as_deref()
                .is_some_and(|receiver| exports_receiver(sdk, receiver))
        {
            missing_in_sdk = true;
            unbound.push(format!("{} {selector}", sdk.manifest));
        }
    }
    if !chosen && !missing_in_sdk {
        unbound.push(selector.to_string());
    }
}

/// Fails each operation's description past [`LONGEST`] characters or
/// holding a letter English does not write.
fn descriptions(catalog: &Catalog, read_once: &mut BTreeSet<String>, findings: &mut Vec<Finding>) {
    for operation in &catalog.operations {
        let subject = format!("{CATALOG} {}", operation.name);
        let length = operation.description.chars().count();
        if length > LONGEST {
            findings.push(Finding::new(
                "too-long",
                subject.clone(),
                format!(
                    "its description has {length} characters, past the {LONGEST} an MCP tool's description holds; move a detail to the parameter or type it is about"
                ),
            ));
        }
        english(&subject, &operation.description, read_once, findings);
    }
}

/// Each of `names` in `known`, as a text to read, or as unbound.
fn bind(
    names: &[String],
    known: &BTreeMap<&str, &str>,
    file: &str,
    texts: &mut Vec<(String, String)>,
    unbound: &mut Vec<String>,
) {
    for name in names {
        match known.get(name.as_str()) {
            Some(description) => texts.push((format!("{file} {name}"), (*description).to_owned())),
            None => unbound.push(name.clone()),
        }
    }
}

/// Standard English loanwords carrying diacritics that remain valid in
/// English documentation (ADR 0073). Matched case-insensitively on full
/// alphabetic tokens so non-English prose (e.g. French `modèle`, `Arrête`,
/// `Démarre`, `à`) is still rejected.
const ENGLISH_LOANWORDS: &[&str] = &[
    "café",
    "cafés",
    "cliché",
    "clichés",
    "coöperate",
    "coöperation",
    "entrée",
    "entrées",
    "exposé",
    "exposés",
    "façade",
    "façades",
    "naïve",
    "naïvely",
    "naïveté",
    "reëntrant",
    "reëntry",
    "résumé",
    "résumés",
    "touché",
];

/// SI micro-prefix technical units (both Greek small mu U+03BC and micro sign
/// U+00B5) allowed in English technical prose. Non-alphabetic typographic and
/// math symbols (`–`, `—`, `×`, `≤`, `≥`) are already skipped by
/// `char::is_alphabetic`.
const TECHNICAL_UNITS: &[&str] = &[
    "μs", "µs", "μm", "µm", "μg", "µg", "μl", "µl", "μL", "µL", "μa", "µa", "μA", "µA", "μv", "µv",
    "μV", "µV", "μw", "µw", "μW", "µW", "μf", "µf", "μF", "µF", "μhz", "µhz", "μHz", "µHz", "μmol",
    "µmol",
];

fn is_allowed_non_ascii_word(word: &str) -> bool {
    if TECHNICAL_UNITS.contains(&word) {
        return true;
    }
    let lowered = word.to_lowercase();
    ENGLISH_LOANWORDS.contains(&lowered.as_str())
}

/// First non-ASCII alphabetic character in `text` that does not belong to an
/// allowed English loanword or SI technical unit.
fn first_non_english_letter(text: &str) -> Option<char> {
    for word in text.split(|c: char| !c.is_alphabetic()) {
        if word.is_empty() || word.is_ascii() || is_allowed_non_ascii_word(word) {
            continue;
        }
        if let Some(letter) = word.chars().find(|c| !c.is_ascii()) {
            return Some(letter);
        }
    }
    None
}

/// Fails `text` when it holds a letter English does not write, once for
/// each `subject`.
fn english(
    subject: &str,
    text: &str,
    read_once: &mut BTreeSet<String>,
    findings: &mut Vec<Finding>,
) {
    if !read_once.insert(subject.to_owned()) {
        return;
    }
    if let Some(letter) = first_non_english_letter(text) {
        findings.push(Finding::new(
            "not-english",
            subject,
            format!("it holds `{letter}`, a letter English does not write: V1's texts are in English (ADR 0073)"),
        ));
    }
}

/// The obligations, which each run of the check reads.
fn read(root: &Path) -> Result<Vec<Obligation>> {
    let path = root.join(OBLIGATIONS);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {OBLIGATIONS}"))?;
    let read: Obligations =
        toml::from_str(&text).with_context(|| format!("parsing {OBLIGATIONS}"))?;
    for obligation in &read.obligations {
        if obligation.members.iter().any(|selector| {
            selector.entry.is_none() && selector.receiver.is_none() && selector.member.is_none()
        }) {
            bail!(
                "{OBLIGATIONS}: the obligation \"{}\" chooses members by none of `entry`, `receiver` and `member`",
                obligation.text
            );
        }
        if obligation.pending.is_some()
            && !(obligation.members.is_empty()
                && obligation.schemas.is_empty()
                && obligation.pages.is_empty())
        {
            bail!(
                "{OBLIGATIONS}: the pending obligation \"{}\" names members, schemas or pages, which exist; a pending one names only operations and settings",
                obligation.text
            );
        }
    }
    Ok(read.obligations)
}

/// Each type's description in the JSON Schema bundle, by its name.
fn schemas(root: &Path) -> Result<BTreeMap<String, String>> {
    #[derive(Deserialize)]
    struct Bundle {
        #[serde(rename = "$defs", default)]
        defs: BTreeMap<String, serde_json::Value>,
    }
    let path = root.join(BUNDLE);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {BUNDLE}"))?;
    let bundle: Bundle =
        serde_json::from_str(&text).with_context(|| format!("parsing {BUNDLE}"))?;
    Ok(bundle
        .defs
        .into_iter()
        .map(|(name, schema)| {
            let description = schema
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            (name, description)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdk_manifests::{Member, MemberEntry};

    fn export(entry: &str, receiver: &str, member: &str, id: &str, doc: &str) -> Exported {
        Exported {
            entry: entry.to_owned(),
            receiver: receiver.to_owned(),
            member: member.to_owned(),
            id: id.to_owned(),
            generated: false,
            library: false,
            doc: doc.to_owned(),
            markers: Vec::new(),
        }
    }

    #[test]
    fn non_op_selector_reads_exported_docs_even_when_omitted_from_manifest() {
        const DOC: &str = "decoded with the response's own encoding (ADR 0119)";
        let ts_exported = vec![
            export(
                "@goodfetch/collie-client",
                "Response",
                "text",
                "ts:text",
                DOC,
            ),
            export("@goodfetch/collie", "Response", "text", "ts:text", DOC),
        ];
        let rust_exported = vec![
            export(
                "goodfetch-collie-client",
                "Response",
                "text",
                "rs:text",
                DOC,
            ),
            export(
                "goodfetch-collie-client",
                "blocking::Response",
                "text",
                "rs:blocking:text",
                "stripped doc",
            ),
        ];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "Response",
                "text",
                "py:text",
                "stripped doc",
            ),
            export(
                "goodfetch_collie",
                "AsyncResponse",
                "text",
                "py:async:text",
                DOC,
            ),
        ];
        let sdks = [
            Sdk {
                manifest: "sdks/typescript/manifest.toml",
                language: Language::TypeScript,
                members: &[],
                exported: &ts_exported,
            },
            Sdk {
                manifest: "crates/goodfetch-collie-client/manifest.toml",
                language: Language::Rust,
                members: &[],
                exported: &rust_exported,
            },
            Sdk {
                manifest: "sdks/python/manifest.toml",
                language: Language::Python,
                members: &[],
                exported: &py_exported,
            },
        ];
        let selector = Selector {
            entry: None,
            receiver: Some("Response".to_owned()),
            member: Some("text".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert!(unbound.is_empty(), "unexpected unbound: {unbound:?}");
        let expected: Vec<(String, String)> = [
            ("sdks/typescript/manifest.toml Response.text", DOC),
            (
                "crates/goodfetch-collie-client/manifest.toml Response.text",
                DOC,
            ),
            (
                "crates/goodfetch-collie-client/manifest.toml blocking::Response.text",
                "stripped doc",
            ),
            ("sdks/python/manifest.toml Response.text", "stripped doc"),
            ("sdks/python/manifest.toml AsyncResponse.text", DOC),
        ]
        .into_iter()
        .map(|(subject, doc)| (subject.to_owned(), doc.to_owned()))
        .collect();
        assert_eq!(texts, expected);
    }

    #[test]
    fn non_op_selector_fails_unbound_when_one_sdk_drops_member_from_exported_receiver() {
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Response",
            "text",
            "ts:Response.text",
            "decoded with the response's own encoding (ADR 0119)",
        )];
        let py_exported = vec![export(
            "goodfetch_collie",
            "Response",
            "status",
            "py:Response.status",
            "HTTP status.",
        )];
        let sdks = [
            Sdk {
                manifest: "sdks/typescript/manifest.toml",
                language: Language::TypeScript,
                members: &[],
                exported: &ts_exported,
            },
            Sdk {
                manifest: "sdks/python/manifest.toml",
                language: Language::Python,
                members: &[],
                exported: &py_exported,
            },
        ];
        let selector = Selector {
            entry: None,
            receiver: Some("Response".to_owned()),
            member: Some("text".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert_eq!(unbound, vec!["sdks/python/manifest.toml Response.text"]);
    }

    #[test]
    fn non_op_selector_matches_camel_and_snake_spellings_across_sdks() {
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Page",
            "waitForURL",
            "ts:Page.waitForURL",
            "waits",
        )];
        let py_exported = vec![export(
            "goodfetch_collie",
            "AsyncPage",
            "wait_for_url",
            "py:AsyncPage.wait_for_url",
            "waits",
        )];
        let sdks = [
            Sdk {
                manifest: "sdks/typescript/manifest.toml",
                language: Language::TypeScript,
                members: &[],
                exported: &ts_exported,
            },
            Sdk {
                manifest: "sdks/python/manifest.toml",
                language: Language::Python,
                members: &[],
                exported: &py_exported,
            },
        ];
        let selector = Selector {
            entry: None,
            receiver: Some("Page".to_owned()),
            member: Some("wait_for_url".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert!(unbound.is_empty(), "unexpected unbound: {unbound:?}");
        assert_eq!(texts.len(), 2);
    }

    #[test]
    fn op_selector_with_member_fails_when_one_language_omits_manifest_row() {
        let ts_member = Member {
            package: "@goodfetch/collie-client".to_owned(),
            receiver: "Run".to_owned(),
            name: "close".to_owned(),
            entry: MemberEntry::One("run.abort".to_owned()),
            words: vec!["close".to_owned()],
            form: "closer".to_owned(),
        };
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Run",
            "close",
            "ts:Run.close",
            "stops",
        )];
        let sdks = [
            Sdk {
                manifest: "sdks/typescript/manifest.toml",
                language: Language::TypeScript,
                members: std::slice::from_ref(&ts_member),
                exported: &ts_exported,
            },
            Sdk {
                manifest: "crates/goodfetch-collie-client/manifest.toml",
                language: Language::Rust,
                members: &[],
                exported: &[],
            },
        ];
        let selector = Selector {
            entry: Some("run.abort".to_owned()),
            receiver: None,
            member: Some("close".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert_eq!(unbound, vec!["Rust entry run.abort *.close"]);
    }

    fn check_english(text: &str) -> Vec<Finding> {
        let mut read_once = BTreeSet::new();
        let mut findings = Vec::new();
        english("test-subject", text, &mut read_once, &mut findings);
        findings
    }

    #[rstest::rstest]
    #[case::naive("A naïve retry loop wastes budget.")]
    #[case::naive_capitalized("Naïve polling is avoided.")]
    #[case::microseconds_greek("Latency stays under 50 μs (10μs median).")]
    #[case::microseconds_micro_sign("Latency stays under 50 µs (10µs median).")]
    #[case::typographic_and_math("Takes 10–20 μs — 2× faster, ≤ 100 μs and ≥ 1 μs.")]
    #[case::facade("A thin façade over the engine RPC layer.")]
    fn english_allows_loanwords_technical_units_and_punctuation(#[case] text: &str) {
        let findings = check_english(text);
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert!(
            findings.is_empty(),
            "unexpected findings for {text:?}: {messages:?}"
        );
    }

    #[rstest::rstest]
    #[case::french_modele("Exige un modèle")]
    #[case::french_arrete("Aborts the Run. Arrête le Run.")]
    #[case::french_demarre("once it is started. Démarre.")]
    #[case::french_preposition("Dans un service, à l'arrêt, in a service")]
    #[case::greek_non_unit("Uses μ as an arbitrary variable name.")]
    fn english_rejects_non_english_words(#[case] text: &str) {
        let findings = check_english(text);
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(
            findings.len(),
            1,
            "expected 1 finding for {text:?}, got {messages:?}"
        );
        assert_eq!(findings[0].kind, "not-english");
    }
}
