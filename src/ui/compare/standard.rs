//! Only catalogue scalars and explicitly selected launch-order IDs cross the persistence boundary.
//! Neither server identity nor arbitrary file text belongs in a standard.
use super::{finished, model::NextMod, worker, Found, Job, Key, FILES};
use crate::catalog::{self, Kind, Setting};
use crate::ui::theme::{tick, BAD, GOOD, MUTED};
use eframe::egui::{self, Ui};
use serde::{Deserialize, Serialize};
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
                Some("") => "not set",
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
            }
            return;
        }
        ui.colored_label(
            MUTED,
            "Saved in Hub data on this computer for this cluster. No server files change.",
        );
        if let Some(record) = &self.saved {
            ui.strong(format!("Revision {} with {} settings", record.revision, record.fields.len()));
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
        let ready = (count > 0 || self.mods) && (self.saved.is_none() || self.replace);
        if ui.add_enabled(ready, egui::Button::new("Save as cluster standard")).clicked() {
            let previous = self.saved.clone();
            let revision = previous.as_ref().map_or(0, |r| r.revision).saturating_add(1);
            let next = sample.selection(&self.selected, self.mods, revision);
            *pending = Some(Pending { sample, previous, next });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
