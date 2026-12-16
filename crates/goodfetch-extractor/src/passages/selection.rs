//! Local passage ranking and exact/estimated token budgeting (spec #4757, ticket #4866).
//!
//! Runs strictly on demand when [`PassageSelection`] is supplied: ordinary
//! Markdown output and unbudgeted passage extraction perform zero ranking,
//! similarity, chunking, or `tiktoken-rs` tokenizer work.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::page::{
    BudgetReport, OversizedUnit, Passage, PassageChunk, PassageKind, PassageRankMode, PassageRef,
    PassageSelection, TokenCount, TokenCountMode,
};

use super::links::LinkNumberer;
use super::{is_closing_fence, opening_fence};

/// Counter name for exact `o200k_base` token counts.
pub const EXACT_TOKEN_COUNTER: &str = "o200k_base";

/// Counter name for character-based estimated token counts.
pub const ESTIMATE_TOKEN_COUNTER: &str = "utf8_chars_div_4";

/// One extracted passage paired with its enclosing Markdown heading lines so
/// chunk serialization can repeat headings accurately.
#[derive(Clone, Debug)]
pub(crate) struct PassageEntry {
    pub(crate) passage: Passage,
    pub(crate) heading_lines: Vec<String>,
}

/// Counts tokens in `text` under `mode`, returning an explicitly labeled
/// [`TokenCount`]. Never touches `tiktoken-rs` in [`TokenCountMode::Estimate`],
/// and uses ordinary encoding so special-token literals in untrusted documents
/// cannot bypass token budgets.
#[must_use]
pub fn count_tokens(text: &str, mode: TokenCountMode) -> TokenCount {
    match mode {
        TokenCountMode::Exact => {
            let bpe = tiktoken_rs::o200k_base_singleton();
            let tokens = u64::try_from(bpe.encode_ordinary(text).len()).unwrap_or(u64::MAX);
            TokenCount {
                tokens,
                mode: TokenCountMode::Exact,
                counter: EXACT_TOKEN_COUNTER.to_owned(),
            }
        }
        TokenCountMode::Estimate => {
            let chars = text.chars().count();
            let tokens = u64::try_from(chars.div_ceil(4)).unwrap_or(u64::MAX);
            TokenCount {
                tokens,
                mode: TokenCountMode::Estimate,
                counter: ESTIMATE_TOKEN_COUNTER.to_owned(),
            }
        }
    }
}

/// Applies local ranking and/or token budgeting to `entries` according to
/// `selection`, returning the ordered [`Passage`] list, complete [`PassageChunk`]s,
/// and optional [`BudgetReport`].
pub(crate) fn apply_selection(
    canonical_markdown: &str,
    mut entries: Vec<PassageEntry>,
    selection: &PassageSelection,
) -> (Vec<Passage>, Vec<PassageChunk>, Option<BudgetReport>) {
    if let Some(query) = selection
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        let rank_mode = selection.rank.unwrap_or(PassageRankMode::Keyword);
        rank_entries(&mut entries, query, rank_mode);
    }

    let (chunks, budget) = match selection.max_tokens {
        Some(max_tokens) => {
            let count_mode = selection.token_count.unwrap_or(TokenCountMode::Exact);
            let (chunks, report) = budget_entries(
                canonical_markdown,
                &entries,
                max_tokens,
                count_mode,
                selection.numbered_links,
            );
            (chunks, Some(report))
        }
        None => (Vec::new(), None),
    };

    let passages = entries.into_iter().map(|entry| entry.passage).collect();
    (passages, chunks, budget)
}

fn rank_entries(entries: &mut [PassageEntry], query: &str, mode: PassageRankMode) {
    let query_terms = tokenize_terms(query);
    if query_terms.is_empty() {
        for entry in entries.iter_mut() {
            entry.passage.score = Some(0);
        }
        entries.sort_by_key(|entry| entry.passage.citation.start);
        return;
    }

    let query_unique: BTreeSet<&str> = query_terms.iter().map(String::as_str).collect();
    let query_tf = term_frequencies(&query_terms);
    let query_trigrams = trigram_frequencies(&query_terms);

    for entry in entries.iter_mut() {
        let mut combined = String::new();
        for heading in &entry.passage.heading_path {
            combined.push_str(heading);
            combined.push(' ');
        }
        combined.push_str(&entry.passage.excerpt);
        let doc_terms = tokenize_terms(&combined);
        let score = match mode {
            PassageRankMode::Keyword => keyword_score(&query_unique, &doc_terms),
            PassageRankMode::Similarity => similarity_score(&query_tf, &query_trigrams, &doc_terms),
        };
        entry.passage.score = Some(score);
    }

    // Deterministic ranking: highest score first, ties broken strictly by canonical start byte.
    entries.sort_by(|a, b| {
        b.passage
            .score
            .cmp(&a.passage.score)
            .then_with(|| a.passage.citation.start.cmp(&b.passage.citation.start))
    });
}

