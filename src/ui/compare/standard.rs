//! Only catalogue scalars and explicitly selected launch-order IDs cross the persistence boundary.
//! Neither server identity nor arbitrary file text belongs in a standard.
use super::{finished, model::NextMod, worker, Found, Job, Key, FILES};
use crate::catalog::{self, Kind, Setting};
use crate::ui::theme::{busy_line, tick, BAD, GOOD, MUTED};
use eframe::egui::{self, Ui};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const INVALID: &str = "Invalid or unsupported cluster standard. The original file was left alone.";
const STALE: &str = "The comparison or standard changed. Refresh and review the selection again.";
const LIMIT: usize = 512 * 1024;
static WRITING: Mutex<()> = Mutex::new(());

fn approved(key: &Key) -> Option<&'static Setting> {
    static CATALOGUE: OnceLock<BTreeMap<Key, &'static Setting>> = OnceLock::new();
    CATALOGUE
        .get_or_init(|| {
            catalog::all()
                .iter()
                .filter_map(|s| {
                    if s.kind == Kind::Text || crate::settings_file::is_secret(s.key, "") {
                        return None;
                    }
                    let file = FILES.iter().position(|file| *file == s.file)?;
                    Some((
                        Key {
                            file,
                            section: s.section.to_lowercase(),
                            name: s.key.to_lowercase(),
                        },
                        s,
                    ))
                })
                .collect()
        })
        .get(key)
        .copied()
}

fn scalar(key: &Key, value: &str) -> Option<String> {
    let setting = approved(key)?;
    if crate::settings_file::is_secret(setting.key, value) {
        return None;
    }
    match setting.kind {
        Kind::Int => Some(value.parse::<i64>().ok()?.to_string()),
        Kind::Float => value.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v.to_string()),
        Kind::Bool => match value.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some("True".into()),
            "false" | "no" | "0" => Some("False".into()),
            _ => None,
        },
        Kind::Text => None,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    id: u64,
    passive: bool,
    dev: bool,
}

