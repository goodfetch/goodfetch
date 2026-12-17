//! PDF reading-order layout block assembly and text/Markdown rendering.

use std::collections::BTreeMap;

use goodfetch_protocol::convert::{LayoutBlock, LayoutBlockKind};

use super::stream::{RawPageOutcome, TextSpan};

pub(super) fn compute_body_font_size(pages: &[(u32, RawPageOutcome)]) -> f64 {
    let mut histogram: BTreeMap<u32, usize> = BTreeMap::new();
    for (_, outcome) in pages {
        if let RawPageOutcome::Parsed { spans, .. } = outcome {
            for span in spans {
                let len = span.text.trim().chars().count();
                if len == 0 {
                    continue;
                }
                let bucket = to_centipt_u32(span.font_size_pt);
                *histogram.entry(bucket).or_insert(0) += len;
            }
        }
    }
    histogram
        .into_iter()
        .max_by_key(|(_, chars)| *chars)
        .map_or(12.0, |(centipt, _)| f64::from(centipt) / 100.0)
}

#[derive(Clone, Debug)]
struct TextLine {
    x_pt: f64,
    top_y_pt: f64,
    right_pt: f64,
    font_size_pt: f64,
    text: String,
}

pub(super) fn build_layout_blocks(
    page_num: u32,
    spans: &[TextSpan],
    body_font_size: f64,
) -> Vec<LayoutBlock> {
    let mut visible: Vec<&TextSpan> = spans
        .iter()
        .filter(|span| !span.text.trim().is_empty())
        .collect();
    if visible.is_empty() {
        return Vec::new();
    }

    // Sort by a strict total order (y ascending, then x ascending) so `sort_by`
    // can never violate transitivity on staggered baselines; line bucketing and
    // per-line x sorting happen in a separate pass below.
    visible.sort_by(|a, b| {
        a.top_y_pt
            .total_cmp(&b.top_y_pt)
            .then_with(|| a.x_pt.total_cmp(&b.x_pt))
    });

    let lines = merge_spans_into_lines(visible);
    let grouped = group_lines_into_blocks(lines, body_font_size);

    let mut blocks = Vec::with_capacity(grouped.len());
    for (idx, group) in grouped.into_iter().enumerate() {
        if let Some(block) = finalize_layout_block(page_num, idx, &group, body_font_size) {
            blocks.push(block);
        }
    }
    blocks
}

fn merge_spans_into_lines(visible: Vec<&TextSpan>) -> Vec<TextLine> {
    let mut bands: Vec<(f64, f64, Vec<&TextSpan>)> = Vec::new();
    for span in visible {
        if let Some((anchor_y, min_font, band)) = bands.last_mut() {
            let y_tol = (min_font.min(span.font_size_pt) * 0.45).max(2.0);
            if (span.top_y_pt - *anchor_y).abs() <= y_tol {
                *min_font = min_font.min(span.font_size_pt);
                band.push(span);
                continue;
            }
        }
        bands.push((span.top_y_pt, span.font_size_pt, vec![span]));
    }

    let mut lines: Vec<TextLine> = Vec::with_capacity(bands.len());
    for (_, _, mut band) in bands {
        band.sort_by(|a, b| {
            a.x_pt
                .total_cmp(&b.x_pt)
                .then_with(|| a.top_y_pt.total_cmp(&b.top_y_pt))
        });

        let mut current: Option<TextLine> = None;
        for span in band {
            let span_text = normalize_span_text(&span.text);
            if span_text.is_empty() {
                continue;
            }
            let span_right = span.x_pt + span.width_pt;
            if let Some(line) = current.as_mut() {
                let gap = span.x_pt - line.right_pt;
                let needs_space = gap > (span.font_size_pt * 0.18).max(1.5)
                    && !line.text.ends_with(' ')
                    && !span_text.starts_with(' ');
                if needs_space {
                    line.text.push(' ');
                }
                line.text.push_str(&span_text);
                line.right_pt = line.right_pt.max(span_right);
                line.font_size_pt = line.font_size_pt.max(span.font_size_pt);
            } else {
                current = Some(TextLine {
                    x_pt: span.x_pt,
                    top_y_pt: span.top_y_pt,
                    right_pt: span_right,
                    font_size_pt: span.font_size_pt,
                    text: span_text,
                });
            }
        }
        if let Some(line) = current {
            lines.push(line);
        }
    }
    lines
}