fn tokenize_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }
    terms
}

fn term_frequencies(terms: &[String]) -> BTreeMap<&str, u64> {
    let mut freq = BTreeMap::new();
    for term in terms {
        *freq.entry(term.as_str()).or_insert(0) += 1;
    }
    freq
}

fn trigram_frequencies(terms: &[String]) -> BTreeMap<String, u64> {
    let mut freq = BTreeMap::new();
    for term in terms {
        let chars: Vec<char> = term.chars().collect();
        if chars.len() <= 3 {
            *freq.entry(term.clone()).or_insert(0) += 1;
            continue;
        }
        for window in chars.windows(3) {
            let gram: String = window.iter().collect();
            *freq.entry(gram).or_insert(0) += 1;
        }
    }
    freq
}

fn keyword_score(query_unique: &BTreeSet<&str>, doc_terms: &[String]) -> u32 {
    if query_unique.is_empty() || doc_terms.is_empty() {
        return 0;
    }
    let mut matched_unique = BTreeSet::new();
    let mut total_hits: u64 = 0;
    for term in doc_terms {
        if query_unique.contains(term.as_str()) {
            matched_unique.insert(term.as_str());
            total_hits += 1;
        }
    }
    if matched_unique.is_empty() {
        return 0;
    }
    let denom = u64::try_from(query_unique.len()).unwrap_or(1);
    let coverage = (u64::try_from(matched_unique.len()).unwrap_or(0) * 7_000) / denom;
    let tf_cap = denom.saturating_mul(3);
    let tf = (total_hits.min(tf_cap) * 3_000) / tf_cap;
    u32::try_from((coverage + tf).min(10_000)).unwrap_or(10_000)
}

fn similarity_score(
    query_tf: &BTreeMap<&str, u64>,
    query_trigrams: &BTreeMap<String, u64>,
    doc_terms: &[String],
) -> u32 {
    if doc_terms.is_empty() {
        return 0;
    }
    let doc_tf = term_frequencies(doc_terms);
    let doc_trigrams = trigram_frequencies(doc_terms);
    let term_cos = cosine(query_tf, &doc_tf);
    let gram_cos = cosine(query_trigrams, &doc_trigrams);
    let blended = (term_cos * 0.6) + (gram_cos * 0.4);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "blended cosine similarity is bounded in [0.0, 1.0], scaled to 0..=10_000"
    )]
    let bps = (blended.clamp(0.0, 1.0) * 10_000.0).round() as u32;
    bps.min(10_000)
}

fn cosine<K: Ord>(a: &BTreeMap<K, u64>, b: &BTreeMap<K, u64>) -> f64 {
    let mut dot = 0.0_f64;
    let mut norm_a = 0.0_f64;
    let mut norm_b = 0.0_f64;
    for (k, &v) in a {
        let vf = u64_to_f64(v);
        norm_a += vf * vf;
        if let Some(&bv) = b.get(k) {
            dot += vf * u64_to_f64(bv);
        }
    }
    for &v in b.values() {
        let vf = u64_to_f64(v);
        norm_b += vf * vf;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot / (norm_a.sqrt() * norm_b.sqrt())
    }
}

fn u64_to_f64(v: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "term frequencies are small integers where f64 precision is exact"
    )]
    let f = v as f64;
    f
}

struct ActiveChunk {
    heading_lines: Vec<String>,
    bodies: Vec<String>,
    citations: Vec<PassageRef>,
    text: String,
    token_count: TokenCount,
    link_numberer: Option<LinkNumberer>,
}

impl ActiveChunk {
    fn into_parts(self) -> (PassageChunk, Option<LinkNumberer>) {
        (
            PassageChunk {
                text: self.text,
                citations: self.citations,
                token_count: self.token_count,
            },
            self.link_numberer,
        )
    }
}

struct BudgetAccumulator {
    max_tokens: u32,
    mode: TokenCountMode,
    committed_links: Option<LinkNumberer>,
    chunks: Vec<PassageChunk>,
    committed_tokens: u64,
    active: Option<ActiveChunk>,
    truncated: bool,
    omitted_passages: u32,
    oversized_units: Vec<OversizedUnit>,
}