fn ordered(mods: &[Choice]) -> String {
    if mods.is_empty() {
        return "no mods".into();
    }
    mods.iter()
        .map(|m| {
            format!(
                "{}{}{}",
                m.id,
                if m.passive { " passive" } else { "" },
                if m.dev { " dev" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn valid_mods(list: &[Choice]) -> bool {
    let mut seen = BTreeSet::new();
    list.len() <= 4096 && list.iter().all(|m| m.id != 0 && seen.insert(m.id))
}

#[derive(Clone, PartialEq)]
struct Column {
    id: String,
    name: String,
    mods: Option<Vec<Choice>>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Sample {
    scope: String,
    columns: Vec<Column>,
    values: BTreeMap<Key, Vec<Option<String>>>,
}

impl Sample {
    pub(super) fn new<'a>(
        host: Option<&str>,
        cluster: &str,
        columns: impl Iterator<Item = (&'a str, &'a str, Option<&'a [NextMod]>)>,
        rows: impl Iterator<Item = (&'a Key, &'a [Option<Found>])>,
    ) -> Self {
        let columns: Vec<_> = columns
            .map(|(id, name, mods)| Column {
                id: id.into(),
                name: name.into(),
                mods: mods
                    .map(|list| {
                        list.iter()
                            .map(|m| Choice {
                                id: m.id,
                                passive: m.passive,
                                dev: m.dev,
                            })
                            .collect::<Vec<_>>()
                    })
                    .filter(|list| valid_mods(list)),
            })
            .collect();
        let mut ids = BTreeSet::new();
        let scope = if cluster.trim().is_empty()
            || host.is_some_and(|v| v.trim().is_empty())
            || columns.is_empty()
            || columns.iter().any(|c| c.id.is_empty() || !ids.insert(&c.id))
        {
            String::new()
        } else {
            let bytes = serde_json::json!([host, cluster]).to_string();
            crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes.as_bytes()).as_ref())
        };
        let values = rows
            .filter(|(key, cells)| approved(key).is_some() && cells.len() == columns.len())
            .map(|(key, cells)| {
                let values = cells
                    .iter()
                    .map(|found| {
                        let f = found.as_ref()?;
                        if f.list || f.disk.len() > 1 {
                            return None;
                        }
                        match f.next.as_slice() {
                            [value] => scalar(key, value),
                            [] => Some(String::new()),
                            _ => None,
                        }
                    })
                    .collect();
                (key.clone(), values)
            })
            .collect();
        Self { scope, columns, values }
    }

    fn reference(&self, key: &Key) -> Option<&str> {
        self.values.get(key)?.first()?.as_deref().filter(|v| !v.is_empty())
    }

    fn selection(&self, keys: &BTreeSet<Key>, mods: bool, revision: u64) -> Result<Record, String> {
        let fields = keys
            .iter()
            .map(|key| Ok((key.clone(), self.reference(key).ok_or(STALE)?.to_string())))
            .collect::<Result<Vec<_>, String>>()?;
        let mods = if mods {
            Some(self.columns.first().and_then(|c| c.mods.clone()).ok_or(STALE)?)
        } else {
            None
        };
        let next = Record {
            version: 1,
            scope: self.scope.clone(),
            revision,
            fields,
            mods,
        };
        next.validate(&self.scope)?;
        Ok(next)
    }

    fn differences(&self, record: &Record, index: usize) -> Vec<String> {
        let mut out = Vec::new();
        for (key, wanted) in &record.fields {
            let actual = self.values.get(key).and_then(|cells| cells.get(index)).and_then(Option::as_deref);
            let shown = match actual {
                Some(value) if value == wanted => continue,
                Some("") => "Game default",
                Some(value) => value,
                None => "unavailable or ambiguous",
            };
            if let Some(s) = approved(key) {
                out.push(format!("{} [{}] {} = {shown} (standard {wanted})", s.file, s.section, s.key));
            }
        }
        if let Some(wanted) = &record.mods {
            match self.columns[index].mods.as_ref() {
                Some(actual) if actual == wanted => (),
                Some(actual) => out.push(format!("Mod order or mode differs. Next start uses {}", ordered(actual))),
                None => out.push("Mod order unavailable".into()),
            }
        }
        out
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    scope: String,
    revision: u64,
    fields: Vec<(Key, String)>,
    mods: Option<Vec<Choice>>,
}

impl Record {
    fn validate(&self, scope: &str) -> Result<(), String> {
        let mut keys = BTreeSet::new();
        if self.version != 1
            || self.revision == 0
            || scope.is_empty()
            || self.scope != scope
            || (self.fields.is_empty() && self.mods.is_none())
            || self.mods.as_ref().is_some_and(|v| !valid_mods(v))
            || self
                .fields
                .iter()
                .any(|(key, value)| !keys.insert(key) || scalar(key, value).as_ref() != Some(value))
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

fn path(scope: &str) -> PathBuf {
    crate::config::data_dir().join(format!("ClusterStandard-{scope}.json"))
}

fn load(path: &Path, scope: &str) -> Result<Option<Record>, String> {
    use std::io::{ErrorKind, Read};
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Unable to read the cluster standard.".into()),
    };
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| INVALID)?;
    if bytes.len() > LIMIT {
        return Err(INVALID.into());
    }
    let saved: Record = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    saved.validate(scope)?;
    Ok(Some(saved))
}

fn save(
    path: &Path,
    previous: Option<&Record>,
    next: Record,
    reviewed: &Sample,
    fresh: impl FnOnce() -> Result<Sample, String>,
) -> Result<Record, String> {
    let _guard = crate::engine::lock(&WRITING);
    next.validate(&reviewed.scope)?;
    let revision = previous.map_or(0, |r| r.revision).checked_add(1).ok_or(INVALID)?;
    if next.revision != revision || fresh()? != *reviewed || load(path, &reviewed.scope)?.as_ref() != previous {
        return Err(STALE.into());
    }
    let bytes = serde_json::to_vec(&next).map_err(|_| INVALID)?;
    if bytes.len() > LIMIT {
        return Err("The selection is too large. Choose fewer settings.".into());
    }
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|_| "Unable to create the Hub data directory.")?;
    }
    crate::config::atomic_write(path, &bytes).map_err(|_| "Unable to save the cluster standard.")?;
    Ok(next)
}

#[derive(Default)]
pub(super) struct State {
    sample: Option<Sample>,
    job: Option<Job<Result<Option<Record>, String>>>,
    saved: Option<Record>,
    error: Option<String>,
    selected: BTreeSet<Key>,
    mods: bool,
    filter: String,
    replace: bool,
}

pub(super) struct Pending {
    sample: Sample,
    previous: Option<Record>,
    next: Result<Record, String>,
}

impl State {
    /// The caller supplies a second authorized read on save. No server mutation is available here.
    pub(super) fn show(&mut self, ui: &mut Ui, sample: Sample, fresh: impl FnOnce() -> Result<Sample, String> + Send + 'static) {
        let mut pending = None;
        self.draw(ui, sample, &mut pending);
        if let Some(request) = pending {
            self.submit(ui.ctx(), request, fresh);
        }
    }

    pub(super) fn submit(
        &mut self,
        ctx: &egui::Context,
        request: Pending,
        fresh: impl FnOnce() -> Result<Sample, String> + Send + 'static,
    ) {
        let Pending { sample, previous, next } = request;
        self.job = Some(worker(ctx, move || {
            save(&path(&sample.scope), previous.as_ref(), next?, &sample, fresh).map(Some)
        }));
    }

    pub(super) fn draw(&mut self, ui: &mut Ui, sample: Sample, pending: &mut Option<Pending>) {
        if sample.scope.is_empty() {
            *self = Self::default();
            ui.colored_label(MUTED, "Choose a reference and maps in the same cluster to use a standard.");
            return;
        }
        if self.sample.as_ref() != Some(&sample) {
            let scope = sample.scope.clone();
            *self = Self {
                sample: Some(sample.clone()),
                job: Some(worker(ui.ctx(), move || load(&path(&scope), &scope))),
                ..Self::default()
            };
        }
        if let Some(answer) = finished(&mut self.job) {
            match answer.unwrap_or_else(|_| Err("The cluster standard operation stopped.".into())) {
                Ok(record) => {
                    self.saved = record;
                    self.replace = false;
                }
                Err(why) => self.error = Some(why),
            }
        }
        if self.job.is_some() {
            ui.label("Checking the cluster standard…");
            ui.ctx().request_repaint_after(super::WAIT);
            return;
        }
        if let Some(why) = &self.error {
            ui.colored_label(BAD, why);
            if ui.button("Reload standard").clicked() {
                *self = Self::default();
                return;
            }
            // The ticks stay: they are also what is published to the host, which a broken file here doesn't stop.
        }
        ui.colored_label(
            MUTED,
            "Saved in Hub data on this computer for this cluster. No server files change.",
        );
        if let Some(record) = &self.saved {
            ui.strong(format!("Revision {} with {} settings", record.revision, record.fields.len()));
            compared(ui, &sample, record);
        }
        ui.label(format!("Choose next-start values from {}", sample.columns[0].name));
        ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter approved settings"));
        let filter = self.filter.trim().to_lowercase();
        egui::ScrollArea::vertical()
            .id_salt("standard-fields")
            .max_height(162.)
            .show(ui, |ui| {
                for key in sample.values.keys() {
                    let Some(value) = sample.reference(key) else { continue };
                    let Some(setting) = approved(key) else { continue };
                    let label = format!("{} = {value}   {} [{}]", setting.key, setting.file, setting.section);
                    if !label.to_lowercase().contains(&filter) {
                        continue;
                    }
                    let mut on = self.selected.contains(key);
                    if tick(ui, &mut on, label).changed() {
                        if on {
                            self.selected.insert(key.clone());
                        } else {
                            self.selected.remove(key);
                        }
                        self.replace = false;
                    }
                }
            });
        if let Some(mods) = &sample.columns[0].mods {
            if tick(ui, &mut self.mods, "Include the ordered next-start mod list and passive/dev modes").changed() {
                self.replace = false;
            }
            if self.mods {
                ui.label(ordered(mods));
            }
        }
        let count = self.selected.len();
        ui.label(format!("{count} settings selected"));
        if self.saved.is_some() {
            tick(ui, &mut self.replace, "Replace the whole standard with this selection");
        }
        let ready = self.error.is_none() && (count > 0 || self.mods) && (self.saved.is_none() || self.replace);
        if ui.add_enabled(ready, egui::Button::new("Save as cluster standard")).clicked() {
            let previous = self.saved.clone();
            let revision = previous.as_ref().map_or(0, |r| r.revision).saturating_add(1);
            let next = sample.selection(&self.selected, self.mods, revision);
            *pending = Some(Pending { sample, previous, next });
        }
    }

    /// The ticked reference values as a standard to share with the host's other operators, if any are ticked.
    pub(super) fn offer(&self) -> Option<Offer> {
        let record = self.sample.as_ref()?.selection(&self.selected, self.mods, 1).ok()?;
        let mut parts: Vec<String> = record
            .fields
            .iter()
            .filter_map(|(key, value)| Some(format!("{} = {value}", approved(key)?.key)))
            .collect();
        if let Some(mods) = &record.mods {
            parts.push(format!("mods {}", ordered(mods)));
        }
        Some(Offer {
            button: "Publish the ticked values as the shared standard".into(),
            detail: format!(
                "Replace the shared standard, and clear its shared differences, with: {}.",
                parts.join(", ")
            ),
            action: "publish",
            data: json!({"fields": record.fields, "mods": record.mods}),
            held: None,
        })
    }
}

/// A standard's values, and how each compared server differs from them.
fn compared(ui: &mut Ui, sample: &Sample, record: &Record) {
    if !record.fields.is_empty() {
        ui.collapsing("Saved settings", |ui| {
            for (key, value) in &record.fields {
                if let Some(s) = approved(key) {
                    ui.label(format!("{} [{}] {} = {value}", s.file, s.section, s.key));
                }
            }
        });
    }
    if let Some(mods) = &record.mods {
        ui.label(format!("Standard mod order: {}", ordered(mods)));
    }
    for (i, col) in sample.columns.iter().enumerate() {
        let differences = sample.differences(record, i);
        if differences.is_empty() {
            ui.colored_label(GOOD, format!("{} matches", col.name));
        } else {
            ui.push_id(&col.id, |ui| {
                ui.collapsing(format!("{} ({} to review)", col.name, differences.len()), |ui| {
                    for line in differences {
                        ui.label(line);
                    }
                })
            });
        }
    }
}

/// One change to the host's shared review, exactly as it is sent. It is made from a `Sample`, or is an exception
/// the host itself holds and `stored` could show, so it has catalogue scalars and mod ids and never file text.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Offer {
    button: String,
    detail: String,
    action: &'static str,
    data: Value,
    /// The line for an exception the host holds, shown where nothing can be changed.
    held: Option<String>,
}

impl Offer {
    /// The reviewed part of the request. The connection adds the host and a request id.
    fn body(&self, revision: &str) -> Value {
        let mut body = json!({"baseRevision": revision, "action": self.action});
        body[if self.action == "publish" { "standard" } else { "exception" }] = self.data.clone();
        body
    }
}

/// An exception the host holds, if this version can show it: its two servers and its words. It must be exactly the
/// shape the host saves, with catalogue scalars or mod ids, as it is shown and sent back as it is.
fn stored(e: &Value, setting: bool) -> Option<(&str, &str, String)> {
    let (reference, target) = (e["reference"].as_str()?, e["target"].as_str()?);
    let values = e["values"].as_array().filter(|v| v.len() == 2)?;
    let what = if setting {
        let key: Key = serde_json::from_value(e["key"].clone()).ok()?;
        let name = approved(&key)?.key;
        fn one<'a>(key: &Key, v: &'a Value) -> Option<&'a str> {
            match v.as_array()?.as_slice() {
                [v] => v.as_str().filter(|v| scalar(key, v).as_deref() == Some(*v)),
                _ => None,
            }
        }
        format!("{name}: {} to {}", one(&key, &values[0])?, one(&key, &values[1])?)
    } else {
        let list = |v: &Value| serde_json::from_value::<Vec<Choice>>(v.clone()).ok().filter(|l| valid_mods(l));
        format!("Mod order: {} to {}", ordered(&list(&values[0])?), ordered(&list(&values[1])?))
    };
    (e.as_object()?.len() == if setting { 4 } else { 3 }).then_some((reference, target, what))
}

