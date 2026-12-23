//! Build a review of the exact operation. The engine is authoritative and checks again under lock.
use super::detail::{fact, facts};
use super::*;

pub(super) struct Review {
    pub(super) additional: Vec<Review>,
    pub(super) merges: BTreeMap<String, plugins::MergeChoice>,
    comparison: compare::Compare,
    pub(super) action: Action,
    pub(super) archive: Option<Box<Archive>>,
    pub(super) expires: Instant,
    restart_maps: bool,
    pub(super) trusted: bool,
    pub(super) downgrade: bool,
}

impl Review {
    pub(super) fn new(action: Action) -> Self {
        Self {
            additional: Vec::new(),
            merges: Default::default(),
            action,
            comparison: Default::default(),
            archive: None,
            expires: Instant::now() + Duration::from_secs(300),
            restart_maps: true,
            trusted: false,
            downgrade: false,
        }
    }
    pub(super) fn archive(archive: Box<Archive>) -> Self {
        let action = Action::Install {
            path: archive.path.clone(),
            sha256: archive.package.sha256.clone(),
        };
        Self {
            archive: Some(archive),
            ..Self::new(action)
        }
    }

    pub(super) fn batch(archives: Vec<Archive>) -> Self {
        let additional = archives.into_iter().map(|a| Self::archive(Box::new(a))).collect();
        Self {
            additional,
            ..Self::new(Action::UpdateSelected { packages: vec![] })
        }
    }

    fn update(&self) -> Option<plugins::Update> {
        let a = self.archive.as_ref()?;
        Some(plugins::Update {
            name: a.package.name.clone(),
            path: a.path.clone(),
            sha256: a.package.sha256.clone(),
            merges: self.merges.clone(),
        })
    }

    pub(super) fn clear_private(&mut self) {
        self.comparison = Default::default();
        // A focus change hides the diff. Keep approved file hashes, which contain no values.
        for child in &mut self.additional {
            child.clear_private();
        }
    }

    /// Installed plugins this change touches that the Hub has no record of yet. The engine records them first.
    fn untracked<'a>(&'a self, inventory: &'a Inventory) -> impl Iterator<Item = &'a str> {
        let names: Vec<&str> = match &self.action {
            Action::SwitchGroup { names, .. } => names.iter().map(String::as_str).collect(),
            Action::SetEnabled { name, .. }
            | Action::SaveConfig { name, .. }
            | Action::StageConfig { name, .. }
            | Action::Remove { name } => {
                vec![name]
            }
            _ => self
                .additional
                .iter()
                .chain([self])
                .filter_map(|r| r.archive.as_ref())
                .map(|a| a.package.name.as_str())
                .collect(),
        };
        inventory
            .plugins
            .iter()
            .filter(move |p| !p.managed && !p.removed && names.contains(&p.name.as_str()))
            .map(|p| p.name.as_str())
    }

    /// The packages to update in place. A ZIP for a new or removed plugin stays an install.
    pub(super) fn update_action(&self, inventory: &Inventory) -> Option<Action> {
        let packages = if !self.additional.is_empty() {
            self.additional.iter().filter_map(Review::update).collect()
        } else if self.archive.is_some() && (!self.merges.is_empty() || self.untracked(inventory).next().is_some()) {
            self.update().into_iter().collect()
        } else {
            return None;
        };
        Some(Action::UpdateSelected { packages })
    }

    /// Settings kept for later and dropped proposals never touch the live files, so servers can keep running.
    fn while_running(&self) -> bool {
        matches!(self.action, Action::StageConfig { .. } | Action::DiscardConfig { .. })
    }

    fn maintenance(&self, scan: &Scan) -> bool {
        !self.while_running() && !matches!(self.action, Action::DeleteRetained { .. }) && running(scan)
    }
}

fn running(scan: &Scan) -> bool {
    scan.maintenance.as_ref().is_some_and(|plan| plan.running().next().is_some())
}

pub(super) fn dependencies(ui: &mut Ui, inventory: &Inventory, name: &str, requires: &[String]) {
    let used_by = inventory
        .plugins
        .iter()
        .filter(|p| !p.removed && p.dependencies.iter().any(|d| d == name))
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>();
    if !requires.is_empty() {
        ui.label(format!("Needs: {}", requires.join(", ")));
    }
    if !used_by.is_empty() {
        ui.label(format!("Needed by: {}", used_by.join(", ")));
    }
    for dep in requires {
        let problem = match inventory.plugins.iter().find(|p| p.name == *dep) {
            Some(p) if p.removed => format!("Restore {dep} first. {name} needs it."),
            Some(p) if !p.enabled => format!("Turn on {dep} first. {name} needs it."),
            Some(p) if !p.warnings.is_empty() => format!("Fix the problem with {dep} first. {name} needs it."),
            None => format!("Add {dep} first. {name} needs a plugin with exactly this name."),
            _ => continue,
        };
        ui.colored_label(WARN, problem);
    }
}