impl BudgetAccumulator {
    fn total_used(&self) -> u64 {
        self.committed_tokens
            + self
                .active
                .as_ref()
                .map_or(0, |chunk| chunk.token_count.tokens)
    }

    fn remaining(&self) -> u64 {
        u64::from(self.max_tokens).saturating_sub(self.total_used())
    }

    /// Link numberer reflecting all chunks committed so far plus the active chunk.
    fn current_links(&self) -> Option<LinkNumberer> {
        self.active
            .as_ref()
            .and_then(|active| active.link_numberer.clone())
            .or_else(|| self.committed_links.clone())
    }

    fn flush_active(&mut self) {
        if let Some(active) = self.active.take() {
            let (chunk, links) = active.into_parts();
            self.committed_tokens += chunk.token_count.tokens;
            if links.is_some() {
                self.committed_links = links;
            }
            self.chunks.push(chunk);
        }
    }

    fn push_entry(&mut self, entry: &PassageEntry) {
        let headings = effective_headings(&entry.passage, &entry.heading_lines);

        // First try extending the active chunk when it shares the exact heading hierarchy.
        if let Some(active) = &self.active
            && active.heading_lines == headings
        {
            let mut candidate_bodies: Vec<&str> =
                active.bodies.iter().map(String::as_str).collect();
            candidate_bodies.push(&entry.passage.excerpt);
            let mut candidate_links = self.committed_links.clone();
            let candidate_text =
                render_chunk(&headings, &candidate_bodies, candidate_links.as_mut());
            let candidate_tc = count_tokens(&candidate_text, self.mode);
            if self.committed_tokens + candidate_tc.tokens <= u64::from(self.max_tokens)
                && let Some(active) = &mut self.active
            {
                active.bodies.push(entry.passage.excerpt.clone());
                active.citations.push(entry.passage.citation.clone());
                active.text = candidate_text;
                active.token_count = candidate_tc;
                active.link_numberer = candidate_links;
                return;
            }
        }

        // Next check if the whole unit fits as a fresh self-contained chunk.
        let mut alone_links = self.current_links();
        let alone_text = render_chunk(&headings, &[&entry.passage.excerpt], alone_links.as_mut());
        let alone_tc = count_tokens(&alone_text, self.mode);
        if alone_tc.tokens <= self.remaining() {
            self.flush_active();
            self.active = Some(ActiveChunk {
                heading_lines: headings,
                bodies: vec![entry.passage.excerpt.clone()],
                citations: vec![entry.passage.citation.clone()],
                text: alone_text,
                token_count: alone_tc,
                link_numberer: alone_links,
            });
            return;
        }

        // Whole unit did not fit in remaining budget; try structured splitting for
        // multi-row tables (repeating header + separator) and multi-line code blocks
        // (repeating opening + closing fences).
        if self.try_split_structured(entry, &headings) {
            return;
        }

        if alone_tc.tokens > u64::from(self.max_tokens) {
            self.oversized_units.push(OversizedUnit {
                citation: entry.passage.citation.clone(),
                required: alone_tc,
                max_tokens: self.max_tokens,
            });
        } else {
            self.truncated = true;
            self.omitted_passages = self.omitted_passages.saturating_add(1);
        }
    }

    fn try_split_structured(&mut self, entry: &PassageEntry, headings: &[String]) -> bool {
        let parts = match entry.passage.kind {
            PassageKind::Table => split_table_parts(&entry.passage.excerpt),
            PassageKind::CodeBlock => split_code_block_parts(&entry.passage.excerpt),
            PassageKind::Heading
            | PassageKind::Paragraph
            | PassageKind::List
            | PassageKind::Blockquote => None,
        };
        let Some((prefix, items, suffix)) = parts else {
            return false;
        };

        let base_links = self.current_links();
        let build_piece = |count: usize| -> (String, Option<LinkNumberer>) {
            let mut body = String::new();
            body.push_str(&prefix);
            for item in &items[..count] {
                body.push('\n');
                body.push_str(item);
            }
            if !suffix.is_empty() {
                body.push('\n');
                body.push_str(&suffix);
            }
            let mut links = base_links.clone();
            let text = render_chunk(headings, &[&body], links.as_mut());
            (text, links)
        };

        let (first_text, first_links) = build_piece(1);
        let first_tc = count_tokens(&first_text, self.mode);
        if first_tc.tokens > u64::from(self.max_tokens) {
            self.oversized_units.push(OversizedUnit {
                citation: entry.passage.citation.clone(),
                required: first_tc,
                max_tokens: self.max_tokens,
            });
            return true;
        }

        let remaining = self.remaining();
        if first_tc.tokens > remaining {
            self.truncated = true;
            self.omitted_passages = self.omitted_passages.saturating_add(1);
            return true;
        }

        let mut lo = 1usize;
        let mut hi = items.len();
        let mut best_text = first_text;
        let mut best_tc = first_tc;
        let mut best_links = first_links;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let (cand_text, cand_links) = build_piece(mid);
            let cand_tc = count_tokens(&cand_text, self.mode);
            if cand_tc.tokens <= remaining {
                lo = mid;
                best_text = cand_text;
                best_tc = cand_tc;
                best_links = cand_links;
            } else {
                hi = mid - 1;
            }
        }
        let taken = lo;