/// Whether two exceptions are for the same servers in the same order, and the same setting.
fn same_pair(a: &Value, b: &Value) -> bool {
    ["reference", "target", "key"].iter().all(|k| a[*k] == b[*k])
}

impl Sample {
    fn named(&self, id: &str) -> &str {
        self.columns
            .iter()
            .find(|c| c.id == id)
            .map_or("another server", |c| c.name.as_str())
    }

    /// Every difference from the reference that can be shared: whether it is a setting, the exception as the host
    /// takes it and as it would be held had the target been the reference, and its words. The host reproduces both
    /// values itself, so one that is unset, repeated or outside the catalogue on either server is never offered.
    fn current(&self) -> Vec<(bool, [Value; 2], String)> {
        let mut out = Vec::new();
        let Some(reference) = self.columns.first() else { return out };
        for (at, target) in self.columns.iter().enumerate().skip(1) {
            let both = |key: Option<&Key>, a: Value, b: Value| {
                let mut both = [
                    json!({"reference": reference.id, "target": target.id, "values": [a, b]}),
                    json!({"reference": target.id, "target": reference.id, "values": [b, a]}),
                ];
                if let Some(key) = key {
                    both.iter_mut().for_each(|e| e["key"] = json!(key));
                }
                both
            };
            for (key, cells) in &self.values {
                let cell = |i: usize| cells.get(i)?.as_deref().filter(|v| !v.is_empty());
                let (Some(a), Some(b), Some(setting)) = (cell(0), cell(at), approved(key)) else {
                    continue;
                };
                if a != b {
                    let what = format!("{} on {}: {a} to {b}", setting.key, target.name);
                    out.push((true, both(Some(key), json!([a]), json!([b])), what));
                }
            }
            if let (Some(a), Some(b)) = (&reference.mods, &target.mods) {
                if a != b {
                    let what = format!("Mod order on {}: {} to {}", target.name, ordered(a), ordered(b));
                    out.push((false, both(None, json!(a), json!(b)), what));
                }
            }
        }
        out
    }

