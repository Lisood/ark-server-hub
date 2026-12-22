//! The same row widgets as Game settings, with edits keyed by exact token position.
//! Labels are for display only. Repeated keys and array entries never share a draft.
use super::*;
use crate::plugin_schema::Rule;
use crate::ui::game_settings::{setting_controls, setting_input, SETTING_ROW};
use std::collections::{BTreeMap, BTreeSet};

struct Row {
    field: usize,
    section: usize,
    label: String,
    search: String,
}

#[derive(Default)]
pub(super) struct Guided {
    pub(super) hint: Option<&'static str>,
    pub(super) changed: bool,
    rules: BTreeMap<usize, &'static Rule>,
    rows: Vec<Row>,
    sections: Vec<String>,
    chips: Vec<String>,
    private: BTreeSet<usize>,
    revealed: Option<usize>,
    visible: Vec<(bool, usize)>,
    groups: Vec<usize>,
    group: Option<usize>,
    query: String,
    changed_only: bool,
    earlier_changes: BTreeSet<usize>,
    drafts: BTreeMap<usize, String>,
    invalid: BTreeSet<usize>,
    order: Vec<usize>,
    redo: Vec<(usize, String)>,
    budget: usize,
    jump: Option<usize>,
    refresh: bool,
}

fn label(key: &str) -> String {
    if let Some(n) = key
        .strip_prefix('[')
        .and_then(|k| k.strip_suffix(']'))
        .and_then(|k| k.parse::<usize>().ok())
    {
        return format!("Item {}", n.saturating_add(1));
    }
    if key.contains(' ') || key.contains('[') || key.is_empty() {
        return if key.is_empty() { "Value".to_owned() } else { key.to_owned() };
    }
    match key {
        "MysqlPass" => "MySQL Password".to_owned(),
        "MysqlDB" => "MySQL Database".to_owned(),
        _ => crate::catalog::pretty(key).replace("Mysql", "MySQL"),
    }
}

/// Settings that stay masked until the owner shows them one by one, including credentials in arrays.
/// The list opens by itself, so this leans towards masking too much.
pub(in crate::ui::plugins) fn private(path: &str, value: &str) -> bool {
    let value = value.to_ascii_lowercase().replace("\\/", "/");
    let login = value
        .split_once("://")
        .is_some_and(|(_, rest)| rest.split('/').next().is_some_and(|host| host.contains('@')));
    if login
        || ["/api/webhooks/", "bearer ", "password=", "pwd="]
            .iter()
            .any(|mark| value.contains(mark))
    {
        return true;
    }
    let path = path.to_ascii_lowercase().replace(['_', '-', ' ', '.'], "");
    // INI paths end with the line or the occurrence they came from.
    let key = path.split("(line").next().unwrap_or_default();
    let key = key.split("/occurrence").next().unwrap_or_default();
    let ends = |word: &str| key.ends_with(word);
    [
        "password",
        "passwd",
        "mysqlpass",
        "secret",
        "token",
        "apikey",
        "privatekey",
        "webhook",
        "connectionstring",
        "connstr",
        "credential",
        "authoriz",
        "authkey",
        "bearer",
        "accesskey",
        "clientkey",
        "licensekey",
        "encryptionkey",
        "passphrase",
        "pwd",
        "discord/url",
        "discordurl",
    ]
    .iter()
    .any(|word| path.contains(word))
        || (ends("pass") && !ends("bypass"))
        || ends("/auth")
        || ends("]auth")
}

fn names(index: &Index, field: usize) -> (String, String) {
    let f = &index.fields[field];
    if f.kind == Kind::Ini {
        let (section, name) = f
            .label
            .split_once("] ")
            .map_or(("General", f.label.trim()), |(s, k)| (s.trim_start_matches('['), k));
        return (section.to_owned(), name.to_owned());
    }
    let section = f.parent.map(|p| index.fields[p].label.as_str()).unwrap_or("Root");
    let key = f
        .label
        .strip_prefix(section)
        .and_then(|s| s.strip_prefix(" / "))
        .unwrap_or(&f.label);
    let section = section.strip_prefix("Root / ").unwrap_or("General");
    (section.split(" / ").map(label).collect::<Vec<_>>().join(" / "), label(key))
}

fn decoded(kind: Kind, raw: &str) -> String {
    if kind == Kind::String {
        serde_json::from_str(raw).unwrap_or_default()
    } else {
        raw.to_owned()
    }
}