        self.flush_active();
        self.committed_tokens += best_tc.tokens;
        if best_links.is_some() {
            self.committed_links = best_links;
        }
        self.chunks.push(PassageChunk {
            text: best_text,
            citations: vec![entry.passage.citation.clone()],
            token_count: best_tc,
        });
        if taken < items.len() {
            self.truncated = true;
        }
        true
    }
}

fn budget_entries(
    canonical_markdown: &str,
    entries: &[PassageEntry],
    max_tokens: u32,
    mode: TokenCountMode,
    numbered_links: bool,
) -> (Vec<PassageChunk>, BudgetReport) {
    let mut acc = BudgetAccumulator {
        max_tokens,
        mode,
        committed_links: numbered_links.then(|| LinkNumberer::for_document(canonical_markdown)),
        chunks: Vec::new(),
        committed_tokens: 0,
        active: None,
        truncated: false,
        omitted_passages: 0,
        oversized_units: Vec::new(),
    };
    for entry in entries {
        acc.push_entry(entry);
    }
    acc.flush_active();

    let counter = match mode {
        TokenCountMode::Exact => EXACT_TOKEN_COUNTER,
        TokenCountMode::Estimate => ESTIMATE_TOKEN_COUNTER,
    };
    let report = BudgetReport {
        max_tokens,
        used: TokenCount {
            tokens: acc.committed_tokens,
            mode,
            counter: counter.to_owned(),
        },
        truncated: acc.truncated,
        omitted_passages: acc.omitted_passages,
        oversized_units: acc.oversized_units,
    };
    (acc.chunks, report)
}

fn effective_headings(passage: &Passage, heading_lines: &[String]) -> Vec<String> {
    if passage.kind == PassageKind::Heading
        && heading_lines.last().is_some_and(|h| h == &passage.excerpt)
    {
        heading_lines[..heading_lines.len() - 1].to_vec()
    } else {
        heading_lines.to_vec()
    }
}

fn render_chunk(
    heading_lines: &[String],
    bodies: &[&str],
    link_numberer: Option<&mut LinkNumberer>,
) -> String {
    let mut raw = String::new();
    for line in heading_lines {
        if !raw.is_empty() {
            raw.push_str("\n\n");
        }
        raw.push_str(line);
    }
    for body in bodies {
        if body.is_empty() {
            continue;
        }
        if !raw.is_empty() {
            raw.push_str("\n\n");
        }
        raw.push_str(body);
    }
    match link_numberer {
        Some(numberer) => numberer.number_text(&raw),
        None => raw,
    }
}

fn split_table_parts(excerpt: &str) -> Option<(String, Vec<&str>, String)> {
    let mut lines = excerpt.lines();
    let header = lines.next()?;
    let sep = lines.next()?;
    let rows: Vec<&str> = lines.collect();
    if rows.len() <= 1 {
        return None;
    }
    let mut prefix = String::with_capacity(header.len() + 1 + sep.len());
    prefix.push_str(header);
    prefix.push('\n');
    prefix.push_str(sep);
    Some((prefix, rows, String::new()))
}

fn split_code_block_parts(excerpt: &str) -> Option<(String, Vec<&str>, String)> {
    let lines: Vec<&str> = excerpt.lines().collect();
    if lines.len() <= 2 {
        return None;
    }
    let open = *lines.first()?;
    let (fence_char, fence_len) = opening_fence(open)?;
    let last = *lines.last()?;
    let (body, close) = if is_closing_fence(last, fence_char, fence_len) {
        (lines[1..lines.len() - 1].to_vec(), last.to_owned())
    } else {
        let synthesized: String = std::iter::repeat_n(fence_char, fence_len).collect();
        (lines[1..].to_vec(), synthesized)
    };
    if body.len() <= 1 {
        return None;
    }
    Some((open.to_owned(), body, close))
}
