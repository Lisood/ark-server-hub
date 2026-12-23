use super::*;
use crate::plugins::rebind::Review as StoreReview;

#[derive(Default)]
pub(super) struct Recovery {
    pending: Option<Job<StoreReview>>,
    plan: Option<(Instant, StoreReview)>,
    error: String,
}

impl Manager {
    pub(super) fn rebind_ui(&mut self, ui: &mut Ui, index: usize, engine: Arc<Engine>, allowed: bool) {
        if self.job.is_some() || self.editor.is_some() || self.error.is_empty() {
            self.rebind = Recovery::default();
            return;
        }
        const STOP: &str = "Stop every server in this folder first.";
        let recovery = &mut self.rebind;
        if let Some(result) = recovery.pending.as_ref().and_then(poll) {
            recovery.pending = None;
            match result {
                Ok(plan) => recovery.plan = Some((Instant::now(), plan)),
                Err(error) => recovery.error = error,
            }
        }
        ui.separator();
        ui.strong("Did you move or restore this server?");
        ui.label("The Hub can reconnect to its plugin records. First stop every server in this folder. Use the same Windows account as before, and a complete backup with its file permissions intact.");
        let root = self.root.clone();
        let profile = self.profile.clone();
        ui.monospace(root.display().to_string());
        if recovery.pending.is_some() {
            ui.label("Checking this folder…");
            return;
        }
        if !recovery.error.is_empty() {
            ui.colored_label(WARN, &recovery.error);
        }
        if recovery
            .plan
            .as_ref()
            .is_some_and(|(when, _)| when.elapsed() > Duration::from_secs(300))
        {
            recovery.plan = None;
        }
        if let Some((_, plan)) = &recovery.plan {
            ui.label("Your plugin files stay as they are. Check that these servers and plugin fingerprints match your backup.");
            for (_, name, _) in &plan.profiles {
                ui.label(name);
            }
            for plugin in &plan.plugins {
                ui.monospace(plugin);
            }
            if ui.button("Cancel").clicked() {
                recovery.plan = None;
                return;
            }
            if danger_twice(
                ui,
                "reconnect-restored-store",
                allowed,
                "Reconnect plugins",
                "Yes, reconnect them",
                STOP,
            ) {
                let (_, plan) = recovery.plan.take().unwrap();
                self.writing = true;
                self.start(ui.ctx(), "Reconnecting plugins…", move || {
                    engine.rebind_plugin_store(index, &profile, &root, Some(&plan))?;
                    Ok(Outcome::Applied(
                        "Plugins reconnected. Check the list before you start a server.".into(),
                    ))
                });
            }
        } else if ui
            .add_enabled(allowed, egui::Button::new("Check this folder"))
            .on_disabled_hover_text(STOP)
            .clicked()
        {
            recovery.error.clear();
            recovery.pending = Some(worker(ui.ctx(), move || engine.rebind_plugin_store(index, &profile, &root, None)));
        }
    }
}
