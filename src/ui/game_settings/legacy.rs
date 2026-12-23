//! Explicit conversion of an unmarked Windows-1252 settings file to UTF-8. Offered only after a read refused
//! the file, shown before anything is written, and never part of another edit.
use super::document;
use super::*;
use crate::settings_file::{convert_legacy_guarded, preview_legacy, waiting_for, LegacyPreview, LEGACY_REDACTED};

type Previewed = Result<LegacyPreview, String>;

struct Reading {
    endpoint: String,
    folder: String,
    generation: u64,
    slot: Shared<Previewed>,
}

struct BoundPreview {
    endpoint: String,
    folder: String,
    generation: u64,
    preview: LegacyPreview,
}

#[derive(Default)]
pub(in crate::ui) struct Conversion {
    reading: Option<Reading>,
    /// Bound to the endpoint, install folder, and loaded settings generation it was read for.
    preview: Option<BoundPreview>,
}

impl Conversion {
    fn clear(&mut self) {
        self.reading = None;
        self.preview = None;
    }

    fn matches(target: (&str, &str, u64), endpoint: &str, folder: &str, generation: u64) -> bool {
        target.0 == endpoint && target.1 == folder && target.2 == generation
    }

    /// Drops any in-flight read or preview belonging to another server, folder, or loaded revision,
    /// and promotes a completed read only if it still matches this server, folder, and revision.
    fn sync(&mut self, endpoint: &str, folder: &str, generation: u64, encodings: &[&'static str; 2]) -> Option<String> {
        if self.reading.as_ref().is_some_and(|pending| {
            !Self::matches(
                (&pending.endpoint, &pending.folder, pending.generation),
                endpoint,
                folder,
                generation,
            )
        }) {
            self.reading = None;
        }
        if self.preview.as_ref().is_some_and(|shown| {
            !Self::matches((&shown.endpoint, &shown.folder, shown.generation), endpoint, folder, generation)
                || encodings[slot(shown.preview.file)] != ini::LEGACY
        }) {
            self.preview = None;
        }
        let found = self.reading.as_ref().and_then(|pending| crate::engine::lock(&pending.slot).take());
        if let Some(found) = found {
            let pending = self.reading.take()?;
            if Self::matches(
                (&pending.endpoint, &pending.folder, pending.generation),
                endpoint,
                folder,
                generation,
            ) {
                match found {
                    Ok(preview) => {
                        if encodings[slot(preview.file)] == ini::LEGACY {
                            self.preview = Some(BoundPreview {
                                endpoint: pending.endpoint,
                                folder: pending.folder,
                                generation: pending.generation,
                                preview,
                            });
                        }
                    }
                    Err(error) => return Some(error),
                }
            }
        }
        None
    }

    fn start(&mut self, endpoint: String, folder: String, generation: u64) -> Shared<Previewed> {
        let slot: Shared<Previewed> = Arc::default();
        self.reading = Some(Reading {
            endpoint,
            folder,
            generation,
            slot: slot.clone(),
        });
        self.preview = None;
        slot
    }

    fn showing_file(&self, endpoint: &str, folder: &str, generation: u64, file: &str) -> bool {
        self.preview.as_ref().is_some_and(|shown| {
            Self::matches((&shown.endpoint, &shown.folder, shown.generation), endpoint, folder, generation) && shown.preview.file == file
        })
    }

    fn shown(&self, endpoint: &str, folder: &str, generation: u64) -> Option<&LegacyPreview> {
        self.preview.as_ref().and_then(|shown| {
            Self::matches((&shown.endpoint, &shown.folder, shown.generation), endpoint, folder, generation).then_some(&shown.preview)
        })
    }

    fn take_matching(&mut self, endpoint: &str, folder: &str, generation: u64) -> Option<BoundPreview> {
        let shown = self.preview.take()?;
        Self::matches((&shown.endpoint, &shown.folder, shown.generation), endpoint, folder, generation).then_some(shown)
    }
}

impl App {
    pub(super) fn legacy_conversion(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        if self.settings.read_error.is_none() {
            self.settings.work.legacy.clear();
            return;
        }
        let stopped = self.engine.state_of(index) == Some(State::Stopped);
        let locked = self.locked;
        let generation = self.settings.text_generation;
        let encodings = self.settings.encodings;
        let unsaved = self.settings.unsaved() || self.settings.drafts_unsaved();
        if let Some(error) = self
            .settings
            .work
            .legacy
            .sync(&server.endpoint, &server.folder, generation, &encodings)
        {
            self.engine.toast_error(error);
        }
        for file in FILES {
            if encodings[slot(file)] != ini::LEGACY
                || self
                    .settings
                    .work
                    .legacy
                    .showing_file(&server.endpoint, &server.folder, generation, file)
            {
                continue;
            }
            let text = format!(
                "{file} is not saved as UTF-8, so it can't be edited here. It can be converted from Windows-1252 once you have checked the result."
            );
            if banner(ui, WARN, &text, Some("Preview conversion")) {
                let slot = self
                    .settings
                    .work
                    .legacy
                    .start(server.endpoint.clone(), server.folder.clone(), generation);
                let (server, ctx) = (server.clone(), ui.ctx().clone());
                self.settings.looks.run(move |free| {
                    let found = preview_legacy(&server, file);
                    drop(free);
                    *crate::engine::lock(&slot) = Some(found);
                    ctx.request_repaint();
                });
            }
        }
        let Some(preview) = self.settings.work.legacy.shown(&server.endpoint, &server.folder, generation) else {
            return;
        };
        let (file, legacy) = (preview.file, &preview.legacy);
        let pending_changes =
            waiting_for(server, file) || server.ini_guards.contains_key(file) || self.engine.has_staged_ini(&server.endpoint, file);
        // Some(true) converts. Some(false) closes the preview, which has written nothing.
        let mut act = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.label(RichText::new(format!("Convert {file} from Windows-1252 to UTF-8")).strong());
            ui.label(format!(
                "Lines with characters outside the basic English alphabet: {}. Check that they read correctly. Every other byte stays as it is.",
                legacy.count
            ));
            if legacy.undefined > 0 {
                ui.colored_label(
                    BAD,
                    format!(
                        "Lines with bytes that Windows-1252 gives no character: {}. This file can't be converted here. Save it as UTF-8 in a text editor.",
                        legacy.undefined
                    ),
                );
            }
            if legacy.utf8 > 0 {
                ui.colored_label(
                    WARN,
                    format!(
                        "Lines that already look like UTF-8 and would be garbled: {}. Check them before converting.",
                        legacy.utf8
                    ),
                );
            }
            egui::ScrollArea::vertical()
                .id_salt(("legacy-lines", file))
                .max_height(220.)
                .show(ui, |ui| {
                    for line in &legacy.lines {
                        let text = if document::sensitive(&line.text) {
                            LEGACY_REDACTED
                        } else {
                            line.text.as_str()
                        };
                        let colour = if line.undefined {
                            BAD
                        } else if line.utf8 {
                            WARN
                        } else {
                            ui.visuals().text_color()
                        };
                        ui.label(RichText::new(format!("{:>6}  {text}", line.line)).monospace().color(colour));
                    }
                    if legacy.count > legacy.lines.len() {
                        ui.colored_label(MUTED, format!("… {} more lines not shown", legacy.count - legacy.lines.len()));
                    }
                });
            ui.label(format!(
                "The file as it is now is kept beside it as {}.windows-1252-<time>.ini (private to this account). That copy may contain passwords.",
                file.trim_end_matches(".ini")
            ));
            ui.horizontal_wrapped(|ui| {
                let why = if legacy.undefined > 0 {
                    Some("Can't be converted here")
                } else if !stopped {
                    Some("Stop the server first")
                } else if locked {
                    Some("Read-only")
                } else if unsaved {
                    Some("Save or discard unsaved edits first")
                } else if pending_changes {
                    Some("Apply or discard pending changes first")
                } else {
                    None
                };
                if why.is_some() {
                    ui.add_enabled(false, egui::Button::new("Convert and keep backup"));
                } else if second_click(ui, ("convert-legacy", file), "Convert and keep backup", "Convert the file") {
                    act = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    act = Some(false);
                }
                if let Some(why) = why {
                    ui.colored_label(MUTED, why);
                }
            });
        });
        let Some(convert) = act else {
            return;
        };
        let bound = self
            .settings
            .work
            .legacy
            .take_matching(&server.endpoint, &server.folder, generation);
        let Some(bound) = bound.filter(|_| convert) else {
            return;
        };
        if self.locked || self.settings.unsaved() || self.settings.drafts_unsaved() {
            return;
        }
        let engine = self.engine.clone();
        let result = convert_legacy_guarded(
            &engine,
            index,
            &bound.endpoint,
            &bound.folder,
            bound.preview.file,
            &bound.preview.revision,
        );
        match result {
            Ok(copy) => {
                engine.toast(format!(
                    "{} is now UTF-8. The original is kept as {} and may contain passwords.",
                    bound.preview.file,
                    copy.file_name().unwrap_or_default().to_string_lossy()
                ));
                self.settings.reload();
            }
            Err(error) => engine.toast_error(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_preview(file: &'static str) -> LegacyPreview {
        LegacyPreview {
            file,
            revision: "rev".into(),
            legacy: ini::Legacy {
                text: String::new(),
                count: 1,
                undefined: 0,
                utf8: 0,
                lines: vec![ini::LegacyLine {
                    line: 2,
                    text: "SessionName=Café".into(),
                    undefined: false,
                    utf8: false,
                }],
            },
        }
    }

    #[test]
    fn legacy_preview_and_reading_stay_bound_to_endpoint_and_folder() {
        let legacy_enc = [ini::LEGACY, ini::LEGACY];
        let mut conv = Conversion::default();

        // An in-flight read completing after switching servers is discarded and never binds to the new server.
        let slot = conv.start("ep-a".into(), "dir-a".into(), 1);
        *crate::engine::lock(&slot) = Some(Ok(sample_preview(FILES[1])));
        assert!(conv.sync("ep-b", "dir-a", 1, &legacy_enc).is_none());
        assert!(conv.shown("ep-b", "dir-a", 1).is_none());
        assert!(conv.shown("ep-a", "dir-a", 1).is_none());

        // An in-flight error from another folder is dropped instead of toasting on the current one.
        let slot = conv.start("ep-a".into(), "dir-a".into(), 1);
        *crate::engine::lock(&slot) = Some(Err("read failed".into()));
        assert!(conv.sync("ep-a", "dir-b", 1, &legacy_enc).is_none());

        // A matching read promotes to a preview bound strictly to endpoint, folder, and generation.
        let slot = conv.start("ep-a".into(), "dir-a".into(), 1);
        *crate::engine::lock(&slot) = Some(Ok(sample_preview(FILES[1])));
        assert!(conv.sync("ep-a", "dir-a", 1, &legacy_enc).is_none());
        assert!(conv.showing_file("ep-a", "dir-a", 1, FILES[1]));
        assert!(conv.shown("ep-a", "dir-a", 1).is_some());
        assert!(conv.shown("ep-b", "dir-a", 1).is_none());
        assert!(conv.shown("ep-a", "dir-b", 1).is_none());
        assert!(conv.shown("ep-a", "dir-a", 2).is_none());

        // Changing folder or resolving the file encoding clears the preview.
        assert!(conv.sync("ep-a", "dir-b", 1, &legacy_enc).is_none());
        assert!(conv.shown("ep-a", "dir-a", 1).is_none());

        let slot = conv.start("ep-a".into(), "dir-a".into(), 2);
        *crate::engine::lock(&slot) = Some(Ok(sample_preview(FILES[0])));
        assert!(conv.sync("ep-a", "dir-a", 2, &legacy_enc).is_none());
        assert!(conv.shown("ep-a", "dir-a", 2).is_some());
        assert!(conv.sync("ep-a", "dir-a", 2, &["UTF-8", ini::LEGACY]).is_none());
        assert!(conv.shown("ep-a", "dir-a", 2).is_none());
    }
}
