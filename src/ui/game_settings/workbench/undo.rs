//! Per-document 32 MiB undo budget, oversized-edit guard, and giant-line slice splicing.
use super::{egui, ini, Shared};
use std::collections::VecDeque;
use std::ops::Range;

pub(super) const MAX_UNDO_BYTES: usize = 32 << 20;
const MAX_WIDGET_UNDOS: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UndoPatch {
    pub start: usize,
    pub removed: String,
    pub inserted: String,
    pub cursor_before: usize,
    pub cursor_after: usize,
}

pub(super) enum EditDiff {
    Unchanged,
    Fits(UndoPatch),
    Oversized { needed: usize, budget: usize },
}

fn minimal_diff_bounds(before: &str, after: &str) -> Option<(usize, usize, usize)> {
    if before == after {
        return None;
    }
    let common_prefix = before.as_bytes().iter().zip(after.as_bytes()).take_while(|(a, b)| a == b).count();
    let prefix = before.floor_char_boundary(common_prefix);
    let before_tail = &before.as_bytes()[prefix..];
    let after_tail = &after.as_bytes()[prefix..];
    let mut suffix = before_tail
        .iter()
        .rev()
        .zip(after_tail.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0 && (!before.is_char_boundary(before.len() - suffix) || !after.is_char_boundary(after.len() - suffix)) {
        suffix -= 1;
    }
    Some((prefix, before.len() - suffix, after.len() - suffix))
}

impl UndoPatch {
    pub fn bytes(&self) -> usize {
        self.removed.len().saturating_add(self.inserted.len())
    }

    /// Compute the minimal UTF-8 char-boundary patch without allocating if it exceeds `budget`.
    pub fn try_diff(before: &str, after: &str, cursor_before: usize, cursor_after: usize, budget: usize) -> EditDiff {
        let Some((prefix, before_end, after_end)) = minimal_diff_bounds(before, after) else {
            return EditDiff::Unchanged;
        };
        let needed = (before_end - prefix).saturating_add(after_end - prefix);
        if needed > budget {
            return EditDiff::Oversized { needed, budget };
        }
        EditDiff::Fits(Self {
            start: prefix,
            removed: before[prefix..before_end].to_owned(),
            inserted: after[prefix..after_end].to_owned(),
            cursor_before,
            cursor_after,
        })
    }

    pub fn try_window_diff(
        window_start: usize,
        before_window: &str,
        after_window: &str,
        cursor_before: usize,
        cursor_after: usize,
        budget: usize,
    ) -> EditDiff {
        match Self::try_diff(before_window, after_window, cursor_before, cursor_after, budget) {
            EditDiff::Fits(mut patch) => {
                patch.start = patch.start.saturating_add(window_start);
                EditDiff::Fits(patch)
            }
            other => other,
        }
    }
}

pub(super) struct DocumentUndo {
    budget: usize,
    total_bytes: usize,
    undos: VecDeque<UndoPatch>,
    redos: Vec<UndoPatch>,
}

impl Default for DocumentUndo {
    fn default() -> Self {
        Self {
            budget: MAX_UNDO_BYTES,
            total_bytes: 0,
            undos: VecDeque::new(),
            redos: Vec::new(),
        }
    }
}

impl DocumentUndo {
    #[cfg(test)]
    pub fn with_budget(budget: usize) -> Self {
        Self {
            budget,
            ..Default::default()
        }
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn remaining_budget(&self) -> usize {
        self.budget.saturating_sub(self.total_bytes)
    }

    pub fn can_undo(&self) -> bool {
        !self.undos.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redos.is_empty()
    }

    pub fn clear(&mut self) {
        self.undos.clear();
        self.redos.clear();
        self.total_bytes = 0;
    }

    /// Record a patch within the per-document byte budget, evicting oldest entries first.
    /// Returns `false` without mutating existing history if the patch alone exceeds the budget.
    pub fn record(&mut self, patch: UndoPatch) -> bool {
        let size = patch.bytes();
        if size > self.budget {
            return false;
        }
        for dropped in self.redos.drain(..) {
            self.total_bytes = self.total_bytes.saturating_sub(dropped.bytes());
        }
        while self.total_bytes.saturating_add(size) > self.budget {
            let Some(oldest) = self.undos.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(oldest.bytes());
        }
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.undos.push_back(patch);
        true
    }

    pub fn undo(&mut self, text: &mut String) -> Option<usize> {
        let patch = self.undos.pop_back()?;
        let end = patch.start.checked_add(patch.inserted.len())?;
        if text.get(patch.start..end) != Some(patch.inserted.as_str()) {
            self.clear();
            return None;
        }
        text.replace_range(patch.start..end, &patch.removed);
        let cursor = patch.cursor_before;
        self.redos.push(patch);
        Some(cursor)
    }

    pub fn redo(&mut self, text: &mut String) -> Option<usize> {
        let patch = self.redos.pop()?;
        let end = patch.start.checked_add(patch.removed.len())?;
        if text.get(patch.start..end) != Some(patch.removed.as_str()) {
            self.clear();
            return None;
        }
        text.replace_range(patch.start..end, &patch.inserted);
        let cursor = patch.cursor_after;
        self.undos.push_back(patch);
        Some(cursor)
    }
}

/// Cap `egui::TextEdit`'s built-in snapshot undoer so its retained buffer copies
/// stay within the remaining per-document 32 MiB budget.
pub(super) fn widget_max_undos(buffer_bytes: usize, remaining_budget: usize) -> usize {
    let slot = buffer_bytes.max(4096);
    (remaining_budget / slot).saturating_sub(2).min(MAX_WIDGET_UNDOS)
}

pub(super) fn bound_widget_undoer(
    ctx: &egui::Context,
    id: egui::Id,
    buffer_bytes: usize,
    remaining_budget: usize,
    cached_cap: &mut Option<(egui::Id, usize)>,
) {
    let max_undos = widget_max_undos(buffer_bytes, remaining_budget);
    let make_undoer = || {
        egui::util::undoer::Undoer::with_settings(egui::util::undoer::Settings {
            max_undos,
            ..Default::default()
        })
    };
    match *cached_cap {
        Some((prev_id, prev_cap)) if prev_id == id && max_undos >= prev_cap => {}
        Some((prev_id, _)) if prev_id == id => {
            if let Some(mut state) = egui::widgets::text_edit::TextEditState::load(ctx, id) {
                state.set_undoer(make_undoer());
                state.store(ctx, id);
            }
            *cached_cap = Some((id, max_undos));
        }
        _ => {
            if egui::widgets::text_edit::TextEditState::load(ctx, id).is_none() {
                let mut state = egui::widgets::text_edit::TextEditState::default();
                state.set_undoer(make_undoer());
                state.store(ctx, id);
            }
            *cached_cap = Some((id, max_undos));
        }
    }
}

pub(super) struct OversizedEdit {
    pub revision: u64,
    pub file_slot: usize,
    pub label: String,
    pub next_text: String,
    pub other_next: Option<String>,
    pub needed_bytes: usize,
    pub budget_bytes: usize,
    pub checkpointing: Option<Shared<Result<(), String>>>,
    pub error: Option<String>,
}

/// The most `ini_guard::history` will read back of the newest protected copy. Keep the two in step.
pub(super) const MAX_CHECKPOINT_BYTES: usize = 24 << 20;

/// A checkpoint is the only way back from an edit too large to undo, and History is the only way to
/// reach it. `texts` are the lengths of the files it would copy.
pub(super) fn checkpoint_recoverable(texts: impl IntoIterator<Item = usize>) -> bool {
    texts.into_iter().all(|bytes| bytes <= MAX_CHECKPOINT_BYTES)
}

pub(super) fn format_bytes(bytes: usize) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LongLineEdit {
    pub line_start: usize,
    pub abs_range: Range<usize>,
    pub prefix_chars: usize,
    pub generation: u64,
}

/// Splice an edited slice back into the complete document without ever replacing
/// bytes outside `edit.abs_range`.
pub(super) fn apply_long_line_slice(
    full_text: &mut String,
    edit: &mut LongLineEdit,
    page_window: &mut Option<(usize, Range<usize>)>,
    replacement: &str,
) -> Result<Range<usize>, &'static str> {
    let range = edit.abs_range.clone();
    if range.start > range.end
        || range.end > full_text.len()
        || !full_text.is_char_boundary(range.start)
        || !full_text.is_char_boundary(range.end)
    {
        return Err("The edited slice is out of date. Reopen this part and try again.");
    }
    let old_len = range.len();
    let next_total = full_text.len().saturating_sub(old_len).saturating_add(replacement.len());
    if next_total as u64 > ini::MAX_LOCAL_BYTES {
        return Err("This edit exceeds the 64 MiB local file limit.");
    }
    let start = range.start;
    full_text.replace_range(range, replacement);
    let new_range = start..start + replacement.len();
    edit.abs_range = new_range.clone();
    if let Some((_, window)) = page_window.as_mut() {
        window.end = window.end.saturating_sub(old_len).saturating_add(replacement.len());
    }
    Ok(new_range)
}
