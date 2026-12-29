//! The wording check (ADRs 0035, 0090, 0097 and 0150):
//! - no text published about either Product uses a term or combination of
//!   `wording.toml` (whole words, case-insensitive, clause-scoped in prose
//!   only, skipping code);
//! - no published docs page or rendered skill names "Goodfetch Cloud" before
//!   it exists (ADRs 0027 and 0097);
//! - no repository README, docs home, published package README opening, or
//!   published package registry description leads with stealth, anti-bot,
//!   unblock, circumvent, or evade (ADR 0097);
//! - every published Collie Markdown file, README, release note, skill and
//!   package manifest description should write "Goodfetch Collie" at first
//!   mention (emitted as a non-blocking note; ADRs 0090 and 0097).
//!
//! It reads the docs pages (`docs/` but `docs/adr/`, `docs/agents/` and
//! `docs/testing/`, and the site's own pages in `website/`), every README and
//! `CHANGELOG.md`, the skills (`skills/`), the descriptions, titles and
//! messages of the generated catalog and JSON Schema bundle (the settings
//! schema and the Error codes' messages among them), and every package's
//! description and keywords (Cargo, npm and PyPI manifests). Frozen `rnd/` and fixtures are never read.
//!
//! Size: one concern, the repository wording policy checker (`wording.toml`
//! term and clause-scoped combination matching, Goodfetch Cloud absence,
//! opening-lead checks, Collie first-mention checks, and Markdown code/link
//! blanking).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::check::Finding;
use crate::tree;

/// The one list of terms (ADR 0097).
pub(crate) const LIST: &str = "wording.toml";

/// The generated contract files whose texts are published (ADR 0038).
const CONTRACTS: [&str; 2] = [tree::CATALOG, tree::BUNDLE];

/// The keys of the contract files that hold prose.
const PROSE_KEYS: [&str; 3] = ["description", "message", "title"];

/// Maximum number of allowlisted filler tokens a `[[combination]]` may permit
/// between its `lead` and `target` phrases.
const MAX_COMBINATION_BETWEEN: usize = 2;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    term: Vec<TermEntry>,
    #[serde(default)]
    combination: Vec<CombinationEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TermEntry {
    words: String,
    #[serde(default)]
    every_form: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CombinationEntry {
    name: String,
    lead: Vec<String>,
    target: Vec<String>,
    #[serde(default)]
    between: Vec<String>,
    #[serde(default)]
    max_between: usize,
}

/// One token in a parsed `wording.toml` phrase.
struct PhraseToken {
    word: String,
    /// Whether this token was separated from the previous token by a bare `.`
    /// (as in `Castle.io`), so it matches `Gap::Dot`, `Gap::Space`, or
    /// `Gap::Hyphen` rather than only `Gap::Space | Gap::Hyphen`.
    dot_separated: bool,
}

/// A single-clause phrase of one or more lowercased words.
struct Phrase {
    tokens: Vec<PhraseToken>,
}

impl Phrase {
    fn len(&self) -> usize {
        self.tokens.len()
    }

    fn matches(&self, slice: &[Token], every_form: bool) -> bool {
        if slice.len() < self.tokens.len() {
            return false;
        }
        let last = self.tokens.len() - 1;
        self.tokens
            .iter()
            .zip(slice)
            .enumerate()
            .all(|(index, (expected, actual))| {
                if index > 0 {
                    let gap_ok = if expected.dot_separated {
                        matches!(actual.gap, Gap::Dot | Gap::Space | Gap::Hyphen)
                    } else {
                        matches!(actual.gap, Gap::Space | Gap::Hyphen)
                    };
                    if !gap_ok {
                        return false;
                    }
                }
                if index == last && every_form {
                    actual.word.starts_with(expected.word.as_str())
                } else {
                    actual.word == expected.word
                }
            })
    }
}

/// One term: its words in a row within a single clause, lowercased, and
/// whether its last word also matches every word it starts.
struct Term {
    text: String,
    phrase: Phrase,
    every_form: bool,
}

impl Term {
    /// Whether the term starts at `tokens[0]`.
    fn starts(&self, tokens: &[Token]) -> bool {
        self.phrase.matches(tokens, self.every_form)
    }
}

/// A clause-scoped compound `(lead, target)` rule with optional allowlisted
/// single-word fillers between them.
struct Combination {
    name: String,
    lead: Vec<Phrase>,
    target: Vec<Phrase>,
    between: Vec<String>,
    max_between: usize,
}

impl Combination {
    /// Returns the longest token span matched starting at `tokens[0]`, if any.
    fn match_len(&self, tokens: &[Token]) -> Option<usize> {
        let mut longest: Option<usize> = None;
        for lead in &self.lead {
            if !lead.matches(tokens, false) {
                continue;
            }
            let after_lead = lead.len();
            for skipped in 0..=self.max_between {
                let target_start = after_lead + skipped;
                if target_start >= tokens.len() {
                    break;
                }
                if skipped > 0 {
                    let filler = &tokens[target_start - 1];
                    if !matches!(filler.gap, Gap::Space | Gap::Hyphen)
                        || !self.between.contains(&filler.word)
                    {
                        break;
                    }
                }
                if !matches!(tokens[target_start].gap, Gap::Space | Gap::Hyphen) {
                    continue;
                }
                for target in &self.target {
                    if target.matches(&tokens[target_start..], false) {
                        let total = target_start + target.len();
                        longest = Some(longest.map_or(total, |best| best.max(total)));
                    }
                }
            }
        }
        longest
    }
}

/// The parsed rules of `wording.toml`.
struct Rules {
    terms: Vec<Term>,
    combinations: Vec<Combination>,
}

/// How a token is separated from the previous token in prose.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gap {
    /// First token in the scanned text.
    Start,
    /// Separated only by spaces/tabs, a single non-heading line wrap,
    /// Markdown emphasis (`*`, `_`), or quotation marks.
    Space,
    /// Separated by a single hyphen (`-`) with no surrounding punctuation.
    Hyphen,
    /// Separated by a single dot (`.`) with no surrounding whitespace, as in
    /// `Castle.io`.
    Dot,
    /// Separated by sentence/clause punctuation, a blank line, or a heading.
    Break,
}

