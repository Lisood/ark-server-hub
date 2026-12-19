//! Editors for Game.ini lines that repeat, so the Settings tab can't show them as one value:
//! wild dino replacements, crafting costs, stack sizes, player stats and dino stats. Each is a list of rows
//! over one key. Saving swaps just those lines and leaves the rest of the file alone.

use super::theme::*;
use super::App;
use crate::catalog::{self, STATS};
use crate::ini;
use eframe::egui::{self, RichText, Ui};

mod lists;

#[cfg(test)]
use lists::{commit_to, next_change, read_list, remove_list_at, set_list, LISTS};
pub(super) use lists::{import_list, list, loaded, read_problem, remove_list, ListKind};
use lists::{save_later, Named, SAVE_PROBLEM};

const SECTION: &str = "/script/shootergame.shootergamemode";
const NPC: &str = "NPCReplacements";
const COST: &str = "ConfigOverrideItemCraftingCosts";
const QTY: &str = "ConfigOverrideItemMaxQuantity";
const BASE: &str = "PlayerBaseStatMultipliers";
const LEVEL: &str = "PerLevelStatsMultiplier_Player";
const NAMES: [&str; 5] = ["Dino replacements", "Crafting costs", "Stack sizes", "Player stats", "Dino stats"];
/// The chip that holds the creature stat lists, so the Settings page can point people to it.
pub(super) const DINO_STATS_CHIP: usize = 4;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Replacement {
    from: String,
    /// Empty removes the dino.
    to: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ingredient {
    item: String,
    amount: f64,
    exact: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CraftCost {
    item: String,
    ingredients: Vec<Ingredient>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MaxQuantity {
    item: String,
    max: u32,
    ignore_multiplier: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatLine {
    index: usize,
    value: f64,
}

/// How many suggestions the drop-down shows at once.
const SUGGESTIONS: usize = 8;

/// The places in `items` whose name or class name hold every word of `term`. An empty term matches them all.
fn matching(items: &[Named], term: &str) -> Vec<usize> {
    let term = term.trim().to_lowercase();
    let words: Vec<&str> = term.split_whitespace().collect();
    let all = words.is_empty();
    items
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            all || {
                let (name, class) = (n.name.to_lowercase(), n.class.to_lowercase());
                words.iter().all(|w| name.contains(w) || class.contains(w))
            }
        })
        .map(|(at, _)| at)
        .collect()
}

/// Adds a name and class name to a list kept in name order. A blueprint path is cut down to its class name, as when
/// importing, and a class name already in the list is refused, as the list holds each once.
fn add_row(items: &mut Vec<Named>, name: &str, class: &str) -> Result<(), String> {
    let class = class_from_path(class);
    if class.is_empty() {
        return Err("Type a class name without spaces, such as Dodo_Character_BP_C.".into());
    }
    if items.iter().any(|n| n.class.eq_ignore_ascii_case(&class)) {
        return Err("That class name is already in the list.".into());
    }
    let name = name.replace(['\t', '\r', '\n'], " ").trim().to_string();
    let name = if name.is_empty() { class.clone() } else { name };
    let key = name.to_lowercase();
    let at = items.partition_point(|n| n.name.to_lowercase() <= key);
    items.insert(at, Named { name, class });
    Ok(())
}

/// Takes the row with this class name out of a list. False when there was none.
fn remove_row(items: &mut Vec<Named>, class: &str) -> bool {
    let before = items.len();
    items.retain(|n| n.class != class);
    items.len() != before
}

/// A list open in the manager window. Changes are saved as they are made.
struct Manager {
    kind: ListKind,
    title: &'static str,
    items: Vec<Named>,
    search: String,
    /// The places in `items` that match the search, worked out again only when the search or the list changes.
    shown: Vec<usize>,
    shown_for: Option<String>,
    name: String,
    class: String,
    problem: String,
}

static MANAGER: std::sync::Mutex<Option<Manager>> = std::sync::Mutex::new(None);

/// Opens the manager for one list. `title` is what the list is called, such as "Creatures".
pub(super) fn open_manager(kind: ListKind, title: &'static str) {
    // Opened before the list is read, it would start empty and save over the real one.
    if !loaded(kind) {
        return;
    }
    let items = list(kind).as_ref().clone();
    *MANAGER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Manager {
        kind,
        title,
        items,
        search: String::new(),
        shown: Vec::new(),
        shown_for: None,
        name: String::new(),
        class: String::new(),
        problem: String::new(),
    });
}

/// A fixed-width cell in a manager row, so the names and class names line up down the list.
fn cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, BUTTON_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(egui::vec2(width, BUTTON_HEIGHT));
            ui.set_max_width(width);
            add(ui);
        },
    );
}

/// The manager window, drawn while one is open.
pub(super) fn manager_window(ctx: &egui::Context, engine: &std::sync::Arc<crate::engine::Engine>) {
    let Some(mut m) = MANAGER.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let room = (ctx.content_rect().height() - 110.0).max(240.0);
    let (mut add, mut remove, mut done) = (false, None, false);
    if let Some(why) = SAVE_PROBLEM.lock().unwrap_or_else(|e| e.into_inner())[m.kind as usize].take() {
        m.problem = why;
    }
    let modal = modal(ctx, "name-list-manager", |ui| {
        ui.set_width(560.0);
        done = closable_title(ui, format!("Manage the {} list", m.title.to_lowercase()));
        ui.label(RichText::new("Changes are saved as you make them. The Game data editors suggest names from this list.").color(MUTED));
        ui.add_space(4.0);
        ui.add(
            search_field(&mut m.search)
                .hint_text("Search by name or class")
                .desired_width(f32::INFINITY),
        );
        if m.shown_for.as_deref() != Some(m.search.as_str()) {
            m.shown = matching(&m.items, &m.search);
            m.shown_for = Some(m.search.clone());
        }
        ui.label(
            RichText::new(if m.shown.len() == m.items.len() {
                plural(m.items.len(), "name")
            } else {
                format!("{} of {}", m.shown.len(), plural(m.items.len(), "name"))
            })
            .small()
            .color(MUTED),
        );
        ui.add_space(2.0);
        // Only the rows in view are drawn, so thousands of names stay quick.
        egui::ScrollArea::vertical()
            .max_height((room - 260.0).max(120.0))
            .auto_shrink([false, true])
            .show_rows(ui, BUTTON_HEIGHT, m.shown.len(), |ui, range| {
                for at in range {
                    let Some(item) = m.shown.get(at).and_then(|i| m.items.get(*i)) else {
                        continue;
                    };
                    ui.horizontal(|ui| {
                        cell(ui, 210.0, |ui| {
                            ui.add(egui::Label::new(&item.name).truncate());
                        });
                        cell(ui, 200.0, |ui| {
                            ui.add(egui::Label::new(RichText::new(&item.class).monospace().color(MUTED)).truncate());
                        });
                        if remove_button(ui, &item.class) {
                            remove = Some(item.class.clone());
                        }
                    });
                }
            });
        if m.shown.is_empty() {
            ui.label(
                RichText::new(if m.items.is_empty() {
                    "The list is empty. Add a name below."
                } else {
                    "Nothing matches that search."
                })
                .color(MUTED),
            );
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut m.name).hint_text("Name").desired_width(210.0));
            ui.add(
                egui::TextEdit::singleline(&mut m.class)
                    .hint_text("Class name")
                    .desired_width(200.0),
            );
            add = ui
                .add_enabled(!m.class.trim().is_empty(), egui::Button::new("Add"))
                .on_disabled_hover_text("Type a class name first")
                .clicked();
        });
        if !m.problem.is_empty() {
            ui.label(RichText::new(&m.problem).color(WARN));
        }
        ui.add_space(6.0);
        done |= button_row(ui, &[("Done", Look::Primary)])[0].clicked();
    });
    let mut changed = false;
    if let Some(class) = remove {
        changed = remove_row(&mut m.items, &class);
    }
    if add {
        match add_row(&mut m.items, &m.name, &m.class) {
            Ok(()) => {
                (m.name, m.class, m.problem) = (String::new(), String::new(), String::new());
                changed = true;
            }
            Err(why) => m.problem = why,
        }
    }
    if changed {
        save_later(engine, m.kind, m.items.clone());
        m.problem.clear();
        m.shown_for = None;
    }
    if !(done || modal.should_close()) {
        *MANAGER.lock().unwrap_or_else(|e| e.into_inner()) = Some(m);
    }
}

/// The rows of a CSV file. The separator (comma, semicolon or tab) is whichever the first line uses most,
/// quotes may hold separators and line breaks, and a doubled quote is one quote.
fn csv_rows(text: &str) -> Vec<Vec<String>> {
    let text = text.trim_start_matches('\u{feff}');
    let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
    let separator = [',', ';', '\t']
        .into_iter()
        .max_by_key(|s| (first.matches(*s).count(), *s == ','))
        .unwrap_or(',');
    let (mut rows, mut row, mut cell, mut quoted) = (Vec::new(), Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cell.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == separator && !quoted => row.push(std::mem::take(&mut cell)),
            '\r' if !quoted => {}
            '\n' if !quoted => {
                row.push(std::mem::take(&mut cell));
                rows.push(std::mem::take(&mut row));
            }
            c => cell.push(c),
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows.retain(|r| r.iter().any(|c| !c.trim().is_empty()));
    rows
}

/// A header with only letters and digits, in lower case, so "Entity ID", "entity_id" and "EntityID" match.
fn plain_header(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

/// The class name the game uses, from a blueprint path such as `/Game/Dinos/Dodo/Dodo_Character_BP.Dodo_Character_BP_C`,
/// `Blueprint'/Game/Dinos/Dodo/Dodo_Character_BP.Dodo_Character_BP'` or `/Game/Dinos/Dodo/Dodo_Character_BP`.
/// A plain class name comes back as it is. Nothing comes back for text that can't be a class name.
fn class_from_path(text: &str) -> String {
    let mut text = text.trim().trim_matches('"').trim();
    if let (Some(start), Some(end)) = (text.find('\''), text.rfind('\'')) {
        if end > start {
            text = &text[start + 1..end];
        }
    }
    let is_path = text.contains(['/', '.']);
    let mut name = text.rsplit('/').next().unwrap_or("");
    name = name.rsplit('.').next().unwrap_or("");
    if name.is_empty() || name.contains(char::is_whitespace) {
        return String::new();
    }
    if is_path && !name.ends_with("_C") {
        return format!("{name}_C");
    }
    name.to_string()
}

/// The names and class names in a CSV, tolerant of column order, quotes and missing columns. The first line says which
/// column is which: a class or entity column, or else a blueprint path column, for the class name, and a name column.
/// Without a name column the class name is used as the name. Rows without a class name are left out and repeats are dropped.
fn parse_list(text: &str) -> Result<Vec<Named>, String> {
    let rows = csv_rows(text);
    let Some((head, body)) = rows.split_first() else {
        return Err("That file is empty.".into());
    };
    let heads: Vec<String> = head.iter().map(|h| plain_header(h)).collect();
    let find = |wanted: &[&str], part: &[&str], not: &[&str]| {
        wanted.iter().find_map(|w| heads.iter().position(|h| h == w)).or_else(|| {
            heads
                .iter()
                .position(|h| part.iter().any(|p| h.contains(p)) && !not.iter().any(|n| h.contains(n)))
        })
    };
    let class = find(
        &["entityid", "classname", "class", "itemclass", "creatureclass", "classstring"],
        &["class", "entityid"],
        &[],
    );
    let path = find(&["blueprintpath", "blueprint", "path"], &["blueprint", "path"], &[]);
    let name = find(
        &["name", "displayname", "itemname", "creaturename", "creature", "item"],
        &["name"],
        &["tag", "class", "path"],
    )
    .filter(|n| Some(*n) != class && Some(*n) != path);
    if class.is_none() && path.is_none() {
        return Err(
            "No class name or blueprint column was found. The first line of the file needs headings such as Name and BlueprintPath.".into(),
        );
    }
    let cell = |row: &Vec<String>, at: Option<usize>| at.and_then(|i| row.get(i)).map(|c| c.trim().to_string()).unwrap_or_default();
    let mut items: Vec<Named> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in body {
        let mut class_name = class_from_path(&cell(row, class));
        if class_name.is_empty() {
            class_name = class_from_path(&cell(row, path));
        }
        if class_name.is_empty() || !seen.insert(class_name.to_ascii_lowercase()) {
            continue;
        }
        let shown = cell(row, name).replace(['\t', '\r', '\n'], " ");
        items.push(Named {
            name: if shown.is_empty() { class_name.clone() } else { shown },
            class: class_name,
        });
    }
    if items.is_empty() {
        return Err("The file has headings but no names with class names in it.".into());
    }
    items.sort_by_key(|n| n.name.to_lowercase());
    Ok(items)
}

/// The entries that match what was typed: every word of it is in the name or the class name. Nothing once the
/// box holds a whole class name from the list, as it has been picked.
fn suggestions<'a>(items: &'a [Named], typed: &str) -> Vec<&'a Named> {
    let typed = typed.trim().to_lowercase();
    if items.iter().any(|n| n.class.eq_ignore_ascii_case(&typed)) {
        return Vec::new();
    }
    let words: Vec<&str> = typed.split_whitespace().collect();
    items
        .iter()
        .filter(|n| {
            words
                .iter()
                .all(|w| super::log_viewer::contains_ignore_case(&n.name, w) || super::log_viewer::contains_ignore_case(&n.class, w))
        })
        .collect()
}