// A literal key containing a dot or the displayed breadcrumb separator must
// never borrow a rule from a nested object. Walk the actual field parents.
fn rule_for(schema: Schema, index: &Index, mut field: usize) -> Option<&'static Rule> {
    let mut keys = Vec::new();
    while let Some(parent) = index.fields[field].parent {
        if keys.len() == 5 || index.fields[parent].kind != Kind::Object {
            return None;
        }
        let key = index.fields[field]
            .label
            .strip_prefix(&index.fields[parent].label)?
            .strip_prefix(" / ")?;
        keys.push(key);
        field = parent;
    }
    keys.reverse();
    if let ["General", "TimedPointsReward", "Groups", _, "Amount"] = keys.as_slice() {
        return schema.field("General.TimedPointsReward.Groups.*.Amount");
    }
    if keys.len() > 3 || keys.iter().any(|key| key.contains(['.', '/'])) {
        return None;
    }
    schema.field(&keys.join("."))
}

fn token(kind: Kind, value: &str) -> Result<String, String> {
    if kind == Kind::String {
        serde_json::to_string(value).map_err(|_| "Could not encode the text.".into())
    } else if kind.accepts(value) {
        Ok(value.to_owned())
    } else {
        Err("Correct the highlighted values before saving.".into())
    }
}

impl Guided {
    /// Carry existing Raw, Structure and staged changes into the guided filter.
    /// This never supplies edit coordinates. Structural shifts conservatively mark affected rows.
    pub fn from_source(index: &Index, text: &str, original: &str, json: bool, schema: Option<Schema>) -> Self {
        let mut state = Self::new(index, text);
        if let Some(schema) = schema {
            for row in &state.rows {
                if let Some(rule) = rule_for(schema, index, row.field) {
                    state.rules.insert(row.field, rule);
                }
            }
        }
        if text != original {
            let base = Index::parse(original, json).unwrap_or_default();
            for row in &state.rows {
                let field = &index.fields[row.field];
                if base.fields.get(row.field).is_none_or(|old| {
                    old.label != field.label || old.kind != field.kind || original[old.span.clone()] != text[field.span.clone()]
                }) {
                    state.earlier_changes.insert(row.field);
                }
            }
        }
        state
    }

    pub fn new(index: &Index, text: &str) -> Self {
        let mut state = Self::default();
        let mut sections = BTreeMap::new();
        for (field, f) in index.fields.iter().enumerate() {
            if matches!(f.kind, Kind::Object | Kind::Array) {
                continue;
            }
            let (section, label) = names(index, field);
            let id = *sections.entry(section.clone()).or_insert_with(|| {
                state.sections.push(section);
                state.sections.len() - 1
            });
            let search = format!("{} {} {label}", f.label, state.sections[id]).to_lowercase();
            // A name that was cut no longer says what it is.
            if f.label.contains('…') || private(&f.label, &text[f.span.clone()]) {
                state.private.insert(field);
            }
            state.rows.push(Row {
                field,
                section: id,
                label,
                search,
            });
        }
        // Use a short chip only if it is unambiguous. Keep the breadcrumb on the heading.
        if state.sections.len() <= 10 {
            let leaf = |s: &String| s.rsplit(" / ").next().unwrap().to_owned();
            let names: Vec<_> = state.sections.iter().map(leaf).collect();
            for (i, name) in names.iter().enumerate() {
                let title = if names.iter().filter(|v| *v == name).count() == 1 {
                    name
                } else {
                    &state.sections[i]
                };
                if title.chars().count() > 32 || title.contains(['\n', '\r']) {
                    state.chips.clear();
                    break;
                }
                state.chips.push(title.clone());
            }
        }
        state.rebuild();
        state
    }

    pub fn conceal(&mut self) {
        self.revealed = None;
        // Not while typing, because swapping the field for a masked one would drop the cursor.
        let typed = self.drafts.iter().filter(|(_, value)| private("", value));
        self.private.extend(typed.map(|(&field, _)| field));
    }

    fn rebuild(&mut self) {
        self.jump = None;
        self.visible.clear();
        self.groups.clear();
        let search = self.query.trim().to_lowercase();
        let mut last = None;
        for (i, row) in self.rows.iter().enumerate() {
            if (!search.is_empty() && !row.search.contains(&search))
                || (self.changed_only && !self.drafts.contains_key(&row.field) && !self.earlier_changes.contains(&row.field))
                || (search.is_empty() && !self.changed_only && self.group.is_some_and(|g| g != row.section))
            {
                continue;
            }
            if last != Some(row.section) {
                self.groups.push(self.visible.len());
                self.visible.push((true, i));
                last = Some(row.section);
            }
            self.visible.push((false, i));
        }
        self.refresh = false;
    }

