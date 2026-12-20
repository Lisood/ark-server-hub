//! Indentation guides and bounded diff/line navigation helpers.
use super::document;
use std::ops::Range;

pub(super) const TAB_WIDTH: usize = 4;
pub(super) const HUNK_PAGE_SIZE: usize = 64;
const MAX_LEADING_SCAN: usize = 256;
const MAX_GUIDES_PER_LINE: usize = 16;
const BLANK_LOOKAHEAD: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LineIndent {
    pub columns: usize,
    pub blank: bool,
}

/// Measure visual leading indentation in monospace columns (bounded scan).
pub(super) fn measure_indent(row: &str, tab_width: usize) -> LineIndent {
    let tab_width = tab_width.max(1);
    let body = row.trim_end_matches(['\r', '\n']);
    let mut columns = 0;
    for (seen, ch) in body.chars().enumerate() {
        if seen >= MAX_LEADING_SCAN {
            let blank = body[body.char_indices().nth(seen).map_or(body.len(), |(i, _)| i)..]
                .chars()
                .all(|c| matches!(c, ' ' | '\t'));
            return LineIndent { columns, blank };
        }
        match ch {
            ' ' => columns += 1,
            '\t' => columns += tab_width - (columns % tab_width),
            _ => return LineIndent { columns, blank: false },
        }
    }
    LineIndent { columns, blank: true }
}

/// Choose a 2-space or 4-space guide step from the visible lines.
pub(super) fn detect_indent_step<'a>(lines: impl IntoIterator<Item = &'a str>) -> usize {
    for row in lines.into_iter().take(256) {
        let body = row.trim_end_matches(['\r', '\n']);
        if body.starts_with('\t') {
            continue;
        }
        let spaces = body.bytes().take(MAX_LEADING_SCAN).take_while(|&b| b == b' ').count();
        if spaces >= 2 && spaces < body.len() && spaces % 4 != 0 && spaces % 2 == 0 {
            return 2;
        }
    }
    4
}

/// Effective indent columns for `index`, bridging blank lines between two
/// indented neighbours within a bounded window.
pub(super) fn effective_indent(indents: &[LineIndent], index: usize) -> usize {
    let Some(current) = indents.get(index) else {
        return 0;
    };
    if !current.blank {
        return current.columns;
    }
    let prev = indents[..index]
        .iter()
        .rev()
        .take(BLANK_LOOKAHEAD)
        .find(|line| !line.blank)
        .map(|line| line.columns);
    let next = indents
        .get(index + 1..)
        .into_iter()
        .flatten()
        .take(BLANK_LOOKAHEAD)
        .find(|line| !line.blank)
        .map(|line| line.columns);
    match (prev, next) {
        (Some(a), Some(b)) => a.min(b),
        _ => 0,
    }
}

/// Column offsets where vertical indentation guides should be drawn for a line.
pub(super) fn guide_columns(columns: usize, step: usize) -> impl Iterator<Item = usize> {
    let count = columns.checked_div(step).unwrap_or(0).min(MAX_GUIDES_PER_LINE);
    (0..count).map(move |level| level * step)
}

/// Innermost guide column for the active line, if indented.
pub(super) fn active_guide_column(indents: &[LineIndent], active_index: usize, step: usize) -> Option<usize> {
    if step == 0 {
        return None;
    }
    let columns = effective_indent(indents, active_index);
    let count = (columns / step).min(MAX_GUIDES_PER_LINE);
    count.checked_sub(1).map(|level| level * step)
}

pub(super) fn hunk_page_count(total: usize, page_size: usize) -> usize {
    if total == 0 || page_size == 0 {
        0
    } else {
        total.div_ceil(page_size)
    }
}

pub(super) fn hunk_page_range(total: usize, page: usize, page_size: usize) -> Range<usize> {
    let pages = hunk_page_count(total, page_size);
    if pages == 0 {
        return 0..0;
    }
    let clamped = page.min(pages - 1);
    let start = clamped * page_size;
    start..(start + page_size).min(total)
}

pub(super) fn hunk_page_for(index: usize, page_size: usize) -> usize {
    index.checked_div(page_size).unwrap_or(0)
}

/// Binary-search the next diff hunk strictly after `current_line`, wrapping to 0.
pub(super) fn next_hunk(hunks: &[document::Hunk], current_line: usize) -> Option<usize> {
    if hunks.is_empty() {
        return None;
    }
    let pos = hunks.partition_point(|h| h.line <= current_line);
    Some(if pos < hunks.len() { pos } else { 0 })
}

/// Binary-search the previous diff hunk strictly before `current_line`, wrapping to last.
pub(super) fn prev_hunk(hunks: &[document::Hunk], current_line: usize) -> Option<usize> {
    if hunks.is_empty() {
        return None;
    }
    let pos = hunks.partition_point(|h| h.line < current_line);
    Some(if pos > 0 { pos - 1 } else { hunks.len() - 1 })
}

/// Parse a 1-based line number and clamp it to `0..line_count`.
pub(super) fn clamp_goto_line(input: &str, line_count: usize) -> Option<usize> {
    let number = input.trim().parse::<usize>().ok()?;
    if number == 0 || line_count == 0 {
        return None;
    }
    Some(number.min(line_count) - 1)
}
