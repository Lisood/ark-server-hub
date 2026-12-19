//! Read access is optional. Opening this screen never contacts a destination.
use super::*;
use crate::offsite::browse::{Action, Entry, Kind, Outcome, Page, Task};
use std::sync::atomic::Ordering;

#[derive(Default)]
pub(super) struct Browser {
    page: Option<Page>,
    selected: Option<usize>,
    task: Option<Task>,
    cancelling: bool,
    password: String,
    output: Option<PathBuf>,
    trusted: bool,
    error: Option<String>,
    saved: Option<Outcome>,
    revision: u64,
    preview: bool,
    preview_progress: bool,
    allow_quiet: bool,
    filter: Option<Kind>,
    offset: usize,
    filtered: Vec<usize>,
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::World => "Server world",
        Kind::Settings => "Hub settings",
        Kind::Disaster => "Full Hub recovery",
    }
}

fn extension(kind: Kind) -> &'static str {
    if kind == Kind::Settings {
        "json"
    } else {
        "zip"
    }
}

fn valid_output(path: &Path, kind: Kind) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(crate::paths::valid_transfer_component)
        && path.extension().is_some_and(|e| e.eq_ignore_ascii_case(extension(kind)))
}

fn suggested_name(entry: &Entry) -> String {
    if crate::paths::valid_transfer_component(&entry.name) && valid_output(Path::new(&entry.name), entry.kind) {
        entry.name.clone()
    } else {
        format!("verified-backup.{}", extension(entry.kind))
    }
}

impl Browser {
    pub(super) fn preview(screen: &str) -> Self {
        let samples = [
            ("worlds", "TheIsland_WP_19.12.2026_04.30.00.zip", "20261219T043000Z", 824),
            ("settings", "config-20261219-030000.json", "20261219T030000Z", 1),
            ("disaster", "hub.zip", "20261219T010000Z", 42),
            ("worlds", "ScorchedEarth_WP_18.12.2026_05.15.00.zip", "20261218T051500Z", 618),
        ];
        let items = samples
            .into_iter()
            .map(|(folder, name, when, mib)| {
                let key = format!("ark/{folder}/{when}-0123456789abcdef0123456789abcdef/{name}.ashb");
                crate::offsite::browse::parse("ark", &key, mib * 1024 * 1024).expect("valid screenshot sample")
            })
            .collect();
        let mut browser = Self::default();
        browser.page = Some(Page { items });
        browser.preview = true;
        browser.refilter();
        if screen != "remote-browser" {
            browser.select(Some(if screen == "remote-download" { 0 } else { 1 }));
            match screen {
                "remote-verified" => {
                    browser.saved = Some(Outcome::Settings(PathBuf::from(
                        r"C:\Hub\settings-history\config-20261219-030000.json",
                    )))
                }
                "remote-error" => {
                    browser.error = Some("Authentication failed. Check the recovery password, file integrity and free space.".into())
                }
                "remote-download" => browser.preview_progress = true,
                _ => {}
            }
        }
        browser
    }

