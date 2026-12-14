//! The doc obligations (ADRs 0117, 0119, 0121): the rules users missed,
//! each listed once in [`OBLIGATIONS`] with the texts that state it. An
//! obligation's text is in each text it binds, however that text wraps its
//! lines, and at its start when it `opens` it:
//! - `members`: hand-written members across SDKs, each with the doc text
//!   [`super::exports`] reads: selectors with `entry` choose manifest members
//!   serving that catalog operation plus export-backed twin and subclass
//!   overrides on the same member name (requiring every concrete exported twin
//!   when `member` is set), while non-operation selectors (`entry` omitted,
//!   requiring `receiver`) match hand-written public exports directly across
//!   every concrete exported receiver of every SDK language;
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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::{Exported, LANGUAGES, flattened, listed_export};
use crate::check::Finding;
use crate::codegen;
use crate::sdk_manifests::{CRATE, Catalog, Language, MODULE, Member, shared_receiver};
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

/// The SDK members an obligation binds: selectors with `entry` choose
/// manifest rows serving that catalog operation (plus export-backed twin and
/// subclass overrides on the same member name), while non-operation selectors
/// (`entry` omitted, requiring `receiver`) match hand-written public exports
/// directly by normalized receiver and member name across every SDK.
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

/// Concrete receiver names that `sdk` publicly exports for the normalized
/// receiver `target` (such as `Response` and `blocking::Response` in Rust, or
/// `Response` and `AsyncResponse` in Python), including type-only exports
/// whose methods were dropped and generated handles (such as `Locator`).
fn exported_receivers(sdk: &Sdk<'_>, target: &str) -> BTreeSet<String> {
    let mut receivers = BTreeSet::new();
    for found in sdk.exported.iter().filter(|found| !found.library) {
        if shared_receiver(sdk.language, &found.receiver) == target {
            receivers.insert(found.receiver.clone());
        }
        if target == MODULE {
            continue;
        }
        let candidate = match sdk.language {
            Language::TypeScript | Language::Python if found.receiver == MODULE => {
                Some(found.member.clone())
            }
            Language::Rust if found.receiver == CRATE => Some(found.member.clone()),
            Language::Rust
                if found.receiver != CRATE
                    && found.receiver.starts_with(|c: char| c.is_ascii_lowercase()) =>
            {
                Some(format!("{}::{}", found.receiver, found.member))
            }
            _ => None,
        };
        if let Some(candidate) = candidate
            && shared_receiver(sdk.language, &candidate) == target
        {
            receivers.insert(candidate);
        }
    }
    receivers
}

/// Non-generated base classes and implemented interfaces recorded on `(module)`
/// type rows in `sdk`, keyed by exported type name.
fn receiver_bases<'a>(sdk: &'a Sdk<'_>) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut bases: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    for found in sdk
        .exported
        .iter()
        .filter(|found| !found.library && !found.generated && found.receiver == MODULE)
    {
        if found.bases.is_empty() {
            continue;
        }
        bases
            .entry(found.member.as_str())
            .or_default()
            .extend(found.bases.iter().map(String::as_str));
    }
    bases
}

