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
        let recovery = &mut self.rebind;
        if let Some(result) = recovery.pending.as_ref().and_then(poll) {
            recovery.pending = None;
            match result {
                Ok(plan) => recovery.plan = Some((Instant::now(), plan)),
                Err(error) => recovery.error = error,
            }
        }
        ui.separator();
        ui.strong("Moved or restored this installation?");
        ui.label("Stop all profiles. Use the original Windows account and a complete backup with its private permissions intact.");
        let root = self.root.clone();
        let profile = self.profile.clone();
        ui.monospace(root.display().to_string());
        if recovery.pending.is_some() {
            ui.label("Verifying the restored installation…");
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
            ui.label("Only the folder identity and history in the manifest will change. Verify these profiles and DLL hashes against your trusted backup.");
            for (_, name, _) in &plan.profiles {
                ui.label(name);
            }
            for plugin in &plan.plugins {
                ui.monospace(plugin);
            }
            if ui.button("Cancel review").clicked() {
                recovery.plan = None;
                return;
            }
            if danger_twice(
                ui,
                "reconnect-restored-store",
                allowed,
                "Reconnect plugin store",
                "Confirm reconnect",
                "",
            ) {
                let (_, plan) = recovery.plan.take().unwrap();
                self.writing = true;
                self.start(ui.ctx(), "Reconnecting restored plugin store…", move || {
                    engine.rebind_plugin_store(index, &profile, &root, Some(&plan))?;
                    Ok(Outcome::Applied(
                        "Reconnected the restored plugin store. Review the library before starting.".into(),
                    ))
                });
            }
        } else if ui.add_enabled(allowed, egui::Button::new("Review restored plugin store")).clicked() {
            recovery.error.clear();
            recovery.pending = Some(worker(ui.ctx(), move || engine.rebind_plugin_store(index, &profile, &root, None)));
        }
    }
}
