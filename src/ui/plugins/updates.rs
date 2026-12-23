//! Newer versions and the version lock. A check only reads version numbers; a download always goes through a review.
use super::*;

impl Manager {
    fn sources(inventory: &Inventory) -> Vec<(String, &'static plugin_feed::Source)> {
        let installed = inventory.plugins.iter().filter(|p| !p.removed);
        installed
            .filter_map(|p| plugin_feed::source(&p.name).map(|source| (p.name.clone(), source)))
            .collect()
    }

    fn catalogued(&self, inventory: &Inventory) -> Vec<String> {
        let installed = inventory.plugins.iter().filter(|p| !p.removed);
        installed
            .filter(|p| self.is_qualified_name(&p.name))
            .map(|p| p.name.clone())
            .collect()
    }

    pub(super) fn checkable(&self, inventory: &Inventory) -> bool {
        !Self::sources(inventory).is_empty() || !self.catalogued(inventory).is_empty()
    }

    pub(super) fn check_updates(&mut self, ctx: &egui::Context, inventory: &Inventory) {
        self.check_projects(ctx, Self::sources(inventory), true);
        let names = self.catalogued(inventory);
        if names.is_empty() {
            return;
        }
        #[cfg(test)]
        let test_check = self.test_release_check.clone();
        self.start(ctx, "Checking for updates…", move || {
            let check = |name: &str| {
                #[cfg(test)]
                if let Some(check) = &test_check {
                    return check(name);
                }
                plugin_feed::check(name)
            };
            Ok(Outcome::Checked(
                names
                    .into_iter()
                    .map(|name| {
                        let result = check(&name);
                        (name, result)
                    })
                    .collect(),
            ))
        });
    }

    /// The hourly check stays off until the owner turns it on: GitHub sees this PC's address.
    pub(super) fn automatic_item(&mut self, ui: &mut Ui, inventory: &Inventory) {
        if Self::sources(inventory).is_empty() && !self.checks.automatic {
            return;
        }
        if menu_toggle(ui, "Check every hour", &mut self.checks.automatic) {
            self.save_checks = true;
            self.next_check = None;
        }
        egui::Frame::new().inner_margin(egui::Margin::symmetric(10, 2)).show(ui, |ui| {
            ui.colored_label(
                MUTED,
                "Only while this page is open. Reads version\nnumbers from GitHub. Never installs anything.",
            );
        });
    }

    pub(super) fn check_summary(&self, ui: &mut Ui) {
        if self.checking.is_some() {
            busy_line(ui, "Checking for updates…");
            return;
        }
        if self.checked_at.is_empty() {
            return;
        }
        if let Some((name, why)) = self.advisory.iter().find_map(|(name, r)| Some((name, r.as_ref().err()?))) {
            ui.colored_label(WARN, format!("Couldn't check {name}. {why}"));
            return;
        }
        let names = self.advisory.keys().map(String::as_str).collect::<Vec<_>>().join(" and ");
        ui.colored_label(MUTED, format!("Checked {names} at {}.", self.checked_at));
    }

    pub(super) fn locked(&self, p: &Plugin) -> bool {
        self.checks.pinned.get(&p.name) == Some(&p.version)
    }

    /// Menu entries for the version lock, a version the owner chose to skip and files replaced by hand.
    pub(super) fn version_items(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        let locked = self.locked(p);
        if menu_item(ui, if locked { "Unlock version" } else { "Lock version" }) {
            self.set_lock(p, !locked);
        }
        if self.checks.skipped.contains_key(&p.name) && menu_item(ui, "Stop skipping a version") {
            self.checks.skipped.remove(&p.name);
            self.save_checks = true;
            self.filtered = None;
        }
        // A plugin can look fine here while its replaced files still stop the next start, and that error names this item.
        if p.managed && !p.removed && (p.warnings.is_empty() || p.files_changed) {
            let why = self.use_files_why(inventory, p);
            if menu_item_if(ui, why.is_none(), "Use these files", why.unwrap_or_default()) {
                self.use_files(ui.ctx(), p);
            }
        }
    }

    fn set_lock(&mut self, p: &Plugin, on: bool) {
        if on {
            self.checks.pinned.insert(p.name.clone(), p.version.clone());
        } else {
            self.checks.pinned.remove(&p.name);
        }
        self.save_checks = true;
        self.filtered = None;
    }