/// Concrete receivers in `by_receiver` reachable from `seeds` via undirected
/// twin edges (`shared_receiver(u) == shared_receiver(v)`) and inheritance
/// edges (`bases`), restricted to receivers present in `by_receiver` so shared
/// non-member bases (such as `AsyncDisposable`, `Handle`, `ABC`, `RunMembers`)
/// never bridge unrelated receivers.
fn reachable_receivers<'a>(
    language: Language,
    by_receiver: &BTreeMap<&'a str, Vec<&'a Exported>>,
    bases: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    seeds: &BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
    let mut adjacency: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    let mut by_shared: BTreeMap<&'a str, Vec<&'a str>> = BTreeMap::new();
    for &receiver in by_receiver.keys() {
        by_shared
            .entry(shared_receiver(language, receiver))
            .or_default()
            .push(receiver);
    }
    for group in by_shared.values() {
        for &u in group {
            for &v in group {
                if u != v {
                    adjacency.entry(u).or_default().insert(v);
                }
            }
        }
    }
    for (&child, child_bases) in bases {
        if !by_receiver.contains_key(child) {
            continue;
        }
        for &parent in child_bases {
            if parent != child && by_receiver.contains_key(parent) {
                adjacency.entry(child).or_default().insert(parent);
                adjacency.entry(parent).or_default().insert(child);
            }
        }
    }
    let mut reachable = BTreeSet::new();
    let mut queue = VecDeque::new();
    for &seed in seeds {
        if by_receiver.contains_key(seed) && reachable.insert(seed) {
            queue.push_back(seed);
        }
    }
    while let Some(current) = queue.pop_front() {
        if let Some(neighbors) = adjacency.get(current) {
            for &next in neighbors {
                if reachable.insert(next) {
                    queue.push_back(next);
                }
            }
        }
    }
    reachable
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
/// or the selector as unbound when it chooses none (or misses an SDK or twin).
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
            let mut seen_ids = BTreeSet::new();
            let mut bound_receivers = BTreeSet::new();
            let mut seed_receivers = BTreeSet::new();
            let mut seeds_by_name: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
            for member in sdk
                .members
                .iter()
                .filter(|member| selector.chooses(sdk.language, member))
            {
                chosen = true;
                languages.insert(sdk.language);
                seed_receivers.insert(member.receiver.as_str());
                seeds_by_name
                    .entry(member.name.as_str())
                    .or_default()
                    .insert(member.receiver.as_str());
                if let Some(found) = listed_export(member, sdk.exported) {
                    bound_receivers.insert(found.receiver.as_str());
                    if seen_ids.insert(found.id.as_str()) {
                        texts.push((
                            crate::sdk_manifests::subject(sdk.manifest, member),
                            found.doc.clone(),
                        ));
                    }
                }
            }
            if seed_receivers.is_empty() {
                continue;
            }
            let bases = receiver_bases(sdk);
            let mut all_reachable = BTreeSet::new();
            if let Some(sel_member) = selector.member.as_deref() {
                expand_op_closure(
                    sdk,
                    selector,
                    &bases,
                    &seed_receivers,
                    |found| matches_member_name(sdk.language, &found.member, sel_member),
                    &mut seen_ids,
                    &mut bound_receivers,
                    &mut all_reachable,
                    texts,
                );
                let mut required_twins = BTreeSet::new();
                for receiver in seed_receivers.iter().chain(&all_reachable) {
                    let shared = shared_receiver(sdk.language, receiver);
                    required_twins.extend(exported_receivers(sdk, shared));
                }
                for twin in required_twins {
                    if !bound_receivers.contains(twin.as_str()) {
                        unbound.push(format!("{} {twin}.{sel_member}", sdk.manifest));
                    }
                }
            } else {
                for (seed_name, seeds) in &seeds_by_name {
                    expand_op_closure(
                        sdk,
                        selector,
                        &bases,
                        seeds,
                        |found| found.member == *seed_name,
                        &mut seen_ids,
                        &mut bound_receivers,
                        &mut all_reachable,
                        texts,
                    );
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

/// Expands an operation selector's manifest `seeds` across export-backed twins
/// and subclass/superclass receivers in `sdk` that carry a hand-written export
/// matching `member_matches`, collecting any unseen declaration's doc text.
#[expect(
    clippy::too_many_arguments,
    reason = "internal closure helper sharing per-SDK accumulator state"
)]
fn expand_op_closure<'a>(
    sdk: &'a Sdk<'_>,
    selector: &Selector,
    bases: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    seeds: &BTreeSet<&'a str>,
    member_matches: impl Fn(&Exported) -> bool,
    seen_ids: &mut BTreeSet<&'a str>,
    bound_receivers: &mut BTreeSet<&'a str>,
    all_reachable: &mut BTreeSet<&'a str>,
    texts: &mut Vec<(String, String)>,
) {
    let mut by_receiver: BTreeMap<&'a str, Vec<&'a Exported>> = BTreeMap::new();
    for found in sdk.exported.iter().filter(|found| {
        !found.generated
            && !found.library
            && selector
                .receiver
                .as_deref()
                .is_none_or(|target| shared_receiver(sdk.language, &found.receiver) == target)
            && member_matches(found)
    }) {
        by_receiver
            .entry(found.receiver.as_str())
            .or_default()
            .push(found);
    }
    let reachable = reachable_receivers(sdk.language, &by_receiver, bases, seeds);
    for receiver in reachable {
        all_reachable.insert(receiver);
        for found in &by_receiver[receiver] {
            bound_receivers.insert(found.receiver.as_str());
            if seen_ids.insert(found.id.as_str()) {
                texts.push((
                    format!("{} {}.{}", sdk.manifest, found.receiver, found.member),
                    found.doc.clone(),
                ));
            }
        }
    }
}