    pub fn count(&self) -> usize {
        self.drafts.len()
    }
    pub fn valid(&self) -> bool {
        self.invalid.is_empty() && self.budget <= LIMIT
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn undo(&mut self) {
        if let Some(field) = self.order.pop() {
            if let Some(value) = self.drafts.remove(&field) {
                self.budget -= value.len();
                self.invalid.remove(&field);
                self.redo.push((field, value));
                self.refresh = true;
            }
        }
    }
    pub fn redo(&mut self, index: &Index) {
        if let Some((field, value)) = self.redo.pop() {
            self.set(field, index.fields[field].kind, Some(value));
        }
    }

    fn set(&mut self, field: usize, kind: Kind, value: Option<String>) {
        if let Some(old) = self.drafts.remove(&field) {
            self.budget -= old.len();
        }
        self.order.retain(|&id| id != field);
        self.invalid.remove(&field);
        if let Some(value) = value {
            if (kind != Kind::String && !kind.accepts(&value))
                || (kind == Kind::Number && self.rules.get(&field).is_some_and(|rule| !rule.accepts_number(&value)))
            {
                self.invalid.insert(field);
            }
            self.order.push(field);
            self.budget += value.len();
            self.drafts.insert(field, value);
        }
        self.refresh |= self.changed_only;
    }

    pub fn compose(&self, index: &Index, text: &str) -> Result<String, String> {
        if !self.valid() {
            return Err("Fix the highlighted settings first.".into());
        }
        let mut next = String::with_capacity(text.len());
        let mut offset = 0;
        for (&field, value) in &self.drafts {
            let item = &index.fields[field];
            next.push_str(&text[offset..item.span.start]);
            next.push_str(&token(item.kind, value)?);
            offset = item.span.end;
        }
        next.push_str(&text[offset..]);
        if next.len() > LIMIT {
            return Err("The edited settings exceed 4 MiB. Shorten a value before continuing.".into());
        }
        Ok(next)
    }

    pub fn preview(&self, ui: &mut Ui, index: &Index, text: &str) {
        ui.strong(plural(self.order.len(), "changed setting"));
        let short = |s: &str| {
            let mut brief = s.chars().take(256).collect::<String>();
            if brief.len() < s.len() {
                brief.push('…');
            }
            brief
        };
        egui::ScrollArea::vertical().id_salt("guided-review").max_height(275.).show_rows(
            ui,
            SETTING_ROW * 1.6,
            self.order.len(),
            |ui, range| {
                for i in range {
                    let id = self.order[i];
                    let field = &index.fields[id];
                    ui.add(
                        egui::Label::new(egui::RichText::new(field.label.strip_prefix("Root / ").unwrap_or(&field.label)).strong())
                            .truncate(),
                    );
                    if self.private.contains(&id) || private("", &self.drafts[&id]) {
                        ui.colored_label(MUTED, "Private value changed");
                        continue;
                    }
                    let from = decoded(field.kind, &text[field.span.clone()]);
                    let to = &self.drafts[&id];
                    ui.columns(2, |cols| {
                        cols[0]
                            .add(egui::Label::new(egui::RichText::new(format!("Before   {}", short(&from))).color(MUTED)).truncate())
                            .on_hover_text(short(&from));
                        cols[1]
                            .add(egui::Label::new(egui::RichText::new(format!("After   {}", short(to))).color(ACCENT)).truncate())
                            .on_hover_text(short(to));
                    });
                }
            },
        );
    }

    // Return whether to scroll, and whether Enter should focus the highlighted control.
    fn filters(&mut self, ui: &mut Ui) -> (bool, bool) {
        let mut changed = false;
        let mut focused = false;
        let mut enter = false;
        ui.horizontal_wrapped(|ui| {
            let width = (ui.available_width() - 240.).clamp(120., 280.);
            let search = spoken(
                ui.add(
                    search_field(&mut self.query)
                        .hint_text("Search all settings    Ctrl+F")
                        .desired_width(width),
                ),
                "Search all settings",
            );
            super::super::find_focus(ui, &search);
            focused = search.has_focus();
            enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            changed |= search.changed();
            search.on_hover_text("Use the arrow keys to move between matches. Press Enter to edit the highlighted setting.");
            changed |= tick(ui, &mut self.changed_only, "Only what I changed").changed();
            if (!self.query.is_empty() || self.changed_only) && ui.button("Clear filters").clicked() {
                self.query.clear();
                self.changed_only = false;
                self.group = None;
                changed = true;
            }
        });
        if self.query.trim().is_empty() && !self.changed_only && self.sections.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.;
                if chip(ui, self.group.is_none(), "All") {
                    self.group = None;
                    changed = true;
                }
                if !self.chips.is_empty() {
                    for (i, s) in self.chips.iter().enumerate() {
                        if chip(ui, self.group == Some(i), s) {
                            self.group = Some(i);
                            changed = true;
                        }
                    }
                } else {
                    let selected = self.group.map_or("Choose section", |i| self.sections[i].as_str());
                    let selected = selected.chars().take(26).collect::<String>();
                    egui::ComboBox::from_id_salt("settings-section")
                        .selected_text(selected)
                        .width(240.)
                        .show_ui(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(260.)
                                .show_rows(ui, BUTTON_HEIGHT, self.sections.len(), |ui, rows| {
                                    for i in rows {
                                        if ui.selectable_label(self.group == Some(i), &self.sections[i]).clicked() {
                                            self.group = Some(i);
                                            changed = true;
                                            ui.close();
                                        }
                                    }
                                });
                        });
                }
            });
        }
        if changed || self.refresh {
            self.rebuild();
        }
        if changed {
            self.conceal();
        }
        if enter && !self.visible.is_empty() {
            self.jump.get_or_insert(1);
            return (true, true);
        }
        if let Some(at) = super::super::list_move(ui, focused, self.visible.len(), self.jump) {
            let previous = self.jump;
            let reverse = previous.is_some_and(|p| at < p && p - at == 1 || at > p + 1);
            let at = if self.visible[at].0 {
                if reverse {
                    at.checked_sub(1).unwrap_or(self.visible.len() - 1)
                } else {
                    at + 1
                }
            } else {
                at
            };
            self.jump = Some(at);
            return (true, false);
        }
        (changed, false)
    }

    pub fn draw(&mut self, ui: &mut Ui, index: &Index, text: &str, locked: bool) -> Option<usize> {
        self.hint = None;
        self.changed = false;
        let (jump, activate) = self.filters(ui);
        if self.budget > LIMIT {
            ui.colored_label(WARN, "These changes are too large to save. Shorten a value or undo a change.");
        }
        if let Some(&field) = self.invalid.first() {
            let expected = self.rules.get(&field).map_or("a valid value", |rule| rule.expected());
            let key = &index.fields[field].label;
            ui.colored_label(WARN, format!("{} needs {expected}.", key.strip_prefix("Root / ").unwrap_or(key)));
        }
        if self.visible.is_empty() {
            ui.colored_label(
                MUTED,
                if self.rows.is_empty() {
                    "No settings here yet. Use the menu next to Save to edit the raw text or add an entry."
                } else if self.changed_only {
                    "No changed settings here."
                } else {
                    "No settings match this search."
                },
            );
            return None;
        }
        let mut raw = None;
        // A group occupies one heading, its fields, card margins and a gap. `y` counts the heading as a row.
        // Binary search keeps both thousands of groups and one huge group cheap.
        // Leave room for the syntax note outside this viewport, so the page
        // doesn't gain a second scrollbar just for the last few pixels.
        let footer = ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y + 16.;
        let height = (ui.clip_rect().bottom() - ui.cursor().top() - footer).max(145.);
        let mut area = egui::ScrollArea::vertical()
            .id_salt("guided-settings")
            .auto_shrink(false)
            .max_height(height);
        // The title sits as close to the card's edge as in Game settings, so its row is lower than a setting's.
        const HEADING: f32 = SETTING_ROW - 9.;
        const GROUP_SPACE: f32 = 46. + HEADING - SETTING_ROW;
        let y = |row: usize, group: usize| row as f32 * SETTING_ROW + group as f32 * GROUP_SPACE;
        if jump {
            let row = self.jump.unwrap_or(0);
            let g = self.groups.partition_point(|&r| r <= row).saturating_sub(1);
            area = area.vertical_scroll_offset((y(row, g) - height * 0.4).max(0.));
        }
        area.show_viewport(ui, |ui, view| {
            let origin = ui.cursor().min;
            let width = ui.available_width();
            ui.set_min_height(y(self.visible.len(), self.groups.len()) - 10.);
            let mut low = 0;
            let mut high = self.groups.len();
            while low < high {
                let mid = (low + high) / 2;
                if y(self.groups[mid], mid) < view.min.y {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            for g in low.saturating_sub(1)..self.groups.len() {
                let start = self.groups[g];
                let end = self.groups.get(g + 1).copied().unwrap_or(self.visible.len());
                let top = y(start, g);
                if top > view.max.y {
                    break;
                }
                let rect = egui::Rect::from_min_size(origin + egui::vec2(0., top), egui::vec2(width, y(end, g + 1) - top));
                let mut section = ui.new_child(egui::UiBuilder::new().id_salt(("settings-group", start)).max_rect(rect));
                card(&mut section, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.;
                    let title = &self.sections[self.rows[self.visible[start].1].section];
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), HEADING),
                        egui::Layout::left_to_right(egui::Align::Min),
                        |ui| {
                            ui.set_min_height(HEADING);
                            if title.chars().count() <= 30 && !title.contains(['\n', '\r']) {
                                card_title(ui, title);
                            } else {
                                ui.add(egui::Label::new(egui::RichText::new(title).strong().color(TEXT)).truncate())
                                    .on_hover_text(title);
                            }
                        },
                    );
                    let first_row = start + 1;
                    let skip = (((view.min.y - top - 17. - HEADING) / SETTING_ROW).floor() as usize).min(end - first_row);
                    let last = (first_row + skip + (view.height() / SETTING_ROW).ceil() as usize + 2).min(end);
                    ui.add_space(skip as f32 * SETTING_ROW);
                    for i in first_row + skip..last {
                        let row = &self.rows[self.visible[i].1];
                        let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), SETTING_ROW));
                        if self.jump == Some(i) || ui.rect_contains_pointer(rect) {
                            ui.painter().rect_filled(rect, 4., HOVER);
                        }
                        if i > first_row {
                            ui.painter().hline(rect.x_range(), rect.top(), egui::Stroke::new(1., LINE));
                        }
                        let field = row.field;
                        let rule = self.rules.get(&field).copied();
                        let item = &index.fields[field];
                        let source = &text[item.span.clone()];
                        let modified = self.drafts.contains_key(&field);
                        let invalid = self.invalid.contains(&field);
                        let colour = if invalid {
                            BAD
                        } else if modified || self.earlier_changes.contains(&field) {
                            ACCENT
                        } else {
                            TEXT
                        };
                        let mut update = None;
                        ui.push_id(field, |ui| {
                            setting_controls(ui, |ui| {
                                let mut current = if source.len() > PAGE {
                                    String::new()
                                } else {
                                    self.drafts.get(&field).cloned().unwrap_or_else(|| decoded(item.kind, source))
                                };
                                let long = source.len() > PAGE || current.contains(['\n', '\r']);
                                let is_switch = item.kind == Kind::Bool
                                    || (item.kind == Kind::Ini
                                        && (source.eq_ignore_ascii_case("true") || source.eq_ignore_ascii_case("false")));
                                let response = if long || item.kind == Kind::Null {
                                    let response = ui.button("Open in raw text");
                                    if response.clicked() {
                                        raw = Some(item.span.start);
                                    }
                                    response
                                } else if is_switch {
                                    let mut on = current.eq_ignore_ascii_case("true");
                                    let response = ui.add_enabled_ui(!locked, |ui| switch(ui, &mut on, &row.label)).inner;
                                    if response.changed() {
                                        update = Some(toggle(source, item.kind, on));
                                    }
                                    response
                                } else {
                                    let numeric = item.kind == Kind::Number;
                                    let response = if self.private.contains(&field) {
                                        let show = self.revealed == Some(field);
                                        let width = (ui.available_width() - 420.).clamp(110., 300.);
                                        let edit = egui::TextEdit::singleline(&mut current).password(!show).desired_width(width);
                                        let response = spoken(ui.add_enabled(!locked, edit), &row.label);
                                        if ui
                                            .button(if show { "Hide" } else { "Show" })
                                            .on_hover_text("Show or hide this value only")
                                            .clicked()
                                        {
                                            self.revealed = (!show).then_some(field);
                                        }
                                        response
                                    } else {
                                        setting_input(ui, &row.label, &mut current, numeric, !invalid, locked).on_hover_text(
                                            if let Some(rule) = rule {
                                                rule.expected()
                                            } else if numeric {
                                                "Enter a JSON number. Exact digits are preserved."
                                            } else {
                                                "Enter plain text. Quotes and escapes are handled for you."
                                            },
                                        )
                                    };
                                    if response.changed() {
                                        update = Some(current.clone());
                                    }
                                    response
                                };
                                if activate && self.jump == Some(i) && response.enabled() {
                                    response.request_focus();
                                }
                                if (response.has_focus() || ui.rect_contains_pointer(rect)) && rule.is_some() {
                                    self.hint = rule.map(|rule| rule.help);
                                }
                                if modified && ui.button("Revert").on_hover_text("Undo this field’s changes").clicked() {
                                    update = Some(decoded(item.kind, source));
                                }
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    let mut label = egui::Label::new(egui::RichText::new(&row.label).color(colour)).truncate();
                                    if is_switch && !locked {
                                        label = label.sense(egui::Sense::click()).selectable(false);
                                    }
                                    let label = ui.add(label);
                                    let label = if let Some(rule) = rule {
                                        label.on_hover_text(format!("{}\n{}\n{}", item.label, rule.help, rule.expected()))
                                    } else {
                                        label.on_hover_text(&item.label)
                                    };
                                    if label.clicked() && is_switch && !locked {
                                        update = Some(toggle(source, item.kind, !current.eq_ignore_ascii_case("true")));
                                    }
                                });
                            });
                        });
                        if let Some(value) = update {
                            self.changed = true;
                            self.redo.clear();
                            let changed = decoded(item.kind, source) != value;
                            self.set(field, item.kind, changed.then_some(value));
                        }
                    }
                    ui.add_space((end - last) as f32 * SETTING_ROW);
                });
            }
        });
        raw
    }
}