fn group_lines_into_blocks(lines: Vec<TextLine>, body_font_size: f64) -> Vec<Vec<TextLine>> {
    let mut grouped: Vec<Vec<TextLine>> = Vec::new();
    for line in lines {
        let start_new = match grouped.last().and_then(|group| group.last()) {
            None => true,
            Some(prev) => {
                let line_height = prev.font_size_pt.max(line.font_size_pt).max(8.0);
                let vertical_gap = (line.top_y_pt - prev.top_y_pt).abs();
                let font_jump = (line.font_size_pt - prev.font_size_pt).abs() > 1.5;
                let heading_transition = is_heading_font(prev.font_size_pt, body_font_size)
                    != is_heading_font(line.font_size_pt, body_font_size);
                vertical_gap > line_height * 1.65 || font_jump || heading_transition
            }
        };
        if start_new {
            grouped.push(vec![line]);
        } else if let Some(group) = grouped.last_mut() {
            group.push(line);
        }
    }
    grouped
}

fn finalize_layout_block(
    page_num: u32,
    idx: usize,
    group: &[TextLine],
    body_font_size: f64,
) -> Option<LayoutBlock> {
    let min_x = group.iter().map(|l| l.x_pt).fold(f64::INFINITY, f64::min);
    let max_right = group
        .iter()
        .map(|l| l.right_pt)
        .fold(f64::NEG_INFINITY, f64::max);
    let top_y = group
        .iter()
        .map(|l| l.top_y_pt)
        .fold(f64::INFINITY, f64::min);
    let bottom_y = group
        .iter()
        .map(|l| l.top_y_pt + l.font_size_pt)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_font = group.iter().map(|l| l.font_size_pt).fold(0.0_f64, f64::max);
    let text = group
        .iter()
        .map(|l| l.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    let kind = if is_heading_font(max_font, body_font_size) && text.chars().count() <= 160 {
        LayoutBlockKind::Heading
    } else {
        LayoutBlockKind::Paragraph
    };
    Some(LayoutBlock {
        page: page_num,
        index: u32::try_from(idx).unwrap_or(u32::MAX),
        x_centipt: to_centipt_i32(min_x),
        y_centipt: to_centipt_i32(top_y),
        width_centipt: to_centipt_u32((max_right - min_x).max(0.0)),
        height_centipt: to_centipt_u32((bottom_y - top_y).max(max_font)),
        font_size_centipt: Some(to_centipt_u32(max_font)),
        kind,
        text,
    })
}

fn is_heading_font(font_size_pt: f64, body_font_size_pt: f64) -> bool {
    font_size_pt >= (body_font_size_pt * 1.25).max(body_font_size_pt + 2.0)
}

fn normalize_span_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_space = false;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_owned()
}

pub(super) fn render_blocks_text(blocks: &[LayoutBlock]) -> String {
    blocks
        .iter()
        .map(|block| block.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(super) fn render_blocks_markdown(blocks: &[LayoutBlock], body_font_size_pt: f64) -> String {
    blocks
        .iter()
        .map(|block| match block.kind {
            LayoutBlockKind::Heading => {
                let font_pt = block
                    .font_size_centipt
                    .map_or(body_font_size_pt, |c| f64::from(c) / 100.0);
                if font_pt >= body_font_size_pt * 1.55 {
                    format!("# {}", block.text)
                } else {
                    format!("## {}", block.text)
                }
            }
            LayoutBlockKind::Paragraph => block.text.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to i32::MIN..=i32::MAX before conversion"
)]
fn to_centipt_i32(pt: f64) -> i32 {
    if !pt.is_finite() {
        return 0;
    }
    let scaled = (pt * 100.0).round();
    scaled.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0.0..=u32::MAX before conversion"
)]
fn to_centipt_u32(pt: f64) -> u32 {
    if !pt.is_finite() || pt <= 0.0 {
        return 0;
    }
    let scaled = (pt * 100.0).round();
    scaled.clamp(0.0, f64::from(u32::MAX)) as u32
}
