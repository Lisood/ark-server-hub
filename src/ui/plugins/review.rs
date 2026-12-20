//! Build a review of the exact operation. The engine is authoritative and checks again under lock.
use super::*;

pub(super) fn dependencies(ui: &mut Ui, inventory: &Inventory, name: &str, requires: &[String]) {
    let used_by = inventory
        .plugins
        .iter()
        .filter(|p| !p.removed && p.dependencies.iter().any(|d| d == name))
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>();
    if !requires.is_empty() {
        ui.label(format!("Requires: {}", requires.join(", ")));
    }
    if !used_by.is_empty() {
        ui.label(format!("Required by: {}", used_by.join(", ")));
    }
    if requires.is_empty() && used_by.is_empty() {
        ui.colored_label(MUTED, "No declared dependencies.");
    }
    for dep in requires {
        match inventory.plugins.iter().find(|p| p.name == *dep) {
            Some(p) if p.removed => {
                ui.colored_label(WARN, format!("Restore {dep} before using this plugin."));
            }
            Some(p) if !p.enabled => {
                ui.colored_label(WARN, format!("Turn on {dep} before using this plugin."));
            }
            None => {
                ui.colored_label(WARN, format!("Missing {dep}. Install it with this exact name first."));
            }
            _ => {}
        }
    }
}

fn description(action: &Action) -> (String, &'static str) {
    match action{
        Action::SwitchGroup{name,enabled:true,..}=>(format!("Turn on {name} and prerequisites"),"Review each required plugin. Each can run native code when ArkAPI starts."),
        Action::SwitchGroup{name,enabled:false,..}=>(format!("Turn off {name} and dependants"),"Review each affected plugin. Check permissions, economy, cluster protections and Advanced Messages first."),
        Action::Adopt{name}=>(format!("Adopt {name}"),"Record the current DLL, matching debug symbols and metadata as a local baseline. Verify the publisher first."),
        Action::Readopt{name,..}=>(format!("Trust local changes to {name}"),"Replace the recorded DLL and metadata fingerprints. This clears the previous package identity and defaults. The local code can run on the next enabled ArkAPI start."),
        Action::SetEnabled{name,enabled:true}=>(format!("Turn on {name}"),"Return the complete folder to ArkAPI. It can run native code on the next API start."),
        Action::SetEnabled{name,enabled:false}=>(format!("Turn off {name}"),"Move the complete folder out of the loader’s reach. Review permissions, economy, cluster protection and Advanced Messages."),
        Action::UpdateSelected{..}=>("Review selected updates".into(),"Every package is checked before any changes are made. An interrupted update recovers the whole group. After success you can roll back individual plugins."),
        Action::Install{..}=>("Review package".into(),"Check the publisher and package contents. Existing settings and data stay local. Verify migrations with the publisher first."),
        Action::SaveConfig{name,file,..}=>(format!("Save {name} / {file}"),"Replace the local settings after a revision check. Changes take effect on the next API start."),
        Action::StageConfig{name,file,..}=>(format!("Stage {name} / {file}"),"Store a protected proposal for this installation. Apply explicitly during maintenance. A restart alone leaves settings unchanged."),
        Action::ApplyConfig{name,file}=>(format!("Apply {name} / {file}"),"Publish the staged proposal only if the original settings still match."),
        Action::DiscardConfig{name,file}=>(format!("Discard staged {name} / {file}"),"Remove this proposal. The settings on disk stay unchanged."),
        Action::Rollback{name}=>(format!("Roll back {name}"),"Restore the eligible snapshot after verifying its contents and current state. Check compatibility first."),
        Action::RollbackBinaries{name,..}=>(format!("Restore the previous package for {name}"),"Keep current settings and player data. External migrations are separate."),
        Action::Remove{name}=>(format!("Remove {name}"),"Remove the plugin from use for every listed profile. Review dependencies, permissions and economy protection. External data stays in place."),
        Action::DeleteRetained{name,..}=>(format!("Delete retained data for {name}"),"Forget this removed plugin and delete its recovery snapshot, previous package and saved defaults. The export contains the last removed folder only. Any original adoption baseline stays in the private store. This cannot be undone in the Hub."),
    }
}