    /// Everything that can be asked of the host. First each exception it holds, forgotten exactly as it is held,
    /// whichever server was its reference and whatever the values are now. Then each difference it holds nothing for.
    fn offers(&self, remote: &Remote) -> Vec<Offer> {
        let current = self.current();
        let mut out = Vec::new();
        for (setting, list) in [(true, &remote.settings), (false, &remote.mods)] {
            for e in list {
                let Some((reference, target, what)) = stored(e, setting) else {
                    continue;
                };
                let open = current.iter().any(|(_, both, _)| both.contains(e));
                let rest = format!("between {} and {}, {what}", self.named(reference), self.named(target));
                // Only a pair compared here, one of them the reference, is known to have other values now.
                let here = |id: &str| self.columns.iter().position(|c| c.id == id);
                let (verb, note) = match (open, here(reference).zip(here(target))) {
                    (true, _) => ("Reopen", ""),
                    (_, Some((a, b))) if a == 0 || b == 0 => ("Forget earlier", " for earlier values"),
                    _ => ("Forget", " for servers not compared here"),
                };
                let button = format!("{verb} shared difference {rest}");
                out.push(Offer {
                    detail: format!("{button}."),
                    button,
                    action: if setting { "forgetSetting" } else { "forgetMods" },
                    data: e.clone(),
                    held: Some(format!("Accepted{note} {rest}")),
                });
            }
        }
        for (setting, [data, reverse], what) in current {
            let list = if setting { &remote.settings } else { &remote.mods };
            // The host replaces what it holds for this pair in this order only. Held the other way round it would
            // be kept beside a new one, so that one is forgotten first.
            if list.iter().any(|e| *e == data || same_pair(e, &reverse)) {
                continue;
            }
            let older = list.iter().any(|e| same_pair(e, &data));
            let button = format!(
                "Share accepted difference{}, {what}",
                if older { " with the current values" } else { "" }
            );
            out.push(Offer {
                detail: format!("{button}."),
                button,
                action: if setting { "acceptSetting" } else { "acceptMods" },
                data,
                held: None,
            });
        }
        out
    }
}

/// The host's shared review of this cluster, as last read.
struct Remote {
    revision: String,
    version: u64,
    writable: bool,
    /// None when nothing is published. An error is one this version can't check, so it isn't shown.
    standard: Option<Result<Record, ()>>,
    settings: Vec<Value>,
    mods: Vec<Value>,
}

impl Remote {
    fn parse(body: &Value, sample: &Sample, host: &str) -> Result<Self, String> {
        let reference = sample.columns.first().map_or("", |c| c.id.as_str());
        if host.is_empty() || body["hostId"] != host || body["profileId"] != reference {
            return Err("The host answered for a different server. Review again.".into());
        }
        let revision = body["revision"]
            .as_str()
            .filter(|r| r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit()));
        let (Some(revision), Some(version)) = (revision, body["version"].as_u64()) else {
            return Err("The host sent an incomplete shared review. Review again.".into());
        };
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            fields: Vec<(Key, String)>,
            mods: Option<Vec<Choice>>,
        }
        let standard = (!body["standard"].is_null()).then(|| -> Result<Record, ()> {
            let Wire { fields, mods } = serde_json::from_value(body["standard"].clone()).map_err(|_| ())?;
            let record = Record {
                version: 1,
                scope: sample.scope.clone(),
                revision: version.max(1),
                fields,
                mods,
            };
            record.validate(&sample.scope).map_err(|_| ())?;
            Ok(record)
        });
        // The host's own list of the servers that share this cluster's files. An older host sends none.
        if let Some(members) = body.get("members").filter(|m| !m.is_null()) {
            let members: Vec<&str> = members
                .as_array()
                .and_then(|m| m.iter().map(Value::as_str).collect())
                .ok_or("The host sent an incomplete shared review. Review again.")?;
            if sample.columns.iter().any(|c| !members.contains(&c.id.as_str())) {
                return Err("A compared server isn't in this cluster on the host. Compare only its servers to share.".into());
            }
        }
        let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
        Ok(Self {
            revision: revision.to_owned(),
            version,
            writable: body["writable"] == true,
            standard,
            settings: list("settingExceptions"),
            mods: list("modExceptions"),
        })
    }

    /// Whether it holds what `offer` asked for.
    fn holds(&self, offer: &Offer) -> bool {
        match offer.action {
            "publish" => {
                matches!(&self.standard, Some(Ok(r)) if json!({"fields": r.fields, "mods": r.mods}) == offer.data)
            }
            "acceptSetting" => self.settings.contains(&offer.data),
            "acceptMods" => self.mods.contains(&offer.data),
            _ => !self.settings.iter().chain(&self.mods).any(|e| *e == offer.data),
        }
    }
}