/// The title, one sentence on the effect, and the main button. `loads` says when a new plugin loads, if it will.
fn wording(review: &Review, inventory: &Inventory, loads: &str) -> (String, String, String) {
    let (title, effect, button): (String, &str, String) = match &review.action {
        Action::SwitchGroup { name, names, enabled } => {
            let button = format!("Turn {} {}", if *enabled { "on" } else { "off" }, plural(names.len(), "plugin"));
            let title = format!("{button}?");
            return if *enabled {
                (title, format!("{name} needs other plugins, so they turn on together. They load the next time a server starts with ArkAPI. Only turn on plugins you trust, because they run code on this PC."), button)
            } else {
                (title, format!("Other plugins need {name}, so they turn off together. Whatever they do for your players stops too. Settings and data are kept, and you can turn them back on at any time."), button)
            };
        }
        Action::SetEnabled { name, enabled: true } => (
            format!("Turn on {name}?"),
            "It loads the next time a server starts with ArkAPI. Only turn on plugins you trust, because they run code on this PC.",
            format!("Turn on {name}"),
        ),
        Action::SetEnabled { name, enabled: false } => (
            format!("Turn off {name}?"),
            "It no longer loads when a server starts, and whatever it does for your players stops too. Its settings and data are kept, and you can turn it back on at any time.",
            format!("Turn off {name}"),
        ),
        Action::Readopt { name, .. } => (
            format!("Use these files for {name}?"),
            "Only continue if you trust these changes. The Hub accepts the files as they are now and stops tracking deleted files. A future update can replace these files. If the DLL, PluginInfo.json or debug file changed, the Hub also forgets which package they came from and its default settings.",
            "Use these files".into(),
        ),
        Action::UpdateSelected { .. } => {
            let button = format!("Update {}", plural(review.additional.len(), "plugin"));
            return (
                button.clone(),
                "Every ZIP is checked before anything changes, and they are updated together or not at all. Your settings and data are kept. You can undo each update on that plugin's page.".into(),
                button,
            );
        }
        Action::Install { .. } => return package_wording(review, inventory, loads),
        Action::SaveConfig { name, file, .. } => {
            return (
                format!("Save {name} settings?"),
                format!("Your changes replace {file}. They take effect the next time a server starts."),
                "Save settings".into(),
            )
        }
        Action::StageConfig { name, file, .. } => {
            return (
                format!("Save {name} settings for later?"),
                format!("Nothing changes in {file} until you stop the servers, open {name} and apply your changes. Restarting a server does not apply them."),
                "Save for later".into(),
            )
        }
        Action::ApplyConfig { name, file } => {
            return (
                format!("Apply the saved {name} settings?"),
                format!("The settings you saved for later replace {file}. If that file has changed since, nothing is replaced."),
                "Apply settings".into(),
            )
        }
        Action::DiscardConfig { name, file } => {
            return (
                format!("Discard the saved {name} settings?"),
                format!("The changes you saved for later are deleted. {file} stays as it is."),
                "Discard saved settings".into(),
            )
        }
        Action::Rollback { name } if inventory.plugins.iter().any(|p| p.name == *name && p.removed) => (
            format!("Restore {name}?"),
            "The Hub checks its backup, then puts the plugin back with the settings and data it had when you removed it.",
            format!("Restore {name}"),
        ),
        Action::Rollback { name } => (
            format!("Undo the last change to {name}?"),
            "The Hub checks its saved copy, then puts it back. Make sure the plugin's current data still works with it.",
            "Undo last change".into(),
        ),
        Action::RollbackBinaries { name, .. } => (
            format!("Go back to the previous version of {name}?"),
            "Only the plugin's own files change. Your settings and player data stay as they are now, and databases kept elsewhere are not touched.",
            "Go back to previous version".into(),
        ),
        Action::Remove { name } => (
            format!("Remove {name}?"),
            "It no longer loads, and whatever it does for your players stops too. The Hub keeps a backup with its settings and data, so you can restore it later. Databases kept elsewhere are not touched.",
            format!("Remove {name}"),
        ),
        Action::DeleteRetained { name, .. } => (
            format!("Delete the backup of {name}?"),
            "You will not be able to restore this plugin from the Hub, or go back to its previous version. The copy you saved is not touched. It holds only the plugin's last folder. This can't be undone.",
            "Delete backup".into(),
        ),
    };
    (title, effect.into(), button)
}

fn installed<'a>(inventory: &'a Inventory, name: &str) -> Option<&'a Plugin> {
    inventory.plugins.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

/// "ArkShop 1.82 to 1.83", or just the new version when the installed one is unknown.
fn change_of(name: &str, from: &str, to: &str) -> String {
    let from = if from.is_empty() { String::new() } else { format!(" {from}") };
    format!("{name}{from} to {}", version(to))
}

