//! Drafts stay separate from the active paths until the worker checks both locations.
use super::{theme::*, App};
use crate::engine::{lock, storage::Locations};
use eframe::egui::{self, RichText, Ui};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Default)]
struct Work {
    cancel: AtomicBool,
    progress: Mutex<Option<(u64, u64)>>,
    result: Mutex<Option<Result<String, String>>>,
}

#[derive(Clone)]
struct Draft {
    original: Locations,
    next: Locations,
    reuse: bool,
    work: Option<Arc<Work>>,
    result: Option<Result<String, String>>,
}

impl Draft {
    fn new(current: Locations) -> Self {
        Self {
            original: current.clone(),
            next: current,
            reuse: true,
            work: None,
            result: None,
        }
    }
}

fn location(ui: &mut Ui, key: &'static str, title: &str, reset: &str, path: &mut String, hint: &str) {
    ui.push_id(key, |ui| {
        ui.strong(title);
        let mut browse = false;
        ui.horizontal_wrapped(|ui| {
            spoken(folder_field(ui, path, &mut browse), title);
            if !path.is_empty() && ui.button(reset).clicked() {
                path.clear();
            }
        });
        if let Some(picked) = pick_folder_later(ui, key, browse) {
            *path = picked;
        }
        ui.label(RichText::new(hint).color(MUTED));
    });
}

impl App {
    pub(super) fn storage_settings(&self, ui: &mut Ui) {
        let (current, shared) = {
            let config = self.engine.config();
            (Locations::current(&config), config.shared_cache)
        };
        let id = egui::Id::unique("storage-settings");
        let mut draft = ui
            .ctx()
            .data(|data| data.get_temp::<Draft>(id))
            .unwrap_or_else(|| Draft::new(current.clone()));
        let result = draft.work.as_ref().and_then(|work| lock(&work.result).take());
        if let Some(result) = result {
            draft.work = None;
            if result.is_ok() || current != draft.original {
                draft = Draft::new(current.clone());
            }
            draft.result = Some(result);
        }
        if draft.work.is_none() && draft.original != current && draft.original == draft.next {
            draft = Draft::new(current.clone());
        }
        let running = draft.work.is_some();
        section(
            ui,
            "Storage locations",
            "Choose separate drives for updates and cluster transfers. Leave either field empty to use its default.",
            |ui| {
                ui.add_enabled_ui(!running, |ui| {
                let prior = draft.next.clone();
                location(ui, "shared-cache-parent", "Steam cache parent", "Use server location", &mut draft.next.cache_parent,
                    "Leave empty to follow the new server location. Hub manages only the UpdateCache subfolder.");
                ui.label(format!("Cache   {}", draft.next.cache().display()));
                if !shared {
                    ui.colored_label(WARN, "Shared downloads are off. Enable the cache above to reuse builds across servers.");
                }
                if draft.next.cache() != draft.original.cache() {
                    tick(ui, &mut draft.reuse, "Copy the completed build if the destination is new");
                    ui.label(RichText::new("An existing Hub cache takes priority. The original stays in place. A fresh copy needs space for one server.").color(MUTED));
                }
                ui.add_space(6.0);
                location(ui, "default-cluster-base", "Default cluster folder", "Use each server’s parent", &mut draft.next.cluster_base,
                    "New clusters use this base across drives. Existing clusters keep their paths. To change one, edit Shared folder on each member.");
                ui.label(match draft.next.clusters() {
                    Some(path) => format!("Transfers   {}", path.join("<cluster ID>").display()),
                    None => "Transfers   Each server’s parent folder, under clusters".into(),
                });
                if prior != draft.next { draft.result = None; }
                let changed = draft.next != draft.original;
                let stale = draft.original != current;
                if stale {
                    ui.colored_label(WARN, "The active folders changed. Reset to load their current locations.");
                }
                if changed || stale {
                    ui.horizontal_wrapped(|ui| {
                        let apply = !stale && primary(ui, "Apply storage changes").clicked();
                        if apply {
                            let engine = self.engine.clone();
                            let (from, to, reuse) = (draft.original.clone(), draft.next.clone(), draft.reuse);
                            let work = Arc::new(Work::default());
                            draft.result = None;
                            draft.work = Some(work.clone());
                            let ctx = ui.ctx().clone();
                            let spawn = std::thread::Builder::new().name("storage-settings".into()).spawn(move || {
                                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    engine.change_storage(from, to, reuse, &work.cancel, |stage| {
                                        *lock(&work.progress) = Some((stage.done, stage.total));
                                    })
                                })).unwrap_or_else(|_| Err("Storage check stopped unexpectedly.".into()));
                                *lock(&work.result) = Some(result);
                                ctx.request_repaint();
                            });
                            if let Err(e) = spawn {
                                draft.work = None;
                                draft.result = Some(Err(e.to_string()));
                            }
                        }
                        if ui.button("Reset").clicked() { draft = Draft::new(current); }
                    });
                }
            });
                if let Some(work) = &draft.work {
                    ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(200)));
                    if let Some((done, total)) = *lock(&work.progress) {
                        ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).text(format!(
                            "Copying {} of {}",
                            crate::process::format_bytes(done),
                            crate::process::format_bytes(total)
                        )));
                    } else {
                        ui.label("Checking storage and available files…");
                    }
                    if work.cancel.load(Ordering::Relaxed) {
                        ui.label("Cancelling…");
                    } else if ui.button("Cancel").clicked() {
                        work.cancel.store(true, Ordering::Relaxed);
                    }
                }
                match &draft.result {
                    Some(Ok(message)) => {
                        ui.colored_label(GOOD, message);
                    }
                    Some(Err(message)) => {
                        ui.colored_label(WARN, message);
                    }
                    None => {}
                }
            },
        );
        ui.ctx().data_mut(|data| data.insert_temp(id, draft));
    }
}
