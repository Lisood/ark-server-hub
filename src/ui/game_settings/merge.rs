//! Review of a raw draft whose file changed on disk: the text the draft began from, the draft and the file now.
//! Whole lines only, as exact byte ranges of those three texts, so comments, repeated keys, order and line
//! endings pass through untouched. The encoding and its mark are the save's to keep.
use super::document;
use super::workbench::safe_row;
use super::*;
use std::ops::Range;

/// Keep large reviews responsive, with conflicts on the first pages.
const SHOWN: usize = 48;
/// Lines drawn of one version of one part.
const ROWS: usize = 40;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Version {
    Original,
    Draft,
    Disk,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Change {
    Same,
    /// Only this version changed these lines, or both changed them alike.
    Took(Version),
    /// Both changed lines that overlap or touch. Nothing is chosen for the user.
    Conflict(Option<Version>),
}

/// The same stretch of the file in each text. The parts of a merge cover all three texts in order.
pub(super) struct Part {
    pub base: Range<usize>,
    pub draft: Range<usize>,
    pub disk: Range<usize>,
    /// Its first line in the original, from 1.
    pub line: usize,
    pub change: Change,
}

pub(super) fn merge3(base: &str, draft: &str, disk: &str) -> Vec<Part> {
    let sides = [document::diff(base, draft), document::diff(base, disk)];
    let (mut next, mut pos, mut at, mut line) = ([0usize; 2], [0usize; 2], 0, 1);
    let mut parts: Vec<Part> = Vec::new();
    let mut add = |span: Range<usize>, pos: &mut [usize; 2], grew: [isize; 2], change: Change| {
        if span.is_empty() && grew == [0, 0] {
            return;
        }
        let ends = [0, 1].map(|side| (pos[side] + span.len()).saturating_add_signed(grew[side]));
        let rows = ini::rows(&base[span.clone()]).count();
        parts.push(Part {
            base: span,
            draft: pos[0]..ends[0],
            disk: pos[1]..ends[1],
            line,
            change,
        });
        line += rows;
        *pos = ends;
    };
    while let Some(start) = (0..2)
        .filter_map(|side: usize| sides[side].get(next[side]))
        .map(|hunk| hunk.old.start)
        .min()
    {
        add(at..start, &mut pos, [0, 0], Change::Same);
        let (mut end, mut grew, mut used) = (start, [0isize; 2], [false; 2]);
        loop {
            let before = next;
            for side in 0..2 {
                // Touching counts: an insertion beside another side's edit has no safe order.
                while let Some(hunk) = sides[side].get(next[side]).filter(|hunk| hunk.old.start <= end) {
                    end = end.max(hunk.old.end);
                    grew[side] += hunk.new.len() as isize - hunk.old.len() as isize;
                    used[side] = true;
                    next[side] += 1;
                }
            }
            if next == before {
                break;
            }
        }
        let change = match used {
            [true, false] => Change::Took(Version::Draft),
            [false, true] => Change::Took(Version::Disk),
            _ => Change::Conflict(None),
        };
        add(start..end, &mut pos, grew, change);
        at = end;
    }
    add(at..base.len(), &mut pos, [0, 0], Change::Same);
    for part in &mut parts {
        if part.change == Change::Conflict(None) && draft[part.draft.clone()] == disk[part.disk.clone()] {
            part.change = Change::Took(Version::Draft);
        }
    }
    parts
}

/// The merged text, once every conflict has an answer.
pub(super) fn resolved(parts: &[Part], base: &str, draft: &str, disk: &str) -> Option<String> {
    let mut out = String::with_capacity(draft.len().max(disk.len()));
    for part in parts {
        out.push_str(match part.change {
            Change::Same | Change::Took(Version::Original) | Change::Conflict(Some(Version::Original)) => &base[part.base.clone()],
            Change::Took(Version::Draft) | Change::Conflict(Some(Version::Draft)) => &draft[part.draft.clone()],
            Change::Took(Version::Disk) | Change::Conflict(Some(Version::Disk)) => &disk[part.disk.clone()],
            Change::Conflict(None) => return None,
        });
    }
    Some(out)
}

#[derive(Default)]
pub(in crate::ui) struct Review {
    at: usize,
    endpoint: String,
    folder: String,
    reading: Option<Shared<Read>>,
    base: String,
    draft: String,
    disk: String,
    /// Of the bytes `disk` was read from. The save is refused unless the file still holds them.
    revision: Option<String>,
    stamp: Option<std::time::SystemTime>,
    encoding: &'static str,
    pub(super) parts: Vec<Part>,
    side_by_side: bool,
    page: usize,
    pub(super) error: Option<String>,
}

impl Review {
    /// Takes in a fresh read of the files, made by the reader the editor's own text came from.
    pub(super) fn load(&mut self, read: Read) {
        let file = FILES[self.at];
        self.reading = None;
        if let Some(error) = read.error {
            self.error = Some(error);
            return;
        }
        // A missing file reads as empty text, which would merge as every line deleted.
        if read.revisions[self.at].is_none() {
            self.error = Some(format!(
                "{file} is no longer on disk. Go back to your draft and save it to write the file again."
            ));
            return;
        }
        self.revision.clone_from(&read.revisions[self.at]);
        self.stamp = read.stamps[self.at];
        self.encoding = read.encodings[self.at];
        self.disk = read
            .texts
            .into_iter()
            .find(|(name, _)| *name == file)
            .map(|(_, text)| text)
            .unwrap_or_default();
        self.parts = merge3(&self.base, &self.draft, &self.disk);
    }
}

impl SettingsState {
    /// Opens a review of the file on screen from the text its draft began from. `Review::load` adds the file as it is now.
    pub(super) fn begin_review(&mut self, server: &Server) -> &mut Review {
        let at = self.raw_file;
        self.work.review.insert(Review {
            at,
            endpoint: server.endpoint.clone(),
            folder: server.folder.clone(),
            base: self.text.get(FILES[at]).cloned().unwrap_or_default(),
            draft: self.raw_text.clone(),
            ..Default::default()
        })
    }
}

fn block(ui: &mut Ui, title: &str, text: &str) {
    ui.label(RichText::new(title).color(MUTED).small());
    if text.is_empty() {
        ui.label(RichText::new("No lines").color(MUTED).italics());
        return;
    }
    let mut shown: Vec<String> = ini::rows(text).take(ROWS).map(safe_row).collect();
    let more = ini::rows(text).skip(ROWS).count();
    if more > 0 {
        shown.push(format!("… {more} more lines"));
    }
    ui.label(RichText::new(shown.join("\n")).monospace());
}

impl App {
    /// Reads the files again off this thread and opens the review.
    pub(super) fn start_review(&mut self, ctx: &egui::Context, server: &Server) {
        let slot: Shared<Read> = Arc::default();
        self.settings.begin_review(server).reading = Some(slot.clone());
        let (server, ctx) = (server.clone(), ctx.clone());
        self.settings.looks.run(move |free| {
            let read = read_editor_files(&server);
            drop(free);
            *crate::engine::lock(&slot) = Some(read);
            ctx.request_repaint();
        });
    }

    /// Moves the draft onto the file as the review read it, then saves through the guarded write, which checks the
    /// file's revision and the install folder again. An outside edit made meanwhile opens the review again with
    /// the merged draft, which stays on screen.
    pub(super) fn apply_review(&mut self, ctx: &egui::Context, index: usize, server: &Server, running: bool) -> bool {
        let Some(review) = self.settings.work.review.take() else {
            return false;
        };
        let (at, file) = (review.at, FILES[review.at]);
        let s = &mut self.settings;
        if s.raw_file != at
            || s.raw_text != review.draft
            || s.loaded_endpoint.as_deref() != Some(review.endpoint.as_str())
            || server.endpoint != review.endpoint
            || server.folder != review.folder
        {
            self.engine.toast_error(format!(
                "{file} or its server changed during the review, so nothing was saved. Review it again."
            ));
            return false;
        }
        let Some(merged) = resolved(&review.parts, &review.base, &review.draft, &review.disk) else {
            s.work.review = Some(review);
            return false;
        };
        // The save copies the file aside first when part of what is on disk is left out.
        let dropped = review
            .parts
            .iter()
            .any(|part| matches!(part.change, Change::Conflict(Some(kept)) if kept != Version::Disk));
        let same = merged == review.disk;
        s.text.insert(file, review.disk);
        s.revisions[at].clone_from(&review.revision);
        s.stamps[at] = review.stamp;
        s.encodings[at] = review.encoding;
        s.text_changed();
        s.work.invalidate();
        // The merged text is not a step from the draft, so nothing in the journal leads back from it.
        s.work.drop_undo(at);
        s.reset_find();
        s.raw_text = merged;
        s.raw_dirty = !same;
        s.raw_outside = dropped && !same;
        if same {
            s.work.joined[at] = false;
            s.work.status[at] = Some("Matches the file on disk");
            return true;
        }
        if self.save_raw(index, server, running) {
            return true;
        }
        // A refused save reports the revision it found instead.
        if self.settings.revisions[at] != review.revision {
            self.start_review(ctx, server);
        }
        false
    }

    pub(super) fn review_panel(&mut self, ui: &mut Ui, index: usize, server: &Server, running: bool, locked: bool) {
        let Some(review) = self.settings.work.review.as_mut() else {
            return;
        };
        let read = review.reading.as_ref().and_then(|slot| crate::engine::lock(slot).take());
        if let Some(read) = read {
            review.load(read);
        }
        let file = FILES[review.at];
        // Some(true) saves the merge. Some(false) goes back to the draft.
        let mut act = None;
        if review.reading.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Reading {file} from disk…"));
            });
        } else if let Some(error) = &review.error {
            ui.colored_label(BAD, error);
        }
        if review.reading.is_some() || review.error.is_some() {
            if ui.button("Back to draft").clicked() {
                self.settings.work.review = None;
            }
            return;
        }
        let Review {
            parts,
            base,
            draft,
            disk,
            side_by_side,
            page,
            ..
        } = review;
        let count = |wanted: fn(&Change) -> bool| parts.iter().filter(|part| wanted(&part.change)).count();
        let merged = count(|change| matches!(change, Change::Took(_)));
        let conflicts = count(|change| matches!(change, Change::Conflict(_)));
        let open = count(|change| *change == Change::Conflict(None));
        ui.label(format!(
            "{file} changed on disk while you were editing. Changes merged without overlap: {merged}. Conflicts: {conflicts}, {open} still to choose."
        ));
        ui.horizontal_wrapped(|ui| {
            if chip(ui, !*side_by_side, "Inline") {
                *side_by_side = false;
            }
            if chip(ui, *side_by_side, "Side by side") {
                *side_by_side = true;
            }
            if conflicts > 0 {
                for (label, version) in [("Keep all from draft", Version::Draft), ("Keep all from disk", Version::Disk)] {
                    if ui.button(label).clicked() {
                        for part in parts.iter_mut() {
                            if let Change::Conflict(keep) = &mut part.change {
                                *keep = Some(version);
                            }
                        }
                    }
                }
            }
            let label = if running {
                "Save merged for next start"
            } else {
                "Save merged file"
            };
            let why = if locked {
                "Read-only"
            } else {
                "Choose a version for each conflict first"
            };
            if ui
                .add_enabled(open == 0 && !locked, styled(label, Look::Primary))
                .on_disabled_hover_text(why)
                .clicked()
            {
                act = Some(true);
            }
            if ui.button("Back to draft").clicked() {
                act = Some(false);
            }
        });
        let changed = merged + conflicts;
        let pages = changed.div_ceil(SHOWN).max(1);
        *page = (*page).min(pages - 1);
        if pages > 1 {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(*page > 0, egui::Button::new("Previous changes")).clicked() {
                    *page -= 1;
                }
                ui.label(format!("Page {} of {pages}, conflicts first", *page + 1));
                if ui.add_enabled(*page + 1 < pages, egui::Button::new("Next changes")).clicked() {
                    *page += 1;
                }
            });
        }
        egui::ScrollArea::vertical()
            .id_salt(("ini-merge", *page))
            .auto_shrink(false)
            .show(ui, |ui| {
                let conflict = |part: &Part| matches!(part.change, Change::Conflict(_));
                let mut order: Vec<usize> = (0..parts.len()).filter(|i| conflict(&parts[*i])).collect();
                order.extend((0..parts.len()).filter(|i| matches!(parts[*i].change, Change::Took(_))));
                for i in order.into_iter().skip(*page * SHOWN).take(SHOWN) {
                    let part = &mut parts[i];
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format!("Line {}", part.line)).strong());
                        match &mut part.change {
                            Change::Took(Version::Disk) => {
                                ui.colored_label(GOOD, "Changed on disk only   Kept");
                            }
                            Change::Took(_) => {
                                ui.colored_label(GOOD, "Changed in your draft   Kept");
                            }
                            Change::Conflict(keep) => {
                                ui.colored_label(if keep.is_some() { WARN } else { BAD }, "Conflict");
                                for (label, version) in [
                                    ("Keep draft", Version::Draft),
                                    ("Keep disk", Version::Disk),
                                    ("Keep original", Version::Original),
                                ] {
                                    if ui.selectable_label(*keep == Some(version), label).clicked() {
                                        *keep = Some(version);
                                    }
                                }
                            }
                            Change::Same => {}
                        }
                    });
                    let versions = [
                        ("Original", &base[part.base.clone()]),
                        ("Your draft", &draft[part.draft.clone()]),
                        ("On disk now", &disk[part.disk.clone()]),
                    ];
                    if *side_by_side {
                        ui.columns(3, |columns| {
                            for (column, (title, text)) in columns.iter_mut().zip(versions) {
                                block(column, title, text);
                            }
                        });
                    } else {
                        for (title, text) in versions {
                            block(ui, title, text);
                        }
                    }
                }
            });
        match act {
            Some(true) => {
                self.apply_review(ui.ctx(), index, server, running);
            }
            Some(false) => self.settings.work.review = None,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merged(base: &str, draft: &str, disk: &str) -> Option<String> {
        let parts = merge3(base, draft, disk);
        // The parts cover each text once, in order, and an unchanged part is the same bytes in all three.
        let mut ends = (0, 0, 0);
        for part in &parts {
            assert_eq!((part.base.start, part.draft.start, part.disk.start), ends);
            ends = (part.base.end, part.draft.end, part.disk.end);
            if part.change == Change::Same {
                assert_eq!(&base[part.base.clone()], &draft[part.draft.clone()]);
                assert_eq!(&base[part.base.clone()], &disk[part.disk.clone()]);
            }
        }
        assert_eq!(ends, (base.len(), draft.len(), disk.len()));
        resolved(&parts, base, draft, disk)
    }

    #[test]
    fn separate_edits_merge_and_every_other_byte_is_kept() {
        // Comments, a repeated key, mixed line ends, a lone CR and no final line end.
        let base = "; top\r\n[S]\r\nA=1\r\nList=x\r\nList=y\nB=2\rC=3\r\n\r\n[T]\r\nD=4";
        let draft = base.replace("A=1", "A=mine");
        let disk = base.replace("D=4", "D=theirs\r\nE=5\r\n");
        assert_eq!(merged(base, &draft, &disk).unwrap(), draft.replace("D=4", "D=theirs\r\nE=5\r\n"));
        assert_eq!(merged(base, base, &disk).unwrap(), disk, "an untouched draft takes the file");
        assert_eq!(merged(base, &draft, base).unwrap(), draft, "an untouched file takes the draft");
        assert_eq!(
            merged(base, &draft, &draft).unwrap(),
            draft,
            "the same edit on both sides is one edit"
        );
        let reordered = base.replace("List=x\r\nList=y\n", "List=y\nList=x\r\n");
        assert_eq!(
            merged(base, &reordered, &disk).unwrap(),
            reordered.replace("D=4", "D=theirs\r\nE=5\r\n")
        );
    }

    #[test]
    fn overlapping_and_touching_edits_ask_and_each_answer_is_exact() {
        let base = "[S]\nA=1\nB=2\nC=3\nZ=9\n";
        let draft = "[S]\nA=mine\nB=2\nC=3\nZ=9\nNew=1\n";
        let disk = "[S]\nA=theirs\nB=2\nC=3\nZ=9\n";
        assert!(merged(base, draft, disk).is_none(), "nothing is chosen for the user");
        let mut parts = merge3(base, draft, disk);
        let asked: Vec<usize> = (0..parts.len()).filter(|i| parts[*i].change == Change::Conflict(None)).collect();
        assert_eq!((asked.len(), parts[asked[0]].line), (1, 2));
        for (keep, line) in [(Version::Draft, "A=mine"), (Version::Disk, "A=theirs"), (Version::Original, "A=1")] {
            parts[asked[0]].change = Change::Conflict(Some(keep));
            assert_eq!(
                resolved(&parts, base, draft, disk).unwrap(),
                format!("[S]\n{line}\nB=2\nC=3\nZ=9\nNew=1\n"),
                "the draft's separate line is merged whatever is kept"
            );
        }
        assert!(
            merged("a\nb\n", "A\nb\n", "a\nB\n").is_none(),
            "edits to neighbouring lines are asked about"
        );
        assert!(
            merged("a\nb\n", "a\nx\nb\n", "a\ny\nb\n").is_none(),
            "two insertions at one place have no safe order"
        );
        assert!(
            merged("a\nb\n", "a\n", "a\nB\n").is_none(),
            "a deletion against an edit is asked about"
        );
    }
}