fn package_wording(review: &Review, inventory: &Inventory, loads: &str) -> (String, String, String) {
    let Some(pkg) = review.archive.as_ref().map(|a| &a.package) else {
        return ("Add a plugin".into(), String::new(), "Add plugin".into());
    };
    let name = &pkg.name;
    let to = version(&pkg.version);
    match installed(inventory, name) {
        None => (
            format!("Add {name} {to}"),
            format!("{loads} The Hub does not change your other plugins.").trim_start().into(),
            format!("Add {name}"),
        ),
        Some(p) => {
            let kept = if p.removed {
                "Its settings and data come back from the backup the Hub kept when you removed it."
            } else {
                "The new files replace the old ones. Your settings and data are kept, and you can undo this."
            };
            let after = if p.enabled { loads } else { "The plugin stays off." };
            let (title, button) = if p.removed || p.version == pkg.version {
                (format!("Reinstall {name} {to}"), format!("Reinstall {name}"))
            } else if plugin_feed::may_downgrade(&p.version, &pkg.version) {
                (
                    format!("Change {}", change_of(name, &p.version, &pkg.version)),
                    format!("Change to {to}"),
                )
            } else {
                (
                    format!("Update {}", change_of(name, &p.version, &pkg.version)),
                    format!("Update {name}"),
                )
            };
            let same = if !p.removed && p.version == pkg.version {
                " It has the same version number as yours, but some publishers forget to change it, so it can still be an update."
            } else {
                ""
            };
            (title, format!("{} {after}", kept.to_owned() + same).trim_end().into(), button)
        }
    }
}

/// Shows why the change can't go ahead. The first reason is also what the greyed button says.
fn stop(ui: &mut Ui, why: &mut String, text: &str) {
    ui.colored_label(WARN, text);
    if why.is_empty() {
        *why = text.into();
    }
}

fn must_tick(ui: &mut Ui, why: &mut String, on: &mut bool, text: &str) {
    tick(ui, on, text);
    if !*on && why.is_empty() {
        *why = "Tick the statement above first.".into();
    }
}