fn package_review(
    ui: &mut Ui,
    root: &std::path::Path,
    scan: &Scan,
    review: &mut Review,
    update_only: bool,
    checks: &crate::config::PluginChecks,
) -> bool {
    let mut blocked = false;
    if let Some(archive) = &review.archive {
        let pkg = &archive.package;
        let old = scan.inventory.plugins.iter().find(|p| p.name.eq_ignore_ascii_case(&pkg.name));
        if update_only && old.is_none_or(|p| p.removed) {
            ui.colored_label(WARN, "This plugin is not installed. Use Install from ZIP first.");
            blocked = true;
        }
        if let Some(plugin) = old {
            if checks.pinned.get(&plugin.name) == Some(&plugin.version) {
                ui.colored_label(WARN, "Version pinned. Unpin this plugin in Updates before changing it.");
                blocked = true;
            }
            let downgrade = plugin_feed::may_downgrade(&plugin.version, &pkg.version);
            ui.strong(format!(
                "{} {} from {} to {}",
                if downgrade { "Possible downgrade of" } else { "Update" },
                pkg.name,
                version(&plugin.version),
                version(&pkg.version)
            ));
            if !plugin.managed || !plugin.staged.is_empty() || plugin.name != pkg.name || !plugin.warnings.is_empty() {
                blocked = true;
                ui.colored_label(WARN, "Review the existing installation, its exact name and staged settings first.");
            }
            if plugin.removed {
                ui.label("Reinstall with settings and data from the verified removal snapshot.");
                if plugin.enabled {
                    ui.colored_label(WARN, "On at the next ArkAPI start.");
                }
            }
            if !plugin.enabled {
                ui.label("The plugin will stay off.");
            }
            if downgrade {
                ui.colored_label(
                    WARN,
                    "An older plugin may not understand current settings or player data. If the Hub finds a SQLite database during preparation, it will refuse this ZIP. Review compatibility under Versions first.",
                );
                tick(
                    ui,
                    &mut review.downgrade,
                    "I verified that this older version supports my current settings and data",
                );
                blocked |= !review.downgrade;
            }
            if !blocked {
                for file in plugin.configs.iter().filter(|file| pkg.files.contains(file)) {
                    if ui
                                .add_enabled(
                                    !review.comparison.busy(),
                                    styled(&format!("Reveal and compare {file}"), Look::Plain),
                                )
                                .on_hover_text(
                                    "Shows values on disk and shipped defaults, including credentials. Keep the local file or review safe defaults.",
                                )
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
                        ui.strong(format!("Apply safe changes to {file}"));
                        !ui.button("Keep local file").clicked()
                    })
                    .inner
                });
                blocked |= review.comparison.busy();
            }
        } else {
            ui.strong(format!("Install {} {}", pkg.name, version(&pkg.version)));
            ui.colored_label(WARN, "On at the next ArkAPI start.");
        }
        ui.label(format!("Minimum API version: {}", version(&pkg.min_api_version)));
        dependencies(ui, &scan.inventory, &pkg.name, &pkg.dependencies);
        if old.is_none_or(|p| p.enabled)
            && pkg.dependencies.iter().any(|dep| {
                !scan
                    .inventory
                    .plugins
                    .iter()
                    .any(|p| p.name == *dep && !p.removed && p.enabled && p.warnings.is_empty())
            })
        {
            blocked = true;
            ui.colored_label(WARN, "Resolve the required plugins before installing this package.");
        }
        ui.monospace(archive.path.display().to_string());
        ui.label(format!(
            "{} files, {} expanded",
            pkg.files.len(),
            crate::process::format_bytes(pkg.size)
        ));
        ui.collapsing("Package contents", |ui| {
            egui::ScrollArea::vertical()
                .max_height(150.)
                .show_rows(ui, 22., pkg.files.len(), |ui, rows| {
                    for row in rows {
                        ui.add(egui::Label::new(&pkg.files[row]).truncate());
                    }
                });
        });
        if let Some(notes) = &pkg.changelog {
            egui::CollapsingHeader::new(format!("Package changelog ({})", notes.file))
                .id_salt(("package-changelog", &pkg.name, &pkg.sha256))
                .default_open(true)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().max_height(160.).show(ui, |ui| {
                        ui.add(egui::Label::new(&notes.text).wrap());
                    });
                    if notes.truncated {
                        ui.colored_label(MUTED, "Showing the first 16 KiB of this changelog.");
                    }
                });
        } else {
            ui.colored_label(MUTED, "Package changelog: None included in this ZIP.");
        }
        ui.label("SHA-256");
        ui.monospace(&pkg.sha256);
        if let Some(url) = &archive.source {
            ui.label(format!("Approved release from {url}"));
            if let Some(release) = &archive.release {
                ui.label(format!("Reviewed source: {}", release.reviewed_source));
                ui.label(format!("Migration risk: {}", release.migration_risk));
                ui.label(format!("Review expires: {}", release.expiry_label()));
                if release.is_expired() {
                    ui.colored_label(WARN, "This reviewed release has expired. Cancel and check for updates again.");
                    blocked = true;
                }
            }
        } else {
            ui.colored_label(
                WARN,
                "Unverified origin. A fingerprint identifies these bytes but cannot confirm the publisher.",
            );
            tick(ui, &mut review.trusted, "I trust this specific archive to run native code");
            blocked |= !review.trusted;
        }
    }
    blocked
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
        let Some(review) = &mut self.review else { return };
        let mut confirm = false;
        let mut cancel = false;
        let mut blocked = !scan.inventory.warnings.is_empty();
        let (title, help) = description(&review.action);
        section(ui, &title, help, |ui| {
            let stage = matches!(review.action, Action::StageConfig { .. } | Action::DiscardConfig { .. });
            let destructive = matches!(
                review.action,
                Action::Remove { .. } | Action::DiscardConfig { .. } | Action::DeleteRetained { .. }
            );
            if let Action::DeleteRetained { export, .. } = &review.action {
                ui.label("Keep all maps and loaders stopped. The Hub will verify this export again before cleanup.");
                ui.monospace(export.display().to_string());
                tick(
                    ui,
                    &mut review.trusted,
                    "I have kept the exported data and no longer need the Hub's rollback copies",
                );
                let running = scan.maintenance.as_ref().is_some_and(|p| p.running().next().is_some());
                if running {
                    ui.colored_label(WARN, "Stop all running maps on this installation before cleanup.");
                }
                blocked |= !review.trusted || running;
            } else if !stage {
                if let Some(plan) = scan.maintenance.as_ref().filter(|plan| plan.running().next().is_some()) {
                    ui.strong("Running maps on this installation");
                    for map in plan.running() {
                        ui.label(map);
                    }
                    ui.label("The Hub checks packages, announces a five-minute countdown on every running map, saves them all and requests a graceful exit.");
                    ui.colored_label(WARN, "A failed stop cancels the change. Some maps may already be stopped.");
                    tick(ui, &mut review.maintenance, "Save and stop the running maps listed above");
                    blocked |= !review.maintenance;
                    if review.maintenance {
                        tick(
                            ui,
                            &mut review.restart_maps,
                            "Restart those maps in order and check plugin loads after each start",
                        );
                    }
                } else {
                    ui.label("Keep every map and loader on this installation stopped until the change finishes.");
                }
            }
            if let Action::Readopt {
                dll, metadata, symbols, ..
            } = &review.action
            {
                ui.label("DLL SHA-256");
                ui.monospace(dll);
                ui.label("PluginInfo.json SHA-256");
                ui.monospace(metadata);
                if let Some((leaf, hash)) = symbols {
                    ui.label(format!("{leaf} SHA-256"));
                    ui.monospace(hash);
                } else {
                    ui.label("No matching debug symbols on disk.");
                }
                tick(
                    ui,
                    &mut review.trusted,
                    "I verified these local files with the publisher and trust this code",
                );
                blocked |= !review.trusted;
            }
            if let Action::SwitchGroup { names, enabled, .. } = &review.action {
                for name in names {
                    let mut accepted = review.accepted.contains(name);
                    let label = if *enabled { "Turn on" } else { "Turn off" };
                    if tick(ui, &mut accepted, format!("{label} {name}")).changed() {
                        if accepted {
                            review.accepted.insert(name.clone());
                        } else {
                            review.accepted.remove(name);
                        }
                    }
                    blocked |= !accepted;
                }
            }
            if let Action::RollbackBinaries {
                compatibility_confirmed, ..
            } = &mut review.action
            {
                tick(ui,compatibility_confirmed,"I have publisher evidence that the previous version can read current settings and data, and a separate restore point for external data");
                blocked |= !*compatibility_confirmed;
            }
            if let Action::Rollback { name } = &review.action {
                if let Some(plugin) = scan.inventory.plugins.iter().find(|p| p.name == *name) {
                    ui.label(&plugin.rollback_note);
                }
            }
            if review.archive.is_some() || !review.additional.is_empty() {
                if !release_valid {
                    blocked = true;
                    ui.colored_label(
                        WARN,
                        "This approved release expired or is no longer qualified. Cancel and check for updates again.",
                    );
                }
                if !review.additional.is_empty() {
                    let bytes: u64 = review
                        .additional
                        .iter()
                        .filter_map(|r| r.archive.as_ref())
                        .map(|a| a.package.size)
                        .sum();
                    ui.strong(format!(
                        "{} plugins, {} expanded",
                        review.additional.len(),
                        crate::process::format_bytes(bytes)
                    ));
                    for (index, item) in review.additional.iter_mut().enumerate() {
                        blocked |= ui
                            .push_id(index, |ui| package_review(ui, &self.root, scan, item, true, &self.checks))
                            .inner;
                    }
                } else {
                    blocked |= package_review(ui, &self.root, scan, review, false, &self.checks);
                }
                tick(
                    ui,
                    &mut self.data_ready,
                    "I checked migration requirements and have a recovery plan for external data",
                );
                blocked |= !self.data_ready;
            }
            if let Action::SetEnabled { name, .. } | Action::Remove { name } = &review.action {
                if let Some(p) = scan.inventory.plugins.iter().find(|p| p.name == *name) {
                    dependencies(ui, &scan.inventory, name, &p.dependencies);
                }
            }
            if let Some(editor) = &self.editor {
                if !matches!(review.action, Action::DiscardConfig { .. }) {
                    editor.preview(ui);
                }
            }
            if Instant::now() >= review.expires {
                blocked = true;
                ui.colored_label(WARN, "Review expired. Cancel and review again.");
            }
            ui.horizontal_wrapped(|ui| {
                confirm = ui
                    .add_enabled(
                        !blocked && local && !self.stale,
                        styled("Confirm change", if destructive { Look::Danger } else { Look::Primary }),
                    )
                    .clicked();
                cancel = ui.button("Cancel").clicked()
                    || (ui.is_enabled() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)));
            });
        });
        if cancel || confirm {
            self.data_ready = false;
        }
        if cancel {
            self.review = None;
        }
        if confirm {
            let Some(mut review) = self.review.take() else { return };
            let action = if !review.additional.is_empty() {
                Some(Action::UpdateSelected {
                    packages: review.additional.iter().filter_map(Review::update).collect(),
                })
            } else if !review.merges.is_empty() {
                Some(Action::UpdateSelected {
                    packages: review.update().into_iter().collect(),
                })
            } else {
                None
            };
            let scan = scan.clone();
            let root = self.root.clone();
            self.writing = true;
            let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let progress = if review.maintenance {
                self.maintenance_cancel = Some(signal.clone());
                "Plugin maintenance in progress. Check each map in Overview."
            } else {
                "Rechecking the installation and applying the change…"
            };
            self.start(ui.ctx(), progress, move || {
                if Instant::now() >= review.expires || engine.plugin_profiles(&root)? != scan.profiles {
                    return Err("The review expired or affected profiles changed. Refresh and review again.".into());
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
                if review.maintenance {
                    let plan = scan.maintenance.as_ref().ok_or("Refresh the list of running maps.")?;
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
        let mut blocked = !scan.inventory.warnings.is_empty();
        let plugin = scan.inventory.plugins.iter().find(|p| p.name == name && !p.removed);
        let qualified = self.check_qualified(&name);
        let qualification_valid = qualified.as_ref().is_ok_and(|current| current == &release);

        section(
            ui,
            &format!("Review download for {name}"),
            "Review the catalogue evidence before downloading. Nothing is downloaded or installed until you continue.",
            |ui| {
                if let Some(p) = plugin {
                    if self.checks.pinned.get(&p.name) == Some(&p.version) {
                        ui.colored_label(WARN, "Version pinned. Unpin this plugin in Updates before updating it.");
                        blocked = true;
                    }
                    let downgrade = plugin_feed::may_downgrade(&p.version, &release.version);
                    ui.strong(format!(
                        "{} {} from {} to {}",
                        if downgrade { "Possible downgrade of" } else { "Download" },
                        p.name,
                        version(&p.version),
                        version(&release.version)
                    ));
                    if downgrade {
                        ui.colored_label(
                            WARN,
                            "This catalogue version appears older than the installed version. Review compatibility before continuing.",
                        );
                    }
                    if !p.managed || !p.staged.is_empty() || !p.warnings.is_empty() {
                        blocked = true;
                        ui.colored_label(WARN, "Resolve local warnings and staged settings before downloading an update.");
                    }
                    if p.version != installed {
                        blocked = true;
                        ui.colored_label(WARN, "The installed version changed. Cancel and check for updates again.");
                    }
                    dependencies(ui, &scan.inventory, &p.name, &p.dependencies);
                } else {
                    blocked = true;
                    ui.colored_label(WARN, "This plugin is no longer installed. Cancel and refresh.");
                }

                ui.label(format!("Reviewed source: {}", release.reviewed_source));
                ui.label(format!("Release changes: {}", release.release_changes));
                ui.label(format!("Dependency impact: {}", release.dependency_impact));
                ui.label(format!("Migration risk: {}", release.migration_risk));
                ui.label(format!("Package size: {}", crate::process::format_bytes(release.size)));
                ui.label("Expected SHA-256");
                ui.monospace(&release.sha256);
                ui.label(format!("Review expires: {}", release.expiry_label()));
                if !checked.is_empty() {
                    ui.colored_label(MUTED, format!("Catalogue checked at {checked}"));
                }

                if !release.review_metadata_complete() {
                    blocked = true;
                    ui.colored_label(WARN, "This catalogue entry is incomplete. Check for a Hub update.");
                }
                if release.is_expired() {
                    blocked = true;
                    ui.colored_label(WARN, "This reviewed release has expired. Check for updates again.");
                } else if Instant::now() >= review_expires {
                    blocked = true;
                    ui.colored_label(WARN, "Review expired. Cancel and review again.");
                } else if !qualification_valid {
                    blocked = true;
                    let reason = match &qualified {
                        Ok(_) => "The approved release changed. Check for updates again.",
                        Err(error) => error.as_str(),
                    };
                    ui.colored_label(WARN, reason);
                }

                ui.colored_label(
                    MUTED,
                    "Downloading saves a verified temporary ZIP for inspection only. Nothing is installed until you review and confirm the package.",
                );

                ui.horizontal_wrapped(|ui| {
                    start_download = ui
                        .add_enabled(
                            !blocked && local && !self.stale && self.job.is_none(),
                            styled("Download and review", Look::Primary),
                        )
                        .clicked();
                    cancel = ui.button("Cancel").clicked()
                        || (ui.is_enabled() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)));
                });
            },
        );

        if cancel {
            self.download_review = None;
            if !qualification_valid || release.is_expired() {
                let reason = if release.is_expired() {
                    "This reviewed release has expired. Check for updates again.".into()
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
                    && p.managed
                    && p.staged.is_empty()
                    && p.warnings.is_empty()
                    && self.checks.pinned.get(&p.name) != Some(&p.version)
            });
        if !valid_plugin || Instant::now() >= item.expires {
            self.error = "The plugin state or review changed. Refresh and review again.".into();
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
        self.start(ctx, "Downloading and verifying package…", move || {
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

    pub(super) fn updates(&mut self, ui: &mut Ui, inventory: &Inventory) {
        let installed = inventory.plugins.iter().filter(|p| !p.removed);
        let sources = plugin_feed::SOURCES
            .iter()
            .filter_map(|src| {
                installed
                    .clone()
                    .find(|p| p.name.eq_ignore_ascii_case(src.name))
                    .map(|p| (p.name.clone(), src))
            })
            .collect::<Vec<_>>();
        let names = installed
            .clone()
            .filter(|p| self.is_qualified_name(&p.name))
            .map(|p| p.name.clone())
            .collect::<Vec<_>>();
        let catalogue = !names.is_empty();

        let supported = sources.len();
        card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if installed
                    .clone()
                    .filter(|p| p.managed && p.staged.is_empty() && p.warnings.is_empty())
                    .take(2)
                    .count()
                    == 2
                    && ui
                        .add_enabled(self.ready(), styled("Update multiple ZIPs", Look::Plain))
                        .on_hover_text("Choose one ZIP for each installed plugin to review and update together.")
                        .clicked()
                {
                    self.choose_updates(ui.ctx(), None);
                }
                if !sources.is_empty() {
                    if ui
                        .add_enabled(
                            self.ready() && self.checking.is_none(),
                            styled("Check source versions", Look::Primary),
                        )
                        .on_hover_text("Read public version metadata for installed ArkShop and Permissions plugins from GitHub.")
                        .clicked()
                    {
                        self.check_projects(ui.ctx(), sources, true);
                    }
                } else if !catalogue {
                    ui.add_enabled(false, styled("Check for updates", Look::Plain))
                        .on_disabled_hover_text("No supported projects are installed.");
                }
                if catalogue && ui.add_enabled(self.ready(), styled("Check for updates", Look::Plain)).clicked() {
                    #[cfg(test)]
                    let test_check = self.test_release_check.clone();
                    self.start(ui.ctx(), "Checking release versions…", move || {
                        Ok(Outcome::Checked(
                            names
                                .into_iter()
                                .map(|name| {
                                    #[cfg(test)]
                                    let result = if let Some(check) = &test_check {
                                        check(&name)
                                    } else {
                                        plugin_feed::check(&name)
                                    };
                                    #[cfg(not(test))]
                                    let result = plugin_feed::check(&name);
                                    (name, result)
                                })
                                .collect(),
                        ))
                    });
                }
                if supported > 0 {
                    ui.colored_label(MUTED, format!("{supported} on GitHub    Published versions may differ."));
                } else if !catalogue {
                    ui.colored_label(MUTED, "No verified feed for these plugins. Choose a ZIP from the publisher.");
                }
            });
            if supported > 0 {
                ui.horizontal_wrapped(|ui| {
                    if tick(ui, &mut self.checks.automatic, "Check GitHub hourly while Server plugins is open")
                        .on_hover_text("Checks public metadata on raw.githubusercontent.com for this installation. No settings or installed versions are sent. Packages are never installed automatically.")
                        .changed() {
                        self.save_checks = true;
                        self.next_check = None;
                    }
                    if self.checking.is_some() {
                        busy(ui);
                        ui.label("Checking projects…");
                    } else if !self.checked_at.is_empty() {
                        ui.colored_label(MUTED, format!("Last check {}", self.checked_at));
                    }
                });
            }
        });
        for p in installed.clone() {
            crate::ui::mods::row_frame(ui, false, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), PLUGIN_BODY),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        let ready = self.ready() && inventory.warnings.is_empty() && p.warnings.is_empty();
                        let pinned = self.checks.pinned.get(&p.name) == Some(&p.version);
                        if p.managed {
                            row_menu(ui, &p.name, &p.name, |ui| {
                                if menu_item(ui, if pinned { "Unpin version" } else { "Pin installed version" }) {
                                    if pinned {
                                        self.checks.pinned.remove(&p.name);
                                    } else {
                                        self.checks.pinned.insert(p.name.clone(), p.version.clone());
                                    }
                                    self.save_checks = true;
                                    self.filtered = None;
                                }
                                if self.checks.skipped.contains_key(&p.name) {
                                    if menu_item(ui, "Resume version alerts") {
                                        self.checks.skipped.remove(&p.name);
                                        self.save_checks = true;
                                        self.filtered = None;
                                    }
                                } else if self.newer_source(p) && menu_item(ui, "Skip this source version") {
                                    if let Some(Ok(version)) = self.advisory.get(&p.name) {
                                        self.checks.skipped.insert(p.name.clone(), version.clone());
                                        self.save_checks = true;
                                        self.filtered = None;
                                    }
                                }
                            });
                        }
                        if !p.managed {
                            self.adopt_button(ui, p, ready);
                        } else if !p.staged.is_empty() {
                            if ui.add_enabled(self.ready(), styled("Staged settings", Look::Plain)).clicked() {
                                self.tab = 0;
                                self.query.clear();
                                self.filter = Filter::All;
                                self.rebuild_library(inventory);
                                self.selected = Some(p.name.clone());
                                self.drill = true;
                                self.detail = 1;
                            }
                        } else if pinned {
                            pill(ui, "Pinned", MUTED);
                        } else if ui
                            .add_enabled(ready, styled("Update from ZIP", Look::Plain))
                            .on_disabled_hover_text("Resolve warnings before updating.")
                            .clicked()
                        {
                            self.choose(ui.ctx(), None, Some(p.name.clone()));
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            badge(ui, p);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.;
                                ui.horizontal(|ui| {
                                    ui.add(egui::Label::new(egui::RichText::new(&p.name).strong()).truncate());
                                    ui.colored_label(MUTED, format!("v{}", version(&p.version)));
                                });
                                if !p.managed {
                                    ui.colored_label(MUTED, "Adopt this local plugin to manage updates.");
                                } else if !p.staged.is_empty() {
                                    ui.colored_label(WARN, "Apply or discard staged settings before updating.");
                                } else if !p.warnings.is_empty() {
                                    ui.colored_label(WARN, "Resolve warnings in Installed before updating.");
                                }
                                if plugin_feed::source(&p.name).is_some()
                                    || self.is_qualified_name(&p.name)
                                    || self.feeds.contains_key(&p.name)
                                {
                                    self.feed_ui(ui, p, inventory.warnings.is_empty());
                                } else if p.managed && p.staged.is_empty() && p.warnings.is_empty() {
                                    ui.colored_label(MUTED, "Manual update from a publisher ZIP");
                                }
                            });
                        });
                    },
                );
            });
        }
        // Removed plugins have no installed row, but their version hold still
        // applies to reinstalls. Keep the same explicit way out of that hold.
        for p in inventory.plugins.iter().filter(|p| p.removed) {
            if self.checks.pinned.get(&p.name) == Some(&p.version)
                && ui.button(format!("Unpin removed {} v{}", p.name, p.version)).clicked()
            {
                self.checks.pinned.remove(&p.name);
                self.save_checks = true;
                self.filtered = None;
            }
        }
        for src in plugin_feed::SOURCES
            .iter()
            .filter(|src| !installed.clone().any(|p| p.name.eq_ignore_ascii_case(src.name)))
        {
            ui.hyperlink_to(format!("Get {} from the official release page", src.name), src.releases);
        }
    }

    pub(super) fn feed_ui(&mut self, ui: &mut Ui, p: &Plugin, inventory_ok: bool) {
        let source = plugin_feed::source(&p.name);
        if let Some(src) = source {
            ui.horizontal_wrapped(|ui| {
                ui.hyperlink_to(format!("Official {} releases", src.name), src.releases);
                match self.advisory.get(&p.name) {
                    Some(Ok(remote)) => {
                        ui.label(format!("Source version: {remote}"));
                        if self.newer_source(p) {
                            pill(ui, "Newer source", ACCENT);
                        } else if self.checks.skipped.get(&p.name) == Some(remote) {
                            pill(ui, "Skipped", MUTED);
                        }
                    }
                    Some(Err(error)) => {
                        ui.colored_label(WARN, error);
                    }
                    None => {
                        ui.colored_label(MUTED, "Source version unchecked");
                    }
                }
            });
            if self.tab != 1 && matches!(self.advisory.get(&p.name), Some(Ok(_))) {
                ui.colored_label(
                    MUTED,
                    "GitHub can be ahead of or behind the published ZIP. Confirm the version on the official page.",
                );
            }
        }
        let qualified_now = self.is_qualified_name(&p.name);
        let stale_reason = self.feeds.get(&p.name).and_then(|feed| {
            let release = feed.release.as_ref()?;
            if release.is_expired() {
                Some("This reviewed release has expired. Check for updates again.".to_owned())
            } else if !self.release_still_qualified(&p.name, release) {
                Some(match self.check_qualified(&p.name) {
                    Ok(_) => "The approved release changed. Check for updates again.".to_owned(),
                    Err(error) => error,
                })
            } else {
                None
            }
        });
        if let Some(reason) = stale_reason {
            self.clear_obsolete_feed(&p.name, reason);
        }
        let Some(feed) = self.feeds.get(&p.name) else {
            if source.is_some() && !qualified_now {
                return;
            }
            ui.colored_label(
                MUTED,
                if qualified_now {
                    "Check the catalogue in Updates."
                } else {
                    "Manual updates from a local ZIP."
                },
            );
            return;
        };
        if !feed.error.is_empty() {
            ui.colored_label(WARN, &feed.error);
        }
        let Some(release) = feed.release.clone() else { return };
        let checked = feed.checked.clone();
        ui.label(format!("Catalogue version {} checked at {}", release.version, checked));
        if self.available(p).is_some()
            && ui
                .add_enabled(
                    self.ready() && inventory_ok && !p.removed && p.managed && p.staged.is_empty() && p.warnings.is_empty(),
                    styled("Review download", Look::Primary),
                )
                .on_hover_text("Review the source, changes, dependencies, migration risk, checksum, size and expiry before downloading.")
                .clicked()
        {
            match self.check_qualified(&p.name) {
                Ok(current) if current == release && !current.is_expired() && current.review_metadata_complete() => {
                    self.error.clear();
                    self.download_review = Some(DownloadReview {
                        name: p.name.clone(),
                        installed: p.version.clone(),
                        release: current,
                        checked,
                        expires: Instant::now() + Duration::from_secs(300),
                    });
                }
                Ok(_) => {
                    let reason = "The approved release changed. Check for updates again.".to_owned();
                    self.clear_obsolete_feed(&p.name, reason.clone());
                    self.error = reason;
                }
                Err(error) => {
                    self.clear_obsolete_feed(&p.name, error.clone());
                    self.error = error;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::draw_headless;

    #[test]
    fn newer_source_is_advisory_only_and_zip_updates_respect_staging() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut manager = Manager {
            tab: 1,
            ..Default::default()
        };
        let mut inventory = Inventory {
            revision: "revision".into(),
            plugins: vec![Plugin {
                name: "Permissions".into(),
                version: "1.1".into(),
                managed: true,
                ..Default::default()
            }],
            warnings: vec![],
            history: vec![],
        };
        let draw = |manager: &mut Manager, inventory: &Inventory| {
            draw_headless(&ctx, egui::vec2(920., 800.), vec![], &mut |ui| manager.updates(ui, inventory))
        };
        let result = draw(&mut manager, &inventory);
        assert!(!result.named("Check source versions").unwrap().2);
        assert!(!result.named("Update from ZIP").unwrap().2);
        assert!(manager.job.is_none());
        manager.advisory.insert("Permissions".into(), Ok("1.2".into()));
        let result = draw(&mut manager, &inventory);
        assert!(result.text.contains("Source version: 1.2") && result.text.contains("Published versions may differ"));
        assert!(result.named("Review download").is_none());
        assert!(result.named("Download and review").is_none());
        assert!(manager.available(&inventory.plugins[0]).is_none());
        inventory.plugins[0].staged.push("config.json".into());
        let staged = draw(&mut manager, &inventory);
        assert!(staged.named("Update from ZIP").is_none());
        assert!(!staged.named("Staged settings").unwrap().2);
        assert!(staged.text.contains("Source version: 1.2"));
        inventory.plugins[0].managed = false;
        assert!(draw(&mut manager, &inventory).named("Update from ZIP").is_none());
        assert!(manager.job.is_none() && manager.review.is_none());
    }
}