/// Text with the spaces the game allows between tokens removed, except inside quotes.
fn squash(text: &str) -> String {
    let mut quoted = false;
    text.chars()
        .filter(|c| {
            quoted ^= *c == '"';
            quoted || !c.is_whitespace()
        })
        .collect()
}

/// What follows `key` in `text`, matched without regard to case.
fn after<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let at = text.to_ascii_lowercase().find(&key.to_ascii_lowercase())?;
    Some(&text[at + key.len()..])
}

/// The pieces of `text` that follow each `key`, matched without regard to case.
fn split_after<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
    let (lower, key) = (text.to_ascii_lowercase(), key.to_ascii_lowercase());
    let starts: Vec<usize> = lower.match_indices(&key).map(|(at, _)| at + key.len()).collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, from)| &text[*from..starts.get(n + 1).map_or(text.len(), |next| next - key.len())])
        .collect()
}

/// The quoted value of `key=`.
fn quoted<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = after(text, key)?.strip_prefix('"')?;
    Some(&rest[..rest.find('"')?])
}

/// The unquoted value of `key=`, up to the next comma or bracket.
fn bare<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let rest = after(text, key)?;
    Some(&rest[..rest.find([',', ')']).unwrap_or(rest.len())])
}

/// A class name as typed, without quotes or line breaks that would break the line.
fn clean(text: &str) -> String {
    text.trim().replace(['"', '\r', '\n'], "")
}

fn missing_class(text: &str) -> bool {
    text.chars().all(|c| c == '"' || c.is_whitespace())
}

fn flag(on: bool) -> &'static str {
    if on {
        "True"
    } else {
        "False"
    }
}

/// Format stat multipliers with two decimals, unless the value has more that
/// would be lost by rounding, as a hand-written 0.145 would.
fn stat_text(value: f64) -> String {
    if ((value * 100.0).round() / 100.0 - value).abs() < 1e-9 {
        format!("{value:.2}")
    } else {
        value.to_string()
    }
}

/// Whole numbers with one decimal, as the game writes them, and anything finer kept as typed.
fn amount(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

fn parse_replacement(_key: &str, value: &str) -> Option<Replacement> {
    let text = squash(value);
    let from = quoted(&text, "FromClassName=")?;
    (!from.is_empty()).then(|| Replacement {
        from: from.to_string(),
        to: quoted(&text, "ToClassName=").unwrap_or("").to_string(),
    })
}

fn write_replacement(_key: &str, row: &Replacement) -> Option<String> {
    let from = clean(&row.from);
    (!from.is_empty()).then(|| format!("{NPC}=(FromClassName=\"{from}\",ToClassName=\"{}\")", clean(&row.to)))
}

fn parse_ingredient(chunk: &str) -> Option<Ingredient> {
    let rest = chunk.strip_prefix('"')?;
    Some(Ingredient {
        item: rest[..rest.find('"')?].to_string(),
        amount: bare(chunk, "BaseResourceRequirement=")?
            .parse()
            .ok()
            .filter(|v: &f64| v.is_finite())?,
        exact: bare(chunk, "bCraftingRequireExactResourceType=").is_some_and(|v| v.eq_ignore_ascii_case("true")),
    })
}

fn parse_cost(_key: &str, value: &str) -> Option<CraftCost> {
    let text = squash(value);
    let item = quoted(&text, "ItemClassString=")?.to_string();
    if item.is_empty() || after(&text, "BaseCraftingResourceRequirements=").is_none() {
        return None;
    }
    let ingredients = split_after(&text, "ResourceItemTypeString=")
        .into_iter()
        .map(parse_ingredient)
        .collect::<Option<Vec<_>>>()?;
    Some(CraftCost { item, ingredients })
}

fn write_cost(_key: &str, row: &CraftCost) -> Option<String> {
    let item = clean(&row.item);
    let parts: Vec<String> = row
        .ingredients
        .iter()
        .filter(|i| !clean(&i.item).is_empty())
        .map(|i| {
            format!(
                "(ResourceItemTypeString=\"{}\",BaseResourceRequirement={},bCraftingRequireExactResourceType={})",
                clean(&i.item),
                amount(i.amount),
                flag(i.exact)
            )
        })
        .collect();
    (!item.is_empty()).then(|| {
        format!(
            "{COST}=(ItemClassString=\"{item}\",BaseCraftingResourceRequirements=({}))",
            parts.join(",")
        )
    })
}

/// An item with a class name but no cost line that has one, which `write_cost` would save as an empty list.
fn has_no_cost(row: &CraftCost) -> bool {
    !clean(&row.item).is_empty() && row.ingredients.iter().all(|i| clean(&i.item).is_empty())
}

fn parse_quantity(_key: &str, value: &str) -> Option<MaxQuantity> {
    let text = squash(value);
    // Anything but a whole number that fits stays in `extra`, untouched, as a cast would change it on the next save.
    let max: f64 = bare(&text, "MaxItemQuantity=")?
        .parse()
        .ok()
        .filter(|v: &f64| *v >= 0.0 && *v <= f64::from(u32::MAX) && v.fract() == 0.0)?;
    let item = quoted(&text, "ItemClassString=")?.to_string();
    if item.is_empty() {
        return None;
    }
    Some(MaxQuantity {
        item,
        max: max as u32,
        ignore_multiplier: bare(&text, "bIgnoreMultiplier=").is_some_and(|v| v.eq_ignore_ascii_case("true")),
    })
}

fn write_quantity(_key: &str, row: &MaxQuantity) -> Option<String> {
    let item = clean(&row.item);
    (!item.is_empty()).then(|| {
        format!(
            "{QTY}=(ItemClassString=\"{item}\",Quantity=(MaxItemQuantity={},bIgnoreMultiplier={}))",
            row.max,
            flag(row.ignore_multiplier)
        )
    })
}

/// `Name[3]=1.50` as stat 3 and 1.5.
fn parse_stat(key: &str, value: &str) -> Option<StatLine> {
    let index = key.split_once('[')?.1.strip_suffix(']')?.trim().parse().ok()?;
    Some(StatLine {
        index,
        value: value.parse().ok().filter(|v: &f64| *v >= 0.0 && v.is_finite())?,
    })
}

fn write_stat(key: &str, row: &StatLine) -> Option<String> {
    Some(format!("{key}[{}]={}", row.index, stat_text(row.value)))
}

/// The rows of one repeated key, as read from the file and as edited.
pub struct Lines<T> {
    prefix: &'static str,
    parse: fn(&str, &str) -> Option<T>,
    write: fn(&str, &T) -> Option<String>,
    rows: Vec<T>,
    /// Lines of this key that couldn't be read, written back untouched rather than lost.
    extra: Vec<String>,
    dirty: bool,
    repeated: Repeats,
}

impl<T> Lines<T> {
    fn new(prefix: &'static str, parse: fn(&str, &str) -> Option<T>, write: fn(&str, &T) -> Option<String>) -> Self {
        Self {
            prefix,
            parse,
            write,
            rows: Vec::new(),
            extra: Vec::new(),
            dirty: false,
            repeated: Repeats::default(),
        }
    }

    fn load(&mut self, text: &str) {
        self.rows.clear();
        self.extra.clear();
        for (key, value) in ini::pairs(text, SECTION, self.prefix) {
            match (self.parse)(&key, &value) {
                Some(row) => self.rows.push(row),
                None => self.extra.push(format!("{key}={value}")),
            }
        }
        self.dirty = false;
    }

    /// `text` with this key's lines swapped for the rows. Rows with no class name are left out.
    fn apply(&self, text: &str) -> String {
        let key = self.prefix.trim_end_matches('[');
        let lines: Vec<String> = self
            .rows
            .iter()
            .filter_map(|row| (self.write)(key, row))
            .chain(self.extra.iter().cloned())
            .collect();
        ini::replace_all(text, SECTION, self.prefix, &lines)
    }
}

pub struct EditorState {
    pub(super) which: usize,
    /// The server the rows belong to, by its `endpoint` id. Not by index, which removing a server hands to the
    /// next one, nor by folder, which two servers can share and a move changes.
    server: Option<String>,
    /// The Game.ini text the rows were read from.
    source: String,
    /// Game.ini changed on disk while there were unsaved edits, so saving replaces those lines with these rows.
    stale: bool,
    npc: Lines<Replacement>,
    craft: Lines<CraftCost>,
    qty: Lines<MaxQuantity>,
    base: Lines<StatLine>,
    level: Lines<StatLine>,
    /// Wild, tamed, tamed added and tamed affinity, in the order of `catalog::DINO_STAT_KEYS`.
    dino: [Lines<StatLine>; 4],
}

impl Default for EditorState {
    fn default() -> Self {
        Self {
            which: 0,
            server: None,
            source: String::new(),
            stale: false,
            npc: Lines::new(NPC, parse_replacement, write_replacement),
            craft: Lines::new(COST, parse_cost, write_cost),
            qty: Lines::new(QTY, parse_quantity, write_quantity),
            base: Lines::new("PlayerBaseStatMultipliers[", parse_stat, write_stat),
            level: Lines::new("PerLevelStatsMultiplier_Player[", parse_stat, write_stat),
            dino: [
                Lines::new("PerLevelStatsMultiplier_DinoWild[", parse_stat, write_stat),
                Lines::new("PerLevelStatsMultiplier_DinoTamed[", parse_stat, write_stat),
                Lines::new("PerLevelStatsMultiplier_DinoTamed_Add[", parse_stat, write_stat),
                Lines::new("PerLevelStatsMultiplier_DinoTamed_Affinity[", parse_stat, write_stat),
            ],
        }
    }
}

impl EditorState {
    /// Makes the Game data page open on the dino stats chip.
    pub(super) fn show_dino_stats(&mut self) {
        self.which = DINO_STATS_CHIP;
    }

    /// Starting stats and per-level gains share one Save button, but each list can be edited independently.
    fn apply_player(&self, text: &str) -> String {
        [&self.base, &self.level]
            .into_iter()
            .filter(|list| list.dirty)
            .fold(text.to_string(), |text, list| list.apply(&text))
    }

    /// `text` with the creature stat lists that have edits swapped for their rows. A list nobody
    /// touched is left as the file has it, so saving one never rewrites the others.
    fn apply_dino(&self, text: &str) -> String {
        self.dino
            .iter()
            .filter(|list| list.dirty)
            .fold(text.to_string(), |text, list| list.apply(&text))
    }

    pub(super) fn dirty(&self) -> bool {
        self.npc.dirty || self.craft.dirty || self.qty.dirty || self.base.dirty || self.level.dirty || self.dino.iter().any(|l| l.dirty)
    }

    /// Drops the rows' unsaved edits. They're read again from the file when the tab is next drawn.
    pub(super) fn discard(&mut self) {
        *self = Self {
            which: self.which,
            ..Self::default()
        };
    }

    fn load(&mut self, server: String, text: String) {
        self.npc.load(&text);
        self.craft.load(&text);
        self.qty.load(&text);
        self.base.load(&text);
        self.level.load(&text);
        self.dino.iter_mut().for_each(|l| l.load(&text));
        self.server = Some(server);
        self.stale = false;
        self.source = text;
    }

    /// Marks the lists in `only` as having no edits.
    fn mark_clean(&mut self, only: &[&str]) {
        let hit = |prefix: &str| only.iter().any(|p| prefix.starts_with(p));
        for (prefix, dirty) in [
            (self.npc.prefix, &mut self.npc.dirty),
            (self.craft.prefix, &mut self.craft.dirty),
            (self.qty.prefix, &mut self.qty.dirty),
            (self.base.prefix, &mut self.base.dirty),
            (self.level.prefix, &mut self.level.dirty),
        ] {
            if hit(prefix) {
                *dirty = false;
            }
        }
        for list in self.dino.iter_mut().filter(|l| hit(l.prefix)) {
            list.dirty = false;
        }
    }

    /// Reads again the lists in `only`, and any list with no edits, from `text`.
    /// A list with unsaved edits keeps them, so saving one list never throws away another's.
    fn reload_lists(&mut self, only: &[&str], text: &str) {
        let hit = |prefix: &str| only.iter().any(|p| prefix.starts_with(p));
        if hit(self.npc.prefix) || !self.npc.dirty {
            self.npc.load(text);
        }
        if hit(self.craft.prefix) || !self.craft.dirty {
            self.craft.load(text);
        }
        if hit(self.qty.prefix) || !self.qty.dirty {
            self.qty.load(text);
        }
        if hit(self.base.prefix) || !self.base.dirty {
            self.base.load(text);
        }
        if hit(self.level.prefix) || !self.level.dirty {
            self.level.load(text);
        }
        for list in self.dino.iter_mut().filter(|l| hit(l.prefix) || !l.dirty) {
            list.load(text);
        }
        self.source = text.to_string();
    }
}

/// For each name, whether another row has the same one. Counted once for the list, not once per row.
fn repeats<'a>(names: impl Iterator<Item = &'a str>) -> Vec<bool> {
    let names: Vec<String> = names.map(|n| clean(n).to_ascii_lowercase()).collect();
    let mut counts = std::collections::HashMap::new();
    for name in names.iter().filter(|n| !n.is_empty()) {
        *counts.entry(name.as_str()).or_insert(0_usize) += 1;
    }
    names.iter().map(|n| counts.get(n.as_str()).is_some_and(|c| *c > 1)).collect()
}

