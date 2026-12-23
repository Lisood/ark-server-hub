//! Paged search and replacement beyond `MATCH_LIMIT`.
use super::document;
use super::{ini, Replacement, MATCH_LIMIT};
use std::ops::Range;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_bounded(text: &str, range: &Range<usize>) -> bool {
    !text[..range.start].chars().next_back().is_some_and(is_word) && !text[range.end..].chars().next().is_some_and(is_word)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PageCursor {
    pub byte: usize,
    pub character: usize,
}

pub(super) struct SearchPage {
    pub starts: Vec<usize>,
    pub next: Option<PageCursor>,
}

/// Scan up to `page_size` character match offsets starting at `start`.
/// Returns the exact cursor of the next match when more matches follow.
pub(super) fn scan_search_page(
    text: &str,
    term: &str,
    match_case: bool,
    whole_word: bool,
    start: PageCursor,
    page_size: usize,
) -> SearchPage {
    if term.is_empty() || page_size == 0 || start.byte >= text.len() || term.len() > text.len() - start.byte {
        return SearchPage {
            starts: Vec::new(),
            next: None,
        };
    }
    let Some(tail) = text.get(start.byte..) else {
        return SearchPage {
            starts: Vec::new(),
            next: None,
        };
    };
    let folded_needle = (!match_case).then(|| term.to_ascii_lowercase());
    let needle = folded_needle.as_deref().unwrap_or(term);
    let mut starts = Vec::new();
    let mut last_byte = start.byte;
    let mut last_char = start.character;

    if term.contains(['\r', '\n']) {
        let folded_tail = (!match_case).then(|| tail.to_ascii_lowercase());
        let hay = folded_tail.as_deref().unwrap_or(tail);
        for (rel, _) in hay.match_indices(needle) {
            let range = start.byte + rel..start.byte + rel + term.len();
            if whole_word && !word_bounded(text, &range) {
                continue;
            }
            last_char += text[last_byte..range.start].chars().count();
            last_byte = range.start;
            if starts.len() < page_size {
                starts.push(last_char);
            } else {
                return SearchPage {
                    starts,
                    next: Some(PageCursor {
                        byte: range.start,
                        character: last_char,
                    }),
                };
            }
        }
        return SearchPage { starts, next: None };
    }

    let mut row_start = start.byte;
    for row in ini::rows(tail) {
        let row_end = row_start + row.len();
        let folded_row = (!match_case).then(|| row.to_ascii_lowercase());
        let hay = folded_row.as_deref().unwrap_or(row);
        for (rel, _) in hay.match_indices(needle) {
            let range = row_start + rel..row_start + rel + term.len();
            if whole_word && !word_bounded(text, &range) {
                continue;
            }
            last_char += text[last_byte..range.start].chars().count();
            last_byte = range.start;
            if starts.len() < page_size {
                starts.push(last_char);
            } else {
                return SearchPage {
                    starts,
                    next: Some(PageCursor {
                        byte: range.start,
                        character: last_char,
                    }),
                };
            }
        }
        last_char += text[last_byte..row_end].chars().count();
        last_byte = row_end;
        row_start = row_end;
    }
    SearchPage { starts, next: None }
}

pub(super) struct PagedSearch {
    revision: u64,
    term: String,
    match_case: bool,
    whole_word: bool,
    page_size: usize,
    pub page: usize,
    page_starts: Vec<PageCursor>,
    pub current_count: usize,
    pub next: Option<PageCursor>,
}

impl PagedSearch {
    pub fn start(revision: u64, text: &str, term: &str, match_case: bool, whole_word: bool, page_size: usize) -> (Self, Vec<usize>) {
        let page_size = page_size.max(1);
        let first = PageCursor::default();
        let scanned = scan_search_page(text, term, match_case, whole_word, first, page_size);
        let state = Self {
            revision,
            term: term.to_owned(),
            match_case,
            whole_word,
            page_size,
            page: 0,
            page_starts: vec![first],
            current_count: scanned.starts.len(),
            next: scanned.next,
        };
        (state, scanned.starts)
    }

    pub fn matches_query(&self, revision: u64, term: &str, match_case: bool, whole_word: bool) -> bool {
        self.revision == revision && self.term == term && self.match_case == match_case && self.whole_word == whole_word
    }

    pub fn is_paged(&self) -> bool {
        self.page > 0 || self.next.is_some()
    }

    pub fn has_prev(&self) -> bool {
        self.page > 0
    }

    pub fn has_next(&self) -> bool {
        self.next.is_some()
    }

    pub fn global_offset(&self) -> usize {
        self.page.saturating_mul(self.page_size)
    }

    pub fn next_page(&mut self, text: &str) -> Option<Vec<usize>> {
        let cursor = self.next?;
        let scanned = scan_search_page(text, &self.term, self.match_case, self.whole_word, cursor, self.page_size);
        if scanned.starts.is_empty() {
            self.next = None;
            return None;
        }
        self.page += 1;
        if self.page_starts.len() == self.page {
            self.page_starts.push(cursor);
        } else if let Some(slot) = self.page_starts.get_mut(self.page) {
            *slot = cursor;
        }
        self.current_count = scanned.starts.len();
        self.next = scanned.next;
        Some(scanned.starts)
    }

    pub fn prev_page(&mut self, text: &str) -> Option<Vec<usize>> {
        let target = self.page.checked_sub(1)?;
        let cursor = *self.page_starts.get(target)?;
        let scanned = scan_search_page(text, &self.term, self.match_case, self.whole_word, cursor, self.page_size);
        self.page = target;
        self.current_count = scanned.starts.len();
        self.next = scanned.next;
        Some(scanned.starts)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ReplaceCursor {
    pub target: usize,
    pub line_start: usize,
    pub byte: usize,
    pub line: usize,
}

pub(super) struct ReplaceTarget<'a> {
    pub at: usize,
    pub text: &'a str,
    pub scope: Range<usize>,
}

pub(super) struct ReplacementPage {
    pub hits: Vec<Replacement>,
    pub next: Option<ReplaceCursor>,
}

/// Scan up to `page_size` replaceable matches across one or two files, skipping
/// sensitive lines before applying the page limit.
pub(super) fn scan_replacement_page(
    targets: &[ReplaceTarget<'_>],
    term: &str,
    case: bool,
    word: bool,
    start: ReplaceCursor,
    page_size: usize,
) -> ReplacementPage {
    let mut hits = Vec::new();
    if term.is_empty() || term.contains(['\r', '\n']) || page_size == 0 {
        return ReplacementPage { hits, next: None };
    }
    let folded_needle = (!case).then(|| term.to_ascii_lowercase());
    let needle = folded_needle.as_deref().unwrap_or(term);

    for (t_idx, target) in targets.iter().enumerate().skip(start.target) {
        if target.scope.is_empty() {
            continue;
        }
        let (mut offset, mut line, min_byte) = if t_idx == start.target {
            (start.line_start.min(target.text.len()), start.line, start.byte)
        } else {
            (0, 0, target.scope.start)
        };
        let Some(slice) = target.text.get(offset..) else {
            continue;
        };
        for row in ini::rows(slice) {
            let row_start = offset;
            offset += row.len();
            let row_line = line;
            line += 1;
            if row_start >= target.scope.end {
                break;
            }
            if offset <= target.scope.start || offset <= min_byte {
                continue;
            }
            let from = row_start.max(target.scope.start).max(min_byte);
            let to = offset.min(target.scope.end);
            let Some(part) = target.text.get(from..to) else {
                continue;
            };
            let folded = (!case).then(|| part.to_ascii_lowercase());
            let mut matches = folded.as_deref().unwrap_or(part).match_indices(needle).peekable();
            if matches.peek().is_none() || document::sensitive(row) {
                continue;
            }
            for (i, _) in matches {
                let range = from + i..from + i + term.len();
                if word && !word_bounded(target.text, &range) {
                    continue;
                }
                if hits.len() < page_size {
                    hits.push(Replacement {
                        at: target.at,
                        line: row_line + 1,
                        range,
                        checked: true,
                    });
                } else {
                    return ReplacementPage {
                        hits,
                        next: Some(ReplaceCursor {
                            target: t_idx,
                            line_start: row_start,
                            byte: range.start,
                            line: row_line,
                        }),
                    };
                }
            }
        }
    }
    ReplacementPage { hits, next: None }
}

/// Names the limit the caller passes, `MAX_REPLACED_BYTES`.
pub(super) const TOO_LARGE: &str =
    "Nothing was replaced. The file would be over the 16 MiB limit for a replacement. Narrow the search or the scope.";

pub(super) struct ReplaceAllOutcome {
    pub primary: Option<String>,
    pub secondary: Option<String>,
    pub count: usize,
}

fn replace_all_one(
    target: &ReplaceTarget<'_>,
    term: &str,
    replacement: &str,
    case: bool,
    word: bool,
    max_bytes: usize,
) -> Result<(Option<String>, usize), &'static str> {
    if term.is_empty() || term.contains(['\r', '\n']) || target.scope.is_empty() {
        return Ok((None, 0));
    }
    let folded_needle = (!case).then(|| term.to_ascii_lowercase());
    let needle = folded_needle.as_deref().unwrap_or(term);
    let mut result = String::new();
    let mut copied_end = 0;
    let mut offset = 0;
    let mut count = 0;

    for row in ini::rows(target.text) {
        let row_start = offset;
        offset += row.len();
        if row_start >= target.scope.end {
            break;
        }
        if offset <= target.scope.start {
            continue;
        }
        let from = row_start.max(target.scope.start);
        let to = offset.min(target.scope.end);
        let Some(part) = target.text.get(from..to) else {
            continue;
        };
        let folded = (!case).then(|| part.to_ascii_lowercase());
        let mut matches = folded.as_deref().unwrap_or(part).match_indices(needle).peekable();
        if matches.peek().is_none() || document::sensitive(row) {
            continue;
        }
        for (i, _) in matches {
            let range = from + i..from + i + term.len();
            if word && !word_bounded(target.text, &range) {
                continue;
            }
            let prefix = target.text.get(copied_end..range.start).ok_or("Invalid replacement range.")?;
            let next_len = result.len().saturating_add(prefix.len()).saturating_add(replacement.len());
            if next_len > max_bytes {
                return Err(TOO_LARGE);
            }
            result.push_str(prefix);
            result.push_str(replacement);
            copied_end = range.end;
            count += 1;
        }
    }

    if count == 0 {
        return Ok((None, 0));
    }
    let tail = target.text.get(copied_end..).ok_or("Invalid replacement tail.")?;
    if result.len().saturating_add(tail.len()) > max_bytes {
        return Err(TOO_LARGE);
    }
    result.push_str(tail);
    Ok((Some(result), count))
}

/// Stream replacements across every page in one or two targets without storing
/// all match structs in memory. Sensitive lines are skipped and `max_bytes` is
/// enforced atomically before returning either modified text.
pub(super) fn replace_all_scoped(
    targets: &[ReplaceTarget<'_>],
    term: &str,
    replacement: &str,
    case: bool,
    word: bool,
    max_bytes: usize,
) -> Result<ReplaceAllOutcome, &'static str> {
    let mut primary = None;
    let mut secondary = None;
    let mut total = 0;
    if let Some(first) = targets.first() {
        let (updated, n) = replace_all_one(first, term, replacement, case, word, max_bytes)?;
        primary = updated;
        total += n;
    }
    if let Some(second) = targets.get(1) {
        let (updated, n) = replace_all_one(second, term, replacement, case, word, max_bytes)?;
        secondary = updated;
        total += n;
    }
    Ok(ReplaceAllOutcome {
        primary,
        secondary,
        count: total,
    })
}

pub(super) const DEFAULT_REPLACE_PAGE: usize = MATCH_LIMIT;
