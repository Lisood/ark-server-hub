//! One plugin's page: what is wrong, what you can do, then everything else folded away.
use super::*;

/// Facts in two columns: the name muted on the left, the value on the right.
pub(super) fn facts(ui: &mut Ui, id: &str, add: impl FnOnce(&mut Ui)) {
    // Closer together than a form, because these are facts and not fields.
    let grid = egui::Grid::new(id).num_columns(2).min_col_width(150.);
    grid.spacing([24., 6.]).min_row_height(20.).show(ui, add);
}

pub(super) fn fact(ui: &mut Ui, name: &str, value: &str, colour: egui::Color32) {
    ui.colored_label(MUTED, name);
    ui.add(egui::Label::new(egui::RichText::new(value).color(colour)).wrap());
    ui.end_row();
}

impl Manager {
    pub(super) fn details(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        let sound = inventory.warnings.is_empty() && p.warnings.is_empty();
        let ready = self.ready() && sound && !p.removed;
        let status = if p.removed { Some(("Removed", MUTED)) } else { self.status(p) };
        card(ui, |ui| {
            let badge = |painter: &egui::Painter, rect| paint_badge(painter, rect, &p.name, p.enabled && !p.removed);
            let title = if p.full_name.is_empty() { &p.name } else { &p.full_name };
            let version = version_label(&p.version);
            let mut notes = vec![(MUTED, version.as_str())];
            if !p.description.is_empty() {
                notes.push((TEXT, &p.description));
            }
            let controls = if p.removed { 0. } else { 80. };
            item_head(ui, badge, title, status, &notes, controls, |ui| {
                if !p.removed {
                    self.switch_button(ui, inventory, p, ready);
                    ui.colored_label(MUTED, if p.enabled { "On" } else { "Off" });
                }
            });
            self.problems(ui, inventory, p);
            if p.removed {
                self.lock_notice(ui, p);
                ui.separator();
                self.undo(ui, inventory, p);
                if p.can_rollback {
                    ui.separator();
                }
                self.retained_ui(ui, p);
                return;
            }
            review::dependencies(ui, inventory, &p.name, &p.dependencies);
            self.update_ui(ui, inventory, p);
            ui.separator();
            self.actions(ui, inventory, p, ready);
        });
        if !p.removed && (p.configs.len() > 1 || !p.staged.is_empty()) {
            section(ui, "Settings", "", |ui| self.settings_files(ui, inventory, p, ready));
        }
        if !p.removed && (p.can_rollback || p.rollback_binaries || !p.rollback_note.is_empty()) {
            section(ui, "Go back", "", |ui| self.undo(ui, inventory, p));
        }
        card(ui, |ui| {
            egui::CollapsingHeader::new("More details")
                .id_salt(("plugin-more", &p.name))
                .show_unindented(ui, |ui| self.more(ui, inventory, p));
        });
    }