/// What `repeats` said of these names, kept until one of them changes.
#[derive(Default)]
struct Repeats {
    names: Vec<String>,
    flags: std::sync::Arc<[bool]>,
}

impl Repeats {
    fn of<'a>(&mut self, names: impl Iterator<Item = &'a str> + Clone) -> std::sync::Arc<[bool]> {
        if !names.clone().eq(self.names.iter().map(String::as_str)) {
            self.names = names.clone().map(str::to_string).collect();
            self.flags = repeats(names).into();
        }
        self.flags.clone()
    }
}

/// A class name box that says when another row names the same thing, as the game only uses one of them.
fn name_cell(ui: &mut Ui, text: &mut String, repeated: bool, kind: ListKind, width: f32) -> bool {
    ui.allocate_ui_with_layout(egui::vec2(width, BUTTON_HEIGHT), egui::Layout::top_down(egui::Align::Min), |ui| {
        let changed = class_input(ui, text, kind, width);
        if repeated {
            ui.label(RichText::new("Listed twice").color(WARN))
                .on_hover_text("Only one of the rows with this name is used by the game. Remove the other.");
        }
        changed
    })
    .inner
}

/// The most a newly typed or dragged stat or crafting amount can be. A value already in the file is left as it is.
/// A stack size keeps the game's own limit (u32::MAX), as an edit between this and the old value would be cut silently.
const MOST_TYPED: f64 = 1_000_000.0;

/// A number box in a list, and whether its value changed. Leaving it with nothing typed keeps the value as it
/// is: one outside the range, or with more places than shown, is neither clamped nor rounded, so the list isn't
/// marked as edited by looking at it. What is typed is taken as it is typed (a value waiting for the box to be
/// let go is lost when the chip, tab or page changes first) and clamped to `range`.
fn list_number(
    ui: &mut Ui,
    name: &str,
    value: &mut f64,
    speed: f64,
    range: std::ops::RangeInclusive<f64>,
    show: fn(f64) -> String,
) -> (egui::Response, bool) {
    let before = *value;
    let untouched = show(before);
    let response = number(
        ui,
        super::theme::amount(value)
            .speed(speed)
            .range(range)
            .custom_formatter(move |v, _| show(v))
            .custom_parser(move |text| {
                let text = text.trim();
                if text == untouched {
                    None
                } else {
                    text.replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite())
                }
            }),
    );
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(name));
    (response, *value != before)
}

/// Where the highlight goes when Up or Down is pressed with `shown` suggestions, and stays at the ends.
fn move_highlight(current: Option<usize>, shown: usize, down: bool) -> Option<usize> {
    let last = shown.checked_sub(1)?;
    Some(match (current, down) {
        (None, true) => 0,
        (None, false) => last,
        (Some(at), true) => (at + 1).min(last),
        (Some(at), false) => at.saturating_sub(1),
    })
}

/// A class name box. With an imported list it suggests matching names as you type, and picking one
/// fills in the class name. Without a list it is a plain text box.
fn class_cell(ui: &mut Ui, text: &mut String, kind: ListKind) -> bool {
    class_input(ui, text, kind, 280.0)
}

fn class_input(ui: &mut Ui, text: &mut String, kind: ListKind, width: f32) -> bool {
    let items = list(kind);
    let what = if kind == ListKind::Creatures { "creature" } else { "item" };
    // The hint is only a placeholder to egui, so the box is named for a screen reader here.
    let name = format!("Class name of a {what}");
    let mut input = egui::TextEdit::singleline(text).desired_width(width);
    if !items.is_empty() {
        input = input.hint_text(format!("Type a {what} name to search"));
    } else {
        input = input.hint_text("Class name");
    }
    let response = ui.add(input);
    ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(name));
    if items.is_empty() {
        if response.hovered() && !text.trim().is_empty() {
            response.clone().on_hover_text(text.as_str());
        }
        return response.changed();
    }
    let mut changed = response.changed();
    // Searched only while the pointer is over the box, as the list can hold thousands of names.
    if response.hovered() {
        if let Some(known) = items.iter().find(|n| n.class.eq_ignore_ascii_case(text.trim())) {
            response.clone().on_hover_text(&known.name);
        }
    }
    // Pressing a suggestion takes the focus from the box before the click lands, so the pop-up stays
    // open while the pointer is over where it was last drawn.
    let memory = response.id.with("suggestions");
    let last: Option<egui::Rect> = ui.data(|d| d.get_temp(memory));
    let over = last.is_some_and(|rect| ui.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p))));
    // Only the box being typed in needs matches, so the other rows cost nothing on a frame.
    let found = if ui.is_enabled() && (response.has_focus() || response.lost_focus() || over) {
        suggestions(&items, text)
    } else {
        Vec::new()
    };
    // Hover keeps a click on a suggestion alive, but must never override an explicit dismissal.
    let mut dismissed = last.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape));
    let open = !dismissed && (response.has_focus() || over) && !found.is_empty();
    let mut picked = None;
    // Up and Down move a highlight through the suggestions and Enter takes it, for those who can't point.
    let (highlight_at, shown_count) = (response.id.with("highlight"), found.len().min(SUGGESTIONS));
    let mut highlight: Option<usize> = ui.data(|d| d.get_temp(highlight_at)).filter(|at| *at < shown_count);
    if response.changed() {
        highlight = None;
    } else if response.has_focus() {
        let (up, down) = ui.input(|i| (i.key_pressed(egui::Key::ArrowUp), i.key_pressed(egui::Key::ArrowDown)));
        if up || down {
            highlight = move_highlight(highlight, shown_count, down);
        }
    } else if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        picked = highlight.and_then(|at| found.get(at)).map(|entry| entry.class.clone());
    }
    // A highlight left behind would be taken by the Enter that comes the next time the box is left.
    if !response.has_focus() {
        highlight = None;
    }
    ui.data_mut(|d| match highlight {
        Some(at) => drop(d.insert_temp(highlight_at, at)),
        None => d.remove::<usize>(highlight_at),
    });
    let shown = egui::Popup::from_response(&response)
        .open(open)
        .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
        .layout(egui::Layout::top_down_justified(egui::Align::LEFT))
        .width(response.rect.width())
        .show(|ui| {
            dismissed = closable_title(ui, "Suggestions");
            for (at, entry) in found.iter().take(SUGGESTIONS).enumerate() {
                let label = if entry.name == entry.class {
                    entry.class.clone()
                } else {
                    format!("{}   {}", entry.name, entry.class)
                };
                if ui.selectable_label(highlight == Some(at), label).clicked() {
                    picked = Some(entry.class.clone());
                }
            }
            if found.len() > SUGGESTIONS {
                ui.label(RichText::new(format!("{} more. Keep typing to narrow it down.", found.len() - SUGGESTIONS)).color(MUTED));
            }
        });
    if dismissed {
        response.surrender_focus();
        ui.data_mut(|d| {
            d.remove::<usize>(highlight_at);
            d.remove::<egui::Rect>(memory);
        });
        ui.ctx().request_repaint();
        return changed;
    }
    ui.data_mut(|d| match shown {
        Some(inner) => drop(d.insert_temp(memory, inner.response.rect)),
        None => d.remove::<egui::Rect>(memory),
    });
    if let Some(class) = picked {
        *text = class;
        changed = true;
    }
    changed
}

/// Under a section's text, says where the names come from when there is no list to pick from.
fn list_hint(ui: &mut Ui, kind: ListKind) {
    if list(kind).is_empty() {
        let what = if kind == ListKind::Creatures { "creature" } else { "item" };
        ui.label(
            RichText::new(format!(
                "To search by name, import a {what} list on the General tab in App settings."
            ))
            .color(MUTED),
        );
    }
}

fn stat_name(index: usize) -> String {
    STATS.get(index).map_or_else(|| format!("Stat {index}"), |name| (*name).to_string())
}

