//! Local-only editor. The masked view emits no private strings, even to accessibility nodes.
mod guided;
use super::document::{Index, Kind, LIMIT};
use super::{worker, Job};
use crate::plugin_schema::Schema;
use crate::plugins::{Action, Config};
use crate::ui::game_settings::plugin_source;
use crate::ui::theme::*;
use eframe::egui::{self, Ui};
pub(super) use guided::private;
use std::{ops::Range, sync::Arc};

const PAGE: usize = 16 * 1024;
const UNDO: usize = 32 * 1024 * 1024;
type Snapshot = Arc<String>;

#[derive(Default)]
struct Difference {
    start: usize,
    line: usize,
    removed: usize,
    added: usize,
}

impl Difference {
    fn between(before: &str, after: &str) -> Self {
        let common = before.bytes().zip(after.bytes()).take_while(|(a, b)| a == b).count();
        let start = before.floor_char_boundary(common);
        let suffix = before[start..]
            .chars()
            .rev()
            .zip(after[start..].chars().rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum::<usize>();
        let line = 1 + before[..start].bytes().filter(|b| *b == b'\n').count();
        Self {
            start,
            line,
            removed: before.len() - start - suffix,
            added: after.len() - start - suffix,
        }
    }
}

pub(super) struct Editor {
    schema: Option<Schema>,
    guided: guided::Guided,
    structure: bool,
    preparing: Option<Job<(Snapshot, Difference)>>,
    proposal: Option<(Snapshot, Difference)>,
    page_line: usize,
    comparison: super::compare::Compare,
    name: String,
    file: String,
    original: Snapshot,
    revision: String,
    difference: Difference,
    outdated: bool,
    staged: bool,
    text: Snapshot,
    index: Result<Index, String>,
    pending: Option<Job<(Index, guided::Guided, Difference)>>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    reveal: bool,
    /// The owner hid the values, so they stay hidden until asked for.
    concealed: bool,
    /// hide() ran since the last frame.
    away: bool,
    /// Closes what was opened in the preview.
    hides: u64,
    filter: String,
    matches: Vec<usize>,
    selected: Option<usize>,
    raw: bool,
    page: Range<usize>,
    scratch: String,
    new_key: String,
    edited: bool,
    serial: u64,
    // egui associates its text undo buffer with a widget ID. Never reuse an ID across files.
    session: String,
    problem: String,
}

pub(super) enum Command {
    Close,
    Review(Action),
}

fn chunk(text: &str, offset: usize) -> Range<usize> {
    let start = text.floor_char_boundary(offset.min(text.len()));
    let mut end = text.floor_char_boundary((start + PAGE).min(text.len()));
    if end < text.len() {
        if let Some(n) = text[start..end].rfind('\n') {
            end = start + n + 1;
        } else if text[..end].ends_with('\r') && text[end..].starts_with('\n') {
            end -= 1;
        }
    }
    start..end
}

impl Editor {
    pub(super) fn plugin_name(&self) -> &str {
        &self.name
    }

    pub(super) fn file_revision(&self) -> (&str, &str) {
        (&self.file, &self.revision)
    }

    pub fn sample(name: String) -> Self {
        let schema = crate::plugin_schema::lookup(&name, "Ark:SA ArkShop", "1.82", "config.json");
        let mut editor = Self::open(
            name,
            "config.json".into(),
            Config {
                schema,
                text: r#"{
  "General": {
    "ItemsPerPage": 15,
    "ShopDisplayTime": 15.0,
    "ShopTextSize": 1.3,
    "DefaultKit": "starter",
    "GiveDinosInCryopods": true,
    "TimedPointsReward": {
      "Enabled": true,
      "Interval": 5,
      "StackRewards": false,
      "AlwaysSendNotifications": false,
      "Groups": {
        "Default": { "Amount": 5 },
        "Premiums": { "Amount": 15 }
      }
    }
  },
  "Mysql": {
    "UseMysql": false,
    "MysqlHost": "localhost",
    "MysqlUser": "",
    "MysqlPass": "",
    "MysqlDB": "shop_demo",
    "MysqlPort": 3306
  }
}"#
                .into(),
                revision: String::new(),
            },
            None,
        );
        editor.reveal = true;
        editor
    }
    /// Called from the file read worker. A staged file is compared to the current settings.
    pub fn open(name: String, file: String, original: Config, proposal: Option<Config>) -> Self {
        let staged = proposal.is_some();
        let schema = original.schema;
        let outdated = proposal.as_ref().is_some_and(|p| p.revision != original.revision);
        let revision = original.revision;
        let original = Arc::new(original.text);
        let text = proposal.map_or_else(|| original.clone(), |p| Arc::new(p.text));
        let difference = if staged {
            Difference::between(&original, &text)
        } else {
            Difference::default()
        };
        let json = file.to_ascii_lowercase().ends_with(".json");
        let index = Index::parse(&text, json);
        let mut editor = Self {
            schema,
            guided: index
                .as_ref()
                .map(|idx| guided::Guided::from_source(idx, &text, &original, json, schema))
                .unwrap_or_default(),
            structure: false,
            preparing: None,
            proposal: None,
            page_line: 1,
            comparison: Default::default(),
            name,
            file,
            original,
            revision,
            difference,
            outdated,
            staged,
            text,
            index,
            pending: None,
            undo: Vec::new(),
            redo: Vec::new(),
            reveal: false,
            concealed: false,
            away: false,
            hides: 0,
            filter: String::new(),
            matches: Vec::new(),
            selected: None,
            raw: false,
            page: 0..0,
            scratch: String::new(),
            new_key: String::new(),
            edited: false,
            serial: 0,
            session: crate::config::new_id(),
            problem: String::new(),
        };
        editor.reset(0);
        editor
    }

