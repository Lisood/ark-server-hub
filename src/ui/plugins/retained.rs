//! Saving a copy is read-only. Deleting the backup has its own confirm screen and needs that copy.
use super::*;

impl Manager {
    pub(super) fn retained_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        if !p.removed || !p.can_rollback {
            return;
        }
        let why = self.busy_reason();
        let note = [(MUTED, "The Hub kept this plugin's folder, with its settings and data, when you removed it. To delete this backup, save a copy first. The Hub checks that copy before it deletes anything.")];
        option_row(ui, "Backup of this plugin", &note, 270., |ui| {
            if ui
                .add_enabled(why.is_none(), styled("Save a copy...", Look::Plain))
                .on_hover_text("Choose where to save it, outside the server's folder. The Hub makes a new private folder there and never overwrites your files. The copy can contain passwords.")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                let root = self.root.clone();
                let name = p.name.clone();
                // Guards quitting or switching installation during the copy.
                self.writing = true;
                self.start(
                    ui.ctx(),
                    "Choose a folder. Servers can't start while the backup is being copied…",
                    move || {
                        let Some(parent) = picker().set_title("Choose where to save the copy").pick_folder() else {
                            return Ok(Outcome::Archive(None));
                        };
                        let done = plugins::export_retained(&root, &name, &parent)?;
                        Ok(Outcome::Applied(format!(
                            "Saved and checked {} files ({}) in {}. The Hub still has its backup.",
                            done.files,
                            crate::process::format_bytes(done.bytes),
                            done.folder.display()
                        )))
                    },
                );
            }
            if danger_if(ui, why.is_none(), "Delete backup...")
                .on_hover_text("Choose the copy you saved. Nothing is deleted until you confirm on the next screen.")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                let name = p.name.clone();
                self.start(ui.ctx(), "Choose the copy you saved…", move || {
                    let Some(export) = picker().set_title("Choose the copy you saved").pick_folder() else {
                        return Ok(Outcome::Archive(None));
                    };
                    Ok(Outcome::Review(Action::DeleteRetained { name, export }))
                });
            }
        });
    }
}