/// A word of prose, lowercased, with the line it is on (from 1) and the gap
/// before it.
struct Token {
    word: String,
    line: usize,
    gap: Gap,
}

/// Where a text sits, for its finding's subject.
enum Place<'a> {
    /// A file read as Markdown: findings name the line.
    Lines(&'a str),
    /// One field of a structured file, by its JSON Pointer.
    Field(&'a str, &'a str),
}

/// The outcome of a wording check: blocking `findings` and non-blocking `notes`.
pub(crate) struct Checked {
    pub(crate) findings: Vec<Finding>,
    pub(crate) notes: Vec<Finding>,
}

/// The findings in `text`, a Markdown file at `file` that is published
/// though no walk reads it, such as a skill's source (ADR 0065).
pub(crate) fn markdown(root: &Path, file: &str, text: &str) -> Result<Vec<Finding>> {
    let rules = read_rules(root)?;
    let mut findings = Vec::new();
    let prose = markdown_prose(text);
    scan(&rules, &prose, &Place::Lines(file), &mut findings);
    Ok(findings)
}

/// The findings and non-blocking notes in a rendered skill Markdown file
/// (`written`), checking blocking "Goodfetch Cloud" absence and (for Collie
/// skills) the non-blocking first-mention "Goodfetch Collie" note (ADRs 0065,
/// 0090 and 0097); `wording.toml` terms are already checked on the source by
/// [`markdown`].
pub(crate) fn rendered_skill(file: &str, check_collie_first_mention: bool, text: &str) -> Checked {
    let mut findings = Vec::new();
    let mut notes = Vec::new();
    let prose = markdown_prose(text);
    scan_goodfetch_cloud(&prose, file, &mut findings);
    if check_collie_first_mention {
        let cleaned = strip_non_prose_directives(&prose);
        scan_first_mention_collie(&cleaned, &Place::Lines(file), &mut notes);
    }
    Checked { findings, notes }
}