    /// A lock outlives the plugin, so a removed plugin needs the same way out of it before it can be added again.
    pub(super) fn lock_notice(&mut self, ui: &mut Ui, p: &Plugin) {
        if !self.locked(p) {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(MUTED, format!("Locked to version {}. Updates are blocked.", version(&p.version)));
            if spoken(ui.button("Unlock"), &format!("Unlock {}", p.name)).clicked() {
                self.set_lock(p, false);
            }
        });
    }

    pub(super) fn update_ui(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        self.lock_notice(ui, p);
        if let Some(source) = plugin_feed::source(&p.name) {
            match self.advisory.get(&p.name).cloned() {
                Some(Ok(remote)) if self.newer_source(p) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(ACCENT, format!("Version {remote} may be out."));
                        if ui.button("Skip this version").clicked() {
                            self.checks.skipped.insert(p.name.clone(), remote);
                            self.save_checks = true;
                            self.filtered = None;
                        }
                    });
                    ui.colored_label(
                        MUTED,
                        "This number comes from the plugin's source code, which can be ahead of the download. Check the page first.",
                    );
                }
                Some(Err(why)) => {
                    ui.colored_label(WARN, why);
                }
                Some(Ok(remote)) if self.checks.skipped.get(&p.name) == Some(&remote) => {
                    ui.colored_label(MUTED, format!("You chose to skip version {remote}."));
                }
                Some(Ok(remote)) => {
                    ui.colored_label(MUTED, format!("Version in the plugin's source code: {remote}"));
                }
                None => {}
            }
            ui.hyperlink_to(format!("{} download page", source.name), source.releases);
        }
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
        let Some(feed) = self.feeds.get(&p.name) else { return };
        if !feed.error.is_empty() {
            ui.colored_label(WARN, &feed.error);
        }
        let Some(release) = feed.release.clone() else { return };
        let checked = feed.checked.clone();
        if self.available(p).is_none() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ACCENT, format!("Version {} is ready to download.", release.version));
            let why = self.held_back(inventory, p);
            if ui
                .add_enabled(why.is_none(), styled("Review download", Look::Primary))
                .on_hover_text("See what changes before anything is downloaded.")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                self.review_download(p, release, checked);
            }
        });
    }

    fn review_download(&mut self, p: &Plugin, release: plugin_feed::Release, checked: String) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{click_named, draw_headless};

    #[test]
    fn a_newer_source_version_is_only_advice_and_never_offers_a_download() {
        let ctx = egui::Context::default();
        apply(&ctx);
        let size = egui::vec2(920., 800.);
        let mut manager = Manager::default();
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
        assert!(manager.checkable(&inventory));
        let draw = |manager: &mut Manager, inventory: &Inventory| {
            draw_headless(&ctx, size, vec![], &mut |ui| manager.details(ui, inventory, &inventory.plugins[0]))
        };
        assert!(!draw(&mut manager, &inventory).named("Update from ZIP").unwrap().2);
        manager.advisory.insert("Permissions".into(), Ok("1.2".into()));
        let newer = draw(&mut manager, &inventory);
        assert!(newer.text.contains("Version 1.2 may be out.") && newer.text.contains("can be ahead of the download"));
        assert!(newer.named("Review download").is_none() && newer.named("Download and review").is_none());
        assert!(manager.available(&inventory.plugins[0]).is_none());
        inventory.plugins[0].staged.push("config.json".into());
        let staged = draw(&mut manager, &inventory);
        assert!(staged.named("Update from ZIP").unwrap().2 && staged.text.contains("Version 1.2 may be out."));
        inventory.plugins[0].staged.clear();
        click_named(&ctx, size, "Skip this version", &mut |ui| {
            manager.details(ui, &inventory, &inventory.plugins[0])
        });
        assert!(manager.save_checks && !manager.newer_source(&inventory.plugins[0]));
        manager.checks.pinned.insert("Permissions".into(), "1.1".into());
        assert!(draw(&mut manager, &inventory).named("Update from ZIP").unwrap().2);
        assert!(manager.job.is_none() && manager.review.is_none() && manager.wanted.is_none());
    }
}