fn package_review(
    ui: &mut Ui,
    root: &std::path::Path,
    scan: &Scan,
    review: &mut Review,
    several: bool,
    checks: &crate::config::PluginChecks,
    data_ready: &mut bool,
) -> String {
    let mut why = String::new();
    let Some(archive) = &review.archive else { return why };
    let pkg = &archive.package;
    let old = installed(&scan.inventory, &pkg.name);
    if several {
        match old.filter(|p| !p.removed) {
            Some(p) => ui.strong(change_of(&pkg.name, &p.version, &pkg.version)),
            None => ui.strong(format!("{} {}", pkg.name, version(&pkg.version))),
        };
        if old.is_none_or(|p| p.removed) {
            let name = &pkg.name;
            let state = if old.is_some() { "was removed earlier" } else { "is new" };
            stop(
                ui,
                &mut why,
                &format!("{name} {state}. Cancel, choose only the ZIPs of plugins you already have, then add {name} on its own."),
            );
            return why;
        }
    }
    if let Some(plugin) = old {
        if checks.pinned.get(&plugin.name) == Some(&plugin.version) {
            stop(
                ui,
                &mut why,
                &format!(
                    "{} is locked to version {}. Unlock it on its page first.",
                    plugin.name,
                    version(&plugin.version)
                ),
            );
        }
        if plugin.name != pkg.name {
            stop(
                ui,
                &mut why,
                &format!(
                    "This ZIP is named {}, but the installed plugin is {}. The names must match exactly.",
                    pkg.name, plugin.name
                ),
            );
        }
        if !plugin.staged.is_empty() {
            stop(
                ui,
                &mut why,
                &format!("{} has settings saved for later. Apply or discard them first.", plugin.name),
            );
        }
        if !plugin.warnings.is_empty() {
            stop(ui, &mut why, &format!("{} has a problem. Fix it on its page first.", plugin.name));
        }
        if several && !plugin.enabled && !plugin.removed {
            ui.label("The plugin stays off.");
        }
        if plugin_feed::may_downgrade(&plugin.version, &pkg.version) {
            ui.colored_label(
                WARN,
                "This may be an older version. It may not understand your current settings or player data. If the Hub finds a SQLite database in the plugin's folder, it refuses this ZIP.",
            );
            must_tick(
                ui,
                &mut why,
                &mut review.downgrade,
                "I checked that this version works with my current settings and data",
            );
        }
    }
    dependencies(ui, &scan.inventory, &pkg.name, &pkg.dependencies);
    if old.is_none_or(|p| p.enabled) && why.is_empty() {
        let missing = pkg.dependencies.iter().find(|dep| {
            !scan
                .inventory
                .plugins
                .iter()
                .any(|p| p.name == **dep && !p.removed && p.enabled && p.warnings.is_empty())
        });
        if let Some(dep) = missing {
            why = format!("{} needs {dep}. Sort that out first.", pkg.name);
        }
    }
    if let Some(notes) = &pkg.changelog {
        egui::CollapsingHeader::new("What's new")
            .id_salt(("package-changelog", &pkg.name, &pkg.sha256))
            .default_open(!several)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().max_height(160.).show(ui, |ui| {
                    ui.add(egui::Label::new(&notes.text).wrap());
                });
                if notes.truncated {
                    ui.colored_label(MUTED, "Only the first 16 KiB is shown.");
                }
            });
    } else {
        ui.colored_label(MUTED, "This ZIP does not say what changed.");
    }
    if let Some(plugin) = old.filter(|_| why.is_empty()) {
        for file in plugin.configs.iter().filter(|file| pkg.files.contains(file)) {
            if ui
                .add_enabled(
                    !review.comparison.busy(),
                    styled(&format!("Compare {file} with the new defaults"), Look::Plain).truncate(),
                )
                .on_hover_text(format!("{file}\nShows the values in your file and in the ZIP. Any that may be private stay hidden until you choose to show them. Your file is kept unless you choose to add new defaults."))
                .on_disabled_hover_text("Wait for the current comparison.")
                .clicked()
            {
                review.merges.remove(file);
                review.comparison.load(ui.ctx(), root, &plugin.name, file, Some(archive));
            }
        }
        review.comparison.draw(ui);
        review.comparison.choices(ui, &mut review.merges);
        review.merges.retain(|file, _| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("New defaults will be added to {file}."));
                !ui.button("Keep my file as it is").clicked()
            })
            .inner
        });
        if review.comparison.busy() {
            why = "Wait for the comparison to finish.".into();
        }
    }
    egui::CollapsingHeader::new("Package details")
        .id_salt(("package-details", &pkg.name, &pkg.sha256))
        .show(ui, |ui| {
            facts(ui, "package-facts", |ui| {
                fact(ui, "ZIP file", &archive.path.display().to_string(), TEXT);
                if let Some(url) = &archive.source {
                    fact(ui, "Downloaded from", url, TEXT);
                }
                fact(ui, "SHA-256", &pkg.sha256, TEXT);
                fact(ui, "Needs", &format!("ArkAPI {} or newer", version(&pkg.min_api_version)), TEXT);
                if !several {
                    fact(ui, "Install folder", &root.display().to_string(), TEXT);
                }
                let size = crate::process::format_bytes(pkg.size);
                fact(
                    ui,
                    "Contents",
                    &format!("{}, {size} unpacked", plural(pkg.files.len(), "file")),
                    TEXT,
                );
            });
            egui::ScrollArea::vertical()
                .max_height(150.)
                .show_rows(ui, 22., pkg.files.len(), |ui, rows| {
                    for row in rows {
                        ui.add(egui::Label::new(&pkg.files[row]).truncate());
                    }
                });
        });
    if archive.source.is_some() {
        if let Some(release) = &archive.release {
            facts(ui, "release-facts", |ui| {
                fact(ui, "Effect on your data", &release.migration_risk, TEXT);
                fact(ui, "Checked release", &release.reviewed_source, TEXT);
                fact(ui, "Check valid until", &release.expiry_label(), TEXT);
            });
            if release.is_expired() {
                stop(
                    ui,
                    &mut why,
                    "The check on this release has expired. Cancel and check for updates again.",
                );
            }
        }
        must_tick(
            ui,
            &mut why,
            data_ready,
            "I read the effect on my data, and I have a backup of any database this plugin uses",
        );
    } else {
        ui.colored_label(WARN, "Unverified origin. The Hub can't confirm who made this ZIP.");
        must_tick(
            ui,
            &mut why,
            &mut review.trusted,
            "I trust where this ZIP came from. I read the publisher's notes and have a backup of any database this plugin uses.",
        );
    }
    why
}