/// What a click in the shared review asks of the host.
pub(super) enum Ask {
    Read,
    /// `baseRevision`, `action` and the reviewed `standard` or `exception`.
    Save(Value),
}

/// The host's shared review as this window has it. Nothing is read or sent before a click, and everything read is
/// dropped as soon as the comparison it was read beside changes.
#[derive(Default)]
pub(super) struct Shared {
    sample: Option<Sample>,
    answer: Option<Result<Value, String>>,
    record: Option<Result<Remote, String>>,
    confirm: Option<Offer>,
    /// The version a save was sent against, and what it asked. Only the read after it says whether it was recorded.
    sent: Option<(u64, Offer)>,
    note: Option<(bool, String)>,
    again: bool,
}

impl Shared {
    pub(super) fn read(&mut self, answer: Result<Value, String>) {
        self.answer = Some(answer);
    }

    /// A save was answered, or never sent. It is not sent again: the host is read once more instead.
    pub(super) fn saved(&mut self, answer: Result<Value, String>) {
        // No answer is not a refusal, so the read that follows says what the host holds.
        self.note = answer
            .err()
            .map(|why| (false, format!("The host didn't confirm the change. {why}")));
        self.again = true;
        self.cancel();
    }

    /// Forgets what was read and what awaited confirmation, so both need a new click.
    pub(super) fn cancel(&mut self) {
        (self.answer, self.record, self.confirm) = (None, None, None);
    }

    fn take(&mut self, answer: Result<Value, String>, sample: &Sample, host: &str) {
        let record = answer.and_then(|body| Remote::parse(&body, sample, host));
        let failed = self.note.take().map(|(_, why)| format!("{why} ")).unwrap_or_default();
        if let Some((base, offer)) = self.sent.take() {
            self.note = Some(match &record {
                Ok(r) if failed.is_empty() && base.checked_add(1) == Some(r.version) => {
                    (true, format!("Shared version {} saved.", r.version))
                }
                // A later version alone could be another operator's change, so what the host now holds decides.
                Ok(r) if r.version > base && r.holds(&offer) => {
                    let lead = if failed.is_empty() {
                        "Saved."
                    } else {
                        "The host didn't answer, but the change is held."
                    };
                    (true, format!("{lead} The shared review is now at version {}.", r.version))
                }
                Ok(r) if r.version == base => (false, format!("{failed}The shared review was not changed.")),
                Ok(r) => (
                    false,
                    format!(
                        "{failed}The shared review is now at version {}. Check it before sharing again.",
                        r.version
                    ),
                ),
                Err(_) => (
                    false,
                    format!("{failed}The result could not be confirmed. Review again before sharing again."),
                ),
            });
        }
        self.record = Some(record);
        self.confirm = None;
    }