    pub fn hide(&mut self) {
        self.guided.conceal();
        self.preparing = None;
        self.proposal = None;
        self.comparison = Default::default();
        if self.reveal {
            self.hides += 1;
            // The list keeps its place, so a look at another window doesn't lose it.
            if self.raw || self.structure {
                self.serial += 1;
            }
        }
        self.reveal = false;
        self.away = true;
    }
    /// Another window has the focus. The values go until this one is back, but a save waiting to be confirmed stays.
    pub fn cover(&mut self) {
        let kept = (self.preparing.take(), self.proposal.take());
        self.hide();
        (self.preparing, self.proposal) = kept;
    }
    pub fn show_sample(&mut self) {
        if self.revision.is_empty() {
            self.reveal = true;
        }
    }
    pub fn dirty(&self) -> bool {
        !self.staged && (self.guided.count() > 0 || self.edited || !Arc::ptr_eq(&self.text, &self.original))
    }
    fn reset(&mut self, offset: usize) {
        self.selected = None;
        self.scratch.clear();
        self.new_key.clear();
        self.edited = false;
        self.serial += 1;
        self.problem.clear();
        self.search();
        if self.raw || !self.index.as_ref().is_ok_and(|idx| !idx.plain) {
            self.page(offset);
        }
    }

    fn page(&mut self, offset: usize) {
        // Undo can land on text that doesn't parse, so the list must not turn into unmasked text by itself.
        self.reveal &= self.raw;
        self.raw = true;
        self.structure = false;
        self.page = chunk(&self.text, offset);
        self.page_line = 1 + self.text[..self.page.start].bytes().filter(|b| *b == b'\n').count();
        self.scratch = self.text[self.page.clone()].to_owned();
        self.serial += 1;
        self.edited = false;
    }

    fn search(&mut self) {
        self.matches.clear();
        let Ok(index) = &self.index else { return };
        let filter = self.filter.to_lowercase();
        self.matches.extend(
            index
                .fields
                .iter()
                .enumerate()
                .filter(|(_, f)| filter.is_empty() || f.label.to_lowercase().contains(&filter))
                .map(|(n, _)| n),
        );
    }

    fn validate(&mut self, ctx: &egui::Context, text: Snapshot, offset: usize) {
        self.text = text;
        let next = self.text.clone();
        let json = self.file.to_ascii_lowercase().ends_with(".json");
        let original = self.original.clone();
        let schema = self.schema;
        self.pending = Some(worker(ctx, move || {
            let index = Index::parse(&next, json)?;
            let guided = guided::Guided::from_source(&index, &next, &original, json, schema);
            Ok((index, guided, Difference::between(&original, &next)))
        }));
        self.edited = false;
        self.page.start = offset;
    }

    fn edit(&mut self, ctx: &egui::Context, range: Range<usize>, replacement: &str) {
        if self.text.len() - range.len() + replacement.len() > LIMIT {
            self.problem = "This edit would exceed the 4 MiB file limit.".into();
            return;
        }
        let mut next = String::with_capacity(self.text.len() - range.len() + replacement.len());
        next.push_str(&self.text[..range.start]);
        next.push_str(replacement);
        next.push_str(&self.text[range.end..]);
        if next == *self.text {
            self.edited = false;
            return;
        }
        self.redo.clear();
        self.undo.push(self.text.clone());
        while self.undo.len() > 100 || self.undo.iter().map(|s| s.len()).sum::<usize>() > UNDO {
            self.undo.remove(0);
        }
        self.validate(ctx, Arc::new(next), if self.raw { range.start } else { 0 });
    }