    /// Why nothing about this plugin can change right now.
    fn unsound(&self, inventory: &Inventory, p: &Plugin) -> Option<&'static str> {
        self.busy_reason().or(if !inventory.warnings.is_empty() {
            Some("Fix the problem at the top of this page first.")
        } else if !p.warnings.is_empty() {
            Some("Fix the problem with this plugin first.")
        } else {
            None
        })
    }

    /// The same for changes that also have to wait for settings saved for later.
    pub(super) fn held_back(&self, inventory: &Inventory, p: &Plugin) -> Option<&'static str> {
        let staged = !p.staged.is_empty();
        self.unsound(inventory, p)
            .or(staged.then_some("Apply or discard the settings you saved for later first."))
    }

    fn problems(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        for warning in &p.warnings {
            banner(ui, WARN, warning, None);
        }
        if !inventory.warnings.is_empty() || !p.warnings.is_empty() {
            ui.horizontal_wrapped(|ui| {
                if p.files_changed && inventory.warnings.is_empty() {
                    let why = self.use_files_why(inventory, p);
                    if ui
                        .add_enabled(why.is_none(), styled("Use these files", Look::Primary))
                        .on_hover_text("If you replaced this plugin's files yourself, check them and let the Hub use them from now on.")
                        .on_disabled_hover_text(why.unwrap_or_default())
                        .clicked()
                    {
                        self.use_files(ui.ctx(), p);
                    }
                }
                if !p.removed && ui.button("Open plugin folder").clicked() {
                    let folder = plugins::folder(&self.root, &p.name, p.enabled);
                    off_window(move || {
                        // A missing folder shows the place it belongs in.
                        let shown = folder.parent().filter(|_| !folder.is_dir()).unwrap_or(&folder);
                        crate::desktop::open_path(shown);
                    });
                }
                if ui
                    .add_enabled(self.job.is_none(), styled("Scan again", Look::Plain))
                    .on_disabled_hover_text("Wait for the current task to finish.")
                    .clicked()
                {
                    // The page scans on its own when it has no scan, and keeps this plugin open.
                    self.scan = None;
                    self.error.clear();
                    ui.ctx().request_repaint();
                }
            });
            ui.colored_label(MUTED, "The other buttons work again once this is fixed.");
        }
        if p.crash_marker {
            banner(
                ui,
                WARN,
                "ArkAPI left a crash note (OffsetCrash.json) in this plugin's folder. Check the server's console to see whether it was skipped.",
                None,
            );
        }
        match self.reports.get(&p.name) {
            Some(&"Failed") => {
                banner(
                    ui,
                    WARN,
                    "ArkAPI couldn't load this plugin on the last start. Check that it supports your ArkAPI version, or look in Console.",
                    None,
                );
            }
            Some(&"Dependency missing") => {
                banner(
                    ui,
                    WARN,
                    "ArkAPI skipped this plugin because another plugin it needs wasn't loaded.",
                    None,
                );
            }
            _ => {}
        }
    }

    pub(super) fn use_files_why(&self, inventory: &Inventory, p: &Plugin) -> Option<&'static str> {
        self.busy_reason().or(if !inventory.warnings.is_empty() {
            Some("Fix the problem at the top of this page first.")
        } else if !p.staged.is_empty() {
            Some("Discard the settings you saved for later first.")
        } else {
            None
        })
    }

    /// For files replaced by hand. The server will not start with files the Hub does not recognise.
    pub(super) fn use_files(&mut self, ctx: &egui::Context, p: &Plugin) {
        let root = self.root.clone();
        let name = p.name.clone();
        self.start(ctx, "Checking the plugin's files…", move || {
            plugins::review_local_files(&root, &name).map(Outcome::Review)
        });
    }

    fn actions(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, ready: bool) {
        ui.horizontal_wrapped(|ui| {
            if p.configs.len() < 2 {
                self.settings_button(ui, p, ready);
            }
            let held = self.held_back(inventory, p);
            let why = held.or(self.locked(p).then_some("This version is locked. Unlock it first."));
            if ui
                .add_enabled(ready && why.is_none(), styled("Update from ZIP", Look::Plain))
                .on_hover_text("Choose the new version's ZIP. Your settings and data stay in place.")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                self.choose(ui.ctx(), None, Some(p.name.clone()));
            }
            let required = p
                .essential
                .then_some("This server is set to require this plugin, so it stays installed.");
            let why = self.busy_reason().or(required).or(held);
            if danger_if(ui, ready && why.is_none(), "Remove...")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                self.wanted = Some(Action::Remove { name: p.name.clone() });
            }
            row_menu(ui, "plugin-actions", &p.name, |ui| self.version_items(ui, inventory, p));
        });
    }

    /// Shown only when there is a choice of file, or something saved for later.
    fn settings_files(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, ready: bool) {
        let unsound = self.unsound(inventory, p);
        // Discarding only forgets the saved copy, so it stays available when the plugin itself needs fixing.
        let broken = (!inventory.warnings.is_empty()).then_some("Fix the problem at the top of this page first.");
        let keep = self.busy_reason().or(broken);
        let mut first = true;
        for file in &p.staged {
            if !std::mem::take(&mut first) {
                ui.separator();
            }
            let title = format!("You saved changes to {file} for later");
            let note = [(ACCENT, "They aren't in use yet.")];
            let gone = !p.configs.contains(file);
            let why = unsound.or(gone.then_some("The plugin no longer has this settings file. Discard these changes."));
            let (open, discard) = option_row(ui, &title, &note, 230., |ui| {
                let open = ui
                    .add_enabled(ready && why.is_none(), styled("Open and apply", Look::Primary))
                    .on_disabled_hover_text(why.unwrap_or_default())
                    .clicked();
                let discard = spoken(danger_if(ui, keep.is_none(), "Discard"), &format!("Discard saved {file}"))
                    .on_disabled_hover_text(keep.unwrap_or_default())
                    .clicked();
                (open, discard)
            });
            if open {
                self.open_file(ui.ctx(), p.name.clone(), file.clone(), true);
            }
            if discard {
                self.wanted = Some(Action::DiscardConfig {
                    name: p.name.clone(),
                    file: file.clone(),
                });
            }
        }
        if p.configs.len() < 2 {
            return;
        }
        for file in &p.configs {
            if !std::mem::take(&mut first) {
                ui.separator();
            }
            let edit = option_row(ui, file, &[], 60., |ui| {
                spoken(ui.add_enabled(ready, styled("Edit", Look::Plain)), &format!("Edit {file}"))
                    .on_disabled_hover_text(unsound.unwrap_or_default())
                    .clicked()
            });
            if edit {
                self.open_file(ui.ctx(), p.name.clone(), file.clone(), p.staged.contains(file));
            }
        }
    }

    fn undo(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        let why = self.held_back(inventory, p);
        let button = |ui: &mut Ui, text: &str, look| {
            ui.add_enabled(why.is_none(), styled(text, look))
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
        };
        if p.can_rollback || !p.rollback_note.is_empty() {
            let title = if p.removed { "Put this plugin back" } else { "Last change" };
            let note = [(MUTED, p.rollback_note.as_str())];
            let note = if p.rollback_note.is_empty() { &[][..] } else { &note[..] };
            let controls = if p.can_rollback { 140. } else { 0. };
            let pressed = option_row(ui, title, note, controls, |ui| {
                p.can_rollback
                    && if p.removed {
                        button(ui, "Restore plugin", Look::Primary)
                    } else {
                        button(ui, "Undo last change", Look::Plain)
                    }
            });
            if pressed {
                self.wanted = Some(Action::Rollback { name: p.name.clone() });
            }
        }
        if p.rollback_binaries {
            if p.can_rollback || !p.rollback_note.is_empty() {
                ui.separator();
            }
            let note = [(MUTED, "Keeps your current settings and player data.")];
            let (title, text) = if p.previous_version.is_empty() || p.previous_version == p.version {
                ("Previous version".to_owned(), "Go back to the previous version".to_owned())
            } else {
                let version = &p.previous_version;
                (format!("Previous version {version}"), format!("Go back to {version}"))
            };
            if option_row(ui, &title, &note, 236., |ui| button(ui, &text, Look::Plain)) {
                self.wanted = Some(Action::RollbackBinaries {
                    name: p.name.clone(),
                    compatibility_confirmed: false,
                });
            }
        }
    }

    /// Plain words for what this run's startup log says about the plugin.
    fn load_sentence(&self, p: &Plugin) -> (&'static str, egui::Color32) {
        let running = self.launch.is_some() || matches!(self.run_state, State::Starting | State::Running);
        if !running && !self.reports.contains_key(&p.name) {
            return ("The server isn't running.", MUTED);
        }
        if matches!(self.run_mode, ApiMode::Bypassed | ApiMode::Direct) {
            return ("Not loaded. This run started without plugins.", WARN);
        }
        if p.removed || !p.enabled {
            return ("Not loaded. The plugin is off for this run.", MUTED);
        }
        if self.reading.is_some() {
            return ("Checking this run's startup log…", MUTED);
        }
        match self.reports.get(&p.name) {
            Some(&"Failed") => ("Didn't load, according to this run's startup log.", WARN),
            Some(&"Dependency missing") => ("Didn't load because a plugin it needs is missing.", WARN),
            Some(&"Loaded") if !p.crash_marker => ("Loaded, according to this run's startup log.", GOOD),
            None if !p.crash_marker => ("Unknown. The startup log doesn't clearly mention this plugin.", MUTED),
            _ => ("Unknown. The plugin left a crash note, so check the startup log.", WARN),
        }
    }

    fn more(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        ui.add_space(6.);
        facts(ui, "plugin-facts", |ui| {
            if !p.removed {
                let (text, colour) = self.load_sentence(p);
                fact(ui, "This run", text, colour);
            }
            match self.verified.get(&p.name) {
                Some((version, at)) => fact(ui, "Last seen working", &format!("Version {version} ({at})"), TEXT),
                None => fact(ui, "Last seen working", "Not recorded yet", MUTED),
            }
            fact(ui, "Folder name", &p.name, TEXT);
            fact(ui, "Needs", &format!("ArkAPI {} or newer", version(&p.min_api_version)), TEXT);
            if !p.configs.is_empty() {
                fact(ui, "Settings files", &p.configs.join(", "), TEXT);
            }
            // A removed plugin has no folder to measure or read.
            if !p.removed {
                ui.colored_label(MUTED, "Folder size");
                self.data_size_ui(ui, p);
                ui.end_row();
            }
        });
        if p.prevent_unloading {
            ui.colored_label(
                MUTED,
                "The publisher doesn't allow this plugin to be unloaded while the server runs.",
            );
        }
        if !p.removed {
            self.changelog_ui(ui, p);
        }
        ui.add_space(8.);
        ui.strong("History");
        history(ui, inventory, Some(&p.name));
    }

    fn data_size_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        let measuring = self.size_job.as_ref().is_some_and(|(who, _)| who == &p.name);
        let waiting = self.size_job.is_some().then_some("Wait for the folder that is being measured.");
        let why = self.busy_reason().or(waiting);
        let mut measure = false;
        ui.horizontal_wrapped(|ui| {
            match self.sizes.get(&p.name) {
                _ if measuring => {
                    busy(ui);
                    ui.label("Measuring…");
                    return;
                }
                Some(Ok(size)) => {
                    let limit = if size.truncated { " or more" } else { "" };
                    ui.label(format!(
                        "{}{limit} in {} files",
                        crate::process::format_bytes(size.total_bytes),
                        size.files
                    ));
                    if let Some(data) = size.data_bytes {
                        ui.colored_label(MUTED, format!("{} of it is settings and data", crate::process::format_bytes(data)))
                            .on_hover_text("A database stored outside this folder isn't counted.");
                    }
                }
                Some(Err(why)) => {
                    ui.colored_label(WARN, format!("Couldn't measure it: {why}"));
                }
                None => {}
            }
            measure = spoken(ui.add_enabled(why.is_none(), styled("Measure", Look::Plain)), "Measure folder size")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked();
        });
        if measure {
            self.measure_size(ui.ctx(), p.name.clone(), p.enabled);
        }
    }

    fn changelog_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        let Some(file) = p.changelog_file.as_deref() else { return };
        let reading = self.changelog_job.as_ref().is_some_and(|(who, _)| who == &p.name);
        let waiting = self
            .changelog_job
            .is_some()
            .then_some("Wait for the other plugin's notes to be read.");
        let why = self.busy_reason().or(waiting);
        let mut load = false;
        match self.changelogs.get(&p.name) {
            _ if reading => busy_line(ui, format!("Reading {file}…")),
            Some(Ok(Some(notes))) => {
                ui.strong("What changed");
                egui::ScrollArea::vertical()
                    .id_salt(("plugin-changelog", &p.name))
                    .max_height(180.)
                    .show(ui, |ui| ui.add(egui::Label::new(&notes.text).wrap()));
                if notes.truncated {
                    ui.colored_label(MUTED, format!("Only the start of {} is shown.", notes.file));
                }
            }
            Some(Ok(None)) => {
                ui.colored_label(MUTED, format!("{file} is empty."));
            }
            Some(Err(why)) => {
                ui.colored_label(WARN, format!("Couldn't read {file}: {why}"));
            }
            None => {
                load = ui
                    .add_enabled(why.is_none(), styled("Read what changed", Look::Plain))
                    .on_disabled_hover_text(why.unwrap_or_default())
                    .clicked();
            }
        }
        if load {
            self.load_changelog(ui.ctx(), p.name.clone(), p.enabled);
        }
    }
}