    /// `publish` is the private selection above, `waiting` a read or save without its answer, and `hold` why nothing
    /// can be shared now.
    pub(super) fn draw(
        &mut self,
        ui: &mut Ui,
        sample: &Sample,
        host: &str,
        publish: Option<Offer>,
        waiting: bool,
        hold: Option<&str>,
    ) -> Option<Ask> {
        if sample.scope.is_empty() {
            self.cancel();
            return None;
        }
        if self.sample.as_ref() != Some(sample) {
            self.cancel();
            self.sample = Some(sample.clone());
        }
        ui.separator();
        ui.strong("Shared with other operators");
        if let Some((good, text)) = &self.note {
            ui.colored_label(if *good { GOOD } else { BAD }, text);
        }
        if waiting {
            busy_line(ui, "Waiting for the host…");
            return None;
        }
        if std::mem::take(&mut self.again) {
            return Some(Ask::Read);
        }
        if let Some(answer) = self.answer.take() {
            self.take(answer, sample, host);
        }
        let remote = match &self.record {
            None => {
                ui.colored_label(
                    MUTED,
                    "Private until you share it. The host's shared review is only read when you ask.",
                );
                return ui.button("Review shared cluster standard").clicked().then_some(Ask::Read);
            }
            Some(Err(why)) => {
                ui.colored_label(BAD, why);
                return ui.button("Review again").clicked().then_some(Ask::Read);
            }
            Some(Ok(remote)) => remote,
        };
        ui.label(format!("Shared version {}", remote.version));
        match &remote.standard {
            None => drop(ui.colored_label(MUTED, "No shared standard for this cluster.")),
            Some(Err(())) => drop(ui.colored_label(BAD, "The host's shared standard holds values this version doesn't show.")),
            Some(Ok(record)) => drop(ui.push_id("shared-standard", |ui| compared(ui, sample, record))),
        }
        let offers = sample.offers(remote);
        let other = remote.settings.len() + remote.mods.len() - offers.iter().filter(|o| o.held.is_some()).count();
        if other > 0 {
            let text = format!("{other} shared differences can't be shown by this version. Publishing a standard clears them.");
            ui.colored_label(MUTED, text);
        }
        let ask = ui.button("Read again").clicked().then_some(Ask::Read);
        let hold = if remote.writable {
            hold
        } else {
            Some("Read only. Sharing needs control of every server in this cluster.")
        };
        if let Some(why) = hold {
            self.confirm = None;
            // What is accepted is still read by those who can't change it.
            egui::ScrollArea::vertical().id_salt("shared-held").max_height(140.).show(ui, |ui| {
                for line in offers.iter().filter_map(|o| o.held.as_deref()) {
                    ui.label(line);
                }
            });
            ui.colored_label(MUTED, why);
            return ask;
        }
        // A selection changed since it was proposed is no longer what the confirmation describes.
        if self
            .confirm
            .as_ref()
            .is_some_and(|o| o.action == "publish" && Some(o) != publish.as_ref())
        {
            self.confirm = None;
        }
        if let Some(offer) = self.confirm.clone() {
            ui.label(format!(
                "{} This changes the shared review for other operators. No settings are written.",
                offer.detail
            ));
            let (mut cancel, mut go) = (false, false);
            ui.horizontal(|ui| {
                cancel = ui.button("Cancel").clicked();
                go = ui.button("Confirm sharing").clicked();
            });
            if !go && !cancel {
                return ask;
            }
            self.confirm = None;
            if !go {
                return ask;
            }
            let body = offer.body(&remote.revision);
            self.sent = Some((remote.version, offer));
            return Some(Ask::Save(body));
        }
        let mut chosen = None;
        match publish {
            Some(offer) if ui.button(offer.button.as_str()).clicked() => chosen = Some(offer),
            Some(_) => {}
            None => drop(ui.colored_label(MUTED, "Tick reference values or the mod list above to publish them.")),
        }
        egui::ScrollArea::vertical()
            .id_salt("shared-differences")
            .max_height(140.)
            .show(ui, |ui| {
                for offer in offers {
                    if ui.button(offer.button.as_str()).clicked() {
                        chosen = Some(offer);
                    }
                }
            });
        if chosen.is_some() {
            self.confirm = chosen;
        }
        ask
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{draw_headless, TALL};

    fn key(name: &str) -> Key {
        Key {
            file: 1,
            section: "serversettings".into(),
            name: name.to_lowercase(),
        }
    }

    fn sample(host: Option<&str>, cluster: &str, value: &str) -> Sample {
        let a = NextMod {
            id: 11,
            passive: false,
            dev: false,
        };
        let b = NextMod {
            id: 22,
            passive: true,
            dev: true,
        };
        let left = [a, b];
        let right = [b, a];
        let single = |v: &str| {
            Some(Found {
                next: vec![v.into()],
                ..Found::default()
            })
        };
        let duplicate = Some(Found {
            next: vec!["1".into(), "2".into()],
            ..Found::default()
        });
        let rows = [
            (key("XPMultiplier"), [single(value), single("2.0")]),
            (key("ServerAdminPassword"), [single("1234"), single("5678")]),
            (key("CustomUnknown"), [single("7"), single("8")]),
            (key("HarvestAmountMultiplier"), [duplicate, single("1")]),
            (key("TamingSpeedMultiplier"), [single("private-note"), single("2")]),
        ];
        Sample::new(
            host,
            cluster,
            [
                ("one", "Private name", Some(left.as_slice())),
                ("two", "Other", Some(right.as_slice())),
            ]
            .into_iter(),
            rows.iter().map(|(key, cells)| (key, cells.as_slice())),
        )
    }

    #[test]
    fn only_selected_safe_fields_and_opted_in_order_are_kept() {
        let view = sample(None, "internal-cluster", "2");
        let xp = key("XPMultiplier");
        assert!(view.selection(&BTreeSet::new(), false, 1).is_err());
        for name in [
            "ServerAdminPassword",
            "CustomUnknown",
            "HarvestAmountMultiplier",
            "TamingSpeedMultiplier",
        ] {
            assert!(view.selection(&BTreeSet::from([key(name)]), false, 1).is_err());
        }
        let fields = BTreeSet::from([xp]);
        let record = view.selection(&fields, false, 1).unwrap();
        assert!(record.mods.is_none() && view.differences(&record, 1).is_empty());
        let with_mods = view.selection(&fields, true, 1).unwrap();
        assert!(view.differences(&with_mods, 0).is_empty());
        assert_eq!(view.differences(&with_mods, 1).len(), 1);
        let text = serde_json::to_string(&with_mods).unwrap();
        for hidden in [
            "internal-cluster",
            "Private name",
            "private-note",
            "\"1234\"",
            "CustomUnknown",
            "ServerAdminPassword",
        ] {
            assert!(!text.contains(hidden));
        }
        let changed = sample(None, "internal-cluster", "3");
        assert_eq!(changed.differences(&with_mods, 0).len(), 1);
    }

    #[test]
    fn stale_reference_revision_and_invalid_record_leave_last_standard_untouched() {
        let root = crate::paths::own_dir("compare-standard-stale");
        let file = root.join("standard.json");
        let view = sample(None, "one", "2");
        assert_ne!(view.scope, sample(Some("remote"), "one", "2").scope);
        assert_ne!(view.scope, sample(None, "two", "2").scope);
        let fields = BTreeSet::from([key("XPMultiplier")]);
        let first = view.selection(&fields, false, 1).unwrap();
        let next = view.selection(&fields, true, 2).unwrap();
        assert!(save(&file, None, first.clone(), &view, || Ok(sample(None, "one", "3"))).is_err());
        assert!(!file.exists());
        save(&file, None, first.clone(), &view, || Ok(view.clone())).unwrap();
        assert!(load(&file, "another-cluster").is_err());
        save(&file, Some(&first), next.clone(), &view, || Ok(view.clone())).unwrap();
        assert!(save(&file, Some(&first), next.clone(), &view, || Ok(view.clone())).is_err());
        assert_eq!(load(&file, &view.scope).unwrap(), Some(next));
        std::fs::write(&file, b"broken").unwrap();
        assert!(save(&file, None, first, &view, || Ok(view.clone())).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"broken");
    }

    /// The host's answer for the reference of `sample`, with `extra` over it.
    fn remote(extra: Value) -> Value {
        let mut body = json!({"hostId": "host", "profileId": "one", "revision": "a".repeat(64), "version": 4,
            "writable": true, "standard": null, "settingExceptions": [], "modExceptions": []});
        for (name, value) in extra.as_object().unwrap() {
            body[name.as_str()] = value.clone();
        }
        body
    }

    fn xp() -> Value {
        json!({"file": 1, "section": "serversettings", "name": "xpmultiplier"})
    }

    #[test]
    fn shared_requests_hold_only_reviewed_catalogue_values_of_the_exact_pair() {
        let view = sample(Some("host"), "home", "3");
        let state = State {
            sample: Some(view.clone()),
            selected: BTreeSet::from([key("XPMultiplier")]),
            ..State::default()
        };
        let publish = state.offer().unwrap();
        assert_eq!(
            publish.body("r"),
            json!({"baseRevision": "r", "action": "publish", "standard": {"fields": [[xp(), "3"]], "mods": null}})
        );
        let nothing = State {
            sample: Some(view.clone()),
            ..State::default()
        };
        assert!(nothing.offer().is_none());
        let setting = json!({"reference": "one", "target": "two", "key": xp(), "values": [["3"], ["2"]]});
        let (a, b) = (
            json!({"id": 11, "passive": false, "dev": false}),
            json!({"id": 22, "passive": true, "dev": true}),
        );
        let order = json!({"reference": "one", "target": "two", "values": [[a, b], [b, a]]});
        let offers = view.offers(&Remote::parse(&remote(json!({})), &view, "host").unwrap());
        let sent: Vec<_> = offers.iter().map(|o| (o.action, o.data.clone())).collect();
        assert_eq!(sent, [("acceptSetting", setting.clone()), ("acceptMods", order.clone())]);
        assert_eq!(
            offers[0].body("r"),
            json!({"baseRevision": "r", "action": "acceptSetting", "exception": setting})
        );
        let text = serde_json::to_string(&(sent, &publish.data)).unwrap();
        for hidden in [
            "Private name",
            "private-note",
            "1234",
            "customunknown",
            "serveradminpassword",
            "home",
        ] {
            assert!(!text.contains(hidden));
        }
        // Exactly this pair and these values reopen. Earlier values are shared again, as the host replaces them.
        let shared = remote(json!({"settingExceptions": [setting], "modExceptions": [order]}));
        let actions = |view: &Sample| {
            let remote = Remote::parse(&shared, view, "host").unwrap();
            view.offers(&remote).iter().map(|o| o.action).collect::<Vec<_>>()
        };
        assert_eq!(actions(&view), ["forgetSetting", "forgetMods"]);
        // What is held for earlier values can be forgotten on its own, as well as replaced or left behind.
        assert_eq!(
            actions(&sample(Some("host"), "home", "4")),
            ["forgetSetting", "forgetMods", "acceptSetting"]
        );
        assert_eq!(actions(&sample(Some("host"), "home", "2")), ["forgetSetting", "forgetMods"]);
    }

    #[test]
    fn held_exceptions_are_listed_and_forgotten_exactly_as_held_whichever_server_was_the_reference() {
        let view = sample(Some("host"), "home", "3");
        let offers = |held: &[&Value]| view.offers(&Remote::parse(&remote(json!({"settingExceptions": held})), &view, "host").unwrap());
        let settings = |offers: &[Offer]| -> Vec<(&'static str, Value)> {
            let about = offers.iter().filter(|o| o.action.ends_with("Setting"));
            about.map(|o| (o.action, o.data.clone())).collect()
        };
        // Held from the other server's side with today's values: reopened as it is held, never accepted beside it.
        let reverse = json!({"reference": "two", "target": "one", "key": xp(), "values": [["2"], ["3"]]});
        let now = offers(&[&reverse]);
        assert_eq!(settings(&now), [("forgetSetting", reverse.clone())]);
        assert!(now[0].button.starts_with("Reopen") && now[0].held.as_deref().is_some_and(|line| line.starts_with("Accepted between")));

        let drifted = json!({"reference": "two", "target": "one", "key": xp(), "values": [["2"], ["5"]]});
        let gone = json!({"reference": "one", "target": "three", "key": xp(), "values": [["3"], ["9"]]});
        let password = json!({"file": 1, "section": "serversettings", "name": "serveradminpassword"});
        let hidden = json!({"reference": "one", "target": "two", "key": password, "values": [["a"], ["b"]]});
        let text = json!({"reference": "one", "target": "three", "key": xp(), "values": [["a note"], ["9"]]});
        let now = offers(&[&drifted, &gone, &hidden, &text]);
        assert_eq!(settings(&now), [("forgetSetting", drifted), ("forgetSetting", gone)]);
        let lines: Vec<&str> = now.iter().filter_map(|o| o.held.as_deref()).collect();
        assert!(lines[0].contains("between Other and Private name") && lines[0].ends_with(": 2 to 5"));
        assert!(lines[0].starts_with("Accepted for earlier values"));
        assert!(lines[1].starts_with("Accepted for servers not compared here") && lines[1].contains("another server"));
        assert!(now[1].button.starts_with("Forget shared difference"));
        let shown: String = now.iter().map(|o| format!("{} {:?}", o.detail, o.held)).collect();
        for unseen in ["three", "serveradminpassword", "a note"] {
            assert!(!shown.contains(unseen));
        }

        // An operator who can't change the shared review still reads what is accepted in it.
        let ctx = egui::Context::default();
        let mut shared = Shared::default();
        drawn(&ctx, &mut shared, &view, false, None);
        shared.read(Ok(remote(json!({"writable": false, "settingExceptions": [reverse]}))));
        for locked in [None, Some("Unlock to change this")] {
            let seen = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                drop(shared.draw(ui, &view, "host", None, false, locked))
            });
            assert!(seen.text.contains("Accepted between"), "{}", seen.text);
        }
    }

    #[test]
    fn a_broken_local_standard_still_shows_the_values_to_tick_and_publish() {
        let ctx = egui::Context::default();
        let view = sample(None, "home", "3");
        let mut state = State {
            sample: Some(view.clone()),
            error: Some(INVALID.into()),
            ..State::default()
        };
        let mut pending = None;
        let seen = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| state.draw(ui, view.clone(), &mut pending));
        assert!(
            seen.text.contains("Reload standard") && seen.text.contains("0 settings selected"),
            "{}",
            seen.text
        );
        assert!(pending.is_none() && state.error.is_some());
    }

    #[test]
    fn a_comparison_outside_the_hosts_own_cluster_members_is_not_shared() {
        let view = sample(Some("host"), "home", "3");
        let read = |members: Value| Remote::parse(&remote(json!({"members": members})), &view, "host");
        assert!(read(json!(["one", "two", "three"])).is_ok());
        assert!(read(Value::Null).is_ok(), "an older host names none");
        for bad in [json!(["one"]), json!([]), json!(["one", 2]), json!("one two")] {
            assert!(read(bad).is_err());
        }
    }

    #[test]
    fn a_shared_answer_for_another_host_or_server_or_with_unlisted_values_is_not_used() {
        let view = sample(Some("host"), "home", "3");
        assert!(Remote::parse(&remote(json!({})), &view, "other").is_err());
        assert!(Remote::parse(&remote(json!({})), &view, "").is_err());
        for bad in [
            json!({"profileId": "two"}),
            json!({"hostId": null}),
            json!({"revision": "short"}),
            json!({"version": "4"}),
        ] {
            assert!(Remote::parse(&remote(bad), &view, "host").is_err());
        }
        let read = |standard: Value| Remote::parse(&remote(json!({"standard": standard})), &view, "host").unwrap();
        let good = read(json!({"fields": [[xp(), "2"]], "mods": null}));
        let Some(Ok(record)) = &good.standard else { panic!("the standard") };
        assert_eq!(view.differences(record, 0).len(), 1);
        assert!(view.differences(record, 1).is_empty());
        let password = json!({"file": 1, "section": "serversettings", "name": "serveradminpassword"});
        for bad in [
            json!({"fields": [[password, "pw"]], "mods": null}),
            json!({"fields": [[xp(), "a note"]], "mods": null}),
            json!({"fields": [[xp(), "2"]], "mods": null, "text": "x"}),
            json!({"fields": [], "mods": [{"id": 0, "passive": false, "dev": false}]}),
        ] {
            assert!(matches!(read(bad).standard, Some(Err(()))));
        }
    }

    fn drawn(ctx: &egui::Context, shared: &mut Shared, view: &Sample, waiting: bool, hold: Option<&str>) -> Option<Ask> {
        let mut asked = None;
        draw_headless(ctx, TALL, Vec::new(), &mut |ui| {
            let now = shared.draw(ui, view, "host", None, waiting, hold);
            asked = asked.take().or(now);
        });
        asked
    }

    #[test]
    fn a_changed_comparison_drops_the_shared_review_and_a_save_is_read_back_not_resent() {
        let ctx = egui::Context::default();
        let view = sample(Some("host"), "home", "3");
        let mut shared = Shared::default();
        assert!(
            drawn(&ctx, &mut shared, &view, false, None).is_none(),
            "nothing is asked before a click"
        );
        shared.read(Ok(remote(json!({}))));
        assert!(drawn(&ctx, &mut shared, &view, false, None).is_none());
        let offer = match &shared.record {
            Some(Ok(remote)) => view.offers(remote).remove(0),
            _ => panic!("the review"),
        };
        shared.confirm = Some(offer.clone());
        drawn(&ctx, &mut shared, &view, false, Some("Unlock to change this"));
        assert!(
            shared.confirm.is_none() && shared.record.is_some(),
            "a hold drops the confirmation only"
        );
        shared.confirm = Some(offer.clone());
        let changed = sample(Some("host"), "home", "4");
        assert!(drawn(&ctx, &mut shared, &changed, false, None).is_none());
        assert!(shared.record.is_none() && shared.confirm.is_none());

        // Unanswered, a save counts only once the host is read holding it at a later version.
        let lost = || Err("No answer".to_owned());
        let held = json!([offer.data]);
        for (answer, back, good) in [
            (Ok(json!({})), json!({"version": 5}), true),
            (Ok(json!({})), json!({"version": 4}), false),
            (lost(), json!({"version": 5}), false),
            (lost(), json!({"version": 6, "settingExceptions": held}), true),
            (lost(), json!({"version": 4, "settingExceptions": held}), false),
            (Ok(json!({})), json!({"version": 6, "settingExceptions": held}), true),
            (Ok(json!({})), json!({"version": 6}), false),
        ] {
            shared.sent = Some((4, offer.clone()));
            shared.saved(answer);
            assert!(drawn(&ctx, &mut shared, &changed, true, None).is_none(), "waits for the save");
            assert!(matches!(drawn(&ctx, &mut shared, &changed, false, None), Some(Ask::Read)));
            assert!(drawn(&ctx, &mut shared, &changed, false, None).is_none(), "read back once");
            shared.read(Ok(remote(back)));
            assert!(drawn(&ctx, &mut shared, &changed, false, None).is_none());
            assert_eq!(shared.note.as_ref().map(|note| note.0), Some(good));
        }
    }
}
