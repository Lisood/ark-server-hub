//! Private defaults comparison. Never align list elements by position or match a
//! shortened display label. A missing baseline must not be interpreted as an empty document.
use super::document::{Index, Kind};
use super::editor::private;
use super::*;
use std::path::Path;

#[derive(Default)]
pub(super) struct Compare {
    job: Option<Job<Report>>,
    report: Option<Result<Report, String>>,
    file: String,
    selected: usize,
    shown: Option<usize>,
}

struct Report {
    merge: Option<Result<MergePreview, String>>,
    baseline: bool,
    updating: bool,
    rows: Vec<Row>,
}

struct MergePreview {
    choice: plugins::MergeChoice,
    applied: Vec<String>,
    conflicts: Vec<String>,
}

#[derive(Debug)]
struct Row {
    path: String,
    values: [Option<String>; 3],
    private: bool,
    advice: &'static str,
}

type Value<'a> = Option<(Kind, &'a str)>;
type Entries<'a> = BTreeMap<String, [Value<'a>; 3]>;

fn segment(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn collect<'a>(text: &'a str, json: bool, map: &mut Entries<'a>, column: usize) -> Result<(), String> {
    let idx = Index::parse(text, json)?;
    let too_large = || "Too many fields or a key path is too long to compare safely. Check the original files.".to_owned();
    if idx.plain {
        return Err(too_large());
    }
    if !json {
        let mut section = String::new();
        let mut counts = BTreeMap::<String, usize>::new();
        for line in text.lines() {
            let row = line.trim();
            if row.starts_with('[') && row.ends_with(']') {
                if row.len() > 512 {
                    return Err(too_large());
                }
                section = segment(row);
            } else if !row.starts_with([';', '#']) {
                if let Some((key, value)) = row.split_once('=') {
                    if key.len() > 512 {
                        return Err(too_large());
                    }
                    let path = format!("{section}/{}", segment(key.trim()));
                    let n = counts.entry(path.clone()).or_default();
                    *n += 1;
                    map.entry(format!("{path} / occurrence {n}")).or_default()[column] = Some((Kind::Ini, value.trim()));
                }
            }
        }
        return Ok(());
    }
    let mut stack = vec![(0, String::from("Root"))];
    while let Some((i, path)) = stack.pop() {
        let field = &idx.fields[i];
        let raw = &text[field.span.clone()];
        if field.kind == Kind::Object {
            // Track empty and newly created containers without comparing whitespace or key order.
            map.entry(path.clone()).or_default()[column] = Some((Kind::Object, "{}"));
            for &child in &field.children {
                let f = &idx.fields[child];
                let key = text[f.start..f.span.start].trim_end().trim_end_matches(':').trim();
                let decoded = serde_json::from_str::<String>(key).map_err(|_| "Could not identify a JSON property.")?;
                let next = format!("{path}/{}", segment(&decoded));
                if next.len() > 512 {
                    return Err(too_large());
                }
                stack.push((child, next));
            }
        } else {
            map.entry(path).or_default()[column] = Some((field.kind, raw));
        }
    }
    Ok(())
}