pub(crate) fn check(root: &Path) -> Result<Checked> {
    let rules = read_rules(root)?;
    let mut findings = Vec::new();
    let mut notes = Vec::new();
    for file in tree::files(root, "")? {
        let Some(kind) = kind(&file) else {
            continue;
        };
        let text =
            std::fs::read_to_string(root.join(&file)).with_context(|| format!("reading {file}"))?;
        match kind {
            Kind::Markdown => {
                let prose = markdown_prose(&text);
                scan(&rules, &prose, &Place::Lines(&file), &mut findings);
                if is_docs_page(&file) {
                    scan_goodfetch_cloud(&prose, &file, &mut findings);
                }
                if is_opening_checked(&file) {
                    let opening = markdown_opening(&text, &prose);
                    scan_opening_lead(&opening, &Place::Lines(&file), &mut findings);
                }
                if is_collie_first_mention_markdown(&file) {
                    let cleaned = strip_non_prose_directives(&prose);
                    scan_first_mention_collie(&cleaned, &Place::Lines(&file), &mut notes);
                }
            }
            Kind::Contract => {
                let value: Value =
                    serde_json::from_str(&text).with_context(|| format!("reading {file}"))?;
                for (pointer, text) in strings(&value, "", &|key| PROSE_KEYS.contains(&key)) {
                    let prose = markdown_prose(&text);
                    scan(
                        &rules,
                        &prose,
                        &Place::Field(&file, &pointer),
                        &mut findings,
                    );
                }
            }
            Kind::Manifest(section) => {
                let value = manifest(&file, &text)?;
                let Some(section) = section.map_or(Some(&value), |name| value.get(name)) else {
                    continue;
                };
                let prefix = section_prefix(&file);
                for (pointer, text) in strings(section, &prefix, &|_| true)
                    .into_iter()
                    .filter(|(pointer, _)| is_published_field(&prefix, pointer))
                {
                    scan(&rules, &text, &Place::Field(&file, &pointer), &mut findings);
                    if pointer == format!("{prefix}/description") {
                        let cleaned = blank_code_spans(&text);
                        if is_collie_first_mention_manifest(&file) {
                            scan_first_mention_collie(
                                &cleaned,
                                &Place::Field(&file, &pointer),
                                &mut notes,
                            );
                        }
                        if is_opening_checked_manifest(&file) {
                            scan_opening_lead(
                                &cleaned,
                                &Place::Field(&file, &pointer),
                                &mut findings,
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(Checked { findings, notes })
}

fn parse_phrase(raw: &str, context: &str) -> Result<Phrase> {
    let parsed = tokens(raw);
    if parsed.is_empty() {
        bail!("{LIST}: {context} has no word");
    }
    for token in parsed.iter().skip(1) {
        if !matches!(token.gap, Gap::Space | Gap::Hyphen | Gap::Dot) {
            bail!("{LIST}: {context} ({raw:?}) crosses a clause or punctuation break");
        }
    }
    let tokens = parsed
        .into_iter()
        .map(|token| PhraseToken {
            word: token.word,
            dot_separated: token.gap == Gap::Dot,
        })
        .collect();
    Ok(Phrase { tokens })
}

fn read_rules(root: &Path) -> Result<Rules> {
    let text =
        std::fs::read_to_string(root.join(LIST)).with_context(|| format!("reading {LIST}"))?;
    let list: List = toml::from_str(&text).with_context(|| format!("reading {LIST}"))?;
    let mut terms = Vec::with_capacity(list.term.len());
    for entry in list.term {
        let phrase = parse_phrase(&entry.words, "a term")?;
        terms.push(Term {
            text: entry.words,
            phrase,
            every_form: entry.every_form,
        });
    }
    let mut combinations = Vec::with_capacity(list.combination.len());
    for entry in list.combination {
        if entry.name.trim().is_empty() {
            bail!("{LIST}: a combination has no name");
        }
        if entry.max_between > MAX_COMBINATION_BETWEEN {
            bail!(
                "{LIST}: combination {:?} max_between={} exceeds maximum {MAX_COMBINATION_BETWEEN}",
                entry.name,
                entry.max_between
            );
        }
        if entry.lead.is_empty() {
            bail!("{LIST}: combination {:?} has no lead phrases", entry.name);
        }
        if entry.target.is_empty() {
            bail!("{LIST}: combination {:?} has no target phrases", entry.name);
        }
        let mut lead = Vec::with_capacity(entry.lead.len());
        for raw in &entry.lead {
            lead.push(parse_phrase(
                raw,
                &format!("combination {:?} lead", entry.name),
            )?);
        }
        let mut target = Vec::with_capacity(entry.target.len());
        for raw in &entry.target {
            target.push(parse_phrase(
                raw,
                &format!("combination {:?} target", entry.name),
            )?);
        }
        let mut between = Vec::with_capacity(entry.between.len());
        for raw in &entry.between {
            let Ok([token]): Result<[Token; 1], _> = tokens(raw).try_into() else {
                bail!(
                    "{LIST}: combination {:?} between entry {raw:?} must be a single word",
                    entry.name
                );
            };
            between.push(token.word);
        }
        combinations.push(Combination {
            name: entry.name,
            lead,
            target,
            between,
            max_between: entry.max_between,
        });
    }
    Ok(Rules {
        terms,
        combinations,
    })
}

enum Kind {
    Markdown,
    /// The catalog or the JSON Schema bundle: only their prose keys.
    Contract,
    /// A package manifest; the table holding its description and keywords,
    /// or `None` for npm's top level.
    Manifest(Option<&'static str>),
}

/// What a file holds for the check, or `None` when it publishes nothing.
fn kind(file: &str) -> Option<Kind> {
    if tree::UNPUBLISHED_DOCS_FOLDERS
        .iter()
        .any(|folder| file.starts_with(folder))
    {
        return None;
    }
    let name = file.rsplit('/').next().unwrap_or(file);
    let lowercase = name.to_ascii_lowercase();
    let extension = extension(file);
    let markdown = matches!(extension.as_deref(), Some("md" | "mdx"));
    if markdown
        && (["docs/", "website/", "skills/"]
            .iter()
            .any(|folder| file.starts_with(folder))
            || lowercase.starts_with("readme")
            || lowercase.starts_with("changelog"))
    {
        return Some(Kind::Markdown);
    }
    if CONTRACTS.contains(&file) {
        return Some(Kind::Contract);
    }
    match name {
        "Cargo.toml" => Some(Kind::Manifest(Some("package"))),
        "pyproject.toml" => Some(Kind::Manifest(Some("project"))),
        "package.json" => Some(Kind::Manifest(None)),
        _ => None,
    }
}

/// A file's extension, lowercased.
fn extension(file: &str) -> Option<String> {
    Path::new(file)
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
}

/// A manifest as JSON values, whatever its format.
fn manifest(file: &str, text: &str) -> Result<Value> {
    if extension(file).as_deref() == Some("json") {
        return serde_json::from_str(text).with_context(|| format!("reading {file}"));
    }
    let table: toml::Table = toml::from_str(text).with_context(|| format!("reading {file}"))?;
    serde_json::to_value(table).with_context(|| format!("reading {file}"))
}

/// The JSON Pointer of a manifest's section.
fn section_prefix(file: &str) -> String {
    match file.rsplit('/').next() {
        Some("Cargo.toml") => "/package".to_owned(),
        Some("pyproject.toml") => "/project".to_owned(),
        _ => String::new(),
    }
}

/// Whether a manifest's string is its description or one of its keywords.
fn is_published_field(prefix: &str, pointer: &str) -> bool {
    let Some(field) = pointer.strip_prefix(prefix) else {
        return false;
    };
    field == "/description"
        || field
            .strip_prefix("/keywords/")
            .is_some_and(|index| index.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Every string under `value` whose key `wanted` accepts (an array's items
/// take their array's key), with its JSON Pointer.
fn strings(value: &Value, pointer: &str, wanted: &dyn Fn(&str) -> bool) -> Vec<(String, String)> {
    fn walk(
        value: &Value,
        pointer: &str,
        key: Option<&str>,
        wanted: &dyn Fn(&str) -> bool,
        found: &mut Vec<(String, String)>,
    ) {
        match value {
            Value::String(text) => {
                if key.is_none_or(wanted) {
                    found.push((pointer.to_owned(), text.clone()));
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    walk(item, &format!("{pointer}/{index}"), key, wanted, found);
                }
            }
            Value::Object(fields) => {
                for (name, item) in fields {
                    let escaped = name.replace('~', "~0").replace('/', "~1");
                    walk(
                        item,
                        &format!("{pointer}/{escaped}"),
                        Some(name),
                        wanted,
                        found,
                    );
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }
    let mut found = Vec::new();
    walk(value, pointer, None, wanted, &mut found);
    found
}

/// Formats a matched slice of tokens using their intra-clause separators.
fn format_matched_phrase(slice: &[Token]) -> String {
    let mut out = String::new();
    for (index, token) in slice.iter().enumerate() {
        if index > 0 {
            match token.gap {
                Gap::Hyphen => out.push('-'),
                Gap::Dot => out.push('.'),
                Gap::Start | Gap::Space | Gap::Break => out.push(' '),
            }
        }
        out.push_str(&token.word);
    }
    out
}

/// Adds a finding for each term and combination in `text`.
fn scan(rules: &Rules, text: &str, place: &Place<'_>, findings: &mut Vec<Finding>) {
    let tokens = tokens(text);
    for start in 0..tokens.len() {
        let subject = || match place {
            Place::Lines(file) => format!("{file}:{}", tokens[start].line),
            Place::Field(file, pointer) => format!("{file}#{pointer}"),
        };
        for term in rules
            .terms
            .iter()
            .filter(|term| term.starts(&tokens[start..]))
        {
            findings.push(Finding::new(
                "wording",
                subject(),
                format!(
                    "\"{}\" is on the wording list ({LIST}, ADRs 0035, 0097 and 0150); rewrite the sentence",
                    term.text
                ),
            ));
        }
        for combination in &rules.combinations {
            if let Some(len) = combination.match_len(&tokens[start..]) {
                let matched = format_matched_phrase(&tokens[start..start + len]);
                findings.push(Finding::new(
                    "wording",
                    subject(),
                    format!(
                        "\"{matched}\" matches wording combination \"{}\" ({LIST}, ADRs 0035, 0097 and 0150); rewrite the sentence",
                        combination.name
                    ),
                ));
            }
        }
    }
}

/// Whether `file` is a published docs page (`docs/` or `website/`), where
/// Goodfetch Cloud must stay absent until it exists (ADR 0097).
fn is_docs_page(file: &str) -> bool {
    file.starts_with("docs/") || file.starts_with("website/")
}

/// Fails when published docs prose names Goodfetch Cloud before it exists
/// (ADRs 0027 and 0097).
fn scan_goodfetch_cloud(prose: &str, file: &str, findings: &mut Vec<Finding>) {
    let tokens = tokens(prose);
    for window in tokens.windows(2) {
        if window[0].word == "goodfetch" && window[1].word == "cloud" && window[1].gap == Gap::Space
        {
            findings.push(Finding::new(
                "wording",
                format!("{file}:{}", window[0].line),
                "\"Goodfetch Cloud\" must stay absent from docs until it exists (ADRs 0027 and 0097)",
            ));
        }
    }
}

/// Whether `file` has an opening subject to ADR 0097's rule against leading
/// with stealth, blocks, challenges or access: published package READMEs, the
/// repository README, and the docs home.
fn is_opening_checked(file: &str) -> bool {
    file == "README.md"
        || file == "docs/index.md"
        || (file.ends_with("/README.md")
            && ["sdks/", "adapters/", "integrations/", "crates/"]
                .iter()
                .any(|folder| file.starts_with(folder)))
}

/// Whether `file` is a published package manifest whose registry description
/// is subject to ADR 0097's opening-lead rule (scoped to published packages,
/// excluding internal support crates).
fn is_opening_checked_manifest(file: &str) -> bool {
    let Some((dir, _)) = file.rsplit_once('/') else {
        return false;
    };
    is_published_collie_package_dir(dir) || is_published_foxhound_package_dir(dir)
}

/// Whether `dir` is a published Foxhound package directory (excluding internal
/// support crates/packages).
fn is_published_foxhound_package_dir(dir: &str) -> bool {
    if dir == "integrations/foxhound/core" || dir.contains("/tests/") {
        return false;
    }
    matches!(
        dir,
        "crates/foxhound/goodfetch-foxhound" | "sdks/typescript/foxhound" | "sdks/python/foxhound"
    ) || dir.starts_with("adapters/foxhound/")
        || dir.starts_with("integrations/foxhound/")
}

/// The opening prose of a Markdown document: every line of `prose` before the
/// first `## ` heading outside fenced code blocks in `raw` (keeping original
/// 1-based line numbers by blanking front matter).
fn markdown_opening(raw: &str, prose: &str) -> String {
    let raw_lines: Vec<&str> = raw.lines().collect();
    let prose_lines: Vec<&str> = prose.lines().collect();
    let mut output = Vec::with_capacity(prose_lines.len());
    let mut index = 0;
    if raw_lines.first() == Some(&"---")
        && let Some(end) = raw_lines.iter().skip(1).position(|line| *line == "---")
    {
        output.extend(std::iter::repeat_n("", end + 2));
        index = end + 2;
    }
    let mut fence: Option<(char, usize)> = None;
    for (offset, &raw_line) in raw_lines.iter().enumerate().skip(index) {
        let fenced = step_fence(&mut fence, raw_line);
        if !fenced && raw_line.starts_with("## ") {
            break;
        }
        output.push(prose_lines.get(offset).copied().unwrap_or(""));
    }
    output.join("\n")
}

/// Fails when a README opening, docs-home opening, or published package
/// registry description leads with stealth, anti-bot, unblock, circumvent, or
/// evade (ADR 0097).
fn scan_opening_lead(prose: &str, place: &Place<'_>, findings: &mut Vec<Finding>) {
    const SINGLE_EXACT: [&str; 2] = ["stealth", "antibot"];
    const SINGLE_PREFIX: [&str; 3] = ["unblock", "circumvent", "evade"];

    let tokens = tokens(prose);
    for (index, token) in tokens.iter().enumerate() {
        let matched = SINGLE_EXACT
            .iter()
            .copied()
            .find(|&word| token.word == word)
            .or_else(|| {
                SINGLE_PREFIX
                    .iter()
                    .copied()
                    .find(|&prefix| token.word.starts_with(prefix))
            })
            .or_else(|| {
                (token.word == "anti"
                    && tokens.get(index + 1).is_some_and(|next| {
                        next.word == "bot" && matches!(next.gap, Gap::Space | Gap::Hyphen)
                    }))
                .then_some("anti-bot")
            });
        if let Some(word) = matched {
            let subject = match place {
                Place::Lines(file) => format!("{file}:{}", token.line),
                Place::Field(file, pointer) => format!("{file}#{pointer}"),
            };
            findings.push(Finding::new(
                "wording",
                subject,
                format!(
                    "\"{word}\" in the opening leads with stealth, blocks or access (ADR 0097); lead with what the Product guarantees"
                ),
            ));
        }
    }
}

/// Whether `file` is a published Collie Markdown file whose first prose
/// mention of Collie must read "Goodfetch Collie" (ADRs 0090 and 0097).
fn is_collie_first_mention_markdown(file: &str) -> bool {
    if file == "README.md"
        || file == "CHANGELOG.md"
        || file.starts_with("docs/")
        || (file.starts_with("website/") && file != "website/README.md")
    {
        return true;
    }
    if file.starts_with("skills/")
        && !file.starts_with("skills/foxhound/")
        && file != "skills/README.md"
    {
        return true;
    }
    let Some(dir) = file.strip_suffix("/README.md") else {
        return false;
    };
    is_published_collie_package_dir(dir)
}

/// Whether `file` is a published Collie package manifest whose `description`
/// must use "Goodfetch Collie" at first mention (ADRs 0090 and 0097).
fn is_collie_first_mention_manifest(file: &str) -> bool {
    let Some((dir, _)) = file.rsplit_once('/') else {
        return false;
    };
    is_published_collie_package_dir(dir)
}

/// Whether `dir` is a published Collie package directory (excluding internal
/// support crates/packages such as `integrations/collie/core`).
fn is_published_collie_package_dir(dir: &str) -> bool {
    if dir == "integrations/collie/core" || dir.contains("/tests/") {
        return false;
    }
    matches!(
        dir,
        "crates/goodfetch-collie"
            | "crates/goodfetch-collie-client"
            | "sdks/typescript/collie"
            | "sdks/typescript/collie-client"
            | "sdks/typescript/collie-live-view"
            | "sdks/typescript/collie-live-view-react"
            | "sdks/python/collie"
            | "sdks/python/collie-client"
    ) || dir.starts_with("adapters/collie/")
        || dir.starts_with("integrations/collie/")
}

/// Blanks YAML front matter `products:` lines and MDX `{/* ... */}` comments
/// while preserving 1-based line numbers.
fn strip_non_prose_directives(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut output: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_front_matter = false;
    let mut in_products = false;
    for (index, &line) in lines.iter().enumerate() {
        if index == 0 && line == "---" {
            in_front_matter = true;
            output.push(String::new());
            continue;
        }
        if in_front_matter {
            if line == "---" {
                in_front_matter = false;
                in_products = false;
                output.push(String::new());
                continue;
            }
            let continues = line.starts_with(' ') || line.starts_with('-') || line.is_empty();
            if line.starts_with("products:") || (in_products && continues) {
                in_products = true;
                output.push(String::new());
                continue;
            }
            in_products = false;
            output.push(line.to_owned());
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("{/*") && trimmed.ends_with("*/}") {
            output.push(String::new());
        } else {
            output.push(line.to_owned());
        }
    }
    output.join("\n")
}

/// Whether `token` is a Goodfetch package/crate/module identifier
/// (`@goodfetch/...`, `goodfetch-...`, `goodfetch_...`) rather than prose.
fn is_goodfetch_identifier(token: &str) -> bool {
    let cleaned = token.trim_matches(|character: char| {
        !character.is_alphanumeric() && !matches!(character, '@' | '/' | '-' | '_')
    });
    let lower = cleaned.to_ascii_lowercase();
    lower.starts_with("@goodfetch/")
        || lower.starts_with("goodfetch-")
        || lower.starts_with("goodfetch_")
}

/// Emits a non-blocking note when "Collie" appears in prose before "Goodfetch
/// Collie" (ADRs 0090 and 0097). Package identifiers such as `@goodfetch/collie`,
/// `goodfetch-collie` and `goodfetch_collie` are skipped so they neither note
/// nor satisfy the prose first-mention rule.
fn scan_first_mention_collie(prose: &str, place: &Place<'_>, notes: &mut Vec<Finding>) {
    let mut cleaned = String::with_capacity(prose.len());
    for line in prose.lines() {
        for piece in line.split_inclusive(char::is_whitespace) {
            let trimmed = piece.trim_end_matches(char::is_whitespace);
            let trailing = &piece[trimmed.len()..];
            if is_goodfetch_identifier(trimmed) {
                cleaned.extend(std::iter::repeat_n(' ', trimmed.chars().count()));
            } else {
                cleaned.push_str(trimmed);
            }
            cleaned.push_str(trailing);
        }
        cleaned.push('\n');
    }
    let tokens = tokens(&cleaned);
    for (index, token) in tokens.iter().enumerate() {
        if token.word != "collie" {
            continue;
        }
        let preceded_by_goodfetch =
            index > 0 && tokens[index - 1].word == "goodfetch" && token.gap == Gap::Space;
        if !preceded_by_goodfetch {
            let subject = match place {
                Place::Lines(file) => format!("{file}:{}", token.line),
                Place::Field(file, pointer) => format!("{file}#{pointer}"),
            };
            notes.push(Finding::new(
                "wording",
                subject,
                "first mention of Collie in published text should be \"Goodfetch Collie\" (ADRs 0090 and 0097)",
            ));
        }
        break;
    }
}

fn is_soft_gap(separator: &str) -> bool {
    separator.chars().all(|character| {
        character.is_whitespace()
            || matches!(
                character,
                '*' | '_' | '"' | '\u{201c}' | '\u{201d}' | '\'' | '\u{2018}' | '\u{2019}'
            )
    })
}

/// The words of a text, lowercased: runs of letters and digits, with the gap
/// separating each token from the previous one.
fn tokens(text: &str) -> Vec<Token> {
    let mut result: Vec<Token> = Vec::new();
    let mut pending_gap = Gap::Start;
    let mut prev_line_heading = false;
    let mut saw_blank_line = false;

    for (line_index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !result.is_empty() {
                saw_blank_line = true;
            }
            continue;
        }
        let is_heading = trimmed.starts_with('#');
        let line_number = line_index + 1;

        let mut chars = line.char_indices().peekable();
        let mut line_first = true;
        let mut separator = String::new();

        while let Some(&(start, character)) = chars.peek() {
            if character.is_alphanumeric() {
                let mut end = start;
                while let Some(&(idx, next)) = chars.peek() {
                    if next.is_alphanumeric() {
                        end = idx + next.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                let gap = if result.is_empty() {
                    Gap::Start
                } else if line_first {
                    if saw_blank_line
                        || prev_line_heading
                        || is_heading
                        || !is_soft_gap(&separator)
                        || pending_gap == Gap::Break
                    {
                        Gap::Break
                    } else {
                        Gap::Space
                    }
                } else if separator == "-" {
                    Gap::Hyphen
                } else if separator == "." {
                    Gap::Dot
                } else if is_soft_gap(&separator) {
                    Gap::Space
                } else {
                    Gap::Break
                };
                result.push(Token {
                    word: line[start..end].to_lowercase(),
                    line: line_number,
                    gap,
                });
                line_first = false;
                saw_blank_line = false;
                pending_gap = Gap::Space;
                separator.clear();
            } else {
                separator.push(character);
                chars.next();
            }
        }
        if !line_first {
            if !is_soft_gap(&separator) {
                pending_gap = Gap::Break;
            }
            prev_line_heading = is_heading;
        } else if !result.is_empty() {
            saw_blank_line = true;
        }
    }
    result
}

/// Advances Markdown fenced-code state for `line` and returns `true` when
/// `line` is inside or delimits a fenced code block.
pub(crate) fn step_fence(fence: &mut Option<(char, usize)>, line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    let opener = trimmed
        .chars()
        .next()
        .filter(|&c| indent < 4 && (c == '`' || c == '~'));
    let run = opener.map_or(0, |c| trimmed.chars().take_while(|&d| d == c).count());
    match *fence {
        Some((character, length)) => {
            if opener == Some(character) && run >= length && trimmed[run..].trim().is_empty() {
                *fence = None;
            }
            true
        }
        None if run >= 3 && (opener != Some('`') || !trimmed[run..].contains('`')) => {
            *fence = opener.map(|character| (character, run));
            true
        }
        None => false,
    }
}

/// A Markdown text with its code blanked out, line for line: fenced code
/// blocks, code spans, link destinations, autolinks and bare URLs.
fn markdown_prose(text: &str) -> String {
    let mut fence: Option<(char, usize)> = None;
    let mut lines = Vec::new();
    for line in text.lines() {
        if step_fence(&mut fence, line) {
            lines.push(String::new());
        } else {
            lines.push(line.to_owned());
        }
    }
    let joined = lines.join("\n");
    blank_urls(&blank_links(&blank_code_spans(&joined)))
}

/// Returns the `(content_start, content_end)` byte offsets of each `CommonMark`
/// inline code span (a run of backticks closed by a run of the same length).
fn code_span_byte_ranges(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let run_at = |index: usize| bytes[index..].iter().take_while(|&&b| b == b'`').count();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'`' {
            index += 1;
            continue;
        }
        let length = run_at(index);
        let content = index + length;
        let mut search = content;
        let mut close = None;
        while search < bytes.len() {
            if bytes[search] == b'`' {
                let run = run_at(search);
                if run == length {
                    close = Some(search);
                    break;
                }
                search += run;
            } else {
                search += 1;
            }
        }
        let Some(close) = close else {
            index = content;
            continue;
        };
        ranges.push((content, close));
        index = close + length;
    }
    ranges
}

/// Extracts the non-empty contents of each `CommonMark` inline code span in `text`.
pub(crate) fn code_spans(text: &str) -> Vec<&str> {
    code_span_byte_ranges(text)
        .into_iter()
        .map(|(start, end)| &text[start..end])
        .filter(|span| !span.is_empty())
        .collect()
}

/// Blanks the contents of each code span (a run of backticks closed by a run
/// of the same length), keeping line breaks.
pub(crate) fn blank_code_spans(text: &str) -> String {
    let ranges = code_span_byte_ranges(text);
    if ranges.is_empty() {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in ranges {
        output.push_str(&text[cursor..start]);
        for character in text[start..end].chars() {
            output.push(if character == '\n' { '\n' } else { ' ' });
        }
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

/// Blanks each Markdown link's destination and surrounding link delimiters
/// (`[text](destination)` -> ` text             `) while keeping link text
/// contiguous inside its clause, and blanks each autolink's interior
/// (`<scheme:…>`).
fn blank_links(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut output = characters.clone();
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '(' && index > 0 && characters[index - 1] == ']' {
            let mut paren_depth = 0usize;
            let mut end = None;
            for (pos, &ch) in characters.iter().enumerate().skip(index + 1) {
                match ch {
                    '\n' => break,
                    '(' => paren_depth += 1,
                    ')' if paren_depth == 0 => {
                        end = Some(pos);
                        break;
                    }
                    ')' => paren_depth -= 1,
                    _ => {}
                }
            }
            if let Some(end) = end {
                if let Some(open) = find_link_label_open(&characters, index - 1) {
                    output[open] = ' ';
                    for character in &mut output[index - 1..=end] {
                        *character = ' ';
                    }
                } else {
                    for character in &mut output[index + 1..end] {
                        *character = ' ';
                    }
                }
                index = end + 1;
                continue;
            }
        } else if characters[index] == '<' && is_autolink(&characters[index + 1..]) {
            let end = characters[index + 1..]
                .iter()
                .position(|&c| c == '>' || c == '\n')
                .map(|offset| index + 1 + offset);
            if let Some(end) = end
                && characters[end] == '>'
            {
                for character in &mut output[index + 1..end] {
                    *character = ' ';
                }
                index = end + 1;
                continue;
            }
        }
        index += 1;
    }
    output.into_iter().collect()
}

/// Finds the matching opening `[` for a Markdown link label closing at
/// `close_bracket`, allowing single line wraps inside the label and stopping
/// at blank lines.
fn find_link_label_open(characters: &[char], close_bracket: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut pos = close_bracket;
    while pos > 0 {
        pos -= 1;
        let escaped = pos > 0 && characters[pos - 1] == '\\';
        match characters[pos] {
            '\n' if pos > 0 && characters[pos - 1] == '\n' => return None,
            ']' if !escaped => depth += 1,
            '[' if !escaped => {
                if depth == 0 {
                    return Some(pos);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

/// Whether text after a `<` opens an autolink: a scheme, then a colon.
fn is_autolink(after: &[char]) -> bool {
    let scheme = after
        .iter()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        .count();
    scheme >= 2 && after.get(scheme) == Some(&':')
}

/// Blanks each bare `http://` or `https://` URL, up to the next whitespace.
fn blank_urls(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        output.push_str(&rest[..start]);
        let url = &rest[start..];
        let end = url.find(char::is_whitespace).unwrap_or(url.len());
        output.extend(std::iter::repeat_n(' ', url[..end].chars().count()));
        rest = &url[end..];
    }
    output.push_str(rest);
    output
}