    pub fn draw(&mut self, ui: &mut Ui, root: &std::path::Path) -> Option<Command> {
        let mut command = None;
        if let Some(job) = &self.pending {
            if let Some(result) = super::poll(job) {
                self.pending = None;
                self.guided = Default::default();
                self.index = result.map(|(index, guided, difference)| {
                    self.guided = guided;
                    if difference.added == 0 && difference.removed == 0 {
                        self.text = self.original.clone();
                    }
                    self.difference = difference;
                    index
                });
                self.reset(self.page.start);
            } else {
                busy(ui);
                ui.label("Checking the settings…");
                return None;
            }
        }
        if let Some(job) = &self.preparing {
            let Some(result) = super::poll(job) else {
                busy(ui);
                ui.label("Checking your changes…");
                return command;
            };
            self.preparing = None;
            match result {
                Ok((next, difference)) => {
                    if difference.added == 0 && difference.removed == 0 {
                        self.problem = "Nothing to save. The file already has these settings.".into();
                    } else {
                        let text = (*next).clone();
                        self.proposal = Some((next, difference));
                        let (name, file, revision) = (self.name.clone(), self.file.clone(), self.revision.clone());
                        return Some(Command::Review(Action::SaveConfig {
                            name,
                            file,
                            text,
                            revision,
                        }));
                    }
                }
                Err(e) => self.problem = e,
            }
        }
        // The list comes back on its own because credentials stay masked one by one in it. Text and entries do not.
        // `away` keeps it hidden under a dialog or lock too, where the window itself still has the focus.
        let away = std::mem::take(&mut self.away);
        if !away && !self.raw && !self.structure && !self.concealed && ui.input(|i| i.focused) {
            self.reveal = true;
        }
        let dirty = self.dirty();
        let can_save = dirty && self.guided.valid() && !(self.structure && self.edited) && (self.index.is_ok() || self.raw);
        let can_undo = !self.edited && (self.guided.count() > 0 || !self.undo.is_empty());
        let can_redo = !self.edited && (self.guided.can_redo() || (self.guided.count() == 0 && !self.redo.is_empty()));
        let listable = self.index.as_ref().is_ok_and(|idx| !idx.plain);
        let json = self.file.to_ascii_lowercase().ends_with(".json");
        let mut save = false;
        let mut hide = false;
        let mut target = None;
        let status_width = if self.staged {
            130.
        } else if dirty {
            80.
        } else {
            0.
        };
        let actions_width = if self.staged {
            260.
        } else {
            140. + if can_undo { 70. } else { 0. } + if can_redo { 70. } else { 0. }
        };
        let wide = ui.available_width() >= status_width + actions_width + 350.;
        ui.horizontal_wrapped(|ui| {
            let leave = if dirty {
                twice(ui, "abandon-plugin-edit", "Leave without saving", |ui| {
                    icon_button(ui, icon::CHEVRON_LEFT, "Back", Look::Plain).clicked()
                })
            } else {
                icon_button(ui, icon::CHEVRON_LEFT, "Back", Look::Plain).clicked()
            };
            if leave {
                command = Some(Command::Close);
            }
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(32.), egui::Sense::hover());
            paint_badge(ui.painter(), rect, &self.name, true);
            let title = format!("{} / {}", self.name, self.file);
            let taken = status_width + if wide { actions_width } else { 0. };
            ui.allocate_ui_with_layout(
                egui::vec2((ui.available_size_before_wrap().x - taken).clamp(106., 305.), 32.),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&title).strong().color(TEXT)).truncate())
                        .on_hover_text(&title);
                },
            );
            if self.staged {
                pill(ui, "Saved for later", WARN);
            } else if dirty {
                pill(ui, "Unsaved", WARN);
            }
            if !wide {
                ui.end_row();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                row_menu(ui, "file-actions", &self.name, |ui| {
                    if menu_item_if(
                        ui,
                        self.reveal && !self.comparison.busy() && !self.revision.is_empty(),
                        "Compare with defaults",
                        if self.reveal {
                            "The original settings are not available."
                        } else {
                            "Show the settings first."
                        },
                    ) {
                        self.comparison.load(ui.ctx(), root, &self.name, &self.file, None);
                    }
                    if !self.raw && menu_item(ui, "Raw text") {
                        target = Some(1);
                    }
                    if json
                        && !self.staged
                        && !self.structure
                        && menu_item_if(ui, listable, "Add or remove entries", "Fix the error in the raw text first.")
                    {
                        target = Some(2);
                    }
                    if self.reveal && menu_item(ui, "Hide values") {
                        hide = true;
                    }
                });
                if self.staged {
                    if ui
                        .add_enabled(!self.outdated && self.index.is_ok(), styled("Apply now", Look::Primary))
                        .on_disabled_hover_text(if self.outdated {
                            "The file changed after you saved this. Discard it, then make your change again."
                        } else {
                            "These settings contain an error, so they can't be applied."
                        })
                        .clicked()
                    {
                        command = Some(Command::Review(Action::ApplyConfig {
                            name: self.name.clone(),
                            file: self.file.clone(),
                        }));
                    }
                    if danger(ui, "Discard").clicked() {
                        command = Some(Command::Review(Action::DiscardConfig {
                            name: self.name.clone(),
                            file: self.file.clone(),
                        }));
                    }
                    return;
                }
                save = ui
                    .add_enabled(can_save, styled("Save", if can_save { Look::Primary } else { Look::Plain }))
                    .on_disabled_hover_text(if !dirty {
                        "Nothing to save yet."
                    } else if self.structure && self.edited {
                        "Add or cancel the new entry first."
                    } else {
                        "Fix the error first."
                    })
                    .on_hover_text("Save all your changes to this file (Ctrl+S)")
                    .clicked()
                    || (can_save && super::shortcut(ui, egui::Key::S));
                if can_redo && ui.button("Redo").clicked() {
                    if self.guided.can_redo() {
                        if let Ok(index) = &self.index {
                            self.guided.redo(index);
                            self.serial += 1;
                        }
                    } else if let Some(snapshot) = self.redo.pop() {
                        self.undo.push(self.text.clone());
                        self.validate(ui.ctx(), snapshot, 0);
                    }
                }
                if can_undo && ui.button("Undo").clicked() {
                    if self.guided.count() > 0 {
                        self.guided.undo();
                        self.serial += 1;
                    } else if let Some(snapshot) = self.undo.pop() {
                        self.redo.push(self.text.clone());
                        self.validate(ui.ctx(), snapshot, 0);
                    }
                }
            });
        });
        if hide {
            self.hide();
            self.concealed = true;
        }
        if command.is_some() || self.pending.is_some() {
            return command;
        }
        if self.outdated {
            ui.colored_label(
                WARN,
                "The settings file changed after you saved this, so it can't be applied. Discard it, then make your change again.",
            );
        } else if self.staged {
            ui.colored_label(MUTED, "These settings are waiting. The file changes when you apply them.");
        }
        if save {
            self.guided.conceal();
            match self.compose() {
                Err(e) => self.problem = e,
                Ok(next) => {
                    let original = self.original.clone();
                    let schema = self.schema;
                    self.preparing = Some(worker(ui.ctx(), move || {
                        Index::parse(&next, json)?;
                        if let Some(schema) = schema {
                            schema.validate(&next)?;
                        }
                        let difference = Difference::between(&original, &next);
                        Ok((next, difference))
                    }));
                    return None;
                }
            }
        }
        if self.raw || self.structure {
            ui.horizontal_wrapped(|ui| {
                // An edit may be the repair the list is waiting for, so let it be checked.
                if (listable || self.edited) && ui.button("Back to the settings list").clicked() {
                    target = Some(0);
                }
                card_title(ui, if self.raw { "Raw text" } else { "Add or remove entries" });
            });
        }
        if let Some(target) = target {
            self.change_view(ui.ctx(), target, 0);
            // Nothing of the new view is drawn until the next frame has checked whether it may be shown.
            ui.ctx().request_repaint();
            return None;
        }
        if let Err(error) = &self.index {
            ui.colored_label(WARN, error);
        } else if !listable {
            ui.label("This file is too large to show as a list. You can edit it here as text.");
        }
        if !self.problem.is_empty() {
            ui.colored_label(WARN, &self.problem);
        }
        if !self.reveal {
            let (why, show) = if self.raw {
                (
                    "The raw text shows everything in this file, including any passwords.",
                    "Show raw text",
                )
            } else if self.structure {
                ("The entries can include passwords and other private text.", "Show entries")
            } else if self.concealed {
                ("You chose to hide the settings.", "Show settings")
            } else {
                ui.colored_label(MUTED, "The settings are hidden while you are away, and come back when you return.");
                return None;
            };
            ui.label(why);
            if ui.button(show).clicked() {
                self.reveal = true;
                self.concealed = false;
            }
            return None;
        }
        self.comparison.draw(ui);
        let salt = egui::Id::unique((&self.session, self.serial, self.raw, self.structure));
        ui.push_id(salt, |ui| {
            if self.raw {
                self.raw_ui(ui);
            } else if self.structure {
                card(ui, |ui| self.fields_ui(ui));
            } else if let Ok(index) = &self.index {
                if let Some(offset) = self.guided.draw(ui, index, &self.text, self.staged) {
                    self.change_view(ui.ctx(), 1, offset);
                }
                if self.guided.changed {
                    self.problem.clear();
                    self.redo.clear();
                }
            }
        });
        if self.structure && self.edited {
            ui.colored_label(WARN, "Add or cancel the new entry before you continue.");
        } else {
            let hint = if self.raw || self.structure { None } else { self.guided.hint };
            let message = hint.unwrap_or(if self.schema.is_some() {
                "Changes take effect the next time the server starts."
            } else {
                "Changes take effect the next time the server starts. The Hub can't check values for this plugin."
            });
            ui.add(egui::Label::new(egui::RichText::new(message).color(MUTED)).truncate())
                .on_hover_text(message);
        }
        command
    }

    fn compose(&self) -> Result<Snapshot, String> {
        if self.raw && self.edited {
            let mut next = (*self.text).clone();
            next.replace_range(self.page.clone(), &self.scratch);
            if next.len() > LIMIT {
                return Err("The file exceeds 4 MiB.".into());
            }
            Ok(Arc::new(next))
        } else if self.guided.count() > 0 {
            Ok(Arc::new(
                self.guided.compose(self.index.as_ref().map_err(Clone::clone)?, &self.text)?,
            ))
        } else {
            Ok(self.text.clone())
        }
    }

    fn change_view(&mut self, ctx: &egui::Context, target: usize, offset: usize) {
        if self.structure && self.edited {
            self.problem = "Add or cancel the entry first.".into();
            return;
        }
        if target != 1 && !self.index.as_ref().is_ok_and(|idx| !idx.plain) && !self.edited {
            self.problem = "Fix the error in the raw text first.".into();
            return;
        }
        let snapshot = match self.compose() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.problem = error;
                return;
            }
        };
        self.filter.clear();
        self.guided.conceal();
        self.reveal &= target == 0;
        self.raw = target == 1;
        self.structure = target == 2;
        if snapshot != self.text {
            self.undo.push(self.text.clone());
            while self.undo.len() > 100 || self.undo.iter().map(|s| s.len()).sum::<usize>() > UNDO {
                self.undo.remove(0);
            }
            self.redo.clear();
            self.validate(ctx, snapshot, offset);
        } else {
            self.reset(offset);
        }
    }

    fn raw_ui(&mut self, ui: &mut Ui) {
        let range = self.page.clone();
        if range.len() < self.text.len() {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.edited && range.start > 0, styled("Previous", Look::Plain))
                    .clicked()
                {
                    let end = range.start;
                    let start = self.text.ceil_char_boundary(end.saturating_sub(PAGE));
                    self.page = start..end;
                    self.page_line = 1 + self.text[..start].bytes().filter(|b| *b == b'\n').count();
                    self.scratch = self.text[self.page.clone()].to_owned();
                    self.serial += 1;
                }
                ui.label(format!(
                    "Bytes {} to {} of {}",
                    self.page.start + usize::from(!self.text.is_empty()),
                    self.page.end,
                    self.text.len()
                ));
                if ui
                    .add_enabled(!self.edited && range.end < self.text.len(), styled("Next", Look::Plain))
                    .clicked()
                {
                    self.page(range.end);
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            let search = spoken(
                ui.add(
                    search_field(&mut self.filter)
                        .hint_text("Find exact text    Ctrl+F")
                        .id(egui::Id::unique((&self.session, "raw-find"))),
                ),
                "Find exact text",
            );
            super::find_focus(ui, &search);
            let backwards = ui.is_enabled() && ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F3));
            let forward = ui.is_enabled() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F3));
            if ui
                .add_enabled(!self.edited && !self.filter.is_empty(), styled("Find next", Look::Plain))
                .on_hover_text("F3 for next match, Shift+F3 for previous match")
                .clicked()
                || ((backwards || forward) && !self.edited && !self.filter.is_empty())
            {
                let next = self.text.ceil_char_boundary((self.page.start + 1).min(self.text.len()));
                let offset = if backwards {
                    self.text[..self.page.start]
                        .rfind(&self.filter)
                        .or_else(|| self.text.rfind(&self.filter))
                } else {
                    self.text[next..]
                        .find(&self.filter)
                        .map(|n| n + next)
                        .or_else(|| self.text.find(&self.filter))
                };
                if let Some(offset) = offset {
                    self.page(offset);
                    self.problem.clear();
                } else {
                    self.problem = "No matching text.".into();
                }
            }
        });
        let id = egui::Id::unique((&self.session, "plugin-source", self.serial));
        let json = self.file.to_ascii_lowercase().ends_with(".json");
        let height = (ui.clip_rect().bottom() - ui.cursor().top() - 68.).max(160.);
        let response = ui
            .add_enabled_ui(!self.staged, |ui| {
                plugin_source(ui, id, &mut self.scratch, json, self.page_line, height)
            })
            .inner;
        if response.changed() {
            self.edited = self.scratch != self.text[self.page.clone()];
            self.problem.clear();
        }
        if self.edited {
            ui.horizontal_wrapped(|ui| {
                if ui.button("Check for errors").clicked() {
                    self.edit(ui.ctx(), self.page.clone(), &self.scratch.clone());
                }
                if ui.button("Cancel edit").clicked() {
                    self.page(self.page.start);
                }
            });
        }
    }

    fn fields_ui(&mut self, ui: &mut Ui) {
        if ui.available_width() >= 760. {
            ui.columns(2, |columns| {
                self.field_list(&mut columns[0], 380.);
                let ui = &mut columns[1];
                egui::Frame::new().fill(INPUT).corner_radius(10.).inner_margin(16.).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.push_id(self.serial, |ui| self.current_field(ui));
                });
            });
        } else {
            self.field_list(ui, 180.);
            ui.separator();
            ui.push_id(self.serial, |ui| self.current_field(ui));
        }
    }

    fn field_list(&mut self, ui: &mut Ui, height: f32) {
        let search = spoken(
            ui.add(
                search_field(&mut self.filter)
                    .hint_text("Search setting names    Ctrl+F")
                    .id(egui::Id::unique((&self.session, "field-find")))
                    .desired_width(f32::INFINITY),
            ),
            "Search setting names",
        )
        .on_hover_text("Move through matches with Up and Down in search, or F3 and Shift+F3.");
        super::find_focus(ui, &search);
        if search.changed() {
            self.search();
        }
        let Ok(index) = &self.index else { return };
        if self.matches.is_empty() {
            if !self.edited {
                self.selected = None;
            }
            ui.label("No matching settings.");
            if ui.button("Clear search").clicked() {
                self.filter.clear();
                self.search();
            }
            return;
        }
        let mut picked = None;
        let target = if self.edited {
            None
        } else {
            let previous = self.selected.and_then(|i| self.matches.binary_search(&i).ok());
            super::list_move(ui, search.has_focus(), self.matches.len(), previous).or_else(|| search.changed().then_some(0))
        };
        if let Some(n) = target {
            picked = Some(self.matches[n]);
        }
        super::scroll_list(egui::ScrollArea::vertical(), ui, target, height)
            .id_salt("plugin-fields")
            .max_height(height)
            .show_rows(ui, BUTTON_HEIGHT, self.matches.len(), |ui, rows| {
                for n in rows {
                    let i = self.matches[n];
                    let field = &index.fields[i];
                    let label = field.label.strip_prefix("Root / ").unwrap_or(&field.label);
                    let button = egui::Button::selectable(picked.or(self.selected) == Some(i), label)
                        .right_text(egui::RichText::new(field.kind.name()).color(MUTED))
                        .truncate()
                        .min_size(egui::vec2(ui.available_width(), BUTTON_HEIGHT));
                    if ui.add_enabled(!self.edited, button).clicked() {
                        picked = Some(i);
                    }
                }
            });
        if let Some(i) = picked {
            let field = &index.fields[i];
            self.selected = Some(i);
            let raw = &self.text[field.span.clone()];
            self.scratch = if field.span.len() > PAGE || matches!(field.kind, Kind::Object | Kind::Array) {
                String::new()
            } else if field.kind == Kind::String {
                serde_json::from_str::<String>(raw).unwrap_or_default()
            } else {
                raw.to_owned()
            };
            self.new_key.clear();
            self.serial += 1;
            self.problem.clear();
        }
    }

    fn current_field(&mut self, ui: &mut Ui) {
        let Ok(index) = &self.index else { return };
        let Some(i) = self.selected else {
            card_title(ui, "Entry details");
            ui.colored_label(
                MUTED,
                "Choose an entry to see what you can do with it. The file changes only when you save.",
            );
            return;
        };
        let field = &index.fields[i];
        let range = field.span.clone();
        let kind = field.kind;
        let (parent, title) = field.label.rsplit_once(" / ").unwrap_or(("", &field.label));
        if !parent.is_empty() {
            ui.colored_label(MUTED, parent);
        }
        ui.horizontal_wrapped(|ui| {
            card_title(ui, title);
            pill(ui, kind.name(), ACCENT);
        });
        ui.separator();
        let mut patch = None;
        if matches!(kind, Kind::Object | Kind::Array) {
            ui.label(format!("{} entries", field.children.len()));
            if !self.staged {
                if kind == Kind::Object {
                    self.edited |= spoken(
                        ui.add(egui::TextEdit::singleline(&mut self.new_key).char_limit(PAGE).hint_text("Name")),
                        "Name of the new entry",
                    )
                    .changed();
                }
                self.edited |= spoken(
                    ui.add(
                        egui::TextEdit::singleline(&mut self.scratch)
                            .char_limit(PAGE)
                            .hint_text("Value, such as 42 or \"Welcome\""),
                    ),
                    "Value of the new entry",
                )
                .changed();
                let valid = Index::parse(&self.scratch, true).is_ok() && (kind != Kind::Object || !self.new_key.is_empty());
                if self.edited && !valid {
                    ui.colored_label(
                        WARN,
                        "Enter a value such as 42, true or \"Welcome\", with quotes around text. A named entry also needs its name.",
                    );
                }
                if ui.add_enabled(valid, styled("Add entry", Look::Plain)).clicked() {
                    let mut insertion = String::new();
                    if !field.children.is_empty() {
                        insertion.push_str(", ");
                    }
                    if kind == Kind::Object {
                        insertion.push_str(&serde_json::to_string(&self.new_key).unwrap_or_default());
                        insertion.push_str(": ");
                    }
                    insertion.push_str(&self.scratch);
                    patch = Some((range.end - 1..range.end - 1, insertion));
                }
            }
        } else {
            ui.label("Change the value itself in the settings list. Here you can move, duplicate or remove it.");
            if ui.button("Open in raw text").clicked() {
                self.page(range.start);
                return;
            }
        }
        if self.edited {
            if ui.button("Cancel edit").clicked() {
                self.reset(0);
                return;
            }
        } else if let Some(parent) = field.parent.filter(|_| !self.staged) {
            ui.collapsing("Entry actions", |ui| {
                if index.fields[parent].kind == Kind::Array {
                    for (label, delta) in [("Move up", -1), ("Move down", 1)] {
                        if ui.button(label).clicked() {
                            patch = index.reposition(&self.text, i, delta);
                        }
                    }
                    if ui.button("Duplicate").clicked() {
                        patch = Some((range.end..range.end, format!(", {}", &self.text[range.clone()])));
                    }
                }
                if danger(ui, "Remove entry").clicked() {
                    patch = index.remove(i).map(|span| (span, String::new()));
                }
            });
        }
        if let Some((range, replacement)) = patch {
            self.edit(ui.ctx(), range, &replacement);
        }
    }

    pub fn preview(&self, ui: &mut Ui) {
        // Back from another window, the change shows again. Whole passages of text stay folded away.
        let back = !self.concealed && ui.input(|i| i.focused);
        if !self.reveal && !back {
            ui.label(if self.concealed {
                "The values are hidden. Cancel and show the settings to see what changes."
            } else {
                "The values are hidden while you are away, and come back when you return."
            });
            return;
        }
        if self.guided.count() > 0 {
            if let Ok(index) = &self.index {
                self.guided.preview(ui, index, &self.text);
                if Arc::ptr_eq(&self.text, &self.original) {
                    return;
                }
            }
        }
        let (after, change) = self
            .proposal
            .as_ref()
            .map(|(text, difference)| (text, difference))
            .unwrap_or((&self.text, &self.difference));
        let (before, after) = (self.original.as_str(), after.as_str());
        let Difference { start: at, line, .. } = *change;
        ui.label(format!("The first change is on line {line}."));
        // Surrounding lines can contain unrelated passwords, including keys removed in Raw.
        ui.push_id((&self.session, self.serial, self.hides), |ui| {
            ui.collapsing("Show the changed text, including any passwords", |ui| {
                for (title, text) in [("Now", before), ("After", after)] {
                    ui.strong(title);
                    ui.monospace(
                        &text[text.ceil_char_boundary(at.saturating_sub(64))..text.floor_char_boundary((at + 512).min(text.len()))],
                    );
                }
                ui.colored_label(
                    MUTED,
                    "This is the text around the first change. Cancel and open Raw text to see all of it.",
                );
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_editor_sessions_hide_private_fields_without_changing_the_draft() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        for i in 0..100 {
            let mut editor = Editor::sample("ArkShop".into());
            let size = egui::vec2(if i % 2 == 0 { 680. } else { 1000. }, 720.);
            let draw = |editor: &mut Editor| {
                crate::ui::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| {
                    editor.draw(ui, std::path::Path::new(""));
                })
            };
            let shown = draw(&mut editor);
            assert!(shown.text.contains("Items Per Page"));
            editor.hide();
            assert!(!editor.reveal && !editor.dirty());
            assert!(!draw(&mut editor).text.contains("Items Per Page"));
        }
    }

    #[test]
    fn diff_stays_on_utf8_boundaries_and_counts_unmodified_lines() {
        let change = Difference::between("header\r\né = 2\r\n", "header\r\nê = 20\r\n");
        assert_eq!((change.start, change.line, change.removed, change.added), (8, 2, 6, 7));
    }

    #[test]
    fn outdated_proposals_are_detected_before_review() {
        let live = Config {
            schema: None,
            text: "[]".into(),
            revision: "new".into(),
        };
        let staged = Config {
            schema: None,
            text: "[1]".into(),
            revision: "old".into(),
        };
        let editor = Editor::open("Shop".into(), "config.json".into(), live, Some(staged));
        assert!(editor.outdated);
        assert!(!editor.dirty());
    }
    #[test]
    fn windows_reassemble_without_losing_multibyte_boundaries() {
        let text = format!("{}\r\n{}\r\n{}", "é".repeat(PAGE), "x".repeat(PAGE - 1), "🦕".repeat(PAGE));
        let mut offset = 0;
        let mut joined = String::new();
        while offset < text.len() {
            let range = chunk(&text, offset);
            assert!(!range.is_empty());
            offset = range.end;
            joined.push_str(&text[range]);
        }
        assert_eq!(joined, text);
    }
    #[test]
    fn private_values_in_neighbouring_lines_do_not_leak_into_staged_review() {
        let config = |value| Config {
            schema: None,
            text: format!(r#"{{"Count":{value},"MysqlPass":"mock-value"}}"#),
            revision: "r".into(),
        };
        let mut editor = Editor::open("Shop".into(), "config.json".into(), config(1), Some(config(2)));
        editor.reveal = true;
        let ctx = egui::Context::default();
        apply(&ctx);
        let drawn = crate::ui::tests::draw_headless(&ctx, egui::vec2(680., 600.), Vec::new(), &mut |ui| editor.preview(ui));
        assert!(!drawn.text.contains("mock-value"));
        assert!(drawn.text.contains("Show the changed text"));
        let open = "Show the changed text, including any passwords";
        crate::ui::tests::click_named(&ctx, egui::vec2(680., 600.), open, &mut |ui| editor.preview(ui));
        // A few frames, as the section opens over time.
        let draw = |editor: &Editor| {
            let frame = || crate::ui::tests::draw_headless(&ctx, egui::vec2(680., 600.), Vec::new(), &mut |ui| editor.preview(ui));
            (0..4).for_each(|_| drop(frame()));
            frame()
        };
        assert!(draw(&editor).text.contains("mock-value"));
        // Coming back to the page must not find it still open.
        editor.hide();
        editor.reveal = true;
        assert!(!draw(&editor).text.contains("mock-value"));
    }

    fn secret_file(text: &str) -> Editor {
        let config = Config {
            schema: None,
            text: text.into(),
            revision: "r".into(),
        };
        Editor::open("Shop".into(), "config.json".into(), config, None)
    }

    /// One frame of the page, with the hide() the app calls first while the window is in the background.
    fn show(ctx: &egui::Context, editor: &mut Editor, focused: bool) -> crate::ui::tests::Drawn {
        if !focused {
            editor.hide();
        }
        crate::ui::tests::draw_headless(ctx, SIZE, Vec::new(), &mut |ui| {
            ui.input_mut(|i| i.focused = focused);
            editor.draw(ui, std::path::Path::new(""));
        })
    }

    fn click(ctx: &egui::Context, editor: &mut Editor, name: &str) {
        crate::ui::tests::click_named(ctx, SIZE, name, &mut |ui| {
            editor.draw(ui, std::path::Path::new(""));
        });
    }

    fn no_secret(drawn: &crate::ui::tests::Drawn) {
        assert!(!drawn.text.contains("secret"), "{}", drawn.text);
        assert!(drawn.nodes.iter().all(|(_, name, _, _)| !name.contains("secret")));
    }

    const SIZE: egui::Vec2 = egui::vec2(680., 600.);

    #[test]
    fn private_values_never_enter_a_masked_frame() {
        let mut editor = secret_file(r#"{"secret-name":"secret-value"}"#);
        let ctx = egui::Context::default();
        apply(&ctx);
        // Opened behind another window, so not even the first frame may show anything.
        no_secret(&crate::ui::tests::draw_headless(&ctx, SIZE, Vec::new(), &mut |ui| {
            ui.input_mut(|i| i.focused = false);
            editor.draw(ui, std::path::Path::new(""));
        }));
        for _ in 0..3 {
            no_secret(&show(&ctx, &mut editor, false));
        }
        // Back in front the list returns by itself, with the credential still masked.
        let back = show(&ctx, &mut editor, true);
        assert!(back.text.contains("secret-name") && !back.text.contains("secret-value"));
        assert!(back.nodes.iter().all(|(_, name, _, _)| !name.contains("secret-value")));
        for _ in 0..3 {
            no_secret(&show(&ctx, &mut editor, false));
        }
        // A dialog or lock hides it over a window that still has the focus.
        editor.hide();
        no_secret(&show(&ctx, &mut editor, true));
        assert!(show(&ctx, &mut editor, true).text.contains("secret-name"));
    }

    #[test]
    fn hidden_values_stay_hidden_until_asked_for() {
        let mut editor = secret_file(r#"{"secret-name":"secret-value"}"#);
        let ctx = egui::Context::default();
        apply(&ctx);
        show(&ctx, &mut editor, true);
        click(&ctx, &mut editor, "More for Shop");
        click(&ctx, &mut editor, "Hide values");
        for focused in [true, false, true, true] {
            no_secret(&show(&ctx, &mut editor, focused));
        }
        click(&ctx, &mut editor, "Show settings");
        assert!(show(&ctx, &mut editor, true).text.contains("secret-name"));
    }

    #[test]
    fn raw_text_and_entries_ask_before_showing_private_values_every_time() {
        let ctx = egui::Context::default();
        apply(&ctx);
        for (view, ask) in [("Raw text", "Show raw text"), ("Add or remove entries", "Show entries")] {
            let mut editor = secret_file(r#"{"secret-name":"secret-value"}"#);
            show(&ctx, &mut editor, true);
            click(&ctx, &mut editor, "More for Shop");
            click(&ctx, &mut editor, view);
            for focused in [true, false, true, true] {
                let asked = show(&ctx, &mut editor, focused);
                no_secret(&asked);
                assert!(asked.text.contains("passwords"));
            }
            click(&ctx, &mut editor, ask);
            assert!(show(&ctx, &mut editor, true).text.contains("secret-name"), "{view}");
            no_secret(&show(&ctx, &mut editor, false));
            no_secret(&show(&ctx, &mut editor, true));
            no_secret(&show(&ctx, &mut editor, true));
            // The list needs no second question.
            click(&ctx, &mut editor, "Back to the settings list");
            let list = show(&ctx, &mut editor, true).text;
            assert!(list.contains("secret-name") && !list.contains("secret-value"), "{view}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_listed_asks_before_its_text_is_shown() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut editor = secret_file(r#"{"secret-name":"secret-value",}"#);
        let asked = show(&ctx, &mut editor, true);
        no_secret(&asked);
        assert!(asked.text.contains("Invalid JSON"));
        assert!(asked.named("Back to the settings list").is_none());
        click(&ctx, &mut editor, "Show raw text");
        assert!(show(&ctx, &mut editor, true).text.contains("secret-value"));

        // The list turning into text, as Undo can do, asks too.
        let mut editor = secret_file(r#"{"secret-name":"secret-value"}"#);
        show(&ctx, &mut editor, true);
        assert!(editor.reveal);
        editor.index = Err("broken".into());
        editor.reset(0);
        assert!(editor.raw && !editor.reveal);
        no_secret(&show(&ctx, &mut editor, true));
    }

    fn next_command(ctx: &egui::Context, editor: &mut Editor) -> Option<Command> {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut command = None;
        while command.is_none() && std::time::Instant::now() < end {
            crate::ui::tests::draw_headless(ctx, SIZE, Vec::new(), &mut |ui| {
                command = editor.draw(ui, std::path::Path::new(""));
            });
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        command
    }

    #[test]
    fn save_always_asks_for_the_edited_file_to_be_saved_now() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut editor = secret_file(r#"{"On":true}"#);
        let clean = show(&ctx, &mut editor, true);
        assert!(clean.named("Save").unwrap().2 && clean.named("Undo").is_none() && clean.named("Redo").is_none());
        click(&ctx, &mut editor, "On");
        let edited = show(&ctx, &mut editor, true);
        assert!(!edited.named("Save").unwrap().2 && edited.named("Undo").is_some() && edited.named("Redo").is_none());
        assert!(edited.text.contains("Unsaved"));
        click(&ctx, &mut editor, "Undo");
        let undone = show(&ctx, &mut editor, true);
        assert!(undone.named("Undo").is_none() && undone.named("Redo").is_some());
        click(&ctx, &mut editor, "Redo");
        editor.preparing = None;
        let at = show(&ctx, &mut editor, true).centre("Save");
        crate::ui::tests::click_pos(&ctx, SIZE, at, &mut |ui| {
            if editor.preparing.is_none() {
                editor.draw(ui, std::path::Path::new(""));
            }
        });
        let Some(Command::Review(Action::SaveConfig {
            name,
            file,
            text,
            revision,
        })) = next_command(&ctx, &mut editor)
        else {
            panic!("Save must ask for a save");
        };
        assert_eq!((name.as_str(), file.as_str(), revision.as_str()), ("Shop", "config.json", "r"));
        assert_eq!(text, r#"{"On":false}"#);
    }

    #[test]
    fn leaving_with_a_draft_takes_a_second_click() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut editor = secret_file(r#"{"On":true}"#);
        show(&ctx, &mut editor, true);
        click(&ctx, &mut editor, "On");
        let mut closed = false;
        let mut draw = |ui: &mut Ui| closed |= matches!(editor.draw(ui, std::path::Path::new("")), Some(Command::Close));
        crate::ui::tests::click_named(&ctx, SIZE, "Back", &mut draw);
        crate::ui::tests::click_named(&ctx, SIZE, "Leave without saving", &mut |ui| {
            // Past the wait that tells a double click from a decision.
            draw(ui);
        });
        assert!(closed);
    }

    #[test]
    fn a_file_saved_for_later_can_be_applied_or_discarded() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let config = |value, revision: &str| Config {
            schema: None,
            text: format!(r#"{{"Count":{value}}}"#),
            revision: revision.into(),
        };
        for (revision, blocked) in [("r", false), ("old", true)] {
            for (button, discard) in [("Apply now", false), ("Discard", true)] {
                let mut editor = Editor::open("Shop".into(), "config.json".into(), config(1, "r"), Some(config(2, revision)));
                let page = show(&ctx, &mut editor, true);
                assert!(page.text.contains("Saved for later") && page.named("Save").is_none());
                assert_eq!(page.named("Apply now").unwrap().2, blocked);
                assert_eq!(page.text.contains("changed after you saved this"), blocked);
                let mut command = None;
                crate::ui::tests::click_named(&ctx, SIZE, button, &mut |ui| {
                    if let Some(next) = editor.draw(ui, std::path::Path::new("")) {
                        command = Some(next);
                    }
                });
                match command {
                    Some(Command::Review(Action::ApplyConfig { .. })) => assert!(!discard && !blocked),
                    Some(Command::Review(Action::DiscardConfig { .. })) => assert!(discard),
                    None => assert!(!discard && blocked),
                    _ => panic!("{button} asked for something else"),
                }
            }
        }
    }
}