impl Manager {
    pub(super) fn review_ui(&mut self, ui: &mut Ui, index: usize, engine: Arc<Engine>, scan: &Arc<Scan>, local: bool) {
        let release_valid = self
            .review
            .as_ref()
            .and_then(|review| review.archive.as_ref())
            .is_none_or(|archive| {
                archive
                    .release
                    .as_ref()
                    .is_none_or(|release| self.release_still_qualified(&archive.package.name, release))
            });
        // Servers sharing this folder that would start without loading what is added here.
        let off: Vec<String> = {
            let config = engine.config();
            // A server elsewhere can have the same name as one that uses this folder.
            let here = |server: &crate::config::Server| server.win64() == self.root;
            let taken = |name: &str| config.servers.iter().any(|server| server.name == name && here(server));
            let ours = |server: &&crate::config::Server| scan.profiles.contains(&server.name) && (here(server) || !taken(&server.name));
            let off = config.servers.iter().filter(ours).filter(|server| !server.use_server_api);
            off.map(|server| server.name.clone()).collect()
        };
        let loads = if !off.is_empty() && off.len() >= scan.profiles.len() {
            ""
        } else {
            "It loads the next time a server starts with ArkAPI."
        };
        let Some(review) = &mut self.review else { return };
        let mut confirm = false;
        let mut later = false;
        let mut cancel = false;
        let mut why = String::new();
        let (title, effect, button) = wording(review, &scan.inventory, loads);
        section(ui, &title, &effect, |ui| {
            if !scan.inventory.warnings.is_empty() {
                stop(
                    ui,
                    &mut why,
                    "This install has a problem. Cancel and fix it on the plugin list first.",
                );
            }
            if self.stale {
                stop(ui, &mut why, "The plugin list is out of date. Cancel and check the list.");
            }
            if scan.profiles.len() > 1 {
                ui.colored_label(
                    WARN,
                    format!(
                        "{} use these plugins, so this affects all of them: {}",
                        plural(scan.profiles.len(), "server"),
                        scan.profiles.join(", ")
                    ),
                );
            }
            // A plugin that stays off promises nothing about the next start.
            let will_load = review
                .additional
                .iter()
                .chain([&*review])
                .filter_map(|r| r.archive.as_ref())
                .any(|a| installed(&scan.inventory, &a.package.name).is_none_or(|p| p.enabled));
            if will_load && !off.is_empty() {
                let what = if review.additional.is_empty() {
                    "the plugin"
                } else {
                    "the plugins"
                };
                ui.colored_label(
                    WARN,
                    if scan.profiles.len() > 1 {
                        format!("Load plugins is off for {}. Turn it on there to load {what}.", off.join(", "))
                    } else {
                        format!("Load plugins is off for this server. Turn it on to load {what}.")
                    },
                );
            }
            if let Action::SwitchGroup { names, .. } = &review.action {
                for name in names {
                    ui.strong(name);
                }
            }
            if let Action::Readopt {
                dll,
                metadata,
                symbols,
                other_files,
                changed,
                deleted,
                ..
            } = &review.action
            {
                for (what, files) in [("Changed or new", changed), ("Deleted", deleted)] {
                    if !files.is_empty() {
                        ui.label(format!("{what}: {}", files.join(", ")));
                    }
                }
                egui::CollapsingHeader::new("File fingerprints").show(ui, |ui| {
                    ui.label("Ask the publisher for these fingerprints (SHA-256) and check that they match.");
                    facts(ui, "file-fingerprints", |ui| {
                        fact(ui, "Plugin DLL", dll, TEXT);
                        fact(ui, "PluginInfo.json", metadata, TEXT);
                        match symbols {
                            Some((leaf, hash)) => fact(ui, leaf, hash, TEXT),
                            None => fact(ui, "Debug file (PDB)", "None", MUTED),
                        }
                        for (leaf, hash) in other_files {
                            fact(ui, leaf, hash.as_deref().unwrap_or("Deleted"), TEXT);
                        }
                    });
                });
                must_tick(
                    ui,
                    &mut why,
                    &mut review.trusted,
                    "I checked these files with the publisher and trust them to run on this PC",
                );
            }
            if let Action::RollbackBinaries {
                compatibility_confirmed, ..
            } = &mut review.action
            {
                must_tick(
                    ui,
                    &mut why,
                    compatibility_confirmed,
                    "The publisher confirms the previous version works with my current settings and data, and I have a backup of any database this plugin uses",
                );
            }
            if let Action::Rollback { name } = &review.action {
                if let Some(plugin) = scan.inventory.plugins.iter().find(|p| p.name == *name) {
                    ui.label(&plugin.rollback_note);
                }
            }
            if !release_valid {
                stop(
                    ui,
                    &mut why,
                    "This release is no longer approved. Cancel and check for updates again.",
                );
            }
            for (index, item) in review.additional.iter_mut().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                let blocked = ui
                    .push_id(index, |ui| {
                        package_review(ui, &self.root, scan, item, true, &self.checks, &mut self.data_ready)
                    })
                    .inner;
                if why.is_empty() {
                    why = blocked;
                }
            }
            if review.archive.is_some() {
                let blocked = package_review(ui, &self.root, scan, review, false, &self.checks, &mut self.data_ready);
                if why.is_empty() {
                    why = blocked;
                }
            }
            match &review.action {
                Action::SetEnabled { name, enabled: true } => {
                    if let Some(p) = scan.inventory.plugins.iter().find(|p| p.name == *name) {
                        dependencies(ui, &scan.inventory, name, &p.dependencies);
                    }
                }
                // The engine refuses this too, but only after it has stopped the servers.
                Action::Remove { name } => {
                    let needed = scan
                        .inventory
                        .plugins
                        .iter()
                        .find(|p| p.enabled && !p.removed && p.dependencies.contains(name));
                    if let Some(p) = needed {
                        stop(ui, &mut why, &format!("{} needs {name}. Turn off {} first.", p.name, p.name));
                    }
                }
                _ => {}
            }
            let untracked = review.untracked(&scan.inventory).collect::<Vec<_>>().join(", ");
            let keeps = matches!(review.action, Action::StageConfig { .. });
            // Only a stopped server lets the engine record the plugin, and a proposal needs that record.
            let no_later = format!("Save {untracked} settings here once with the servers stopped. After that you can save for later.");
            if keeps && !untracked.is_empty() {
                stop(ui, &mut why, &no_later);
            } else if !untracked.is_empty() {
                ui.label(format!(
                    "The Hub will also start keeping track of the files of {untracked}, so update it here from now on."
                ));
            }
            if let Some(editor) = &self.editor {
                if !matches!(review.action, Action::DiscardConfig { .. }) {
                    editor.preview(ui);
                }
            }

            let maintain = review.maintenance(scan);
            let up = self.run_state != State::Stopped || running(scan);
            if let Action::DeleteRetained { export, .. } = &review.action {
                ui.label("The Hub checks your saved copy again before it deletes anything:");
                ui.monospace(export.display().to_string());
                if up {
                    stop(ui, &mut why, "Stop the servers that use this install first.");
                }
                must_tick(
                    ui,
                    &mut why,
                    &mut review.trusted,
                    "I still have the saved copy and no longer need the Hub's backup",
                );
            }
            if Instant::now() >= review.expires {
                stop(
                    ui,
                    &mut why,
                    "This screen was open for more than five minutes. Cancel and start again.",
                );
            }
            // Saving for later never touches the live files, so only the checks above hold it back.
            let why_not_later = if untracked.is_empty() { why.clone() } else { no_later };
            if maintain {
                ui.add_space(4.);
                ui.strong("Running now");
                for map in scan.maintenance.iter().flat_map(|plan| plan.running()) {
                    ui.label(map);
                }
                ui.label("Players get a five-minute warning. Then the Hub saves the worlds, stops these servers and makes the change.");
                ui.colored_label(
                    WARN,
                    "If a server does not stop, the change is cancelled. Some servers may already be stopped by then.",
                );
                tick(ui, &mut review.restart_maps, "Start them again afterwards")
                    .on_hover_text("The servers start one at a time. The Hub checks that plugins loaded before it starts the next one.");
            } else if up && !review.while_running() && !matches!(review.action, Action::DeleteRetained { .. }) {
                let wait = match self.run_state {
                    State::Starting => {
                        "This server is still starting. Once it is running, the Hub can stop it and make this change for you."
                    }
                    State::Stopping => "This server is stopping. You can make this change once it has stopped.",
                    _ => "Stop the server first.",
                };
                stop(ui, &mut why, wait);
            }
            // Another server in this folder can start after the scan, so a shared folder also offers it while stopped.
            let shared = scan.profiles.len() > 1 && untracked.is_empty();
            let offer_later = (up || shared) && matches!(review.action, Action::SaveConfig { .. });
            if offer_later {
                ui.label(if untracked.is_empty() {
                    "Or save for later: nothing changes until you stop the servers, open the plugin and apply it."
                } else {
                    &why_not_later
                });
            }
            if review.archive.is_none() {
                egui::CollapsingHeader::new("Install folder").show(ui, |ui| ui.monospace(self.root.display().to_string()));
            }
            ui.add_space(4.);
            ui.horizontal_wrapped(|ui| {
                let look = if matches!(
                    review.action,
                    Action::Remove { .. } | Action::DiscardConfig { .. } | Action::DeleteRetained { .. }
                ) {
                    Look::Danger
                } else {
                    Look::Primary
                };
                let text = if maintain {
                    format!("Warn players, stop and {}{}", button[..1].to_lowercase(), &button[1..])
                } else {
                    button
                };
                confirm = ui
                    .add_enabled(why.is_empty() && local, styled(&text, look).truncate())
                    .on_disabled_hover_text(&why)
                    .clicked();
                later = offer_later
                    && ui
                        .add_enabled(why_not_later.is_empty() && local, styled("Save for later", Look::Plain))
                        .on_disabled_hover_text(&why_not_later)
                        .clicked();
                cancel = ui.button("Cancel").clicked() || (ui.is_enabled() && escaped(ui.ctx()));
            });
        });
        if cancel {
            self.data_ready = false;
            self.review = None;
        } else if confirm || later {
            let Some(mut review) = self.review.take() else { return };
            if later {
                review.action = match review.action {
                    Action::SaveConfig {
                        name,
                        file,
                        text,
                        revision,
                    } => Action::StageConfig {
                        name,
                        file,
                        text,
                        revision,
                    },
                    other => other,
                };
            }
            self.commit(ui.ctx(), index, engine, scan, review);
        }
    }

    /// Makes a confirmed change on a worker. The engine checks everything again under its lock.
    pub(super) fn commit(&mut self, ctx: &egui::Context, index: usize, engine: Arc<Engine>, scan: &Arc<Scan>, mut review: Review) {
        self.data_ready = false;
        let action = review.update_action(&scan.inventory);
        let maintain = review.maintenance(scan);
        let scan = scan.clone();
        let root = self.root.clone();
        self.writing = true;
        let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress = if maintain {
            self.maintenance_cancel = Some(signal.clone());
            STOPPING
        } else {
            "Checking the install and making the change…"
        };
        self.start(ctx, progress, move || {
            if Instant::now() >= review.expires || engine.plugin_profiles(&root)? != scan.profiles {
                return Err("This took too long, or the servers using this install changed. Check the list and try again.".into());
            }
            if let Some(archive) = &review.archive {
                // Keep downloaded bytes alive until the engine has finished with the exact reviewed path.
                if archive.download.is_some() {
                    let release = plugin_feed::check(&archive.package.name)?;
                    let expected_mismatch = archive.release.as_ref() != Some(&release);
                    if expected_mismatch
                        || Some(&release.url) != archive.source.as_ref()
                        || !release.sha256.eq_ignore_ascii_case(&archive.package.sha256)
                        || release.version.trim_start_matches('v') != archive.package.version
                    {
                        return Err("The approved release changed. Check for updates again.".into());
                    }
                }
            }
            let change = action.as_ref().unwrap_or(&review.action);
            if maintain {
                let plan = scan.maintenance.as_ref().ok_or("Scan again to see which servers are running.")?;
                return engine
                    .maintain_plugins(
                        (index, plan),
                        &scan.inventory.revision,
                        change,
                        review.restart_maps,
                        signal,
                        review.archive.as_ref().and_then(|a| a.release.as_ref()),
                    )
                    .map(|completed| match completed {
                        crate::engine::maintenance::Completed::Applied(message) => Outcome::Applied(message),
                        crate::engine::maintenance::Completed::CheckRestart(message) => Outcome::CheckRestart(message),
                        crate::engine::maintenance::Completed::Refused(message) => Outcome::Refused(message),
                    });
            }
            let result = engine.commit_plugin(index, &root, &scan.inventory.revision, change);
            Ok(match result {
                Ok(message) => Outcome::Applied(message),
                Err(error) => {
                    review.clear_private();
                    Outcome::Retry(Box::new(review), error)
                }
            })
        });
    }

    pub(super) fn download_review_ui(&mut self, ui: &mut Ui, scan: &Arc<Scan>, local: bool) {
        let Some(item) = self.download_review.as_ref() else { return };
        let name = item.name.clone();
        let installed = item.installed.clone();
        let release = item.release.clone();
        let checked = item.checked.clone();
        let review_expires = item.expires;

        let mut start_download = false;
        let mut cancel = false;
        let mut why = String::new();
        let plugin = scan.inventory.plugins.iter().find(|p| p.name == name && !p.removed);
        let qualified = self.check_qualified(&name);
        let qualification_valid = qualified.as_ref().is_ok_and(|current| current == &release);

        section(
            ui,
            &format!("Download {name} {}?", version(&release.version)),
            "The Hub downloads the ZIP and checks it. Nothing is installed until you confirm on the next screen.",
            |ui| {
                if !scan.inventory.warnings.is_empty() {
                    stop(
                        ui,
                        &mut why,
                        "This install has a problem. Cancel and fix it on the plugin list first.",
                    );
                }
                if self.stale {
                    stop(ui, &mut why, "The plugin list is out of date. Cancel and check the list.");
                }
                if let Some(p) = plugin {
                    if self.checks.pinned.get(&p.name) == Some(&p.version) {
                        stop(
                            ui,
                            &mut why,
                            &format!("{name} is locked to version {}. Unlock it on its page first.", version(&p.version)),
                        );
                    }
                    if plugin_feed::may_downgrade(&p.version, &release.version) {
                        ui.colored_label(
                            WARN,
                            "This may be an older version than the one you have. Check that it works with your settings and data before you continue.",
                        );
                    }
                    if !p.staged.is_empty() {
                        stop(
                            ui,
                            &mut why,
                            &format!("{name} has settings saved for later. Apply or discard them first."),
                        );
                    }
                    if !p.warnings.is_empty() {
                        stop(ui, &mut why, &format!("{name} has a problem. Fix it on its page first."));
                    }
                    if p.version != installed {
                        stop(ui, &mut why, "The installed version changed. Cancel and check for updates again.");
                    }
                    dependencies(ui, &scan.inventory, &p.name, &p.dependencies);
                } else {
                    stop(ui, &mut why, "This plugin is no longer installed. Cancel and choose Scan again.");
                }

                facts(ui, "download-facts", |ui| {
                    if let Some(p) = plugin {
                        fact(ui, "Installed version", version(&p.version), TEXT);
                    }
                    fact(ui, "What's new", &release.release_changes, TEXT);
                    fact(ui, "Effect on other plugins", &release.dependency_impact, TEXT);
                    fact(ui, "Effect on your data", &release.migration_risk, TEXT);
                    fact(ui, "Checked release", &release.reviewed_source, TEXT);
                    fact(ui, "Check valid until", &release.expiry_label(), TEXT);
                    fact(ui, "Download size", &crate::process::format_bytes(release.size), TEXT);
                });
                egui::CollapsingHeader::new("Package details").show(ui, |ui| {
                    facts(ui, "download-package-facts", |ui| {
                        fact(ui, "Expected SHA-256", &release.sha256, TEXT);
                        if !checked.is_empty() {
                            fact(ui, "Last checked for updates", &checked, TEXT);
                        }
                        fact(ui, "Install folder", &self.root.display().to_string(), TEXT);
                    });
                });

                if !release.review_metadata_complete() {
                    stop(
                        ui,
                        &mut why,
                        "Some facts about this release are missing. Check for a newer version of the Hub.",
                    );
                }
                if release.is_expired() {
                    stop(
                        ui,
                        &mut why,
                        "The check on this release has expired. Cancel and check for updates again.",
                    );
                } else if Instant::now() >= review_expires {
                    stop(
                        ui,
                        &mut why,
                        "This screen was open for more than five minutes. Cancel and start again.",
                    );
                } else if !qualification_valid {
                    let reason = match &qualified {
                        Ok(_) => "The approved release changed. Check for updates again.",
                        Err(error) => error.as_str(),
                    };
                    stop(ui, &mut why, reason);
                }

                ui.horizontal_wrapped(|ui| {
                    start_download = ui
                        .add_enabled(
                            why.is_empty() && local && self.job.is_none(),
                            styled("Download and review", Look::Primary),
                        )
                        .on_disabled_hover_text(&why)
                        .clicked();
                    cancel = ui.button("Cancel").clicked() || (ui.is_enabled() && escaped(ui.ctx()));
                });
            },
        );

        if cancel {
            self.download_review = None;
            if !qualification_valid || release.is_expired() {
                let reason = if release.is_expired() {
                    "The check on this release has expired. Check for updates again.".into()
                } else {
                    match qualified {
                        Ok(_) => "The approved release changed. Check for updates again.".into(),
                        Err(error) => error,
                    }
                };
                self.clear_obsolete_feed(&name, reason);
            }
            return;
        }
        if start_download {
            self.begin_staged_download(ui.ctx(), scan);
        }
    }

    pub(super) fn begin_staged_download(&mut self, ctx: &egui::Context, scan: &Arc<Scan>) {
        if self.job.is_some() {
            return;
        }
        let Some(item) = self.download_review.take() else { return };
        let valid_plugin = scan.inventory.warnings.is_empty()
            && scan.inventory.plugins.iter().any(|p| {
                !p.removed
                    && p.name == item.name
                    && p.version == item.installed
                    && p.staged.is_empty()
                    && p.warnings.is_empty()
                    && self.checks.pinned.get(&p.name) != Some(&p.version)
            });
        if !valid_plugin || Instant::now() >= item.expires {
            self.error = "The plugin changed, or the screen was open too long. Scan again, then check for updates.".into();
            return;
        }
        match self.check_qualified(&item.name) {
            Ok(current) if current == item.release && !current.is_expired() && current.review_metadata_complete() => {}
            Ok(_) => {
                let reason = "The approved release changed. Check for updates again.".to_owned();
                self.clear_obsolete_feed(&item.name, reason.clone());
                self.error = reason;
                return;
            }
            Err(error) => {
                self.clear_obsolete_feed(&item.name, error.clone());
                self.error = error;
                return;
            }
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.download_cancel = Some(cancel.clone());
        let name = item.name;
        let release = item.release;
        #[cfg(test)]
        let fake_download = self.test_download.clone();
        self.start(ctx, "Downloading and checking the ZIP…", move || {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(Outcome::DownloadCancelled);
            }
            #[cfg(test)]
            let result = if let Some(run) = fake_download {
                run(&release, &cancel)
            } else {
                plugin_feed::download(&release, &cancel)
            };
            #[cfg(not(test))]
            let result = plugin_feed::download(&release, &cancel);

            let path = match result {
                Ok(path) => path,
                Err(plugin_feed::DownloadError::Cancelled) => return Ok(Outcome::DownloadCancelled),
                Err(plugin_feed::DownloadError::Failed(error)) => return Err(error),
            };
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::remove_file(&path);
                return Ok(Outcome::DownloadCancelled);
            }
            let archive = match Archive::inspect(path, Some((&name, &release))) {
                Ok(archive) => archive,
                Err(_) if cancel.load(std::sync::atomic::Ordering::Relaxed) => {
                    return Ok(Outcome::DownloadCancelled);
                }
                Err(error) => return Err(error),
            };
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                archive.discard_now();
                return Ok(Outcome::DownloadCancelled);
            }
            Ok(Outcome::Archive(Some(Box::new(archive))))
        });
    }
}