/// Says so when lines of a list couldn't be read, as they are kept but aren't among the rows.
fn unread_note<T>(ui: &mut Ui, lines: &Lines<T>) {
    if !lines.extra.is_empty() {
        let (count, were) = (
            lines.extra.len(),
            if lines.extra.len() == 1 {
                "line here couldn't be read and is"
            } else {
                "lines here couldn't be read and are"
            },
        );
        ui.label(RichText::new(format!("{count} {were} kept as they are. See Raw files.")).color(WARN));
    }
}

/// A grid of rows with a Remove button on each. `cells` draws one row and says if it changed.
fn rows<T>(ui: &mut Ui, id: &str, lines: &mut Lines<T>, heads: &[&str], mut cells: impl FnMut(&mut Ui, usize, &mut T) -> bool) {
    let (mut remove, mut changed) = (None, false);
    unread_note(ui, lines);
    if lines.rows.is_empty() {
        if lines.extra.is_empty() {
            ui.colored_label(MUTED, "Using the game defaults.");
        }
        return;
    }
    egui::Grid::new(id).spacing([12.0, 8.0]).show(ui, |ui| {
        for head in heads {
            ui.label(RichText::new(*head).color(MUTED));
        }
        ui.end_row();
        for (i, row) in lines.rows.iter_mut().enumerate() {
            changed |= cells(ui, i, row);
            if ui.button("Remove").clicked() {
                remove = Some(i);
            }
            ui.end_row();
        }
    });
    if let Some(i) = remove {
        lines.rows.remove(i);
    }
    lines.dirty |= changed || remove.is_some();
}

/// Rows of stat multipliers. `normal` gives the game's own value for a stat, which a new row starts
/// at and the box names on hover. The step is 0.01 and a value never goes below 0.
fn stat_rows(ui: &mut Ui, id: &str, lines: &mut Lines<StatLine>, normal: &dyn Fn(usize) -> f64) {
    // Keep imported unknown stat numbers intact without formatting and normalising each number every frame.
    let mut used = std::collections::HashMap::new();
    for row in &lines.rows {
        *used.entry(row.index).or_insert(0_usize) += 1;
    }
    rows(ui, id, lines, &["Stat", "Multiplier"], |ui, i, row| {
        let before = row.index;
        // Each list's boxes get their own ids, as two lists sit on one page with the same row numbers.
        egui::ComboBox::from_id_salt((id, i))
            .selected_text(stat_name(before))
            .show_ui(ui, |ui| {
                for (n, name) in STATS.iter().enumerate().filter(|(n, _)| *n == before || !used.contains_key(n)) {
                    ui.selectable_value(&mut row.index, n, *name);
                }
            });
        let stat = row.index;
        let typed = ui
            .horizontal(|ui| {
                let (hover, moved) = list_number(
                    ui,
                    &format!("{} multiplier", stat_name(stat)),
                    &mut row.value,
                    0.01,
                    0.0..=MOST_TYPED,
                    |v| format!("{v:.2}"),
                );
                if used.get(&stat).is_some_and(|count| *count > 1) {
                    ui.label(RichText::new("Listed twice").color(WARN))
                        .on_hover_text("Only the last row for this stat is used by the game. Remove the other.");
                }
                // Built only while the pointer is over the box, not on every frame.
                hover.on_hover_ui(|ui| {
                    drop(ui.label(format!(
                        "The game's own value for {} is {:.2}. Drag, or click and type.",
                        stat_name(stat).to_lowercase(),
                        normal(stat)
                    )))
                });
                let default = normal(stat);
                ui.colored_label(MUTED, format!("Default {}", amount(default)));
                if row.value != default
                    && ui
                        .button("Reset")
                        .on_hover_text("Restore this multiplier to the game default")
                        .clicked()
                {
                    row.value = default;
                    return true;
                }
                moved
            })
            .inner;
        typed || before != row.index
    });
    let free = (0..STATS.len()).find(|n| !used.contains_key(n));
    if ui
        .add_enabled(free.is_some(), egui::Button::new("Add stat"))
        .on_disabled_hover_text("Every stat already has a row")
        .clicked()
    {
        let index = free.unwrap_or(0);
        lines.rows.push(StatLine {
            index,
            value: normal(index),
        });
        lines.dirty = true;
    }
}

impl App {
    pub(super) fn game_data_tab(&mut self, ui: &mut Ui, index: usize, id: &str) {
        let (text, ed) = (self.settings.game_ini(), &self.settings.editors);
        // Length first, so an unchanged file costs one comparison a frame.
        let moved = ed.server.as_deref() != Some(id);
        if moved || ed.source.len() != text.len() || ed.source != text {
            let text = text.to_string();
            if moved && self.settings.editors.dirty() {
                self.engine
                    .toast("Unsaved changes on the Game data tab were discarded when you switched servers");
            }
            let ed = &mut self.settings.editors;
            if moved || !ed.dirty() {
                ed.load(id.to_string(), text);
            } else {
                ed.stale = true;
                ed.reload_lists(&[], &text);
            }
        }
        if !self.settings.editors.dirty() {
            self.settings.editors.stale = false;
        }
        let mut which = self.settings.editors.which;
        ui.horizontal_wrapped(|ui| {
            for (i, name) in NAMES.iter().enumerate() {
                if chip(ui, which == i, name) {
                    which = i;
                }
            }
        });
        self.settings.editors.which = which;
        let ed = &self.settings.editors;
        let mut review = false;
        if ed.dirty() {
            let changed = [
                ed.npc.dirty,
                ed.craft.dirty,
                ed.qty.dirty,
                ed.base.dirty || ed.level.dirty,
                ed.dino.iter().any(|line| line.dirty),
            ];
            let names: Vec<_> = NAMES
                .iter()
                .zip(changed)
                .filter_map(|(name, dirty)| dirty.then_some(*name))
                .collect();
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(WARN, format!("Unsaved changes in {}.", names.join(", ")));
                if changed.get(which).copied().unwrap_or(false) {
                    review = ui
                        .button("Go to save controls")
                        .on_hover_text("Save or discard this section separately")
                        .clicked();
                } else {
                    ui.colored_label(MUTED, "Open each edited section to save it.");
                }
            });
        }
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt(("game-editor", which))
            .auto_shrink(false)
            .show(ui, |ui| {
                match which {
                    0 => self.replacements(ui, index),
                    1 => self.crafting(ui, index),
                    2 => self.stack_sizes(ui, index),
                    3 => self.player_stats(ui, index),
                    _ => self.dino_stats(ui, index),
                }
                if review {
                    ui.scroll_to_cursor(Some(egui::Align::Max));
                }
            });
    }

    /// Save and discard under an editor. `save` builds the new Game.ini from the text on screen. `risky` is what the
    /// second click of Save says when the rows hold something worth a second look.
    fn editor_footer(
        &mut self,
        ui: &mut Ui,
        index: usize,
        dirty: bool,
        risky: Option<&str>,
        prefixes: &[&str],
        save: impl FnOnce(&EditorState, &str) -> String,
    ) {
        ui.add_space(6.0);
        let (mut save_now, mut discard) = (false, false);
        let locked = self.locked;
        ui.horizontal_wrapped(|ui| {
            save_now = match risky.filter(|_| dirty && !locked) {
                Some(again) => second_click(ui, ("save-risky-rows", index, prefixes, again), "Save", again),
                None => ui
                    .add_enabled(dirty && !locked, styled("Save", Look::Primary))
                    .on_disabled_hover_text(if locked {
                        "Unlock to change this"
                    } else {
                        "Nothing has changed yet"
                    })
                    .clicked(),
            };
            if dirty {
                // Dropping unsaved edits changes no file, so it stays possible while locked.
                discard = second_click(ui, ("discard-game-data", prefixes), "Discard changes", "Discard them");
                ui.label(RichText::new("Unsaved changes").color(WARN));
            }
        });
        if dirty && self.settings.editors.stale {
            ui.label(
                RichText::new("Game.ini changed while you were editing. Saving puts your rows in place of those lines in the file.")
                    .color(WARN),
            );
        }
        if save_now && !self.locked {
            let text = save(&self.settings.editors, self.settings.game_ini());
            if self.save_game_ini(index, text) {
                let text = self.settings.game_ini().to_string();
                self.settings.editors.mark_clean(prefixes);
                self.settings.editors.reload_lists(prefixes, &text);
                // On a host's screens the host answers for itself once it has the file.
                if !self.on_client() {
                    self.engine.toast("Game.ini saved");
                }
            }
        }
        if discard {
            let text = self.settings.game_ini().to_string();
            self.settings.editors.mark_clean(prefixes);
            self.settings.editors.reload_lists(prefixes, &text);
        }
    }

    fn replacements(&mut self, ui: &mut Ui, index: usize) {
        let locked = self.locked;
        let lines = &mut self.settings.editors.npc;
        let names = lines.repeated.of(lines.rows.iter().map(|r| r.from.as_str()));
        section(ui, "Dino replacements", "Swap a wild dino for another one. Leave the second box empty to remove that dino from the map. Use class names such as Dodo_Character_BP_C.", |ui| {
            if locked {
                ui.disable();
            }
            list_hint(ui, ListKind::Creatures);
            // Leave room for both class names, their margins and the Remove button.
            let width = ((ui.available_width() - 140.0) / 2.0).clamp(135.0, 280.0);
            rows(ui, "npc-rows", lines, &["Replace this dino", "With (empty removes it)"], |ui, i, row| name_cell(ui, &mut row.from, names.get(i).copied().unwrap_or(false), ListKind::Creatures, width) | class_input(ui, &mut row.to, ListKind::Creatures, width));
            if ui.button("Add replacement").clicked() {
                lines.rows.push(Replacement::default());
                lines.dirty = true;
            }
        });
        let dirty = lines.dirty;
        let incomplete = dirty && lines.rows.iter().any(|row| missing_class(&row.from));
        if incomplete {
            ui.colored_label(WARN, "Rows without an original dino class will be skipped.");
        }
        self.editor_footer(
            ui,
            index,
            dirty,
            incomplete.then_some("Skip incomplete rows and save"),
            &[NPC],
            |e, text| e.npc.apply(text),
        );
    }

    fn crafting(&mut self, ui: &mut Ui, index: usize) {
        let locked = self.locked;
        let lines = &mut self.settings.editors.craft;
        let names = lines.repeated.of(lines.rows.iter().map(|r| r.item.as_str()));
        section(ui, "Crafting costs", "Change what an item needs to craft. Type the item's class name, then what it costs. Items you list here use only the costs you give.", |ui| {
            if locked {
                ui.disable();
            }
            let (mut remove, mut changed) = (None, false);
            list_hint(ui, ListKind::Items);
            unread_note(ui, lines);
            if lines.rows.is_empty() && lines.extra.is_empty() {
                ui.colored_label(MUTED, "Using the game’s crafting costs.");
            }
            for (i, cost) in lines.rows.iter_mut().enumerate() {
                ui.push_id(i, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Item");
                        changed |= name_cell(ui, &mut cost.item, names.get(i).copied().unwrap_or(false), ListKind::Items, 280.0);
                        if ui.button("Remove item").clicked() {
                            remove = Some(i);
                        }
                    });
                    if has_no_cost(cost) {
                        ui.label(RichText::new("No cost yet. Saving this writes an empty list of costs. Add a cost, or remove this item.").color(WARN));
                    }
                    let mut drop = None;
                    for (j, part) in cost.ingredients.iter_mut().enumerate() {
                        // Explicit id so the "No cost yet" line disappearing on the first typed character keeps focus in this box.
                        let row_id = ui.make_persistent_id(("ingredient", j));
                        ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.add_space(24.0);
                                changed |= class_cell(ui, &mut part.item, ListKind::Items);
                                changed |= list_number(ui, &format!("Amount of {}", if part.item.trim().is_empty() { "this cost" } else { part.item.trim() }), &mut part.amount, 0.1, 0.0..=MOST_TYPED, amount).1;
                                let before = part.exact;
                                tick(ui, &mut part.exact, "Exact item only").on_hover_text("Only this exact item counts, not others of the same kind");
                                changed |= before != part.exact;
                                if ui.button("Remove").clicked() {
                                    drop = Some(j);
                                }
                            });
                        });
                    }
                    if let Some(j) = drop {
                        cost.ingredients.remove(j);
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(24.0);
                        if ui.button("Add cost").clicked() {
                            cost.ingredients.push(Ingredient { item: String::new(), amount: 1.0, exact: false });
                            changed = true;
                        }
                    });
                    ui.separator();
                });
            }
            if let Some(i) = remove {
                lines.rows.remove(i);
            }
            lines.dirty |= changed || remove.is_some();
            if ui.button("Add item").clicked() {
                lines.rows.push(CraftCost::default());
                lines.dirty = true;
            }
        });
        let dirty = lines.dirty;
        let incomplete = dirty
            && lines
                .rows
                .iter()
                .any(|row| missing_class(&row.item) || row.ingredients.iter().any(|part| missing_class(&part.item)));
        if incomplete {
            ui.colored_label(WARN, "Items and costs without a class name will be skipped.");
        }
        let risky = if lines.rows.iter().any(has_no_cost) {
            Some("Save with an empty cost")
        } else {
            incomplete.then_some("Skip incomplete rows and save")
        };
        self.editor_footer(ui, index, dirty, risky, &[COST], |e, text| e.craft.apply(text));
    }

    fn stack_sizes(&mut self, ui: &mut Ui, index: usize) {
        let locked = self.locked;
        let lines = &mut self.settings.editors.qty;
        let names = lines.repeated.of(lines.rows.iter().map(|r| r.item.as_str()));
        section(
            ui,
            "Stack sizes",
            "Set the most of an item that fits in one stack. Type the item's class name.",
            |ui| {
                if locked {
                    ui.disable();
                }
                list_hint(ui, ListKind::Items);
                rows(ui, "qty-rows", lines, &["Item class name", "Largest stack", ""], |ui, i, row| {
                    let item = name_cell(ui, &mut row.item, names.get(i).copied().unwrap_or(false), ListKind::Items, 240.0);
                    let mut stack = f64::from(row.max);
                    let max = list_number(
                        ui,
                        &format!(
                            "Largest stack of {}",
                            if row.item.trim().is_empty() { "this item" } else { row.item.trim() }
                        ),
                        &mut stack,
                        1.0,
                        1.0..=f64::from(u32::MAX),
                        |v| format!("{v:.0}"),
                    )
                    .1;
                    if max {
                        row.max = stack as u32;
                    }
                    let before = row.ignore_multiplier;
                    tick(ui, &mut row.ignore_multiplier, "Ignore multiplier")
                        .on_hover_text("Use this stack size without applying the server stack multiplier");
                    item | max | (before != row.ignore_multiplier)
                });
                if ui.button("Add item").clicked() {
                    lines.rows.push(MaxQuantity {
                        item: String::new(),
                        max: 100,
                        ignore_multiplier: false,
                    });
                    lines.dirty = true;
                }
            },
        );
        let dirty = lines.dirty;
        let incomplete = dirty && lines.rows.iter().any(|row| missing_class(&row.item));
        if incomplete {
            ui.colored_label(WARN, "Rows without an item class will be skipped.");
        }
        self.editor_footer(
            ui,
            index,
            dirty,
            incomplete.then_some("Skip incomplete rows and save"),
            &[QTY],
            |e, text| e.qty.apply(text),
        );
    }

    fn player_stats(&mut self, ui: &mut Ui, index: usize) {
        let locked = self.locked;
        let ed = &mut self.settings.editors;
        let (base, level) = (&mut ed.base, &mut ed.level);
        section(
            ui,
            "Starting stats",
            "How strong each stat is for a new character. 1 is normal.",
            |ui| {
                if locked {
                    ui.disable();
                }
                stat_rows(ui, "base-rows", base, &|_| 1.0)
            },
        );
        section(
            ui,
            "Gain per level",
            "How much each point put into a stat gives. 1 is normal.",
            |ui| {
                if locked {
                    ui.disable();
                }
                stat_rows(ui, "level-rows", level, &|_| 1.0)
            },
        );
        let dirty = base.dirty || level.dirty;
        self.editor_footer(ui, index, dirty, None, &[BASE, LEVEL], EditorState::apply_player);
    }
}