    fn refilter(&mut self) {
        self.offset = 0;
        self.filtered.clear();
        if let Some(page) = &self.page {
            self.filtered.extend(
                page.items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| self.filter.is_none_or(|k| k == item.kind))
                    .map(|(i, _)| i),
            );
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn navigation(&mut self, ui: &mut Ui) {
        if !self.busy() && !self.preview_progress && self.selected.is_some() && ui.button("Back to backup list").clicked() {
            self.select(None);
        }
    }

    fn select(&mut self, index: Option<usize>) {
        self.password.zeroize();
        self.selected = index;
        self.output = None;
        self.trusted = false;
        self.allow_quiet = false;
        self.saved = None;
        self.error = None;
        self.revision = self.revision.wrapping_add(1);
    }

    fn start(&mut self, result: Result<Task, String>) {
        self.error = None;
        self.cancelling = false;
        match result {
            Ok(task) => self.task = Some(task),
            Err(reason) => self.error = Some(reason),
        }
    }

    fn poll(&mut self, ui: &mut Ui) {
        let Some(task) = &self.task else { return };
        let result = match task.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Disconnected) => Err("The operation stopped unexpectedly. Try again.".into()),
            Err(TryRecvError::Empty) => {
                ui.ctx().request_repaint_after(no_faster(Duration::from_millis(200)));
                return;
            }
        };
        self.task = None;
        match result {
            Ok(Outcome::Listed(page)) => {
                self.select(None);
                self.page = Some(page);
                self.refilter();
            }
            Ok(saved) => self.saved = Some(saved),
            Err(reason) => self.error = Some(reason),
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, service: &Service, world: Option<World<'_>>, generation: u64) -> Option<super::Handoff> {
        self.poll(ui);
        let entry = self.selected.and_then(|index| self.page.as_ref()?.items.get(index)).cloned();
        let mut handoff = None;
        if self.task.is_some() || self.preview_progress {
            section(ui, if entry.is_some() { "Download and verify" } else { "List backups" }, "", |ui| {
                if self.cancelling {
                    busy_line(ui, "Cancelling...");
                } else {
                    if let Some(item) = &entry {
                        ui.add(egui::Label::new(&item.name).wrap());
                        progress(
                            ui,
                            item,
                            self.task
                                .as_ref()
                                .map_or(item.size * 62 / 100, |task| task.progress.load(Ordering::Relaxed)),
                        );
                    } else {
                        let count = self.task.as_ref().map_or(0, |task| task.progress.load(Ordering::Relaxed));
                        busy_line(ui, format!("Reading backup names… {count} items scanned"));
                    }
                    let label = if entry.is_some() { "Cancel download" } else { "Cancel listing" };
                    if ui.button(label).clicked() {
                        if let Some(task) = &self.task {
                            task.cancel();
                        }
                        self.cancelling = true;
                    }
                }
            });
        } else if let Some(entry) = entry {
            card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    card_title(ui, kind_label(entry.kind));
                    if self.saved.is_some() {
                        pill(ui, "Verified", GOOD);
                    }
                    if entry.encrypted {
                        pill(ui, "Encrypted", LINK);
                    }
                });
                ui.add(egui::Label::new(RichText::new(&entry.name).strong()).wrap().selectable(true));
                ui.colored_label(MUTED, summary(&entry));
                ui.add_space(4.0);
                ui.colored_label(MUTED, "Remote path");
                ui.add(egui::Label::new(RichText::new(&entry.key).monospace()).wrap().selectable(true));
                if let Some(reason) = &self.error {
                    announce(ui, reason, true);
                }
                if self.saved.is_none() {
                    self.actions(ui, service, world, generation, &entry);
                }
            });
            if let Some(outcome) = &self.saved {
                card(ui, |ui| {
                    handoff = completed(ui, outcome, &entry);
                });
            }
        } else {
            self.list(ui, service);
        }
        if let Some(reason) = self.error.as_ref().filter(|_| self.selected.is_none()) {
            announce(ui, reason, true);
        }
        handoff
    }

    fn list(&mut self, ui: &mut Ui, service: &Service) {
        section(
            ui,
            "Browse remote backups",
            "Listing can reveal copies from other Hub installations that share this backup folder.",
            |ui| {
                ui.label("For S3, grant ListBucket only for the backup prefix and GetObject only for its files. Network folders need list and read access.");
                let loaded = self.page.is_some();
                let label = if loaded { "Refresh list" } else { "List backups" };
                let mark = if loaded { icon::REFRESH } else { icon::FOLDER };
                if icon_button(ui, mark, label, if loaded { Look::Plain } else { Look::Primary }).clicked() && !self.preview {
                    self.start(service.browse());
                    ui.ctx().request_repaint();
                    return;
                }
                if !loaded {
                    return;
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    for kind in [None, Some(Kind::World), Some(Kind::Settings), Some(Kind::Disaster)] {
                        let label = kind.map_or("All backups", kind_label);
                        let tab = ui.add(egui::Button::new(label).selected(self.filter == kind));
                        if tab.clicked() {
                            self.filter = kind;
                            self.refilter();
                        }
                        spoken_tab(&tab, label, self.filter == kind);
                    }
                });
                let Some(page) = &self.page else { return };
                let count = self.filtered.len();
                if count == 0 {
                    ui.label(if page.items.is_empty() {
                        "No Hub backups found. Check the saved destination and folder."
                    } else {
                        "No backups of this type found."
                    });
                    return;
                }
                const ROWS: usize = 50;
                let end = (self.offset + ROWS).min(count);
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{}–{end} of {count}, newest first", self.offset + 1));
                    if self.offset > 0 && ui.button("Previous page").clicked() {
                        self.offset = self.offset.saturating_sub(ROWS);
                    }
                    if end < count && ui.button("Next page").clicked() {
                        self.offset = end;
                    }
                });
                let mut choice = None;
                egui::ScrollArea::vertical()
                    .id_salt(("remote-backups", self.revision, self.offset, self.filter.map(kind_label)))
                    .max_height(320.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for &index in self.filtered.iter().skip(self.offset).take(ROWS) {
                            let entry = &page.items[index];
                            let label = format!("{}    {}\n{}", kind_label(entry.kind), entry.name, summary(entry));
                            let button = egui::Button::new(format!("Review {label}"))
                                .wrap()
                                .min_size(egui::vec2(ui.available_width(), 60.0));
                            if spoken(ui.add(button), &format!("Review {label}")).clicked() && !self.preview {
                                choice = Some(index);
                            }
                        }
                    });
                if let Some(index) = choice {
                    self.select(Some(index));
                    ui.ctx().request_repaint();
                }
            },
        );
    }

    fn actions(&mut self, ui: &mut Ui, service: &Service, world: Option<World<'_>>, generation: u64, entry: &Entry) {
        ui.separator();
        let mut settings = service.settings();
        if self.preview {
            settings.quiet_start = 18;
            settings.quiet_end = 23;
        }
        let status = service.status();
        let busy = status.checking || status.active.is_some();
        if settings.quiet_start != settings.quiet_end {
            ui.label(format!(
                "Quiet hours {:02}:00–{:02}:00 stop downloads unless you confirm an exception. Uploads stay paused during quiet hours.",
                settings.quiet_start, settings.quiet_end
            ));
            tick(
                ui,
                &mut self.allow_quiet,
                "Allow this download during quiet hours at the configured speed limit",
            );
        } else {
            ui.label("The configured upload speed limit also applies to downloads.");
        }
        let held = settings.quiet_now() && !self.allow_quiet;
        if held {
            ui.colored_label(WARN, "Quiet hours are active. Confirm this download above or wait until they end.");
        }
        let key = ("remote-save", generation, self.revision);
        if entry.encrypted {
            ui.push_id(key, |ui| secret(ui, "Original recovery password", &mut self.password));
        } else {
            banner(
                ui,
                WARN,
                "The destination protects this copy. File checks alone cannot prove who created it.",
                None,
            );
        }
        let ready = !busy && !held && (!entry.encrypted || !self.password.is_empty());
        ui.add_space(4.0);
        ui.strong("Save a verified copy");
        ui.label("Choose a new file in a private folder. The saved file is readable without a password. Existing files stay untouched.");
        if entry.kind == Kind::Disaster {
            banner(
                ui,
                WARN,
                "This archive includes local credentials. Keep it private and use the full Hub recovery guide before restoring it.",
                None,
            );
        }
        if icon_button(ui, icon::FOLDER, "Save as...", Look::Plain).clicked() {
            let name = suggested_name(entry);
            let ext = extension(entry.kind);
            start_pick(
                ui.ctx(),
                key,
                Box::new(move || filtered(picker(), &[("Backup", &[ext])]).set_file_name(name).save_file()),
            );
        }
        if let Some(path) = finished_pick(ui.ctx(), key) {
            self.output = Some(path);
        }
        let mut action = None;
        if let Some(path) = &self.output {
            ui.add(egui::Label::new(path.to_string_lossy().as_ref()).wrap());
            if !path.is_absolute() || !valid_output(path, entry.kind) {
                ui.colored_label(WARN, format!("Choose a new .{} file with a full path.", extension(entry.kind)));
            } else if icon_button_if(ui, ready, icon::SAVE, "Download and verify", Look::Primary).clicked() {
                action = Some(Action::Save(path.clone()));
            }
        }
        if entry.kind != Kind::Disaster {
            ui.separator();
            ui.strong("Prepare for local restore");
            let target = match (entry.kind, world) {
                (Kind::World, Some((server, _, None))) if crate::backup::own_file(&entry.name, &server.map).is_none() => {
                    ui.label(format!("Choose a backup for {} to prepare it for this server.", server.map));
                    None
                }
                (Kind::World, Some((server, _, None))) => {
                    ui.add(
                        egui::Label::new(format!(
                            "Add a verified copy to the backups for {} ({}). The running world stays unchanged.",
                            server.name, server.map
                        ))
                        .wrap(),
                    );
                    Some((
                        "Add to world backups",
                        Action::World {
                            dir: server.backups_dir(),
                            map: server.map.clone(),
                            endpoint: server.endpoint.clone(),
                        },
                    ))
                }
                (Kind::World, Some((_, _, Some(problem)))) => {
                    ui.label(problem);
                    None
                }
                (Kind::World, None) => {
                    ui.label("Open Remote copies from a server’s Backups screen to add this world to that server.");
                    None
                }
                (Kind::Settings, _) if entry.encrypted => {
                    ui.label("Add a verified copy to Earlier settings for review. Your current Hub settings stay unchanged.");
                    ui.colored_label(
                        WARN,
                        "If current settings become unreadable, the Hub can recover from this history automatically.",
                    );
                    Some(("Add to Earlier settings", Action::Settings))
                }
                _ => {
                    ui.label("Only settings encrypted by the Hub can be added to Earlier settings.");
                    None
                }
            };
            if let Some((label, target)) = target {
                tick(ui, &mut self.trusted, "I trust the source of this backup");
                if icon_button_if(ui, ready && self.trusted, icon::IMPORT, label, Look::Plain).clicked() {
                    action = Some(target);
                }
            }
        }
        if let Some(action) = action.filter(|_| !self.preview) {
            let result = service.fetch(entry.clone(), std::mem::take(&mut self.password), action, self.allow_quiet);
            self.revision = self.revision.wrapping_add(1);
            if result.is_ok() {
                self.allow_quiet = false;
            }
            self.start(result);
            ui.ctx().request_repaint();
        }
    }
}

