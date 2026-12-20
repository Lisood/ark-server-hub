//! Export is read-only. Cleanup requires its own stopped-install review.
use super::*;

impl Manager {
    pub(super) fn retained_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        if !p.removed || !p.can_rollback {
            return;
        }
        ui.separator();
        ui.strong("Retained data");
        ui.label("The private store keeps this removed plugin's last folder, including its settings and local data. Export writes a verified copy to a new private folder outside the server installation. The store is not changed, so the snapshot can still be restored. Server starts and other plugin changes are blocked while the copy runs.");
        if ui
            .add_enabled(self.ready(), styled("Export retained data", Look::Plain))
            .on_hover_text("Choose a parent folder. The Hub creates a new folder inside it and never overwrites existing files.")
            .clicked()
        {
            let root = self.root.clone();
            let name = p.name.clone();
            // Guards quitting or switching installation during the copy.
            self.writing = true;
            self.start(
                ui.ctx(),
                "Choose a folder in the picker. Exporting retained plugin data…",
                move || {
                    let Some(parent) = picker().set_title("Choose where to create the export folder").pick_folder() else {
                        return Ok(Outcome::Archive(None));
                    };
                    let done = plugins::export_retained(&root, &name, &parent)?;
                    Ok(Outcome::Applied(format!(
                        "Exported and verified {} files ({}) to {}. The copy in the plugin store is unchanged.",
                        done.files,
                        crate::process::format_bytes(done.bytes),
                        done.folder.display()
                    )))
                },
            );
        }
        ui.add_space(4.);
        ui.strong("Clean up retained data");
        ui.label("Choose your exported folder to review removal of the Hub's rollback copies. Nothing is deleted until you confirm the separate review.");
        if danger_if(ui, self.ready(), "Review cleanup").clicked() {
            let name = p.name.clone();
            self.start(ui.ctx(), "Choose the exported plugin folder…", move || {
                let Some(export) = picker().set_title("Choose the verified export folder").pick_folder() else {
                    return Ok(Outcome::Archive(None));
                };
                Ok(Outcome::Review(Action::DeleteRetained { name, export }))
            });
        }
    }
}