impl App {
    fn dino_stats(&mut self, ui: &mut Ui, index: usize) {
        let locked = self.locked;
        let lists = &mut self.settings.editors.dino;
        let parts = [
            ("Wild creatures, per level", "How strong a wild creature gets with each of its levels. 1 is normal."),
            ("Tamed creatures, per level", "How much each point you put into a tamed creature gives. Most stats start below 1 in the game, and a new row starts at the game's own value."),
            ("Tamed creatures, added when tamed", "A bonus a creature is given at the moment it is tamed, added on top."),
            ("Tamed creatures, from taming effectiveness", "How much a higher taming effectiveness adds to each stat."),
        ];
        for (n, ((title, help), lines)) in parts.iter().zip(lists.iter_mut()).enumerate() {
            let base = catalog::DINO_STAT_KEYS[n];
            section(ui, title, help, |ui| {
                if locked {
                    ui.disable();
                }
                stat_rows(ui, base, lines, &|stat| catalog::dino_default(base, stat))
            });
        }
        let dirty = lists.iter().any(|l| l.dirty);
        self.editor_footer(ui, index, dirty, None, &catalog::DINO_STAT_KEYS, |e, text| e.apply_dino(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_removal_only_publishes_after_disk_success() {
        let root = crate::paths::own_dir("list-removal");
        let path = root.join("list.tsv");
        std::fs::create_dir(&path).unwrap();
        let ledger = std::sync::Mutex::new([0, 0]);
        let kind = ListKind::Creatures;
        let published = std::cell::Cell::new(false);
        let delete = || remove_list_at(&path, || published.set(true));
        assert!(
            commit_to(&ledger, kind, 2, delete).unwrap().is_err(),
            "a directory cannot be deleted as a list file"
        );
        assert!(!published.get());
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(
            commit_to(&ledger, kind, 1, || std::fs::write(&path, "Dodo\tDodo_C\n")
                .map_err(|e| e.to_string())),
            Some(Ok(())),
            "a failed deletion does not displace a pending write"
        );
        assert_eq!(commit_to(&ledger, kind, 3, delete), Some(Ok(())));
        assert!(published.get() && !path.exists());
        assert!(commit_to::<()>(&ledger, kind, 2, || panic!("an older write must not recreate the deleted file")).is_none());
        assert_eq!(remove_list_at(&path, || {}), Ok(()), "an absent list is already removed");
    }

    #[test]
    fn opening_a_list_with_values_outside_the_boxes_range_changes_nothing() {
        let text = "[/script/shootergame.shootergamemode]\nPerLevelStatsMultiplier_Player[7]=5000\n\
ConfigOverrideItemMaxQuantity=(ItemClassString=\"Stone_C\",Quantity=(MaxItemQuantity=0,bIgnoreMultiplier=False))\n\
ConfigOverrideItemCraftingCosts=(ItemClassString=\"Shirt_C\",BaseCraftingResourceRequirements=((ResourceItemTypeString=\"Hide_C\",BaseResourceRequirement=-2.0,bCraftingRequireExactResourceType=False)))\n";
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings.editors.load("one".into(), text.to_string());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 700.0));
        for _ in 0..2 {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    app.player_stats(ui, 0);
                    app.stack_sizes(ui, 0);
                    app.crafting(ui, 0);
                },
            )
            .textures_delta
            .clear();
        }
        let ed = &app.settings.editors;
        assert!(!ed.dirty(), "drawing the rows is not an edit");
        assert_eq!(ed.level.rows[0].value, 5000.0);
        assert_eq!(ed.qty.rows[0].max, 0);
        assert_eq!(ed.craft.rows[0].ingredients[0].amount, -2.0);
    }

    #[test]
    fn going_into_a_box_and_out_again_with_nothing_typed_changes_nothing() {
        let text =
            "[/script/shootergame.shootergamemode]\nPlayerBaseStatMultipliers[0]=1.2345\nPerLevelStatsMultiplier_Player[7]=5000000\n";
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings.editors.load("one".into(), text.to_string());
        let screen = egui::vec2(900.0, 700.0);
        let page = |app: &mut App| {
            let mut draw = |ui: &mut Ui| app.player_stats(ui, 0);
            crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw)
        };
        page(&mut app);
        for stat in [0, 7] {
            // Click into the box, then press somewhere empty so it is let go.
            let name = format!("{} multiplier", stat_name(stat));
            let at = page(&mut app).centre(&name);
            let press = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            for events in [
                vec![egui::Event::PointerMoved(at)],
                vec![press(at, true)],
                vec![press(at, false)],
                Vec::new(),
                Vec::new(),
            ] {
                crate::ui::tests::draw_headless(&ctx, screen, events, &mut |ui| app.player_stats(ui, 0));
            }
            let away = egui::pos2(880.0, 690.0);
            for events in [
                vec![egui::Event::PointerMoved(away)],
                vec![press(away, true)],
                vec![press(away, false)],
                Vec::new(),
                Vec::new(),
            ] {
                crate::ui::tests::draw_headless(&ctx, screen, events, &mut |ui| app.player_stats(ui, 0));
            }
        }
        let ed = &app.settings.editors;
        assert!(!ed.dirty(), "looking into a box marked the list as edited");
        assert_eq!(
            (ed.base.rows[0].value, ed.level.rows[0].value),
            (1.2345, 5_000_000.0),
            "a value was rounded or clamped"
        );
    }

    #[test]
    fn a_value_typed_in_a_box_is_kept_when_the_chip_changes_and_a_new_one_is_capped() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings.editors.load(
            "one".into(),
            "[/script/shootergame.shootergamemode]\nPlayerBaseStatMultipliers[0]=2.00\n".to_string(),
        );
        let screen = egui::vec2(900.0, 700.0);
        let name = format!("{} multiplier", stat_name(0));
        let at = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.player_stats(ui, 0)).centre(&name);
        let mut draw = |ui: &mut Ui| app.player_stats(ui, 0);
        crate::ui::tests::click_pos(&ctx, screen, at, &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, vec![egui::Event::Text("99999999".into())], &mut draw);
        // Still in the box: the typed value is already an edit, or Save is greyed and the first click on it only moves the focus.
        let typing = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.player_stats(ui, 0));
        assert!(app.settings.editors.dirty(), "a value being typed is not an edit yet");
        assert_eq!(
            typing.named("Save").map(|n| n.2),
            Some(false),
            "Save is greyed while the value is being typed"
        );
        // Another chip is drawn before the box is let go, so it never sees focus leave.
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.stack_sizes(ui, 0));
        let frame = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.player_stats(ui, 0));
        assert_eq!(
            app.settings.editors.base.rows[0].value, MOST_TYPED,
            "the typed value was lost, or not capped at {MOST_TYPED}"
        );
        assert!(app.settings.editors.dirty(), "the typed value did not mark the list as edited");
        assert_eq!(frame.named("Save").map(|n| n.2), Some(false), "Save is greyed after the edit");
    }

    #[test]
    fn a_stack_size_edit_between_the_cap_and_the_old_value_is_not_cut() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings.editors.load("one".into(), "[/script/shootergame.shootergamemode]\nConfigOverrideItemMaxQuantity=(ItemClassString=\"Stone_C\",Quantity=(MaxItemQuantity=3000000,bIgnoreMultiplier=False))\n".to_string());
        let screen = egui::vec2(900.0, 700.0);
        let name = "Largest stack of Stone_C";
        let at = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut |ui| app.stack_sizes(ui, 0)).centre(name);
        let mut draw = |ui: &mut Ui| app.stack_sizes(ui, 0);
        crate::ui::tests::click_pos(&ctx, screen, at, &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, vec![egui::Event::Text("2500000".into())], &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert_eq!(app.settings.editors.qty.rows[0].max, 2_500_000, "an edit was cut to the old cap");
    }

    #[test]
    fn a_row_with_no_cost_makes_save_ask_twice() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings
            .editors
            .load("one".into(), "[/script/shootergame.shootergamemode]\n".to_string());
        app.settings.editors.craft.rows.push(CraftCost {
            item: "Shirt_C".into(),
            ingredients: Vec::new(),
        });
        app.settings.editors.craft.dirty = true;
        let screen = egui::vec2(900.0, 700.0);
        let frame = crate::ui::tests::click_named(&ctx, screen, "Save", &mut |ui| app.crafting(ui, 0));
        assert!(
            frame.named("Save with an empty cost").is_some(),
            "one click on Save went straight through: {:?}",
            frame.nodes.iter().map(|n| n.1.as_str()).collect::<Vec<_>>()
        );
        assert!(app.settings.editors.dirty(), "nothing was saved by the first click");
    }

    #[test]
    fn suggestions_are_picked_with_the_keyboard_and_the_highlight_is_not_kept() {
        // The lists are shared by every test, so what was there comes back when this one ends, however it ends.
        struct Restore(Option<(u64, std::sync::Arc<Vec<Named>>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::engine::lock(&LISTS)[ListKind::Creatures as usize] = self.0.take();
            }
        }
        let _restore = Restore(crate::engine::lock(&LISTS)[ListKind::Creatures as usize].clone());
        set_list(
            ListKind::Creatures,
            next_change() + 1_000_000,
            vec![
                Named {
                    name: "Dodo".into(),
                    class: "Dodo_Character_BP_C".into(),
                },
                Named {
                    name: "Dodo Rex".into(),
                    class: "DodoRex_Character_BP_C".into(),
                },
            ],
        );
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let screen = egui::vec2(900.0, 400.0);
        let mut text = String::new();
        let key = |key, pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut draw = |ui: &mut Ui| {
            class_cell(ui, &mut text, ListKind::Creatures);
        };
        let box_name = "Class name of a creature";
        crate::ui::tests::click_named(&ctx, screen, box_name, &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, vec![egui::Event::Text("dod".into())], &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![key(egui::Key::ArrowDown, true), key(egui::Key::ArrowDown, false)],
            &mut draw,
        );
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![key(egui::Key::Enter, true), key(egui::Key::Enter, false)],
            &mut draw,
        );
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert_eq!(text, "Dodo_Character_BP_C", "Down then Enter did not take the first suggestion");
        // Highlight one, leave the box by clicking away, come back and press Enter: nothing was picked.
        text = "dod".into();
        let mut draw = |ui: &mut Ui| {
            class_cell(ui, &mut text, ListKind::Creatures);
        };
        crate::ui::tests::click_named(&ctx, screen, box_name, &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![key(egui::Key::ArrowDown, true), key(egui::Key::ArrowDown, false)],
            &mut draw,
        );
        // Escape must dismiss the suggestions even if the pointer is still over the pop-up.
        let below = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw).centre(box_name) + egui::vec2(0.0, 30.0);
        for events in [
            vec![egui::Event::PointerMoved(below)],
            Vec::new(),
            vec![key(egui::Key::Escape, true), key(egui::Key::Escape, false)],
            Vec::new(),
            Vec::new(),
        ] {
            crate::ui::tests::draw_headless(&ctx, screen, events, &mut draw);
        }
        let closed = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert!(closed.named("Suggestions").is_none());
        // Return by keyboard, with the pointer still where the pop-up was.
        crate::ui::tests::draw_headless(&ctx, screen, vec![key(egui::Key::Tab, true), key(egui::Key::Tab, false)], &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert!(ctx.memory(|memory| memory.focused()).is_some(), "the box has the keyboard again");
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![key(egui::Key::Enter, true), key(egui::Key::Enter, false)],
            &mut draw,
        );
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        let after_tab = ctx.memory(|memory| memory.focused());
        crate::ui::tests::click_named(&ctx, screen, box_name, &mut draw);
        crate::ui::tests::draw_headless(
            &ctx,
            screen,
            vec![key(egui::Key::Enter, true), key(egui::Key::Enter, false)],
            &mut draw,
        );
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert_eq!(text, "dod", "a highlight left from before was taken by Enter");
        assert_eq!(after_tab, None, "that Enter was for the box");
    }

    #[test]
    fn a_stack_size_the_box_cannot_hold_is_kept_as_a_line() {
        let line = |max: &str| format!("(ItemClassString=\"Stone_C\",Quantity=(MaxItemQuantity={max},bIgnoreMultiplier=False))");
        assert_eq!(parse_quantity("", &line("500")).map(|q| q.max), Some(500));
        assert_eq!(parse_quantity("", &line("0")).map(|q| q.max), Some(0));
        for odd in ["1e10", "100.5", "4294967296", "-1"] {
            assert!(
                parse_quantity("", &line(odd)).is_none(),
                "{odd} would be rewritten as a different number"
            );
        }
    }

    #[test]
    fn a_crafting_row_with_no_cost_is_pointed_out() {
        let row = |item: &str, parts: &[&str]| CraftCost {
            item: item.into(),
            ingredients: parts
                .iter()
                .map(|p| Ingredient {
                    item: (*p).into(),
                    amount: 1.0,
                    exact: false,
                })
                .collect(),
        };
        assert!(has_no_cost(&row("Shirt_C", &[])) && has_no_cost(&row("Shirt_C", &[" "])));
        assert!(!has_no_cost(&row("Shirt_C", &["Hide_C"])));
        assert!(!has_no_cost(&row("", &[])), "a row with no item is left out of the file anyway");
    }

    #[test]
    fn the_highlight_moves_with_up_and_down_and_stops_at_the_ends() {
        assert_eq!(move_highlight(None, 0, true), None);
        assert_eq!(move_highlight(None, 3, true), Some(0));
        assert_eq!(move_highlight(None, 3, false), Some(2));
        assert_eq!(move_highlight(Some(2), 3, true), Some(2));
        assert_eq!(move_highlight(Some(0), 3, false), Some(0));
        assert_eq!(move_highlight(Some(1), 3, true), Some(2));
    }

    const GAME: &str = "[/script/shootergame.shootergamemode]\nMaxTribeLogs=100\n\
NPCReplacements=(FromClassName=\"Dodo_Character_BP_C\",ToClassName=\"Raptor_Character_BP_C\")\n\
NPCReplacements=(FromClassName=\"Bat_Character_BP_C\",ToClassName=\"\")\n\
ConfigOverrideItemCraftingCosts=(ItemClassString=\"PrimalItemArmor_HideShirt_C\",BaseCraftingResourceRequirements=((ResourceItemTypeString=\"PrimalItemResource_Hide_C\",BaseResourceRequirement=2.0,bCraftingRequireExactResourceType=False),(ResourceItemTypeString=\"PrimalItemResource_Thatch_C\",BaseResourceRequirement=0.5,bCraftingRequireExactResourceType=True)))\n\
ConfigOverrideItemMaxQuantity=(ItemClassString=\"PrimalItemResource_Stone_C\",Quantity=(MaxItemQuantity=500,bIgnoreMultiplier=True))\n\
PlayerBaseStatMultipliers[0]=2.50\n\
PerLevelStatsMultiplier_Player[7]=1.20\n\
PerLevelStatsMultiplier_DinoWild[0]=3.00\n[Other]\nA=1\n";

    /// Loads, applies without edits, and loads again: the file and the rows must both be unchanged.
    fn round_trip<T: PartialEq + std::fmt::Debug>(mut lines: Lines<T>, count: usize) -> Lines<T> {
        lines.load(GAME);
        assert_eq!(lines.rows.len(), count);
        assert!(lines.extra.is_empty());
        let written = lines.apply(GAME);
        for (key, value) in ini::pairs(GAME, SECTION, lines.prefix) {
            assert!(written.contains(&format!("{key}={value}")), "lost {key}");
        }
        assert_eq!(written.lines().count(), GAME.lines().count());
        let write = lines.write;
        let key = lines.prefix.trim_end_matches('[');
        let first: Vec<String> = lines.rows.iter().filter_map(|row| write(key, row)).collect();
        lines.load(&written);
        assert_eq!(lines.rows.iter().filter_map(|row| write(key, row)).collect::<Vec<_>>(), first);
        lines
    }

    #[test]
    fn an_older_change_never_lands_over_a_newer_one_in_the_file() {
        let on_disk = std::sync::Mutex::new([0, 0]);
        let write = |name: &'static str| move || Ok::<_, String>(name);
        assert_eq!(commit_to(&on_disk, ListKind::Items, 5, write("five")), Some(Ok("five")));
        assert_eq!(
            commit_to(&on_disk, ListKind::Items, 3, write("three")),
            None,
            "behind a newer change"
        );
        assert_eq!(
            commit_to(&on_disk, ListKind::Creatures, 3, write("other")),
            Some(Ok("other")),
            "each list has its own order"
        );
        assert_eq!(
            commit_to(&on_disk, ListKind::Items, 5, write("again")),
            Some(Ok("again")),
            "the same change may be retried"
        );
        let failed = commit_to(&on_disk, ListKind::Items, 9, || Err::<(), _>("disk full".to_string()));
        assert_eq!(failed, Some(Err("disk full".to_string())));
        assert_eq!(
            commit_to(&on_disk, ListKind::Items, 7, write("seven")),
            Some(Ok("seven")),
            "a failed change doesn't count as written"
        );
    }

    #[test]
    fn a_list_file_that_cannot_be_read_is_not_an_empty_list() {
        let dir = crate::paths::own_dir("list-read");
        assert!(
            read_list(&dir.join("never-imported.tsv")).unwrap().is_empty(),
            "no file is an empty list"
        );
        // A folder where the file should be stands for a drive that gives an error instead of the list.
        let unreadable = dir.join("items.tsv");
        std::fs::create_dir(&unreadable).unwrap();
        assert!(
            read_list(&unreadable).is_err(),
            "a failed read must not look like an empty, loaded list"
        );
        let file = dir.join("good.tsv");
        std::fs::write(&file, "Dodo\tDodo_Character_BP_C\nNo class\t\n").unwrap();
        assert_eq!(
            read_list(&file).unwrap(),
            [Named {
                name: "Dodo".into(),
                class: "Dodo_Character_BP_C".into()
            }]
        );
    }

    #[test]
    fn a_list_in_memory_only_gives_way_to_a_newer_change() {
        set_list(
            ListKind::Items,
            10,
            vec![Named {
                name: "New".into(),
                class: "New_C".into(),
            }],
        );
        set_list(ListKind::Items, 4, Vec::new());
        assert_eq!(list(ListKind::Items).len(), 1, "an older change finishing late is ignored");
        set_list(ListKind::Items, 11, Vec::new());
        assert!(list(ListKind::Items).is_empty());
    }

    #[test]
    fn replacements_round_trip_and_empty_target_removes() {
        let lines = round_trip(Lines::new(NPC, parse_replacement, write_replacement), 2);
        assert_eq!(
            lines.rows[1],
            Replacement {
                from: "Bat_Character_BP_C".into(),
                to: String::new()
            }
        );
        assert_eq!(
            write_replacement(NPC, &lines.rows[0]).unwrap(),
            "NPCReplacements=(FromClassName=\"Dodo_Character_BP_C\",ToClassName=\"Raptor_Character_BP_C\")"
        );
        assert_eq!(
            parse_replacement("", "( FromClassName = \"A\" , ToClassName = \"B\" )").unwrap().to,
            "B"
        );
    }

    #[test]
    fn crafting_costs_round_trip() {
        let lines = round_trip(Lines::new(COST, parse_cost, write_cost), 1);
        let cost = &lines.rows[0];
        assert_eq!(cost.ingredients.len(), 2);
        assert_eq!(
            cost.ingredients[1],
            Ingredient {
                item: "PrimalItemResource_Thatch_C".into(),
                amount: 0.5,
                exact: true
            }
        );
        assert!(write_cost(COST, cost)
            .unwrap()
            .contains("BaseResourceRequirement=2.0,bCraftingRequireExactResourceType=False"));
    }

    #[test]
    fn stack_sizes_round_trip() {
        let lines = round_trip(Lines::new(QTY, parse_quantity, write_quantity), 1);
        assert_eq!(
            lines.rows[0],
            MaxQuantity {
                item: "PrimalItemResource_Stone_C".into(),
                max: 500,
                ignore_multiplier: true
            }
        );
    }

    #[test]
    fn player_stats_round_trip_and_leave_dino_stats_alone() {
        let base = round_trip(Lines::new("PlayerBaseStatMultipliers[", parse_stat, write_stat), 1);
        assert_eq!(base.rows[0], StatLine { index: 0, value: 2.5 });
        let mut level = round_trip(Lines::new("PerLevelStatsMultiplier_Player[", parse_stat, write_stat), 1);
        level.rows.push(StatLine { index: 1, value: 1.0 });
        let text = level.apply(GAME);
        assert!(text.contains("PerLevelStatsMultiplier_Player[7]=1.20\nPerLevelStatsMultiplier_Player[1]=1.00"));
        assert!(text.contains("PerLevelStatsMultiplier_DinoWild[0]=3.00"));
    }

    #[test]
    fn saving_player_stats_preserves_the_other_lists_current_text() {
        let mut ed = EditorState::default();
        ed.load(String::new(), GAME.to_string());
        ed.level.dirty = true;
        ed.level.rows[0].value = 4.0;
        let changed = GAME.replace("PlayerBaseStatMultipliers[0]=2.50", "PlayerBaseStatMultipliers[0]=3.7500");
        let saved = ed.apply_player(&changed);
        assert!(saved.contains("PlayerBaseStatMultipliers[0]=3.7500"));
        assert!(saved.contains("PerLevelStatsMultiplier_Player[7]=4.00"));
        ed.level.dirty = false;
        ed.base.dirty = true;
        ed.base.rows.clear();
        let saved = ed.apply_player(GAME);
        assert!(!saved.contains("PlayerBaseStatMultipliers["));
        assert!(saved.contains("PerLevelStatsMultiplier_Player[7]=1.20"));
    }

    #[test]
    fn dino_stats_round_trip_without_touching_each_other_or_the_player_lists() {
        let more = "PerLevelStatsMultiplier_DinoTamed[0]=0.20\nPerLevelStatsMultiplier_DinoTamed_Add[0]=0.14\nPerLevelStatsMultiplier_DinoTamed_Affinity[0]=0.44\n[Other]";
        let text = GAME.replace("[Other]", more);
        let mut ed = EditorState::default();
        ed.load(String::new(), text.clone());
        let counts: Vec<usize> = ed.dino.iter().map(|l| l.rows.len()).collect();
        assert_eq!(counts, [1, 1, 1, 1], "each key has its own list");
        assert_eq!(ed.dino[0].rows[0], StatLine { index: 0, value: 3.0 });
        assert_eq!(ed.level.rows.len(), 1, "the player list took none of them");
        let untouched = ed.dino.iter().fold(text.clone(), |t, l| l.apply(&t));
        assert_eq!(untouched.lines().count(), text.lines().count(), "no lines gained or lost");
        ed.dino[1].rows.push(StatLine { index: 7, value: 1.5 });
        ed.dino[1].dirty = true;
        let saved = ed.dino.iter().fold(text, |t, l| l.apply(&t));
        assert!(saved.contains("PerLevelStatsMultiplier_DinoTamed[7]=1.50"));
        assert!(
            saved.contains("PerLevelStatsMultiplier_DinoTamed_Add[0]=0.14")
                && saved.contains("PerLevelStatsMultiplier_DinoTamed_Affinity[0]=0.44")
        );
        assert!(saved.contains("PerLevelStatsMultiplier_Player[7]=1.20") && saved.contains("PlayerBaseStatMultipliers[0]=2.50"));
    }

    #[test]
    fn saving_dino_stats_only_rewrites_the_lists_with_edits() {
        let text = GAME.replace("[Other]", "PerLevelStatsMultiplier_DinoTamed[0]=0.145\n[Other]");
        let mut ed = EditorState::default();
        ed.load(String::new(), text.clone());
        assert_eq!(ed.apply_dino(&text), text, "nothing edited, nothing rewritten");
        ed.dino[0].rows[0].value = 4.0;
        ed.dino[0].dirty = true;
        let saved = ed.apply_dino(&text);
        assert!(saved.contains("PerLevelStatsMultiplier_DinoWild[0]=4.00") && saved.contains("PerLevelStatsMultiplier_DinoTamed[0]=0.145"));
        assert_eq!(stat_text(1.2), "1.20");
        assert_eq!(stat_text(0.145), "0.145");
    }

    #[test]
    fn a_list_is_read_when_it_starts_with_blank_lines_or_is_wide_text() {
        assert_eq!(parse_list("\r\n\r\nName;EntityID\r\nDodo;Dodo_C\r\n").unwrap()[0].class, "Dodo_C");
        let wide: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("Name\tEntityID\nDodo\tDodo_C\n".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(parse_list(&ini::decode(&wide)).unwrap()[0].class, "Dodo_C");
    }

    #[test]
    fn removing_the_last_dino_row_takes_the_line_out_of_the_file() {
        let mut ed = EditorState::default();
        ed.load(String::new(), GAME.to_string());
        ed.dino[0].rows.clear();
        let saved = ed.dino[0].apply(GAME);
        assert!(!saved.contains("DinoWild"));
        assert!(saved.contains("MaxTribeLogs=100") && saved.contains("[Other]\nA=1"));
    }

    #[test]
    fn saving_dino_stats_leaves_other_unsaved_lists_dirty() {
        let mut ed = EditorState::default();
        ed.load(String::new(), GAME.to_string());
        ed.level.dirty = true;
        ed.dino[2].dirty = true;
        ed.mark_clean(&catalog::DINO_STAT_KEYS);
        assert!(ed.level.dirty && ed.dino.iter().all(|l| !l.dirty));
        ed.dino[3].dirty = true;
        ed.reload_lists(&[], GAME);
        assert!(ed.dino[3].dirty, "a list with edits keeps them when the file changes");
    }

    #[test]
    fn unreadable_lines_are_kept_and_empty_rows_dropped() {
        let text = "[/script/shootergame.shootergamemode]\nNPCReplacements=garbage\n";
        let mut lines = Lines::new(NPC, parse_replacement, write_replacement);
        lines.load(text);
        lines.rows.push(Replacement::default());
        assert_eq!(lines.apply(text), text);
        let empty = Lines::new(NPC, parse_replacement, write_replacement);
        let none = empty.apply("[Other]\nA=1\n");
        assert!(!none.contains("shootergamemode"));
    }

    #[test]
    fn lower_case_keys_and_spaces_still_read() {
        let line = "configoverrideitemcraftingcosts = ( itemclassstring = \"A_C\" , basecraftingresourcerequirements = ( ( resourceitemtypestring = \"B_C\" , baseresourcerequirement = 3 , bcraftingrequireexactresourcetype = true ) ) )";
        let cost = parse_cost("", line.split_once('=').unwrap().1.trim()).unwrap();
        assert_eq!(
            cost.ingredients,
            vec![Ingredient {
                item: "B_C".into(),
                amount: 3.0,
                exact: true
            }]
        );
        let text = format!("[/Script/ShooterGame.ShooterGameMode]\n{line}\n");
        let mut lines = Lines::new(COST, parse_cost, write_cost);
        lines.load(&text);
        assert_eq!((lines.rows.len(), lines.extra.len()), (1, 0));
    }

    #[test]
    fn cached_ui341_kept_repeats_are_as_counting_them_again_would_give() {
        let mut kept = Repeats::default();
        let mut names: Vec<String> = Vec::new();
        for step in 0..8 {
            match step {
                1 => names = (0..2000).map(|n| format!("Item_{}_C", n % 1500)).collect(),
                2 => names[3] = "item_4_c ".into(),
                3 => _ = names.remove(0),
                4 => names.push(String::new()),
                5 => names.swap(1, 1999),
                6 => names.push(" ".into()),
                7 => names.clear(),
                _ => {}
            }
            for _ in 0..2 {
                assert_eq!(
                    kept.of(names.iter().map(String::as_str)).as_ref(),
                    repeats(names.iter().map(String::as_str)),
                    "step {step}"
                );
            }
        }
        names = vec!["A_C".into(), "a_c".into()];
        let first = kept.of(names.iter().map(String::as_str));
        assert!(
            std::sync::Arc::ptr_eq(&first, &kept.of(names.iter().map(String::as_str))),
            "not counted again"
        );
    }

    #[test]
    fn repeated_class_names_are_flagged() {
        let names = [
            "Dodo_C".to_string(),
            "dodo_c ".to_string(),
            "Bat_C".to_string(),
            String::new(),
            String::new(),
        ];
        let flags = repeats(names.iter().map(String::as_str));
        assert!(flags[0] && flags[1]);
        assert!(!flags[2] && !flags[3] && !flags[4]);
    }

    #[test]
    fn saving_one_list_keeps_another_lists_edits() {
        let mut ed = EditorState::default();
        ed.load(String::new(), GAME.to_string());
        ed.craft.rows[0].item = "Changed_C".into();
        ed.craft.dirty = true;
        ed.npc.rows.push(Replacement {
            from: "X_C".into(),
            to: String::new(),
        });
        ed.npc.dirty = true;
        let saved = ed.npc.apply(GAME);
        ed.mark_clean(&[NPC]);
        ed.reload_lists(&[NPC], &saved);
        assert!(ed.craft.dirty && ed.craft.rows[0].item == "Changed_C");
        assert!(!ed.npc.dirty && ed.npc.rows.len() == 3);
    }

    #[test]
    fn a_new_line_goes_in_the_section_it_belongs_to() {
        let mut lines = Lines::new(NPC, parse_replacement, write_replacement);
        lines.rows.push(Replacement {
            from: "A_C".into(),
            to: "B_C".into(),
        });
        let text = lines.apply("[Other]\nA=1\n");
        assert!(text.ends_with("[/script/shootergame.shootergamemode]\nNPCReplacements=(FromClassName=\"A_C\",ToClassName=\"B_C\")\n"));
    }

    #[test]
    fn a_list_is_read_by_its_headings_in_any_column_order() {
        let list = parse_list("BlueprintPath,Category,Name,EntityID\n\"/Game/Dinos/Dodo/Dodo_Character_BP.Dodo_Character_BP_C\",Land,Dodo,Dodo_Character_BP_C\n").unwrap();
        assert_eq!(
            list,
            vec![Named {
                name: "Dodo".into(),
                class: "Dodo_Character_BP_C".into()
            }]
        );
        let list = parse_list("Map;Name;Category;NameTag;EntityID\nIsland;Raptor;Land;Rex;Raptor_Character_BP_C\n").unwrap();
        assert_eq!(list[0].name, "Raptor", "the name column, not the name tag");
        assert_eq!(list[0].class, "Raptor_Character_BP_C");
    }

    #[test]
    fn quotes_hold_commas_doubled_quotes_and_line_breaks() {
        let list =
            parse_list("\"Name\",\"ClassName\"\n\"Bow, \"\"Long\"\"\",PrimalItem_Bow_C\n\"Two\nlines\",PrimalItem_Two_C\r\n").unwrap();
        assert_eq!(
            list[0],
            Named {
                name: "Bow, \"Long\"".into(),
                class: "PrimalItem_Bow_C".into()
            }
        );
        assert_eq!(
            list[1].name, "Two lines",
            "a line break inside quotes stays in the cell and shows as a space"
        );
    }

    #[test]
    fn a_missing_name_column_uses_the_class_and_a_missing_class_column_uses_the_path() {
        let list = parse_list("\u{feff}ItemClass\nPrimalItemResource_Wood_C\n").unwrap();
        assert_eq!(
            list,
            vec![Named {
                name: "PrimalItemResource_Wood_C".into(),
                class: "PrimalItemResource_Wood_C".into()
            }]
        );
        let list = parse_list("Name,Blueprint\nStone,Blueprint'/Game/Items/Stone.Stone'\n").unwrap();
        assert_eq!(list[0].class, "Stone_C");
    }

    #[test]
    fn a_list_without_a_usable_column_or_row_is_refused() {
        assert!(parse_list("").is_err());
        assert!(parse_list("Name,Category\nDodo,Land\n").is_err());
        assert!(parse_list("Name,EntityID\n,\n").is_err());
    }

    #[test]
    fn repeats_are_dropped_and_rows_sorted_by_name() {
        let list = parse_list("Name,EntityID\nZebra,Z_C\nApe,A_C\nApe again,a_c\n").unwrap();
        assert_eq!(list.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(), ["Ape", "Zebra"]);
    }

    #[test]
    fn class_names_come_out_of_blueprint_paths() {
        assert_eq!(
            class_from_path("/Game/PrimalEarth/Dinos/Dodo/Dodo_Character_BP.Dodo_Character_BP_C"),
            "Dodo_Character_BP_C"
        );
        assert_eq!(
            class_from_path("Blueprint'/Game/PrimalEarth/Dinos/Dodo/Dodo_Character_BP.Dodo_Character_BP'"),
            "Dodo_Character_BP_C"
        );
        assert_eq!(class_from_path("\"/Game/Dinos/Dodo/Dodo_Character_BP\""), "Dodo_Character_BP_C");
        assert_eq!(class_from_path("Dodo_Character_BP_C"), "Dodo_Character_BP_C");
        assert_eq!(class_from_path("  PrimalItem_Wood  "), "PrimalItem_Wood");
        assert_eq!(class_from_path("two words"), "");
        assert_eq!(class_from_path(""), "");
    }

    #[test]
    fn suggestions_match_every_typed_word_in_the_name_or_class() {
        let items = vec![
            Named {
                name: "Dodo".into(),
                class: "Dodo_Character_BP_C".into(),
            },
            Named {
                name: "Raptor".into(),
                class: "Raptor_Character_BP_C".into(),
            },
        ];
        assert_eq!(suggestions(&items, "rap char").len(), 1);
        assert_eq!(suggestions(&items, "").len(), 2);
        assert!(suggestions(&items, "zzz").is_empty());
        assert!(
            suggestions(&items, "dodo_character_bp_c").is_empty(),
            "a whole class name is already picked"
        );
    }

    #[test]
    fn a_row_is_added_in_name_order_and_a_repeat_is_refused() {
        let named = |name: &str, class: &str| Named {
            name: name.into(),
            class: class.into(),
        };
        let mut items = vec![named("Allosaurus", "Allo_Character_BP_C"), named("Raptor", "Raptor_Character_BP_C")];
        add_row(&mut items, "  Dodo ", "Dodo_Character_BP_C").unwrap();
        assert_eq!(
            items.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            ["Allosaurus", "Dodo", "Raptor"]
        );
        add_row(&mut items, "", "/Game/Dinos/Rex/Rex_Character_BP.Rex_Character_BP_C").unwrap();
        assert_eq!(
            items[3],
            named("Rex_Character_BP_C", "Rex_Character_BP_C"),
            "no name uses the class name, and a path is cut down"
        );
        assert!(
            add_row(&mut items, "Another dodo", "dodo_character_bp_c").is_err(),
            "the class name is already there"
        );
        assert!(add_row(&mut items, "Nothing", "has spaces").is_err());
        assert!(add_row(&mut items, "Nothing", "  ").is_err());
        assert_eq!(items.len(), 4);
    }

    #[test]
    fn a_row_is_removed_by_its_class_name() {
        let named = |name: &str, class: &str| Named {
            name: name.into(),
            class: class.into(),
        };
        let mut items = vec![named("A", "A_C"), named("B", "B_C")];
        assert!(remove_row(&mut items, "A_C"));
        assert!(!remove_row(&mut items, "A_C"));
        assert_eq!(items, vec![named("B", "B_C")]);
    }

    #[test]
    fn the_manager_search_needs_every_word_in_the_name_or_class() {
        let named = |name: &str, class: &str| Named {
            name: name.into(),
            class: class.into(),
        };
        let items = vec![
            named("Giant Bat", "Bat_Character_BP_C"),
            named("Dodo", "Dodo_Character_BP_C"),
            named("Giganotosaurus", "Gigant_Character_BP_C"),
        ];
        assert_eq!(matching(&items, ""), [0, 1, 2]);
        assert_eq!(matching(&items, "ant"), [0, 2], "the class name counts as well as the name");
        assert_eq!(matching(&items, "gigan"), [2]);
        assert_eq!(matching(&items, "giant bat_char"), [0]);
        assert!(matching(&items, "zzz").is_empty());
    }

    #[test]
    fn a_list_of_thousands_is_searched_quickly() {
        let items: Vec<Named> = (0..20_000)
            .map(|n| Named {
                name: format!("Creature {n}"),
                class: format!("Creature{n}_C"),
            })
            .collect();
        let start = std::time::Instant::now();
        assert_eq!(matching(&items, "creature 1999").len(), 12);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    /// An app showing the first server's page, with a Game data row that hasn't been saved.
    /// Two maps run from one install, so both servers have the same folder.
    fn app_with_unsaved_row(ctx: &egui::Context) -> App {
        let mut app = crate::ui::tests::test_app(ctx);
        for (n, server) in app.engine.config().servers.iter_mut().take(2).enumerate() {
            (server.folder, server.endpoint) = ("C:/Shared".into(), format!("server-{n}"));
        }
        app.current_server = Some(0);
        app.settings.loaded_for = Some(0);
        app.settings.loaded_endpoint = Some("server-0".into());
        app.tab = 2;
        draw_settings(ctx, &mut app, 0);
        app.settings.editors.qty.rows.push(MaxQuantity {
            item: "PrimalItemResource_Stone_C".into(),
            max: 900,
            ignore_multiplier: false,
        });
        app.settings.editors.qty.dirty = true;
        app
    }

    fn draw_settings(ctx: &egui::Context, app: &mut App, index: usize) {
        ctx.run_ui(egui::RawInput::default(), |ui| app.game_settings(ui, index))
            .textures_delta
            .clear();
    }

    #[test]
    fn removing_a_server_requires_consent_to_discard_its_game_data_draft() {
        let ctx = egui::Context::default();
        let mut app = app_with_unsaved_row(&ctx);
        // Rows shown for another server that shares the install would be saved into it.
        app.settings.loaded_for = Some(1);
        app.settings.loaded_endpoint = Some("server-1".into());
        draw_settings(&ctx, &mut app, 1);
        assert!(!app.settings.editors.dirty(), "the other server's page must not take these rows");
        let mut app = app_with_unsaved_row(&ctx);
        assert!(!app.remove_profile(0));
        assert!(app.settings.editors.dirty() && app.engine.server(0).is_some());
        assert!(app.remove_profile_confirmed(0, true));
        assert!(
            !app.settings.editors.dirty() && app.settings.editors.qty.rows.is_empty(),
            "the next server would be saved with the removed one's rows"
        );
    }

    #[test]
    fn switching_servers_asks_before_unsaved_game_data_rows_are_dropped() {
        let ctx = egui::Context::default();
        let mut app = app_with_unsaved_row(&ctx);
        assert!(!app.open_server(1), "the switch must wait for an answer");
        assert!(matches!(app.dialog, Some(super::super::dialogs::Dialog::UnsavedRaw { .. })));
        assert!(
            app.settings.editors.dirty() && app.current_server == Some(0),
            "cancelling must keep the row"
        );
    }

    #[test]
    fn typing_the_first_ingredient_keeps_focus_when_the_empty_cost_warning_goes() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let mut app = crate::ui::tests::test_app(&ctx);
        app.settings
            .editors
            .load("one".into(), "[/script/shootergame.shootergamemode]\n".to_string());
        app.settings.editors.craft.rows.push(CraftCost {
            item: "Shirt_C".into(),
            ingredients: vec![Ingredient {
                item: String::new(),
                amount: 1.0,
                exact: false,
            }],
        });
        let screen = egui::vec2(900.0, 700.0);
        let mut draw = |ui: &mut Ui| app.crafting(ui, 0);
        // Settle initial wrapped-row layout before reading coordinates.
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        let first = crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        // The second "Class name of a item" box is the ingredient below the item row.
        let mut boxes: Vec<_> = first
            .nodes
            .iter()
            .filter(|n| n.1 == "Class name of a item")
            .filter_map(|n| n.3)
            .collect();
        boxes.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
        assert_eq!(boxes.len(), 2);
        crate::ui::tests::click_pos(&ctx, screen, boxes[1].center(), &mut draw);
        assert!(ctx.memory(|m| m.focused()).is_some(), "ingredient input must gain focus on click");
        crate::ui::tests::draw_headless(&ctx, screen, vec![egui::Event::Text("H".into())], &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert!(
            ctx.memory(|m| m.focused()).is_some(),
            "hiding the 'No cost yet' warning shifted ids and dropped focus"
        );
        crate::ui::tests::draw_headless(&ctx, screen, vec![egui::Event::Text("ide_C".into())], &mut draw);
        crate::ui::tests::draw_headless(&ctx, screen, Vec::new(), &mut draw);
        assert_eq!(app.settings.editors.craft.rows[0].ingredients[0].item, "Hide_C");
    }

    #[test]
    fn malformed_or_empty_item_lines_stay_in_extra_and_clean_strips_line_breaks() {
        assert_eq!(clean("  \"Dodo_C\"\r\nBad=1 "), "Dodo_CBad=1");
        assert!(parse_cost("", "(ItemClassString=\"\",BaseCraftingResourceRequirements=())").is_none());
        assert!(parse_cost("", "(ItemClassString=\"Shirt_C\",UnknownField=1)").is_none());
        assert!(parse_cost("", "(ItemClassString=\"Shirt_C\",BaseCraftingResourceRequirements=())").is_some());
        assert!(parse_quantity("", "(ItemClassString=\"\",Quantity=(MaxItemQuantity=10,bIgnoreMultiplier=False))").is_none());
    }
}