fn summary(item: &Entry) -> String {
    let protection = if item.encrypted {
        "Hub encrypted"
    } else {
        "Destination protection"
    };
    format!("{}, {}, {protection}", item.when, format_bytes(item.size))
}

fn progress(ui: &mut Ui, entry: &Entry, bytes: u64) {
    if entry.size == 0 || bytes >= entry.size {
        busy_line(ui, "Checking the downloaded backup...");
        return;
    }
    let fraction = bytes as f64 / entry.size as f64;
    let text = format!("{} of {} ({:.0}%)", format_bytes(bytes), format_bytes(entry.size), fraction * 100.0);
    let bar = ui.add(egui::ProgressBar::new(fraction as f32).text(text.clone()));
    ui.ctx().accesskit_node_builder(bar.id, |node| {
        node.set_role(egui::Role::ProgressIndicator);
        node.set_label(format!("Downloading {}", entry.name));
        node.set_value(text);
        node.set_numeric_value(fraction * 100.0);
        node.set_min_numeric_value(0.0);
        node.set_max_numeric_value(100.0);
    });
}

fn completed(ui: &mut Ui, outcome: &Outcome, entry: &Entry) -> Option<Handoff> {
    let path = match outcome {
        Outcome::Saved(path) | Outcome::World(path) | Outcome::Settings(path) => path,
        Outcome::Listed(_) => return None,
    };
    card_title(ui, "Download complete");
    announce(ui, "Downloaded and verified. Nothing was restored.", false);
    ui.add_space(4.0);
    entry_row(ui, |ui| {
        ui.colored_label(MUTED, "Saved to");
        ui.add(
            egui::Label::new(RichText::new(path.to_string_lossy()).monospace())
                .wrap()
                .selectable(true),
        );
    });
    ui.add_space(6.0);
    ui.strong("Verification details");
    if entry.encrypted {
        ui.label("The entire encrypted download was authenticated with the original recovery password.");
    }
    if matches!(outcome, Outcome::Saved(_) | Outcome::Settings(_)) {
        ui.label(match entry.kind {
            Kind::World => "The world matches the map in the backup name. File paths, sizes and checksums passed. Server ownership and game startup were not tested.",
            Kind::Settings => "The settings file was parsed without applying it or opening saved credentials.",
            Kind::Disaster => "The manifest, platform, settings and included databases passed their checks. Credentials stayed sealed.",
        });
    }
    if matches!(outcome, Outcome::World(_)) {
        ui.label("The verified copy is available in world backups. Review it there before deciding whether to restore.");
    }
    match outcome {
        Outcome::World(_) if primary(ui, "Review world backups").clicked() => Some(Handoff::World),
        Outcome::Settings(_) if primary(ui, "Open Earlier settings").clicked() => Some(Handoff::Settings),
        Outcome::Saved(_) if entry.kind == Kind::Disaster => {
            ui.label("Keep this archive private. Follow the full Hub recovery guide before restoring files.");
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{draw_headless, test_app};

    #[test]
    fn verified_receipt_distinguishes_the_remote_key_and_local_destination() {
        let ctx = egui::Context::default();
        let app = test_app(&ctx);
        let mut browser = Browser::preview("remote-verified");
        let mut draw = |ui: &mut Ui| {
            browser.navigation(ui);
            assert!(browser.show(ui, &app.engine.offsite, None, 5).is_none());
        };
        let size = egui::vec2(390.0, 1500.0);
        let result = draw_headless(&ctx, size, vec![], &mut draw);
        for label in ["Remote path", "Saved to", "Nothing was restored", "Verification details"] {
            assert!(result.text.contains(label), "{}", result.text);
        }
        assert!(result.named("Open Earlier settings").is_some());
        let list = crate::ui::tests::click_named(&ctx, size, "Back to backup list", &mut draw);
        assert!(list.named("Open Earlier settings").is_none());
        assert!(browser.saved.is_none() && !browser.busy());
    }

    #[test]
    fn browsing_is_explicit_and_details_do_not_start_downloads() {
        let ctx = egui::Context::default();
        let app = test_app(&ctx);
        let mut browser = Browser::default();
        let draw = |browser: &mut Browser| {
            draw_headless(&ctx, egui::vec2(380.0, 1500.0), Vec::new(), &mut |ui| {
                assert!(browser.show(ui, &app.engine.offsite, None, 5).is_none());
            })
        };
        let initial = draw(&mut browser);
        assert!(initial.named("List backups").is_some());
        assert!(!browser.busy() && browser.error.is_none());
        browser = Browser::preview("remote-browser");
        browser.preview = false;
        let rows = draw(&mut browser);
        assert_eq!(rows.nodes.iter().filter(|(_, name, _, _)| name.starts_with("Review ")).count(), 4);
        browser.select(Some(1));
        browser.password = "sensitive-value".into();
        let details = draw(&mut browser);
        assert!(details.named("Original recovery password").is_some());
        assert!(details.named("Add to Earlier settings").unwrap().2);
        assert!(!details.text.contains("sensitive-value"));
        assert!(details.nodes.iter().all(|(_, name, _, _)| !name.contains("sensitive-value")));
        browser.trusted = true;
        browser.select(Some(2));
        let disaster = draw(&mut browser);
        assert!(browser.password.is_empty() && !browser.trusted && !browser.busy());
        assert!(disaster.named("Save as...").is_some());
        assert!(disaster.named("Add to Earlier settings").is_none());
        browser.page.as_mut().unwrap().items[1].encrypted = false;
        browser.select(Some(1));
        let unprotected = draw(&mut browser);
        assert!(unprotected.named("Add to Earlier settings").is_none());
        assert!(unprotected.named("Original recovery password").is_none());
    }

    #[test]
    fn changing_type_returns_to_first_page_and_selection_resets_quiet_consent() {
        let mut browser = Browser::preview("remote-browser");
        browser.offset = 50;
        browser.filter = Some(Kind::World);
        browser.refilter();
        assert_eq!(browser.filtered, [0, 3]);
        assert_eq!(browser.offset, 0);
        browser.allow_quiet = true;
        browser.select(Some(3));
        assert!(!browser.allow_quiet);
        browser.filter = None;
        browser.refilter();
        assert_eq!(browser.filtered, [0, 1, 2, 3]);
    }

    #[test]
    fn picker_only_suggests_a_safe_filename_of_the_expected_type() {
        let mut browser = Browser::preview("remote-browser");
        let entry = &mut browser.page.as_mut().unwrap().items[1];
        assert_eq!(suggested_name(entry), "config-20261219-030000.json");
        for name in ["../config.json", "NUL.json", "config.zip", "backup.cmd", "config:stream.json"] {
            entry.name = name.to_string();
            assert_eq!(suggested_name(entry), "verified-backup.json");
        }
    }
}