fn advice([old, local, new]: [Value<'_>; 3], baseline: bool, updating: bool) -> &'static str {
    if [old, local, new].into_iter().flatten().any(|(k, _)| k == Kind::Array) {
        return "Check this list";
    }
    if !updating {
        return match (old, local) {
            (None, _) => "Only in your file",
            (_, None) => "Missing from your file",
            (Some((a, _)), Some((b, _))) if a != b => "Different kind of value",
            _ => "You changed this",
        };
    }
    if !baseline {
        return "Check this yourself";
    }
    if new.is_none() {
        return if old.is_some() { "Removed or renamed" } else { "Only in your file" };
    }
    if old.is_none() && local.is_none() {
        return "New setting";
    }
    if old.zip(new).is_some_and(|(a, b)| a.0 != b.0) || local.zip(new).is_some_and(|(a, b)| a.0 != b.0) {
        return "Different kind of value";
    }
    if local == new {
        "Same as the new default"
    } else if local == old {
        "New default"
    } else if old == new {
        "You changed this"
    } else {
        "You and the update both changed this"
    }
}

fn snippet(s: &str) -> String {
    if s.len() > 1024 {
        format!("{}… ({} bytes)", &s[..s.floor_char_boundary(1024)], s.len())
    } else {
        s.to_owned()
    }
}

fn compare(old: Option<&str>, local: &str, new: Option<&str>, json: bool) -> Result<Report, String> {
    let mut entries = Entries::new();
    for (i, text) in [old, Some(local), new].into_iter().enumerate() {
        if let Some(text) = text {
            collect(text, json, &mut entries, i)?;
        }
    }
    let baseline = old.is_some();
    let updating = new.is_some();
    let rows = entries
        .into_iter()
        .filter(|(_, [o, l, n])| (baseline && o != l) || (updating && n != l))
        .map(|(path, values)| Row {
            // A list is one value here, so the names in it aren't checked one by one. An INI line can hold a password too.
            private: values
                .iter()
                .flatten()
                .any(|(kind, raw)| *kind == Kind::Array || private(&path, raw) || private(raw, "")),
            path,
            advice: advice(values, baseline, updating),
            values: values.map(|v| v.map(|(kind, raw)| if kind == Kind::Object { "Object".into() } else { snippet(raw) })),
        })
        .collect();
    Ok(Report {
        merge: None,
        baseline,
        updating,
        rows,
    })
}

impl Compare {
    pub fn load(&mut self, ctx: &egui::Context, root: &Path, name: &str, file: &str, package: Option<&Archive>) {
        let root = root.to_owned();
        let name = name.to_owned();
        let file = file.to_owned();
        let source = package.map(|p| (p.path.clone(), p.package.sha256.clone(), p.download.clone()));
        self.selected = 0;
        self.shown = None;
        self.file.clone_from(&file);
        self.report = None;
        self.job = Some(worker(ctx, move || {
            let local = plugins::read_config(&root, &name, &file)?;
            let defaults = plugins::read_defaults(&root, &name, &file);
            let (old, new) = if let Some((path, hash, _download)) = source {
                (defaults.ok(), Some(plugins::read_zip_defaults(&path, &hash, &file)?))
            } else {
                (Some(defaults?), None)
            };
            let json = file.to_ascii_lowercase().ends_with(".json");
            let mut report = compare(
                old.as_ref().map(|c| c.text.as_str()),
                &local.text,
                new.as_ref().map(|c| c.text.as_str()),
                json,
            )?;
            if let (true, Some(old), Some(new)) = (json, old, new) {
                report.merge = Some(
                    crate::plugin_merge::propose(&old.text, &local.text, &new.text).map(|proposal| MergePreview {
                        choice: plugins::MergeChoice {
                            revision: local.revision,
                            result: plugins::sha(proposal.text.as_bytes()),
                        },
                        applied: proposal.applied,
                        conflicts: proposal.conflicts,
                    }),
                );
            }
            Ok(report)
        }));
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn choices(&self, ui: &mut Ui, selected: &mut BTreeMap<String, plugins::MergeChoice>) {
        let Some(Ok(report)) = &self.report else { return };
        let Some(merge) = &report.merge else { return };
        let preview = match merge {
            Ok(p) => p,
            Err(_) => {
                ui.colored_label(WARN, "The Hub can't safely combine these files, so your settings stay as they are.");
                return;
            }
        };
        for (title, paths) in [("Safe to add", &preview.applied), ("Left for you to check", &preview.conflicts)] {
            if !paths.is_empty() {
                ui.collapsing(format!("{title} ({})", paths.len()), |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt(title)
                        .max_height(120.)
                        .show_rows(ui, 22., paths.len(), |ui, range| {
                            for i in range {
                                ui.add(egui::Label::new(paths[i].escape_debug().to_string()).truncate());
                            }
                        });
                });
            }
        }
        if !preview.applied.is_empty() {
            let mut apply = selected.contains_key(&self.file);
            if tick(
                ui,
                &mut apply,
                "Add the new defaults that are safe, and keep my value where both changed",
            )
            .changed()
            {
                if apply {
                    selected.insert(self.file.clone(), preview.choice.clone());
                } else {
                    selected.remove(&self.file);
                }
            }
        }
    }

    pub fn draw(&mut self, ui: &mut Ui) {
        if let Some(job) = &self.job {
            if let Some(result) = poll(job) {
                self.job = None;
                self.report = Some(result);
            } else {
                busy(ui);
                ui.label("Comparing settings…");
                return;
            }
        }
        if self.report.is_none() {
            return;
        }
        if ui.button("Hide comparison").clicked() {
            *self = Self::default();
            return;
        }
        ui.strong(format!("What differs in {}", self.file));
        ui.colored_label(
            MUTED,
            "This compares the saved file, not unsaved edits. Each list is compared as a whole.",
        );
        let Some(result) = &self.report else { return };
        let report = match result {
            Ok(r) => r,
            Err(e) => {
                ui.colored_label(WARN, e);
                return;
            }
        };
        if !report.baseline {
            ui.colored_label(
                WARN,
                "The original defaults are not available, so the Hub can't tell which values you changed. Check them with the publisher.",
            );
        }
        if report.rows.is_empty() {
            ui.label("There are no differences.");
            return;
        }
        ui.label(format!(
            "{}. Your values are kept unless you choose otherwise.",
            plural(report.rows.len(), "difference")
        ));
        egui::ScrollArea::vertical()
            .id_salt(("settings-compare", &self.file))
            .max_height(170.)
            .show_rows(ui, 26., report.rows.len(), |ui, rows| {
                for i in rows {
                    let row = &report.rows[i];
                    let path = row.path.escape_debug().to_string();
                    if ui
                        .add(egui::Button::selectable(self.selected == i, format!("{}    /    {path}", row.advice)).truncate())
                        .clicked()
                    {
                        self.selected = i;
                    }
                }
            });
        let row = &report.rows[self.selected];
        ui.strong(row.path.escape_debug().to_string());
        if row.private && self.shown != Some(self.selected) {
            ui.label("These values may be private.");
            if ui.button("Show these values").clicked() {
                self.shown = Some(self.selected);
            }
            return;
        }
        for (i, label) in ["Original default", "Your file", "New default"].into_iter().enumerate() {
            if (i == 0 && !report.baseline) || (i == 2 && !report.updating) {
                continue;
            }
            ui.colored_label(MUTED, label);
            ui.monospace(row.values[i].as_deref().unwrap_or("Not set"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_defaults_keep_literal_keys_lists_and_exact_numbers_distinct() {
        let old = r#"{"a":{"b":1},"a/b":1,"list":[1,2],"x":3}"#;
        let live = r#"{"a":{"b":11111111111111111111},"a/b":1,"list":[2,1],"x":4}"#;
        let new = r#"{"a":{"b":3},"a/b":2,"list":[1,3],"y":4}"#;
        let report = compare(Some(old), live, Some(new), true).unwrap();
        let rows = &report.rows;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].path, "Root/a/b");
        assert_eq!(rows[0].advice, "You and the update both changed this");
        assert_eq!(rows[0].values[1].as_deref(), Some("11111111111111111111"));
        assert_eq!(rows[1].advice, "New default");
        assert_eq!(rows[2].advice, "Check this list");
        assert_eq!(rows[3].advice, "Removed or renamed");
        assert_eq!(rows[4].advice, "New setting");
    }

    #[test]
    fn passwords_stay_hidden_in_a_comparison_until_they_are_shown() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let old = r#"{"Mysql":{"MysqlPass":""},"Users":[]}"#;
        let live = r#"{"Mysql":{"MysqlPass":"hunter2"},"Users":[{"Password":"swordfish"}]}"#;
        let mut view = Compare {
            report: Some(compare(Some(old), live, None, true)),
            ..Default::default()
        };
        let size = egui::vec2(900., 700.);
        for (row, secret) in ["hunter2", "swordfish"].into_iter().enumerate() {
            view.selected = row;
            assert!(!crate::ui::tests::draw_headless(&ctx, size, vec![], &mut |ui| view.draw(ui))
                .text
                .contains(secret));
            crate::ui::tests::click_named(&ctx, size, "Show these values", &mut |ui| view.draw(ui));
            assert!(crate::ui::tests::draw_headless(&ctx, size, vec![], &mut |ui| view.draw(ui))
                .text
                .contains(secret));
        }
    }

    #[test]
    fn reg_1222_a7_a_list_stays_hidden_until_it_is_shown() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let live = r#"{"Users":[{"DbPass":"swordfish"}],"Other":1}"#;
        let mut view = Compare {
            report: Some(compare(Some(r#"{"Users":[],"Other":2}"#), live, None, true)),
            ..Default::default()
        };
        let Some(Ok(report)) = &view.report else {
            panic!("the files compare")
        };
        let hidden: Vec<_> = report.rows.iter().map(|r| (r.path.as_str(), r.private)).collect();
        assert_eq!(hidden, [("Root/Other", false), ("Root/Users", true)]);
        view.selected = 1;
        let size = egui::vec2(900., 700.);
        let said = |view: &mut Compare| crate::ui::tests::draw_headless(&ctx, size, vec![], &mut |ui| view.draw(ui)).text;
        assert!(!said(&mut view).contains("swordfish"));
        crate::ui::tests::click_named(&ctx, size, "Show these values", &mut |ui| view.draw(ui));
        assert!(said(&mut view).contains("swordfish"));
    }

    #[test]
    fn repeated_ini_keys_and_unknown_originals_need_review() {
        let report = compare(None, "[A]\nx=1\nx=2", Some("[A]\nx=9\nx=3"), false).unwrap();
        assert_eq!(report.rows.len(), 2);
        assert!(report.rows.iter().all(|r| r.advice == "Check this yourself"));
        assert_eq!(report.rows[1].values[1].as_deref(), Some("2"));
    }
}
