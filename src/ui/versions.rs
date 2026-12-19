//! Manual release selection stays independent of the hourly update offer.
use super::theme::*;
use crate::appupdate::{self, Release, VersionChoice};
use eframe::egui::{self, RichText, Ui};
use std::sync::mpsc::{self, Receiver, TryRecvError};

const INSTALLED: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
pub(super) struct Picker {
    open: bool,
    pending: Option<Receiver<Result<Vec<VersionChoice>, appupdate::CheckError>>>,
    choices: Vec<VersionChoice>,
    selected: usize,
    error: Option<String>,
}

impl Picker {
    pub(super) fn open(&mut self, ctx: &egui::Context) {
        self.open = true;
        if self.pending.is_some() {
            return;
        }
        self.choices.clear();
        self.selected = 0;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        match std::thread::Builder::new().name("hub-versions".into()).spawn(move || {
            let _ = tx.send(appupdate::versions());
            ctx.request_repaint();
        }) {
            Ok(_) => self.pending = Some(rx),
            Err(_) => self.error = Some("Could not start the version check. Try again.".into()),
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        match rx.try_recv() {
            Ok(Ok(rows)) => {
                self.selected = rows.iter().position(|row| row.release.version == INSTALLED).unwrap_or(0);
                self.choices = rows;
            }
            Ok(Err(e)) => self.error = Some(e.message),
            Err(TryRecvError::Disconnected) => self.error = Some("The version check stopped. Try again.".into()),
            Err(TryRecvError::Empty) => return,
        }
        self.pending = None;
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) -> Option<Release> {
        if !self.open {
            return None;
        }
        self.poll();
        let (mut close, mut retry, mut review) = (false, false, None);
        let window = modal(ctx, "choose-hub-version", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(240.0, 470.0));
            close = closable_title(ui, "Choose Ark Server Hub version");
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(WARN));
                let buttons = button_row(ui, &[("Close", Look::Plain), ("Try again", Look::Primary)]);
                close |= buttons[0].clicked();
                retry = buttons[1].clicked();
            } else if let Some(choice) = self.choices.get(self.selected) {
                ui.label("Version");
                combo(ui, &self.choices, &mut self.selected, label(choice));
                let target = &self.choices[self.selected].release;
                let older = appupdate::newer(INSTALLED, &target.version);
                let installed = target.version == INSTALLED;
                if self.choices.len() == 1 {
                    ui.label("No other compatible Windows packages were found.");
                }
                ui.label(
                    RichText::new("Older versions may discard newer settings. Back up your data first.").color(if older {
                        WARN
                    } else {
                        MUTED
                    }),
                );
                ui.label(RichText::new("Includes official betas. Automatic update settings stay unchanged.").color(MUTED));
                ui.add_space(6.0);
                let action = if installed {
                    "Installed"
                } else if older {
                    "Review downgrade"
                } else {
                    "Review update"
                };
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
                    close |= ui.add_sized([w, BUTTON_HEIGHT], styled("Close", Look::Plain)).clicked();
                    if ui
                        .add_enabled_ui(!installed && target.package.is_some(), |ui| {
                            ui.add_sized([w, BUTTON_HEIGHT], styled(action, Look::Primary))
                        })
                        .inner
                        .clicked()
                    {
                        review = Some(target.clone());
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Checking official releases on GitHub…");
                });
                close |= button_row(ui, &[("Close", Look::Plain)])[0].clicked();
            }
        });
        if close || window.should_close() || review.is_some() {
            self.open = false;
            self.choices.clear();
        } else if retry {
            self.open(ctx);
        }
        review
    }
}

fn label(row: &VersionChoice) -> String {
    let suffix = if row.latest {
        " (latest release)"
    } else if row.release.version == INSTALLED {
        " (installed)"
    } else {
        ""
    };
    format!("v{}{suffix}", row.release.version)
}

fn combo(ui: &mut Ui, rows: &[VersionChoice], selected: &mut usize, text: String) {
    egui::ComboBox::from_id_salt("hub-version")
        .width(ui.available_width())
        .height(285.0)
        .selected_text(text)
        .show_ui(ui, |ui| {
            for (i, row) in rows.iter().enumerate() {
                let mut details = row.date.clone().unwrap_or_default();
                if let Some(package) = &row.release.package {
                    if !details.is_empty() {
                        details.push_str("    ");
                    }
                    details.push_str(&crate::process::format_bytes(package.archive.size));
                }
                let mut button = egui::Button::selectable(*selected == i, label(row)).truncate();
                if ui.available_width() >= 360.0 {
                    button = button.right_text(RichText::new(&details).color(MUTED));
                }
                if ui
                    .add_sized([ui.available_width(), BUTTON_HEIGHT], button)
                    .on_hover_text(details)
                    .clicked()
                {
                    *selected = i;
                    ui.close();
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn installed_is_disabled_and_the_picker_only_returns_the_reviewed_version() {
        use crate::appupdate::{Asset, Package};
        use crate::ui::tests::{click_named, click_pos, draw_headless};
        let asset = Asset {
            name: "fixture".into(),
            url: String::new(),
            size: 58 * 1024 * 1024,
        };
        let row = |v: &str| VersionChoice {
            release: Release {
                version: v.into(),
                page: String::new(),
                notes: None,
                package: Some(Package {
                    archive: asset.clone(),
                    sums: asset.clone(),
                    signature: asset.clone(),
                }),
            },
            date: Some("Dec 9, 2026".into()),
            latest: v == INSTALLED,
        };
        let ctx = egui::Context::default();
        let size = egui::vec2(820.0, 540.0);
        let mut picker = Picker {
            open: true,
            choices: vec![row(INSTALLED), row("0.1.0-beta.2")],
            ..Default::default()
        };
        let reviewed = std::cell::RefCell::new(None);
        let mut draw = |ui: &mut Ui| {
            if let Some(release) = picker.show(ui.ctx()) {
                reviewed.replace(Some(release.version));
            }
        };
        draw_headless(&ctx, size, vec![], &mut draw);
        let first = draw_headless(&ctx, size, vec![], &mut draw);
        assert!(first.named("Installed").unwrap().2);
        let at = first
            .nodes
            .iter()
            .find(|n| n.0 == egui::accesskit::Role::ComboBox)
            .unwrap_or_else(|| panic!("{:?}", first.nodes))
            .3
            .unwrap()
            .center();
        let menu = click_pos(&ctx, size, at, &mut draw);
        assert!(menu.text.contains("Dec 9, 2026"), "{}", menu.text);
        let at = menu
            .nodes
            .iter()
            .find(|n| n.1.starts_with("v0.1.0-beta.2"))
            .unwrap_or_else(|| panic!("{:?}", menu.nodes))
            .3
            .unwrap()
            .center();
        let picked = click_pos(&ctx, size, at, &mut draw);
        assert!(!picked.named("Review downgrade").unwrap().2);
        assert!(reviewed.borrow().is_none());
        click_named(&ctx, size, "Review downgrade", &mut draw);
        assert_eq!(reviewed.into_inner().as_deref(), Some("0.1.0-beta.2"));
    }
}