fn toggle(source: &str, kind: Kind, on: bool) -> String {
    if source.eq_ignore_ascii_case(if on { "true" } else { "false" }) {
        return source.to_owned();
    }
    if kind == Kind::Ini && source.chars().next().is_some_and(char::is_uppercase) {
        return if on { "True".into() } else { "False".into() };
    }
    on.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{click_named, draw_headless};

    #[test]
    fn reviewed_field_bindings_follow_real_parent_keys() {
        let text = r#"{"General":{"ItemsPerPage":10},"General.ItemsPerPage":10,"General / ItemsPerPage":10,"Mysql":{"MysqlPort":3306}}"#;
        let index = Index::parse(text, true).unwrap();
        let form = Guided::from_source(&index, text, text, true, Some(Schema::Shop182));
        assert_eq!(form.rules.keys().copied().collect::<Vec<_>>(), [2, 6]);
        assert!(form.rules[&2].help.contains("shop page"));
        assert!(!form.rules[&6].accepts_number("65536"));
        assert!(form.rules[&6].accepts_number("3306"));
        let unknown = Guided::from_source(&index, text, text, true, None);
        assert!(unknown.rules.is_empty());
        let text = r#"{"General":{"TimedPointsReward":{"Groups":{"players.all":{"Amount":2}}}},"General.TimedPointsReward.Groups.*":{"Amount":0}}"#;
        let index = Index::parse(text, true).unwrap();
        let form = Guided::from_source(&index, text, text, true, Some(Schema::Shop182));
        assert_eq!(form.rules.keys().copied().collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn passwords_and_addresses_with_logins_are_private_under_any_name() {
        for name in [
            "DbPass",
            "RconPass",
            "Db_Pwd",
            "DiscordURL",
            "Authorization",
            "Client-Key",
            "Discord / URL",
        ] {
            assert!(private(&format!("Root / {name}"), "\"\""), "{name}");
            assert!(private(&format!("[DB]/{name} / occurrence 1"), ""), "{name}");
            let text = format!("[DB]\n{}=x\n", name.replace(" / ", ""));
            let index = Index::parse(&text, false).unwrap();
            assert_eq!(Guided::new(&index, &text).private.len(), 1, "{name}");
        }
        let text = r#"{"Address":"none"}"#;
        let index = Index::parse(text, true).unwrap();
        let mut form = Guided::new(&index, text);
        form.set(1, Kind::String, Some("mysql://user:swordfish@host/db".into()));
        let ctx = egui::Context::default();
        apply(&ctx);
        let said = draw_headless(&ctx, egui::vec2(700., 400.), vec![], &mut |ui| form.preview(ui, &index, text)).text;
        assert!(said.contains("Private value changed") && !said.contains("swordfish"), "{said}");
        form.conceal();
        assert!(form.private.contains(&1));
        for value in [
            "https://discord.com/api/webhooks/1/x",
            "Bearer x",
            "mysql://user:x@host/db",
            "server=a;Pwd=x",
        ] {
            assert!(private("Root / Address", value), "{value}");
        }
        for (name, value) in [
            ("CooldownBypass", "true"),
            ("ItemsPerPage", "10"),
            ("Site", "https://example.com/a@b"),
        ] {
            assert!(!private(name, value), "{name}");
        }
    }

    #[test]
    fn reg_1222_a6_a_setting_whose_name_was_cut_is_private() {
        for depth in [1, 3] {
            let key = "a".repeat(250 / depth);
            let open = format!("{{\"{key}\":").repeat(depth);
            let text = format!("{open}{{\"Password\":\"swordfish\"}}{}", "}".repeat(depth));
            let index = Index::parse(&text, true).unwrap();
            assert!(
                !index.fields.last().unwrap().label.contains("Password"),
                "the name has to be cut for this test"
            );
            assert_eq!(Guided::new(&index, &text).private.len(), 1);
        }
        // INI labels put "(line N)" after the cut key or section name, so the ellipsis is not at the end.
        let long_key = format!("{}Password", "a".repeat(256));
        for text in [
            format!("[General]\n{long_key}=swordfish\n"),
            format!("[{long_key}]\nValue=swordfish\n"),
        ] {
            let index = Index::parse(&text, false).unwrap();
            assert!(!index.fields[0].label.contains("Password"));
            assert_eq!(Guided::new(&index, &text).private.len(), 1, "{}", index.fields[0].label);
        }
    }

    #[test]
    fn invalid_sync_intervals_explain_the_limit_and_block_review_until_fixed() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut editor = Editor::open(
            "Permissions".into(),
            "config.json".into(),
            Config {
                schema: Some(Schema::Permissions11),
                text: r#"{"ClusterSyncTime":60}"#.into(),
                revision: "r".into(),
            },
            None,
        );
        editor.reveal = true;
        let mut draw = |value: &str| {
            editor.guided.set(1, Kind::Number, Some(value.into()));
            draw_headless(&ctx, egui::vec2(930., 650.), vec![], &mut |ui| {
                editor.draw(ui, std::path::Path::new(""));
            })
        };
        let invalid = draw("19");
        assert!(invalid.text.contains("20 seconds"));
        assert!(invalid.named("Save").unwrap().2);
        let valid = draw("20");
        assert!(!valid.named("Save").unwrap().2);
        assert!(valid.text.contains("Changes take effect the next time the server starts."));
        assert_eq!(*editor.compose().unwrap(), r#"{"ClusterSyncTime":20}"#);
    }

    #[test]
    fn guided_edits_batch_exact_tokens_across_categories_and_validate_before_review() {
        let text = r#"{"Shop":{"Price":3.0,"Sell":true},"Extra":{"Name":"Hello","ID":10000000000000000001,"Escaped":"\u0078"}}"#;
        let index = Index::parse(text, true).unwrap();
        let mut form = Guided::new(&index, text);
        assert_eq!(form.sections, ["Shop", "Extra"]);
        form.set(2, Kind::Number, Some("4e".into()));
        assert!(!form.valid());
        assert!(form.compose(&index, text).is_err());
        form.set(2, Kind::Number, Some("4e2".into()));
        form.set(3, Kind::Bool, Some("false".into()));
        form.set(5, Kind::String, Some("Hello \"world\"".into()));
        assert!(form.valid());
        form.changed_only = true;
        form.rebuild();
        assert_eq!(form.visible.len(), 5);
        let expected =
            r#"{"Shop":{"Price":4e2,"Sell":false},"Extra":{"Name":"Hello \"world\"","ID":10000000000000000001,"Escaped":"\u0078"}}"#;
        assert_eq!(form.compose(&index, text).unwrap(), expected);
        form.undo();
        assert_eq!(form.count(), 2);
        form.redo(&index);
        assert_eq!(form.compose(&index, text).unwrap(), expected);
    }

    #[test]
    fn repeated_ini_options_remain_independent_and_keep_their_comments() {
        let text = "[Shop]\r\nSell=True\r\n; second\r\nSell=False\r\n";
        let index = Index::parse(text, false).unwrap();
        let mut form = Guided::new(&index, text);
        form.set(1, Kind::Ini, Some(toggle("False", Kind::Ini, true)));
        assert_eq!(
            form.compose(&index, text).unwrap(),
            "[Shop]\r\nSell=True\r\n; second\r\nSell=True\r\n"
        );
    }

    #[test]
    fn settings_filter_also_shows_edits_that_came_from_raw_files() {
        let text = r#"{"A":1,"B":20}"#;
        let index = Index::parse(text, true).unwrap();
        let mut form = Guided::from_source(&index, text, r#"{"A":1,"B":2}"#, true, None);
        form.changed_only = true;
        form.rebuild();
        assert_eq!(form.visible, [(true, 1), (false, 1)]);
        assert_eq!(form.compose(&index, text).unwrap(), text);
    }

    #[test]
    fn section_search_scrolls_to_the_last_control_without_rendering_the_whole_file() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(745., 520.);
        let text = (0..500).map(|i| format!("[Group{i}]\nValue{i}=True\n")).collect::<String>();
        let index = Index::parse(&text, false).unwrap();
        let mut form = Guided::new(&index, &text);
        assert_eq!(form.groups.len(), 500);
        let last = form.rows.last().unwrap().label.clone();
        let mut show = |ui: &mut Ui| {
            form.draw(ui, &index, &text, false);
        };
        let start = draw_headless(&ctx, size, vec![], &mut show);
        assert!(start.named(&last).is_none());
        let event = egui::Event::Key {
            key: egui::Key::F3,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::SHIFT,
        };
        draw_headless(&ctx, size, vec![event], &mut show);
        let end = draw_headless(&ctx, size, vec![], &mut show);
        let rect = end.named(&last).unwrap().3.unwrap();
        assert!(rect.top() > 0. && rect.bottom() <= size.y);
        assert_eq!(form.count(), 0);
    }

    #[test]
    fn enter_from_search_edits_only_the_selected_nested_reward() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(1060., 870.);
        let mut editor = Editor::sample("ArkShop".into());
        let key = |key, modifiers| {
            [true, false]
                .into_iter()
                .map(|pressed| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                })
                .collect()
        };
        let mut draw = |events| {
            draw_headless(&ctx, size, events, &mut |ui| {
                editor.draw(ui, std::path::Path::new(""));
            })
        };
        draw(vec![]);
        draw(key(egui::Key::F, egui::Modifiers::COMMAND));
        draw(vec![egui::Event::Text("amount".into())]);
        draw(key(egui::Key::ArrowDown, egui::Modifiers::NONE));
        draw(key(egui::Key::ArrowDown, egui::Modifiers::NONE));
        draw(key(egui::Key::Enter, egui::Modifiers::NONE));
        draw(key(egui::Key::A, egui::Modifiers::COMMAND));
        draw(vec![egui::Event::Text("23".into())]);
        assert_eq!(editor.guided.query, "amount");
        let draft: serde_json::Value = serde_json::from_str(&editor.compose().unwrap()).unwrap();
        let groups = &draft["General"]["TimedPointsReward"]["Groups"];
        assert_eq!(groups["Default"]["Amount"], 5);
        assert_eq!(groups["Premiums"]["Amount"], 23);
    }

    #[test]
    fn mysql_password_needs_a_second_reveal_and_is_hidden_in_guided_review() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(1060., 870.);
        let mut editor = Editor::open(
            "Shop".into(),
            "config.json".into(),
            Config {
                schema: None,
                text: r#"{"Mysql":{"MysqlPass":"mock-value"}}"#.into(),
                revision: "r".into(),
            },
            None,
        );
        editor.reveal = true;
        let mut show = |ui: &mut Ui| {
            editor.draw(ui, std::path::Path::new(""));
        };
        let drawn = draw_headless(&ctx, size, vec![], &mut show);
        assert!(!drawn.text.contains("mock-value"));
        assert!(drawn.nodes.iter().all(|(_, name, _, _)| !name.contains("mock-value")));
        click_named(&ctx, size, "Show", &mut show);
        assert!(draw_headless(&ctx, size, vec![], &mut show).text.contains("mock-value"));
        editor.hide();
        assert!(editor.guided.revealed.is_none());
        editor.guided.set(2, Kind::String, Some("draft-value".into()));
        let preview = draw_headless(&ctx, size, vec![], &mut |ui| {
            editor.guided.preview(ui, editor.index.as_ref().unwrap(), &editor.text);
        });
        assert!(preview.text.contains("Private value changed"));
        assert!(!preview.text.contains("mock-value") && !preview.text.contains("draft-value"));
        // The list shows itself again, which must not open the confirm screen's preview any further.
        draw_headless(&ctx, size, vec![], &mut |ui| drop(editor.draw(ui, std::path::Path::new(""))));
        draw_headless(&ctx, size, vec![], &mut |ui| drop(editor.draw(ui, std::path::Path::new(""))));
        assert!(editor.reveal);
        let preview = draw_headless(&ctx, size, vec![], &mut |ui| editor.preview(ui));
        assert!(preview.text.contains("Private value changed"));
        assert!(!preview.text.contains("mock-value") && !preview.text.contains("draft-value"));
    }

    #[test]
    fn inline_settings_offer_the_game_controls_and_a_single_review_path() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(1060., 870.);
        let mut editor = Editor::sample("Shop".into());
        let mut show = |ui: &mut Ui| {
            editor.draw(ui, std::path::Path::new(""));
        };
        let first = draw_headless(&ctx, size, vec![], &mut show);
        for name in [
            "Default Kit",
            "Items Per Page",
            "Give Dinos In Cryopods",
            "Timed Points Reward",
            "MySQL",
            "Only what I changed",
            "Save",
        ] {
            assert!(first.named(name).is_some(), "Missing {name}");
        }
        assert!(!first.text.contains("Update draft"));
        assert!(first.named("Save").unwrap().2);
        click_named(&ctx, size, "Give Dinos In Cryopods", &mut show);
        let edited = draw_headless(&ctx, size, vec![], &mut show);
        assert!(!edited.named("Save").unwrap().2);
        assert!(editor.dirty());
        assert!(editor.compose().unwrap().contains(r#""GiveDinosInCryopods": false"#));
        assert!(editor.original.contains(r#""GiveDinosInCryopods": true"#));
    }
}