/// Binds a non-operation selector (`entry` omitted) directly against every
/// SDK's real hand-written exports, deduplicated by declaration `id` per SDK.
/// Every concrete receiver exported for the selector's target receiver in every
/// SDK language must bind a matching hand-written export.
fn exported_members(
    selector: &Selector,
    sdks: &[Sdk<'_>],
    texts: &mut Vec<(String, String)>,
    unbound: &mut Vec<String>,
) {
    let mut chosen = false;
    let mut missing_in_sdk = false;
    let mut languages_covered = BTreeSet::new();
    for sdk in sdks {
        let mut seen_ids = BTreeSet::new();
        let mut bound_receivers = BTreeSet::new();
        for found in sdk.exported.iter().filter(|found| {
            !found.generated && !found.library && selector.chooses_export(sdk.language, found)
        }) {
            bound_receivers.insert(found.receiver.as_str());
            if !seen_ids.insert(found.id.as_str()) {
                continue;
            }
            chosen = true;
            texts.push((
                format!("{} {}.{}", sdk.manifest, found.receiver, found.member),
                found.doc.clone(),
            ));
        }
        if let Some(target) = selector.receiver.as_deref() {
            for receiver in exported_receivers(sdk, target) {
                languages_covered.insert(sdk.language);
                if !bound_receivers.contains(receiver.as_str()) {
                    missing_in_sdk = true;
                    unbound.push(format!(
                        "{} {receiver}.{}",
                        sdk.manifest,
                        selector.member.as_deref().unwrap_or("*")
                    ));
                }
            }
        } else if !bound_receivers.is_empty() {
            languages_covered.insert(sdk.language);
        }
    }
    if !chosen && !missing_in_sdk {
        unbound.push(selector.to_string());
    } else {
        for language in LANGUAGES {
            if sdks.iter().any(|sdk| sdk.language == language)
                && !languages_covered.contains(&language)
            {
                unbound.push(format!("{} {selector}", language.name()));
            }
        }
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
        if obligation
            .members
            .iter()
            .any(|selector| selector.entry.is_none() && selector.receiver.is_none())
        {
            bail!(
                "{OBLIGATIONS}: the obligation \"{}\" chooses members with neither `entry` nor `receiver`",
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
            bases: Vec::new(),
        }
    }

    fn type_export(
        entry: &str,
        receiver: &str,
        member: &str,
        id: &str,
        bases: &[&str],
    ) -> Exported {
        Exported {
            entry: entry.to_owned(),
            receiver: receiver.to_owned(),
            member: member.to_owned(),
            id: id.to_owned(),
            generated: false,
            library: false,
            doc: String::new(),
            markers: Vec::new(),
            bases: bases.iter().map(|base| (*base).to_owned()).collect(),
        }
    }

    fn op_member(package: &str, receiver: &str, name: &str, entry: &str) -> Member {
        Member {
            package: package.to_owned(),
            receiver: receiver.to_owned(),
            name: name.to_owned(),
            entry: MemberEntry::One(entry.to_owned()),
            words: vec![name.to_owned()],
            form: "closer".to_owned(),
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

    #[test]
    fn non_op_selector_fails_unbound_when_python_async_twin_drops_member() {
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Response",
            "text",
            "ts:Response.text",
            "decoded",
        )];
        let rust_exported = vec![
            export(
                "goodfetch-collie-client",
                "Response",
                "text",
                "rs:Response.text",
                "decoded",
            ),
            export(
                "goodfetch-collie-client",
                "blocking::Response",
                "text",
                "rs:blocking::Response.text",
                "decoded",
            ),
        ];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "Response",
                "text",
                "py:Response.text",
                "decoded",
            ),
            export(
                "goodfetch_collie",
                "AsyncResponse",
                "status",
                "py:AsyncResponse.status",
                "HTTP status.",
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

        assert_eq!(
            unbound,
            vec!["sdks/python/manifest.toml AsyncResponse.text"]
        );
    }

    #[test]
    fn non_op_selector_fails_unbound_when_rust_blocking_twin_drops_member() {
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Response",
            "text",
            "ts:Response.text",
            "decoded",
        )];
        let rust_exported = vec![
            export(
                "goodfetch-collie-client",
                "Response",
                "text",
                "rs:Response.text",
                "decoded",
            ),
            export(
                "goodfetch-collie-client",
                "blocking::Response",
                "status",
                "rs:blocking::Response.status",
                "HTTP status.",
            ),
        ];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "Response",
                "text",
                "py:Response.text",
                "decoded",
            ),
            export(
                "goodfetch_collie",
                "AsyncResponse",
                "text",
                "py:AsyncResponse.text",
                "decoded",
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

        assert_eq!(
            unbound,
            vec!["crates/goodfetch-collie-client/manifest.toml blocking::Response.text"]
        );
    }

    #[test]
    fn non_op_selector_fails_unbound_when_one_sdk_renames_receiver() {
        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Response",
            "text",
            "ts:Response.text",
            "decoded",
        )];
        let rust_exported = vec![export(
            "goodfetch-collie-client",
            "Response",
            "text",
            "rs:Response.text",
            "decoded",
        )];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "HttpResponse",
                "text",
                "py:HttpResponse.text",
                "decoded",
            ),
            export(
                "goodfetch_collie",
                "AsyncHttpResponse",
                "text",
                "py:AsyncHttpResponse.text",
                "decoded",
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

        assert_eq!(unbound, vec!["Python Response.text"]);
    }

    #[rstest::rstest]
    #[case::typescript_module(
        Language::TypeScript,
        "sdks/typescript/manifest.toml",
        vec![type_export("@goodfetch/collie-client", MODULE, "Response", "ts:Response", &[])],
        "sdks/typescript/manifest.toml Response.text"
    )]
    #[case::python_module(
        Language::Python,
        "sdks/python/manifest.toml",
        vec![
            export("goodfetch_collie", "Response", "text", "py:Response.text", "decoded"),
            type_export("goodfetch_collie", MODULE, "AsyncResponse", "py:AsyncResponse", &[]),
        ],
        "sdks/python/manifest.toml AsyncResponse.text"
    )]
    #[case::rust_crate(
        Language::Rust,
        "crates/goodfetch-collie-client/manifest.toml",
        vec![type_export("goodfetch-collie-client", CRATE, "Response", "rs:Response", &[])],
        "crates/goodfetch-collie-client/manifest.toml Response.text"
    )]
    #[case::rust_blocking_submodule(
        Language::Rust,
        "crates/goodfetch-collie-client/manifest.toml",
        vec![
            export("goodfetch-collie-client", "Response", "text", "rs:Response.text", "decoded"),
            type_export("goodfetch-collie-client", "blocking", "Response", "rs:blocking::Response", &[]),
        ],
        "crates/goodfetch-collie-client/manifest.toml blocking::Response.text"
    )]
    fn non_op_selector_fails_unbound_for_type_only_receiver(
        #[case] language: Language,
        #[case] manifest: &str,
        #[case] exported: Vec<Exported>,
        #[case] expected_unbound: &str,
    ) {
        let sdks = [Sdk {
            manifest,
            language,
            members: &[],
            exported: &exported,
        }];
        let selector = Selector {
            entry: None,
            receiver: Some("Response".to_owned()),
            member: Some("text".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert_eq!(unbound, vec![expected_unbound]);
    }

    #[test]
    fn read_rejects_selector_missing_both_entry_and_receiver() {
        let dir = tempfile::tempdir().unwrap();
        let obligations_path = dir.path().join(OBLIGATIONS);
        std::fs::create_dir_all(obligations_path.parent().unwrap()).unwrap();
        std::fs::write(
            &obligations_path,
            "[[obligation]]\ntext = \"Decoded.\"\nmembers = [{ member = \"text\" }]\n",
        )
        .unwrap();

        let error = read(dir.path()).err().expect("expected parse error");
        let message = error.to_string();
        assert!(message.contains("entry"), "missing `entry` in: {message}");
        assert!(
            message.contains("receiver"),
            "missing `receiver` in: {message}"
        );
    }

    #[test]
    fn op_selector_with_member_catches_dropped_twin_manifest_row() {
        let ts_member = op_member("@goodfetch/collie-client", "Run", "close", "run.abort");
        let rust_member = op_member("goodfetch-collie-client", "Run", "close", "run.abort");
        let py_member = op_member("goodfetch_collie", "Run", "close", "run.abort");

        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Run",
            "close",
            "ts:Run.close",
            "stops with checkpoint",
        )];
        let rust_exported = vec![
            export(
                "goodfetch-collie-client",
                "Run",
                "close",
                "rs:Run.close",
                "stops with checkpoint",
            ),
            export(
                "goodfetch-collie-client",
                "blocking::Run",
                "close",
                "rs:blocking::Run.close",
                "stripped doc",
            ),
        ];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "Run",
                "close",
                "py:Run.close",
                "stops with checkpoint",
            ),
            export(
                "goodfetch_collie",
                "AsyncRun",
                "close",
                "py:AsyncRun.close",
                "stripped doc",
            ),
        ];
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
                members: std::slice::from_ref(&rust_member),
                exported: &rust_exported,
            },
            Sdk {
                manifest: "sdks/python/manifest.toml",
                language: Language::Python,
                members: std::slice::from_ref(&py_member),
                exported: &py_exported,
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

        assert!(unbound.is_empty(), "unexpected unbound: {unbound:?}");
        assert!(texts.contains(&(
            "crates/goodfetch-collie-client/manifest.toml blocking::Run.close".to_owned(),
            "stripped doc".to_owned(),
        )));
        assert!(texts.contains(&(
            "sdks/python/manifest.toml AsyncRun.close".to_owned(),
            "stripped doc".to_owned(),
        )));
    }

    #[test]
    fn op_selector_with_member_fails_unbound_when_twin_export_deleted() {
        let ts_member = op_member("@goodfetch/collie-client", "Run", "close", "run.abort");
        let rust_member = op_member("goodfetch-collie-client", "Run", "close", "run.abort");
        let py_member = op_member("goodfetch_collie", "Run", "close", "run.abort");

        let ts_exported = vec![export(
            "@goodfetch/collie-client",
            "Run",
            "close",
            "ts:Run.close",
            "stops with checkpoint",
        )];
        let rust_exported = vec![
            export(
                "goodfetch-collie-client",
                "Run",
                "close",
                "rs:Run.close",
                "stops with checkpoint",
            ),
            type_export(
                "goodfetch-collie-client",
                "blocking",
                "Run",
                "rs:blocking::Run",
                &[],
            ),
        ];
        let py_exported = vec![
            export(
                "goodfetch_collie",
                "Run",
                "close",
                "py:Run.close",
                "stops with checkpoint",
            ),
            type_export("goodfetch_collie", MODULE, "AsyncRun", "py:AsyncRun", &[]),
        ];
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
                members: std::slice::from_ref(&rust_member),
                exported: &rust_exported,
            },
            Sdk {
                manifest: "sdks/python/manifest.toml",
                language: Language::Python,
                members: std::slice::from_ref(&py_member),
                exported: &py_exported,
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

        assert_eq!(
            unbound,
            vec![
                "crates/goodfetch-collie-client/manifest.toml blocking::Run.close",
                "sdks/python/manifest.toml AsyncRun.close",
            ]
        );
    }

    fn ts_run_hierarchy_exports(run_doc: &str, crawl_doc: &str) -> Vec<Exported> {
        vec![
            type_export(
                "@goodfetch/collie-client",
                MODULE,
                "Run",
                "ts:Run",
                &["RunMembers", "AsyncDisposable"],
            ),
            export(
                "@goodfetch/collie-client",
                "Run",
                "close",
                "ts:Run.close",
                run_doc,
            ),
            type_export(
                "@goodfetch/foxhound",
                MODULE,
                "CrawlRun",
                "ts:CrawlRun",
                &["Run"],
            ),
            export(
                "@goodfetch/foxhound",
                "CrawlRun",
                "close",
                "ts:CrawlRun.close",
                crawl_doc,
            ),
            type_export(
                "@goodfetch/collie-client",
                MODULE,
                "RunView",
                "ts:RunView",
                &["AsyncDisposable"],
            ),
            export(
                "@goodfetch/collie-client",
                "RunView",
                "close",
                "ts:RunView.close",
                "unrelated view close",
            ),
        ]
    }

    #[rstest::rstest]
    #[case::subclass_dropped(
        "@goodfetch/collie-client",
        "Run",
        "stops with checkpoint",
        "stripped subclass doc",
        "sdks/typescript/manifest.toml CrawlRun.close",
        "stripped subclass doc"
    )]
    #[case::superclass_dropped(
        "@goodfetch/foxhound",
        "CrawlRun",
        "stripped base doc",
        "stops with checkpoint",
        "sdks/typescript/manifest.toml Run.close",
        "stripped base doc"
    )]
    fn op_selector_with_member_catches_subclass_and_superclass_overrides_without_bridging_unrelated_bases(
        #[case] package: &str,
        #[case] listed_receiver: &str,
        #[case] run_doc: &str,
        #[case] crawl_doc: &str,
        #[case] expected_subject: &str,
        #[case] expected_doc: &str,
    ) {
        let listed = op_member(package, listed_receiver, "close", "run.abort");
        let exported = ts_run_hierarchy_exports(run_doc, crawl_doc);
        let sdks = [Sdk {
            manifest: "sdks/typescript/manifest.toml",
            language: Language::TypeScript,
            members: std::slice::from_ref(&listed),
            exported: &exported,
        }];
        let selector = Selector {
            entry: Some("run.abort".to_owned()),
            receiver: None,
            member: Some("close".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert!(unbound.is_empty(), "unexpected unbound: {unbound:?}");
        assert!(texts.contains(&(expected_subject.to_owned(), expected_doc.to_owned())));
        assert!(
            !texts
                .iter()
                .any(|(subject, _)| subject.contains("RunView.close")),
            "RunView must not bridge via AsyncDisposable: {texts:?}"
        );
    }

    #[test]
    fn op_selector_with_member_deduplicates_inherited_shared_id() {
        let py_members = [
            op_member("goodfetch_collie", "Run", "close", "run.abort"),
            op_member("goodfetch_collie", "AsyncRun", "close", "run.abort"),
        ];
        let py_exported = vec![
            type_export("goodfetch_collie", MODULE, "Run", "py:Run", &["Handle"]),
            export(
                "goodfetch_collie",
                "Run",
                "close",
                "py:Run.close",
                "stops with checkpoint",
            ),
            type_export(
                "goodfetch_foxhound",
                MODULE,
                "CrawlRun",
                "py:CrawlRun",
                &["Run", "Handle"],
            ),
            export(
                "goodfetch_foxhound",
                "CrawlRun",
                "close",
                "py:Run.close",
                "stops with checkpoint",
            ),
            type_export(
                "goodfetch_collie",
                MODULE,
                "AsyncRun",
                "py:AsyncRun",
                &["AsyncHandle"],
            ),
            export(
                "goodfetch_collie",
                "AsyncRun",
                "close",
                "py:AsyncRun.close",
                "stops with checkpoint",
            ),
            type_export(
                "goodfetch_foxhound",
                MODULE,
                "AsyncCrawlRun",
                "py:AsyncCrawlRun",
                &["AsyncRun", "AsyncHandle"],
            ),
            export(
                "goodfetch_foxhound",
                "AsyncCrawlRun",
                "close",
                "py:AsyncRun.close",
                "stops with checkpoint",
            ),
        ];
        let sdks = [Sdk {
            manifest: "sdks/python/manifest.toml",
            language: Language::Python,
            members: &py_members,
            exported: &py_exported,
        }];
        let selector = Selector {
            entry: Some("run.abort".to_owned()),
            receiver: None,
            member: Some("close".to_owned()),
        };

        let mut texts = Vec::new();
        let mut unbound = Vec::new();
        members(&[selector], &sdks, &mut texts, &mut unbound);

        assert!(unbound.is_empty(), "unexpected unbound: {unbound:?}");
        assert_eq!(
            texts,
            vec![
                (
                    "sdks/python/manifest.toml Run.close".to_owned(),
                    "stops with checkpoint".to_owned(),
                ),
                (
                    "sdks/python/manifest.toml AsyncRun.close".to_owned(),
                    "stops with checkpoint".to_owned(),
                ),
            ]
        );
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
