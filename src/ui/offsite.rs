//! Providers stay on the local desktop. Connected desktops get only the isolated file verifier.
use super::backups::BackupsState;
use super::dialogs::{finished_pick, read_history, start_pick};
use super::theme::*;
use crate::config::{SavedSettings, Server};
use crate::offsite::{Secrets, ServerCopies, Service, Settings, Status};
use crate::process::format_bytes;
use eframe::egui::{self, RichText, Ui};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;
use zeroize::Zeroize;
mod browser;

pub(super) enum Handoff {
    World,
    Settings,
}

type World<'a> = (&'a Server, &'a BackupsState, Option<&'a str>);

#[derive(Default)]
pub(super) struct Panel {
    pub(super) tools_open: bool,
    shown: bool,
    edit: Option<Destination>,
    applying: bool,
    world: Option<(String, PathBuf)>,
    reveal_world: bool,
    hub: bool,
    history: Option<Vec<SavedSettings>>,
    reading: Option<Receiver<Vec<SavedSettings>>>,
    copy: Option<PathBuf>,
    recovery: Option<Recovery>,
    connected: Option<ConnectedVerifier>,
    connected_shown: bool,
    error: Option<String>,
    generation: u64,
    preview: Option<(Settings, Status)>,
    browser: Option<browser::Browser>,
    pub(super) handoff: Option<Handoff>,
}

struct ConnectedVerifier {
    host: String,
    endpoint: String,
    map: String,
    last_frame: u64,
    picker_id: egui::Id,
    form: Recovery,
    worker: Option<crate::offsite::ClientArchiveTest>,
    report: Option<(bool, String)>,
}

#[derive(Default)]
struct Recovery {
    test: bool,
    input: PathBuf,
    output: PathBuf,
    password: String,
}

impl Drop for Recovery {
    fn drop(&mut self) {
        self.password.zeroize();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Amazon,
    Compatible,
    Folder,
}

impl Provider {
    fn of(settings: &Settings) -> Self {
        if settings.region.is_empty() {
            Self::Folder
        } else if settings.endpoint.is_empty() {
            Self::Amazon
        } else {
            Self::Compatible
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Amazon => "Amazon S3",
            Self::Compatible => "S3 compatible",
            Self::Folder => "Network folder",
        }
    }
}

struct Destination {
    editing_existing: bool,
    provider: Provider,
    draft: Settings,
    secrets: Secrets,
    confirm: String,
    accepts_risk: bool,
    timing: bool,
    quiet: bool,
}

impl Drop for Destination {
    fn drop(&mut self) {
        self.confirm.zeroize();
    }
}

impl Destination {
    fn new(settings: &Settings) -> Self {
        Self {
            editing_existing: !settings.remote.is_empty(),
            provider: Provider::of(settings),
            draft: settings.clone(),
            secrets: Secrets::default(),
            confirm: String::new(),
            accepts_risk: false,
            timing: false,
            quiet: settings.quiet_start != settings.quiet_end,
        }
    }

    fn change(&mut self, provider: Provider) {
        if provider == self.provider {
            return;
        }
        self.provider = provider;
        self.draft.remote.clear();
        self.draft.endpoint.clear();
        self.draft.region = if provider == Provider::Folder {
            String::new()
        } else {
            Settings::default().region
        };
        self.clear_secrets();
    }

    fn clear_secrets(&mut self) {
        self.secrets = Secrets::default();
        self.confirm.zeroize();
        self.accepts_risk = false;
    }

    fn same_target(&self, saved: &Settings) -> bool {
        !saved.remote.is_empty()
            && self.draft.remote == saved.remote
            && self.draft.region == saved.region
            && self.draft.endpoint == saved.endpoint
            && self.draft.prefix == saved.prefix
            && self.draft.encrypted == saved.encrypted
    }

    fn problem(&self, saved: &Settings) -> Option<&'static str> {
        let d = &self.draft;
        let s = &self.secrets;
        let retain = self.same_target(saved);
        if self.provider == Provider::Folder {
            if !Path::new(&d.remote).is_absolute() {
                return Some("Choose an existing folder or enter its full path.");
            }
        } else {
            if d.remote.trim().is_empty() {
                return Some("Enter the bucket name.");
            }
            if d.region.trim().is_empty() {
                return Some("Enter the signing region for this bucket.");
            }
            if self.provider == Provider::Compatible && !d.endpoint.starts_with("https://") {
                return Some("Enter a secure endpoint beginning with https:// for this provider.");
            }
            if (!retain || !s.access_key.is_empty() || !s.secret_key.is_empty()) && (s.access_key.is_empty() || s.secret_key.is_empty()) {
                return Some("Enter both the access key ID and the secret access key.");
            }
        }
        if d.encrypted {
            if s.password.trim() != s.password {
                return Some("Remove spaces from the beginning or end of the recovery password.");
            }
            if (!retain || !s.password.is_empty()) && !Settings::valid_password(&s.password) {
                return Some("Use a recovery password of at least 14 characters and at most 1,024 bytes.");
            }
            if s.password != self.confirm {
                return Some("The recovery passwords differ. Enter the same password twice.");
            }
        } else if !self.accepts_risk {
            return Some("Confirm that you trust the destination to protect these backups.");
        }
        if self.quiet && d.quiet_start == d.quiet_end {
            return Some("Choose different start and end times for quiet hours.");
        }
        if (d.auto_worlds || d.auto_hub || d.daily_disaster) && !d.window_available() {
            return Some("Allow at least one automatic upload hour outside quiet hours.");
        }
        None
    }

    fn form(&mut self, ui: &mut Ui, saved: &Settings, generation: u64) {
        if self.timing {
            self.timing_form(ui, saved);
            return;
        }
        section(
            ui,
            "Destination",
            "One destination for this Hub and its servers. Local backups stay in place.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    for provider in [Provider::Amazon, Provider::Compatible, Provider::Folder] {
                        let choice = ui.add(egui::Button::new(provider.label()).selected(self.provider == provider));
                        if choice.clicked() {
                            self.change(provider);
                        }
                        spoken_tab(&choice, provider.label(), self.provider == provider);
                    }
                });
                let old_target = (self.draft.remote.clone(), self.draft.region.clone(), self.draft.endpoint.clone());
                let remote = &mut self.draft.remote;
                if self.provider == Provider::Folder {
                    ui.label("Existing network folder or mounted share");
                    let mut browse = false;
                    spoken(folder_field(ui, remote, &mut browse), "Network folder");
                    if let Some(path) = pick_folder_later(ui, ("remote-backup", generation), browse) {
                        *remote = path;
                    }
                    ui.colored_label(
                        MUTED,
                        "Use a private share with encrypted transport and write access for this account.",
                    );
                } else {
                    pair(ui, |ui, first| {
                        if first {
                            entry(ui, "Bucket name", remote, "my-backups");
                        } else {
                            entry(ui, "Signing region", &mut self.draft.region, "us-east-1");
                        }
                    });
                    if self.provider == Provider::Compatible {
                        entry(ui, "Service endpoint", &mut self.draft.endpoint, "https://storage.example.com");
                        ui.colored_label(MUTED, "Use the provider's secure service address without the bucket or path.");
                    }
                }
                if old_target.0 != self.draft.remote || old_target.1 != self.draft.region || old_target.2 != self.draft.endpoint {
                    self.clear_secrets();
                }
                if ui.available_width() >= 540.0 {
                    ui.columns(2, |cols| {
                        entry(&mut cols[0], "Folder inside destination", &mut self.draft.prefix, "ark")
                    });
                } else {
                    entry(ui, "Folder inside destination", &mut self.draft.prefix, "ark");
                }
                if self.provider != Provider::Folder {
                    if self.same_target(saved) {
                        ui.label("Leave both keys blank to keep the saved pair.");
                    } else if !saved.remote.is_empty() {
                        ui.label("Changing destination, folder or protection requires fresh credentials.");
                    }
                    if !self.secrets.access_key.is_empty() || !self.secrets.secret_key.is_empty() || !self.secrets.password.is_empty() {
                        ui.colored_label(
                            MUTED,
                            "Changing the bucket, signing region or endpoint clears the keys and passwords entered here.",
                        );
                    }
                    ui.push_id(("keys", generation, self.provider as u8), |ui| {
                        pair(ui, |ui, first| {
                            if first {
                                secret(ui, "Access key ID", &mut self.secrets.access_key);
                            } else {
                                secret(ui, "Secret access key", &mut self.secrets.secret_key);
                            }
                        });
                    });
                    ui.colored_label(MUTED, "Keep the bucket private. Limit this key to the backup folder.");
                }
            },
        );
        section(ui, "Protection", "", |ui| {
            if tick(ui, &mut self.draft.encrypted, "Encrypt before upload").changed() {
                self.secrets.password.zeroize();
                self.draft.daily_disaster = false;
                self.confirm.zeroize();
                self.accepts_risk = false;
            }
            if self.draft.encrypted {
                ui.colored_label(
                    WARN,
                    "Save this password separately. Without it, you cannot recover encrypted files.",
                );
                if self.same_target(saved) {
                    ui.colored_label(
                        MUTED,
                        "Leave both fields blank to keep the saved password. Older copies still need their original password.",
                    );
                }
                ui.push_id(("protection", generation), |ui| {
                    pair(ui, |ui, first| {
                        if first {
                            secret(ui, "Recovery password", &mut self.secrets.password);
                        } else {
                            secret(ui, "Confirm recovery password", &mut self.confirm);
                        }
                    });
                });
            } else {
                banner(ui, WARN, "Anyone with access to the destination may read player data, settings and credentials. Full Hub recovery requires encryption.", None);
                if self.provider == Provider::Folder {
                    ui.colored_label(
                        WARN,
                        "Only use a trusted network folder. Require encrypted SMB or an equivalent encrypted connection.",
                    );
                }
                tick(ui, &mut self.accepts_risk, "I trust the destination to protect these backups");
            }
        });
    }

    fn timing_form(&mut self, ui: &mut Ui, saved: &Settings) {
        section(
            ui,
            "Bandwidth",
            "One upload runs at a time. Leave room for players and other traffic.",
            |ui| {
                let d = &mut self.draft;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Upload limit");
                    spoken(
                        number(ui, amount(&mut d.kib_per_second).range(0..=1_048_576)),
                        "Upload limit in KiB per second",
                    );
                    ui.label("KiB/s");
                    ui.colored_label(
                        MUTED,
                        if d.kib_per_second == 0 {
                            "Unlimited".into()
                        } else {
                            format!("About {:.2} Mbps", f64::from(d.kib_per_second) * 0.008192)
                        },
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Wait between uploads");
                    spoken(number(ui, amount(&mut d.gap_secs).range(0..=86_400)), "Seconds between uploads");
                    ui.label("seconds");
                    ui.colored_label(MUTED, "0 for no wait");
                });
            },
        );
        section(
            ui,
            "Schedule",
            "Times are local to this computer. A window can cross midnight.",
            |ui| {
                let d = &mut self.draft;
                tick(ui, &mut d.auto_worlds, "Copy completed world backups for all servers");
                tick(ui, &mut d.auto_hub, "Copy new Hub settings history");
                if saved.auto_worlds || saved.auto_hub || saved.daily_disaster {
                    ui.label("Turning off an automatic backup also removes its waiting uploads when you save.");
                }
                if d.encrypted {
                    tick(ui, &mut d.daily_disaster, "Include a full Hub recovery backup once a day");
                    if d.daily_disaster {
                        banner(ui, WARN, "Full recovery copies include private data and local credentials.", None);
                    }
                }
                if d.auto_worlds || d.auto_hub || d.daily_disaster {
                    hours(ui, "Automatic uploads", &mut d.start_hour, &mut d.end_hour, "All day");
                }
                ui.separator();
                if tick(ui, &mut self.quiet, "Pause all uploads during quiet hours").changed() {
                    (d.quiet_start, d.quiet_end) = if self.quiet { (18, 23) } else { (0, 0) };
                }
                if self.quiet {
                    hours(ui, "Quiet hours", &mut d.quiet_start, &mut d.quiet_end, "Choose an end time");
                    ui.colored_label(MUTED, "Manual copies also wait until quiet hours end.");
                }
            },
        );
    }
}

fn hours(ui: &mut Ui, name: &str, start: &mut u8, end: &mut u8, same: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(name);
        spoken(number(ui, amount(start).range(0..=23).suffix(":00")), &format!("{name} start hour"));
        ui.label("to");
        spoken(number(ui, amount(end).range(0..=23).suffix(":00")), &format!("{name} end hour"));
        if start == end {
            ui.colored_label(MUTED, same);
        } else if *start > *end {
            ui.colored_label(MUTED, "Next day");
        }
    });
}

fn pair(ui: &mut Ui, mut field: impl FnMut(&mut Ui, bool)) {
    if ui.available_width() >= 540.0 {
        ui.columns(2, |columns| {
            field(&mut columns[0], true);
            field(&mut columns[1], false);
        });
    } else {
        field(ui, true);
        field(ui, false);
    }
}

// Keep one confirmation open until the user decides or leaves this screen.
fn confirm(ui: &mut Ui, key: &'static str, first: &str, action: &str) -> bool {
    let pending = egui::Id::unique("offsite-confirmation");
    let id = ui.make_persistent_id(key);
    let frame = ui.ctx().cumulative_frame_nr();
    let armed = ui
        .data(|d| d.get_temp::<(egui::Id, u64)>(pending))
        .is_some_and(|(which, seen)| which == id && frame.saturating_sub(seen) <= 1);
    if !armed {
        if ui.button(first).clicked() {
            ui.data_mut(|d| d.insert_temp(pending, (id, frame)));
            ui.ctx().request_repaint();
        }
        return false;
    }
    let back = match key {
        "forget" => "Keep destination",
        "clear-uploads" | "cancel-uploads" => "Keep uploads",
        _ => "Cancel",
    };
    let cancel = spoken(ui.button(back), &format!("Cancel confirmation for {first}")).clicked();
    let accepted = ui
        .add(styled(action, if back == "Cancel" { Look::Plain } else { Look::Danger }))
        .clicked();
    ui.data_mut(|d| {
        if accepted || cancel {
            d.remove::<(egui::Id, u64)>(pending);
        } else {
            d.insert_temp(pending, (id, frame));
        }
    });
    accepted
}

fn announce(ui: &mut Ui, message: &str, problem: bool) {
    let response = ui.colored_label(if problem { BAD } else { TEXT }, message);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::Role::Alert);
        node.set_label(message);
        node.set_live(if problem {
            egui::accesskit::Live::Assertive
        } else {
            egui::accesskit::Live::Polite
        });
    });
}

fn entry(ui: &mut Ui, name: &str, text: &mut String, hint: &str) {
    ui.label(name);
    let width = ui.available_width().min(460.0);
    spoken(ui.add(egui::TextEdit::singleline(text).desired_width(width).hint_text(hint)), name);
}

fn secret(ui: &mut Ui, name: &str, text: &mut String) {
    ui.label(name);
    let width = ui.available_width().min(460.0);
    let field = spoken(ui.add(egui::TextEdit::singleline(text).desired_width(width).password(true)), name);
    // Password edits must not be recoverable from the widget's undo history.
    if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), field.id) {
        state.clear_undoer();
        egui::TextEdit::store_state(ui.ctx(), field.id, state);
    }
}

impl Panel {
    // Screenshot mode supplies synthetic display data only. No settings are applied or jobs queued.
    pub(super) fn preview(&mut self, page: &str) {
        let mut saved = Settings {
            remote: "island-backups".into(),
            auto_worlds: true,
            auto_hub: true,
            daily_disaster: true,
            quiet_start: 18,
            quiet_end: 23,
            ..Settings::default()
        };
        let mut status = Status::default();
        if matches!(
            page,
            "remote-browser" | "remote-detail" | "remote-download" | "remote-error" | "remote-verified"
        ) {
            self.browser = Some(browser::Browser::preview(page));
        } else if page == "remote-queue" {
            status.active = Some("The Island PvE world backup".into());
            status.total = 800 * 1024 * 1024;
            status.sent = 496 * 1024 * 1024;
            status.queued = vec!["Hub settings history".into(), "Full Hub recovery".into()];
            status.pending = status.queued.len();
            self.hub = true;
            self.history = Some(Vec::new());
        } else {
            if page == "remote-nas" {
                saved.region.clear();
                saved.remote = r"\\Atlas\Backups".into();
            }
            let mut edit = Destination::new(&saved);
            edit.timing = page == "remote-schedule";
            self.edit = Some(edit);
        }
        self.preview = Some((saved, status));
    }

    fn toggle_recovery(&mut self, test: bool) {
        self.recovery = if self.recovery.is_some() {
            None
        } else {
            Some(Recovery {
                test,
                input: PathBuf::new(),
                output: PathBuf::new(),
                password: String::new(),
            })
        };
        self.generation = self.generation.wrapping_add(1);
        if let Some(edit) = &mut self.edit {
            edit.clear_secrets();
        }
        self.error = None;
    }

    pub(super) fn open_tools(&mut self) {
        self.tools_open = true;
        self.shown = true;
    }

    pub(super) fn select_world(&mut self, server: &Server, path: &Path) {
        self.browser = None;
        self.world = Some((server.endpoint.clone(), path.to_owned()));
        self.reveal_world = true;
        self.hub = false;
        self.recovery = None;
        self.error = None;
    }

    /// No host actions, provider settings, upload queue or local desktop receipts are accessible here.
    pub(super) fn client_verifier(&mut self, ui: &mut Ui, profile: Option<(String, crate::remote_host::RemoteServer)>) {
        let Some((host, profile)) = profile else {
            self.connected = None;
            ui.label("Connect to a host with backup access and select an available profile with a known map.");
            return;
        };
        self.connected_shown = true;
        let frame = ui.ctx().cumulative_frame_nr();
        if self.connected.as_ref().is_none_or(|state| {
            state.host != host || state.endpoint != profile.id || state.map != profile.map || frame.saturating_sub(state.last_frame) > 1
        }) {
            self.connected = Some(ConnectedVerifier {
                picker_id: ui.make_persistent_id(("client-backup-test", &host, &profile.id, &profile.map, frame)),
                host,
                endpoint: profile.id,
                map: profile.map,
                last_frame: frame,
                form: Recovery::default(),
                worker: None,
                report: None,
            });
        }
        let Some(state) = &mut self.connected else { return };
        state.last_frame = frame;
        ui.label("Choose a copy already downloaded to this computer. The file, recovery password and result stay here. Leaving this view clears the result.");
        if let Some(result) = state.worker.as_ref().and_then(|worker| worker.poll()) {
            state.worker = None;
            state.report = Some(result);
        }
        if let Some(worker) = &state.worker {
            busy_line(ui, "Testing the selected backup on this computer...");
            if ui.button("Cancel recovery test").clicked() {
                worker.cancel();
            }
            ui.ctx().request_repaint_after(no_faster(Duration::from_millis(350)));
            return;
        }
        let old = state.form.input.clone();
        let result = state
            .form
            .test_form(ui, state.picker_id, Some((&profile.name, &state.map)), |path, password| {
                state.worker = Some(crate::offsite::ClientArchiveTest::start(
                    path,
                    password,
                    &state.map,
                    &state.endpoint,
                )?);
                Ok(())
            });
        if result.is_some() || old != state.form.input {
            state.report = result.and_then(Result::err).map(|why| (true, why));
        }
        if let Some((problem, report)) = &state.report {
            announce(ui, report, *problem);
        }
    }

    // Never carry typed credentials into another screen, including a connected host.
    pub(super) fn finish_frame(&mut self) {
        if !std::mem::take(&mut self.connected_shown) {
            self.connected = None;
        }
        if !std::mem::take(&mut self.shown)
            && (self.browser.is_some()
                || self.tools_open
                || self.edit.is_some()
                || self.history.is_some()
                || self.reading.is_some()
                || self.recovery.is_some())
        {
            self.tools_open = false;
            self.browser = None;
            self.handoff = None;
            self.history = None;
            self.reading = None;
            if let Some(edit) = &mut self.edit {
                edit.clear_secrets();
                if edit.editing_existing {
                    self.edit = None;
                }
            }
            self.recovery = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, service: &Service, world: Option<World<'_>>) {
        self.shown = true;
        let (saved, status) = self.preview.clone().unwrap_or_else(|| (service.settings(), service.status()));
        let ready = !saved.remote.is_empty();
        if self.applying && !status.checking {
            self.applying = false;
            if status.check_error.is_none() {
                self.edit = None;
            }
        }
        let editing = (!ready || self.edit.is_some()) && self.recovery.is_none();
        if editing && self.edit.is_none() {
            self.edit = Some(Destination::new(&saved));
        }
        let timing = editing && self.edit.as_ref().is_some_and(|d| d.timing);
        let footer = if editing {
            if ui.available_width() < 380.0 || (ready && ui.available_width() < 560.0) {
                146.0
            } else {
                96.0
            }
        } else {
            0.0
        };
        egui::ScrollArea::vertical()
            .id_salt(("remote-body", editing, timing, self.recovery.is_some(), self.browser.is_some()))
            .auto_shrink([false, false])
            .max_height((ui.available_height() - footer).max(90.0))
            .show(ui, |ui| self.body(ui, service, world, &saved, &status, editing));
        if editing && self.recovery.is_none() {
            self.edit_destination(ui, service, &saved, &status);
        }
    }

    fn body(&mut self, ui: &mut Ui, service: &Service, world: Option<World<'_>>, saved: &Settings, status: &Status, editing: bool) {
        let ready = !saved.remote.is_empty();
        if let Some(browser) = self.browser.as_mut() {
            let close = ui
                .horizontal_wrapped(|ui| {
                    let close = if browser.busy() {
                        confirm(ui, "close-browser", "Back to uploads", "Cancel operation and leave")
                    } else {
                        ui.button("Back to uploads").clicked()
                    };
                    browser.navigation(ui);
                    close
                })
                .inner;
            if close {
                self.browser = None;
                self.generation = self.generation.wrapping_add(1);
                return;
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                if ready && !editing && self.recovery.is_none() && ui.button("Browse remote backups").clicked() {
                    self.browser = Some(browser::Browser::default());
                    self.generation = self.generation.wrapping_add(1);
                    self.error = None;
                }
                if let Some(edit) = self.edit.as_mut().filter(|_| editing) {
                    for (schedule, label) in [(false, "Destination & protection"), (true, "Schedule & bandwidth")] {
                        let tab = ui.add(egui::Button::new(label).selected(edit.timing == schedule));
                        if tab.clicked() {
                            edit.timing = schedule;
                        }
                        spoken_tab(&tab, label, edit.timing == schedule);
                    }
                    ui.separator();
                } else if world.is_none() {
                    card_title(ui, "Remote copies");
                }
                if ui
                    .button(if self.recovery.is_some() {
                        if ready {
                            "Back to uploads"
                        } else {
                            "Back to setup"
                        }
                    } else {
                        "Recover a file"
                    })
                    .clicked()
                {
                    self.toggle_recovery(false);
                }
                if self.recovery.is_none() && ui.button("Test a downloaded backup").clicked() {
                    self.toggle_recovery(true);
                }
            });
        }
        if status.testing_archive {
            busy_line(ui, "Testing the selected backup offline...");
            if ui.button("Cancel recovery test").clicked() {
                service.cancel_recovery_test();
            }
        } else if status.checking && self.browser.is_none() {
            busy_line(
                ui,
                if status.active.is_some() {
                    "Recovering backup..."
                } else {
                    "Checking local settings..."
                },
            );
            if status.active.is_some() && ui.button("Cancel recovery").clicked() {
                service.cancel_recovery_test();
            }
        }
        if status.checking || status.active.is_some() {
            ui.ctx().request_repaint_after(no_faster(Duration::from_millis(350)));
        } else if status.pending > 0 && !status.paused {
            ui.ctx().request_repaint_after(Duration::from_secs(2));
        }
        if (self.recovery.is_some() || self.browser.is_some() || editing) && status.active.is_some() && !status.checking {
            if status.paused {
                ui.label("To continue, return the paused upload to the queue. It will restart from the beginning when resumed.");
                if ui.button("Return paused upload to queue").clicked() {
                    service.release_if_paused();
                }
            } else {
                ui.label("Pause uploads or wait for the active upload to finish before continuing.");
                if ui.button("Pause uploads").clicked() {
                    service.set_paused(true);
                }
            }
        }
        if let Some(browser) = self.browser.as_mut() {
            self.handoff = browser.show(ui, service, world, self.generation);
            if self.handoff.is_some() {
                self.browser = None;
                self.generation = self.generation.wrapping_add(1);
            }
            return;
        }
        if let Some(recovery) = &mut self.recovery {
            let result = ui
                .add_enabled_ui(!status.checking && status.active.is_none(), |ui| {
                    if recovery.test {
                        let server = world.map(|(server, _, _)| server);
                        let id = ui.make_persistent_id(("local-backup-test", self.generation));
                        recovery.test_form(ui, id, server.map(|s| (s.name.as_str(), s.map.as_str())), |path, password| {
                            service.test_archive(path, password, server)
                        })
                    } else {
                        recovery.show(ui, service, self.generation)
                    }
                })
                .inner;
            if let Some(result) = result {
                self.error = result.err();
                self.generation = self.generation.wrapping_add(1);
            }
        } else if !ready || self.edit.is_some() {
            if let Some(draft) = self.edit.as_mut() {
                ui.add_enabled_ui(!status.checking, |ui| draft.form(ui, saved, self.generation));
                if ready {
                    ui.colored_label(
                        MUTED,
                        "Disconnecting forgets keys, activity and the recovery password. Remote files still need their original password.",
                    );
                }
            }
        } else {
            section(ui, Provider::of(saved).label(), "", |ui| {
                ui.add(egui::Label::new(RichText::new(destination(saved)).strong()).wrap());
                if !saved.endpoint.is_empty() {
                    ui.add(egui::Label::new(&saved.endpoint).wrap());
                }
                if saved.encrypted {
                    ui.colored_label(GOOD, "Encrypted before upload");
                } else {
                    ui.colored_label(WARN, "Protected by the destination only. Copies may contain private data.");
                }
                if saved.region.is_empty() && saved.folder_id.is_none() {
                    ui.colored_label(
                        WARN,
                        "Check that the share is mounted, then save this destination again to detect a replaced folder.",
                    );
                }
                let speed = if saved.kib_per_second == 0 {
                    "No speed limit".into()
                } else {
                    format!("{} KiB/s", saved.kib_per_second)
                };
                ui.label(format!("{speed}, {} seconds between uploads", saved.gap_secs));
                if saved.auto_worlds || saved.auto_hub || saved.daily_disaster {
                    let mut kinds = Vec::new();
                    if saved.auto_worlds {
                        kinds.push("all worlds");
                    }
                    if saved.auto_hub {
                        kinds.push("Hub settings");
                    }
                    if saved.daily_disaster {
                        kinds.push("daily full recovery");
                    }
                    let time = if saved.start_hour == saved.end_hour {
                        "all day".into()
                    } else {
                        format!("from {:02}:00 to {:02}:00", saved.start_hour, saved.end_hour)
                    };
                    ui.label(format!("Automatic uploads {time} for {}", kinds.join(", ")));
                } else {
                    ui.label("Manual uploads only");
                }
                if saved.quiet_start != saved.quiet_end {
                    ui.label(format!("Quiet from {:02}:00 to {:02}:00", saved.quiet_start, saved.quiet_end));
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Edit destination").clicked() {
                        self.edit = Some(Destination::new(saved));
                        self.error = None;
                    }
                    if !status.checking && confirm(ui, "probe", "Test destination", "Send test file") {
                        self.error = service.test_destination().err();
                        ui.ctx().request_repaint();
                    }
                });
                ui.colored_label(
                    MUTED,
                    "Test destination writes a small sample file. The backup test only reads a copy you choose.",
                );
            });
            queue(ui, service, status, &mut self.error);
            self.manual(ui, service, world, saved, status);
        }
        if let Some(why) = self.error.as_ref().or(status.check_error.as_ref()) {
            announce(ui, why, true);
        }
        if status.latest_upload.is_some() || status.last_test.is_some() || status.test_details.is_some() {
            ui.label(format!(
                "Latest upload    {}",
                status.latest_upload.as_deref().unwrap_or("None recorded")
            ));
            ui.label(format!(
                "Last tested copy    {}",
                status.last_test.as_deref().unwrap_or("None recorded")
            ));
            if let Some(details) = &status.test_details {
                announce(ui, details, false);
            }
        }
        if ready && !editing && self.recovery.is_none() && !status.servers.is_empty() {
            ui.collapsing("Confirmed copies by server", |ui| {
                for copies in &status.servers {
                    ui.label(RichText::new(format!("{} {}", copies.map, copies.endpoint).trim_end()).strong());
                    show_copies(ui, Some(copies));
                }
            });
        }
        ui.add_space(12.0);
    }

    fn edit_destination(&mut self, ui: &mut Ui, service: &Service, saved: &Settings, status: &Status) {
        let draft = self.edit.get_or_insert_with(|| Destination::new(saved));
        let mut cancel = false;
        ui.add_enabled_ui(!status.checking, |ui| {
            ui.separator();
            let problem = if status.active.is_some() {
                Some("Wait for the active transfer or return it to the queue.")
            } else if status.pending != 0 && !draft.same_target(saved) {
                Some("Finish or clear pending uploads before changing destination or protection.")
            } else {
                draft.problem(saved)
            };
            if let Some(why) = problem {
                ui.colored_label(WARN, why);
            } else {
                ui.colored_label(MUTED, "Save locally, then use Test destination to verify access.");
            }
            ui.horizontal_wrapped(|ui| {
                let apply = if status.load_failed && problem.is_none() {
                    ui.colored_label(
                        WARN,
                        "Replacing unreadable settings discards the stored password and pending uploads.",
                    );
                    confirm(ui, "replace-unreadable", "Save destination", "Replace unreadable settings")
                } else {
                    icon_button_if(ui, problem.is_none(), icon::SAVE, "Save destination", Look::Primary)
                        .on_disabled_hover_text(problem.unwrap_or_default())
                        .clicked()
                };
                if apply {
                    let result = service.apply(draft.draft.clone(), draft.secrets.clone());
                    self.applying = result.is_ok();
                    self.error = result.err();
                    if self.applying {
                        draft.clear_secrets();
                        self.generation = self.generation.wrapping_add(1);
                    }
                    ui.ctx().request_repaint();
                }
                if !saved.remote.is_empty() {
                    cancel = ui.button("Discard edits").clicked();
                    if status.pending == 0 && status.active.is_none() && confirm(ui, "forget", "Disconnect", "Disconnect destination") {
                        let result = service.forget();
                        self.applying = result.is_ok();
                        self.error = result.err();
                        ui.ctx().request_repaint();
                    }
                } else {
                    ui.add_enabled(false, egui::Button::new("Test destination"))
                        .on_disabled_hover_text("Save the destination first.");
                }
            });
        });
        if cancel {
            self.edit = None;
            self.error = None;
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn manual(&mut self, ui: &mut Ui, service: &Service, world: Option<World<'_>>, saved: &Settings, status: &Status) {
        section(
            ui,
            "Upload a copy",
            "Manual copies respect quiet hours. Keep the original until the upload finishes.",
            |ui| {
                if world.is_some() {
                    ui.horizontal_wrapped(|ui| {
                        for (hub, label) in [(false, "This world"), (true, "Server Hub")] {
                            let choice = ui.selectable_value(&mut self.hub, hub, label);
                            spoken_tab(&choice, label, self.hub == hub);
                        }
                    });
                }
                if let Some((server, backups, problem)) = world.filter(|_| !self.hub) {
                    if std::mem::take(&mut self.reveal_world) {
                        ui.scroll_to_cursor(Some(egui::Align::Center));
                    }
                    if let Some(problem) = problem {
                        ui.colored_label(WARN, problem);
                        return;
                    }
                    ui.label(format!("World backups for {}", server.name));
                    show_copies(
                        ui,
                        status.servers.iter().find(|c| c.endpoint == server.endpoint && c.map == server.map),
                    );
                    let selected = self.world.as_ref().filter(|(id, _)| *id == server.endpoint).map(|(_, path)| path);
                    let current = backups
                        .remote_choices()
                        .find(|(path, _, _)| Some(*path) == selected.map(PathBuf::as_path));
                    if backups.remote_choices().next().is_none() {
                        ui.colored_label(MUTED, "No world backups listed yet. Create a backup on the World backups tab.");
                        return;
                    }
                    let mut picked = None;
                    let choice = egui::ComboBox::from_id_salt("world-copy")
                        .width(ui.available_width().min(420.0))
                        .selected_text(current.map_or("Choose a backup", |(_, when, _)| when))
                        .show_ui(ui, |ui| {
                            for (path, when, size) in backups.remote_choices() {
                                let name = format!("{when}, {}", format_bytes(size));
                                if ui.selectable_label(selected.is_some_and(|p| p == path), name).clicked() {
                                    picked = Some(path);
                                }
                            }
                        });
                    spoken(choice.response, "World backup");
                    if let Some(path) = picked {
                        self.world = Some((server.endpoint.clone(), path.to_owned()));
                        return;
                    }
                    if let Some((path, _, size)) = current {
                        ui.add(
                            egui::Label::new(format!(
                                "{}, {}",
                                path.file_name().unwrap_or_default().to_string_lossy(),
                                format_bytes(size)
                            ))
                            .wrap(),
                        );
                        if crate::backup::own_file(&path.file_name().unwrap_or_default().to_string_lossy(), &server.map).is_none() {
                            ui.colored_label(WARN, "Choose a complete world backup for this map.");
                        } else if icon_button_if(ui, !status.checking, icon::HOSTS, "Upload world", Look::Primary).clicked() {
                            self.error = service.world(server, path).err();
                            ui.ctx().request_repaint();
                        }
                    }
                } else {
                    self.hub_copies(ui, service, saved, status);
                }
            },
        );
    }

    fn hub_copies(&mut self, ui: &mut Ui, service: &Service, saved: &Settings, status: &Status) {
        show_copies(ui, status.servers.iter().find(|s| s.endpoint.is_empty() && s.map == "Server Hub"));
        ui.label("Settings history includes Hub settings and server profiles. Saved passwords can be tied to the original account.");
        if let Some(reader) = &self.reading {
            match reader.try_recv() {
                Ok(items) => {
                    self.history = Some(items);
                    self.reading = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Could not read settings history. Try again.".into());
                    self.reading = None;
                    self.history = Some(Vec::new());
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.reading.is_none() && (self.history.is_none() || ui.button("Refresh history").clicked()) {
            self.reading = Some(read_history());
            self.copy = None;
        }
        if self.reading.is_some() {
            busy_line(ui, "Reading settings history...");
            ui.ctx().request_repaint_after(no_faster(Duration::from_millis(150)));
        } else if let Some(items) = &self.history {
            let selected = items.iter().find(|item| self.copy.as_ref() == Some(&item.path));
            if items.is_empty() {
                ui.label("No earlier copies yet. One is kept each hour while settings change.");
            } else {
                let choice = egui::ComboBox::from_id_salt("hub-copy")
                    .width(ui.available_width().min(420.0))
                    .selected_text(selected.map_or_else(|| "Choose a settings copy".to_string(), |item| moment_text(item.when)))
                    .show_ui(ui, |ui| {
                        for item in items {
                            let label = format!("{}, {}", moment_text(item.when), plural(item.servers, "server"));
                            if ui.selectable_label(self.copy.as_ref() == Some(&item.path), label).clicked() {
                                self.copy = Some(item.path.clone());
                            }
                        }
                    });
                spoken(choice.response, "Hub settings backup");
                if let Some(item) = selected.filter(|item| self.copy.as_ref() == Some(&item.path)) {
                    ui.label(format!(
                        "{}, {}, {}",
                        item.path.file_name().unwrap_or_default().to_string_lossy(),
                        plural(item.servers, "server"),
                        format_bytes(item.size)
                    ));
                    if icon_button_if(ui, !status.checking, icon::HOSTS, "Upload settings", Look::Primary).clicked() {
                        self.error = service.hub(&item.path).err();
                        ui.ctx().request_repaint();
                    }
                }
            }
        }
        ui.separator();
        ui.strong("Full Hub recovery");
        if saved.encrypted {
            banner(
                ui,
                WARN,
                "Includes private data and local credentials. Store the recovery password separately.",
                None,
            );
            if !status.checking && confirm(ui, "full-hub", "Upload full Hub backup", "Include credentials and upload") {
                self.error = service.disaster().err();
                ui.ctx().request_repaint();
            }
        } else {
            ui.colored_label(WARN, "Enable encryption before upload to make a full recovery copy.");
        }
    }
}

fn destination(settings: &Settings) -> String {
    if settings.prefix.is_empty() {
        settings.remote.clone()
    } else {
        format!("{}/{}", settings.remote.trim_end_matches(['/', '\\']), settings.prefix)
    }
}

/// The confirmed line and, when automatic copies were skipped, what to do about them.
fn copies_text(copies: Option<&ServerCopies>) -> (String, Option<String>) {
    let confirmed = copies
        .and_then(|c| c.confirmed.as_deref())
        .unwrap_or("None recorded at this destination");
    let skipped = copies.filter(|c| c.skipped > 0).map(|c| {
        format!(
            "Automatic copies skipped: {}. Latest: {} Queue any missing backup manually while the local file still exists.",
            c.skipped, c.last_skipped
        )
    });
    (format!("Last confirmed copy    {confirmed}"), skipped)
}

fn show_copies(ui: &mut Ui, copies: Option<&ServerCopies>) {
    let (confirmed, skipped) = copies_text(copies);
    ui.add(egui::Label::new(confirmed).wrap());
    if let Some(skipped) = skipped {
        ui.colored_label(WARN, skipped);
    }
}

fn queue(ui: &mut Ui, service: &Service, status: &Status, error: &mut Option<String>) {
    section(
        ui,
        "Transfers",
        "Pause keeps progress while the Hub is open. An unfinished upload restarts from the beginning on next launch.",
        |ui| {
            if let Some(active) = status.active.as_ref().filter(|_| !status.checking) {
                ui.add(egui::Label::new(RichText::new(active).strong()).wrap());
                if status.total == 0 {
                    busy_line(ui, "Preparing the copy...");
                } else {
                    let progress = (status.sent as f64 / status.total as f64).clamp(0.0, 1.0);
                    let percent = progress * 100.0;
                    let text = format!("{} of {} ({percent:.0}%)", format_bytes(status.sent), format_bytes(status.total));
                    let bar = ui.add(egui::ProgressBar::new(progress as f32).text(text.clone()));
                    ui.ctx().accesskit_node_builder(bar.id, |node| {
                        node.set_role(egui::Role::ProgressIndicator);
                        node.set_label(format!("Uploading {active}"));
                        node.set_value(text);
                        node.set_numeric_value(percent);
                        node.set_min_numeric_value(0.0);
                        node.set_max_numeric_value(100.0);
                    });
                    if status.sent >= status.total {
                        ui.label("Waiting for confirmation...");
                    }
                }
            }
            if status.paused {
                ui.colored_label(WARN, "Uploads paused");
            } else if let Some(wait) = &status.waiting {
                ui.label(wait);
            } else if status.active.is_none() && status.pending == 0 {
                ui.colored_label(MUTED, "No uploads waiting");
            }
            if status.full {
                ui.colored_label(
                    WARN,
                    "The upload queue is full. New automatic copies are skipped and local backups are unchanged. Let uploads finish or clear the queue.",
                );
            }
            let skipped: u64 = status.servers.iter().map(|c| u64::from(c.skipped)).sum();
            if skipped > 0 {
                ui.colored_label(
                    WARN,
                    format!("Automatic copies skipped: {skipped}. See Confirmed copies by server below."),
                );
            }
            if !status.checking {
                ui.horizontal_wrapped(|ui| {
                    if ui.button(if status.paused { "Resume uploads" } else { "Pause uploads" }).clicked() {
                        service.set_paused(!status.paused);
                        *error = None;
                        ui.ctx().request_repaint();
                    }
                    if status.pending > 0 && confirm(ui, "clear-uploads", "Clear queue", "Remove queued copies") {
                        *error = None;
                        service.cancel_pending();
                        ui.ctx().request_repaint();
                    }
                    if status.active.is_some() && confirm(ui, "cancel-uploads", "Stop all", "Stop and remove all") {
                        *error = None;
                        service.cancel_all();
                        ui.ctx().request_repaint();
                    }
                });
            }
            if status.pending > 0 {
                ui.collapsing(format!("{} queued", status.pending), |ui| {
                    for item in &status.queued {
                        ui.label(item);
                    }
                });
            }
            if let Some((latest, older)) = status.recent.split_first() {
                ui.separator();
                announce(ui, latest, false);
                if !older.is_empty() {
                    ui.collapsing("Recent activity", |ui| {
                        for message in older {
                            ui.label(message);
                        }
                    });
                }
            }
        },
    );
}

impl Recovery {
    fn test_form(
        &mut self,
        ui: &mut Ui,
        generation: egui::Id,
        server: Option<(&str, &str)>,
        submit: impl FnOnce(&Path, String) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        let mut result = None;
        section(
            ui,
            "Test a downloaded backup",
            "Choose a downloaded or local Hub copy. This offline test never restores files, starts a server or checks that a world boots.",
            |ui| {
                if ui.button("Choose ZIP, settings JSON or encrypted backup").clicked() {
                    start_pick(
                        ui.ctx(),
                        ("offsite-test", generation),
                        Box::new(|| filtered(picker(), &[("Hub backup", &["ashb", "json", "zip"])]).pick_file()),
                    );
                }
                if let Some(input) = finished_pick(ui.ctx(), ("offsite-test", generation)) {
                    self.input = input;
                    self.password.zeroize();
                }
                if self.input.as_os_str().is_empty() {
                    return;
                }
                ui.add(egui::Label::new(self.input.to_string_lossy().as_ref()).wrap());
                if let Some((name, map)) = server {
                    ui.label(format!("World backups will be compared with {name} ({map})"));
                } else {
                    ui.label("To compare a world with a specific server, start this test from that server's Backups screen.");
                }
                let encrypted = self.input.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ashb"));
                if encrypted {
                    ui.push_id(("test-password", generation), |ui| {
                        secret(ui, "Original recovery password", &mut self.password)
                    });
                }
                if icon_button_if(
                    ui,
                    !encrypted || !self.password.is_empty(),
                    icon::SAVE,
                    "Run offline test",
                    Look::Primary,
                )
                .clicked()
                {
                    result = Some(submit(&self.input, std::mem::take(&mut self.password)));
                    ui.ctx().request_repaint();
                }
            },
        );
        result
    }

    // The downloaded file's name may have been changed by somebody else. Never suggest
    // executable names, alternate streams or special path components in the save dialog.
    fn suggested_name(&self) -> String {
        let name = self.input.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        if (name.ends_with(".zip") || name.ends_with(".json")) && crate::paths::valid_transfer_component(name) {
            name.to_owned()
        } else {
            "recovered-backup.bin".to_owned()
        }
    }

    fn show(&mut self, ui: &mut Ui, service: &Service, generation: u64) -> Option<Result<(), String>> {
        let mut result = None;
        section(
            ui,
            "Decrypt a downloaded copy",
            "Choose an .ashb file and save a new file in a private folder. This leaves the running Hub and servers unchanged.",
            |ui| {
                if ui.button("Choose encrypted file").clicked() {
                    start_pick(
                        ui.ctx(),
                        ("offsite-input", generation),
                        Box::new(|| filtered(picker(), &[("Encrypted backup", &["ashb"])]).pick_file()),
                    );
                }
                if let Some(input) = finished_pick(ui.ctx(), ("offsite-input", generation)) {
                    self.input = input;
                    self.output.clear();
                    self.password.zeroize();
                }
                if self.input.as_os_str().is_empty() {
                    return;
                }
                ui.add(egui::Label::new(self.input.to_string_lossy().as_ref()).wrap());
                if ui.button("Save decrypted file as...").clicked() {
                    let suggested = self.suggested_name();
                    start_pick(
                        ui.ctx(),
                        ("offsite-output", generation),
                        Box::new(move || picker().set_file_name(suggested).save_file()),
                    );
                }
                if let Some(output) = finished_pick(ui.ctx(), ("offsite-output", generation)) {
                    self.output = output;
                }
                if self.output.as_os_str().is_empty() {
                    return;
                }
                ui.add(egui::Label::new(self.output.to_string_lossy().as_ref()).wrap());
                ui.push_id(("recover", generation), |ui| {
                    secret(ui, "Original recovery password", &mut self.password)
                });
                banner(ui, WARN, "The decrypted file may contain credentials. Keep it private.", None);
                if icon_button_if(ui, !self.password.is_empty(), icon::SAVE, "Decrypt file", Look::Primary).clicked() {
                    result = Some(service.recover(&self.input, &self.output, std::mem::take(&mut self.password)));
                    ui.ctx().request_repaint();
                }
            },
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{draw_headless, test_app};

    #[test]
    fn a_sensitive_action_waits_for_explicit_confirmation_and_can_be_cancelled() {
        use crate::ui::tests::click_named;
        let ctx = egui::Context::default();
        let size = egui::vec2(380.0, 220.0);
        let mut submissions = 0;
        let mut draw = |ui: &mut Ui| {
            if confirm(ui, "test-probe", "Test destination", "Send test file") {
                submissions += 1;
            }
        };
        click_named(&ctx, size, "Test destination", &mut draw);
        for _ in 0..50 {
            let frame = draw_headless(&ctx, size, Vec::new(), &mut draw);
            assert!(frame.named("Send test file").is_some());
        }
        let cancelled = click_named(&ctx, size, "Cancel confirmation for Test destination", &mut draw);
        assert!(cancelled.named("Test destination").is_some());
        click_named(&ctx, size, "Test destination", &mut draw);
        click_named(&ctx, size, "Send test file", &mut draw);
        assert_eq!(submissions, 1);
    }

    #[test]
    fn recovery_only_suggests_known_archive_and_settings_names() {
        for (file, suggested) in [
            ("map.zip.ashb", "map.zip"),
            ("hub.json.ashb", "hub.json"),
            ("unsafe.cmd.ashb", "recovered-backup.bin"),
            ("unsafe:stream.zip.ashb", "recovered-backup.bin"),
        ] {
            let mut recovery = Recovery::default();
            recovery.input = file.into();
            assert_eq!(recovery.suggested_name(), suggested);
        }
    }

    #[test]
    fn overlapping_hours_must_leave_room_for_automatic_work() {
        let saved = Settings {
            remote: "vault".into(),
            ..Settings::default()
        };
        let mut edit = Destination::new(&saved);
        edit.draft.quiet_start = 21;
        edit.draft.quiet_end = 8;
        assert_eq!(edit.problem(&saved), None);
        edit.draft.auto_hub = true;
        assert!(edit.problem(&saved).is_some());
        edit.draft.end_hour = 9;
        assert_eq!(edit.problem(&saved), None);
    }

    #[test]
    fn changing_provider_cannot_reuse_keys_or_bypass_encryption_warning() {
        let saved = Settings {
            remote: "vault".into(),
            ..Settings::default()
        };
        let mut edit = Destination::new(&saved);
        assert_eq!(edit.problem(&saved), None);
        edit.draft.remote = "other".into();
        assert!(edit.problem(&saved).is_some());
        edit.secrets.secret_key = "private".into();
        edit.secrets.password = "different password".into();
        edit.change(Provider::Folder);
        assert!(edit.secrets.secret_key.is_empty() && edit.secrets.password.is_empty());
        edit.draft.remote = std::env::temp_dir().to_string_lossy().into_owned();
        edit.draft.encrypted = false;
        assert!(edit.problem(&saved).is_some());
        edit.accepts_risk = true;
        assert_eq!(edit.problem(&saved), None);
        edit.change(Provider::Compatible);
        assert!(!edit.accepts_risk);
        assert!(edit.problem(&saved).is_some());
    }

    #[test]
    fn setup_labels_are_accessible_at_narrow_width_and_leaving_discards_credentials() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut edit = Destination::new(&Settings::default());
        edit.secrets.secret_key = "hidden-value".into();
        edit.secrets.password = "hidden-value".into();
        edit.confirm = "hidden-value".into();
        app.offsite.edit = Some(edit);
        let drawn = draw_headless(&ctx, egui::vec2(380.0, 2600.0), Vec::new(), &mut |ui| {
            app.offsite.show(ui, &app.engine.offsite, None);
        });
        for name in [
            "Access key ID",
            "Secret access key",
            "Recovery password",
            "Confirm recovery password",
            "Save destination",
        ] {
            let node = drawn.named(name).unwrap_or_else(|| panic!("missing {name}"));
            assert!(node.3.unwrap().right() <= 380.0, "{name}");
        }
        assert!(!drawn.text.contains("hidden-value"));
        assert!(drawn.nodes.iter().all(|(_, value, _, _)| !value.contains("hidden-value")));
        app.offsite.finish_frame();
        app.offsite.finish_frame();
        let edit = app.offsite.edit.unwrap();
        assert!(edit.secrets.secret_key.is_empty() && edit.secrets.password.is_empty() && edit.confirm.is_empty());
    }

    #[test]
    fn tools_can_open_recovery_without_a_server_or_destination() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers.clear();
        app.tab = 5;
        app.offsite.open_tools();
        app.offsite.finish_frame();
        let recovered = crate::ui::tests::click_named(&ctx, egui::vec2(980.0, 1900.0), "Recover a file", &mut |ui| {
            app.app_settings(ui);
            app.offsite.finish_frame();
        });
        assert!(recovered.named("Choose encrypted file").is_some());
        assert!(recovered.named("Save destination").is_none());
    }

    #[test]
    fn offline_test_can_open_without_a_server_or_destination_and_discards_its_password() {
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        let service = Service::default();
        let size = egui::vec2(380.0, 1900.0);
        let form = crate::ui::tests::click_named(&ctx, size, "Test a downloaded backup", &mut |ui| {
            panel.show(ui, &service, None);
            panel.finish_frame();
        });
        assert!(form.named("Choose ZIP, settings JSON or encrypted backup").is_some());
        assert!(form.named("Save destination").is_none());
        let recovery = panel.recovery.as_mut().unwrap();
        recovery.input = "copy.ashb".into();
        recovery.password = "hidden-drill-password".into();
        let drawn = draw_headless(&ctx, size, Vec::new(), &mut |ui| panel.show(ui, &service, None));
        assert!(drawn.named("Original recovery password").is_some());
        assert!(drawn.named("Run offline test").is_some());
        assert!(!drawn.text.contains("hidden-drill-password"));
        panel.finish_frame();
        panel.finish_frame();
        assert!(panel.recovery.is_none());
        assert!(!service.busy());
    }

    #[test]
    fn connected_test_is_isolated_from_providers_and_forgets_the_file_when_authority_changes() {
        let (mut app, commands) = crate::ui::client::live_host(&["backups"], serde_json::json!({}));
        let ctx = egui::Context::default();
        let size = egui::vec2(880.0, 1200.0);
        app.tab = 4;
        let _ = commands.try_iter().count();
        let draw = |app: &mut crate::ui::App| {
            draw_headless(&ctx, size, Vec::new(), &mut |ui| {
                app.backups_page(ui, 0);
                app.offsite.finish_frame();
            })
        };
        let screen = draw(&mut app);
        assert!(screen.named("Choose ZIP, settings JSON or encrypted backup").is_some());
        for action in [
            "Remote copies",
            "Edit destination",
            "Save destination",
            "Recover a file",
            "Test destination",
        ] {
            assert!(screen.named(action).is_none(), "{action}");
        }
        let state = app.offsite.connected.as_mut().unwrap();
        assert_eq!(state.endpoint, "one");
        assert_eq!(state.map, "TheIsland_WP");
        state.form.input = "download.ashb".into();
        state.form.password = "private-client-test-value".into();
        let old_picker = state.picker_id;
        let selected = draw(&mut app);
        assert!(selected.named("Run offline test").is_some());
        assert!(!selected.text.contains("private-client-test-value"));
        let view = app.client.as_ref().unwrap().session.view.clone();
        crate::remote_host::lock(&view).servers[0].map = "NewMap_WP".into();
        draw(&mut app);
        let state = app.offsite.connected.as_ref().unwrap();
        assert_eq!(state.map, "NewMap_WP");
        assert_ne!(state.picker_id, old_picker);
        assert!(state.form.input.as_os_str().is_empty() && state.form.password.is_empty());
        crate::remote_host::lock(&view).operations = serde_json::json!({});
        let denied = draw(&mut app);
        assert!(app.offsite.connected.is_none());
        assert!(denied.named("Choose ZIP, settings JSON or encrypted backup").is_none());
        assert_eq!(commands.try_iter().count(), 0);
    }

    #[test]
    fn each_server_shows_its_confirmed_copy_and_how_to_recover_skipped_ones() {
        let none = copies_text(None);
        assert!(none.0.ends_with("None recorded at this destination") && none.1.is_none());
        let mut copies = ServerCopies {
            confirmed: Some("2026-12-19 02:10  TheIsland_WP_19.12.2026_02.00.00.zip".into()),
            ..Default::default()
        };
        let (confirmed, skipped) = copies_text(Some(&copies));
        assert!(confirmed.ends_with("02.00.00.zip") && skipped.is_none());
        copies.skipped = 3;
        copies.last_skipped = "2026-12-19 03:00  newer.zip. The upload queue was full.".into();
        let skipped = copies_text(Some(&copies)).1.unwrap();
        assert!(skipped.contains(": 3. Latest: 2026-12-19 03:00  newer.zip.") && skipped.contains("manually"));
    }

    #[test]
    fn remote_copies_are_only_in_local_navigation() {
        let tasks = crate::ui::quick_nav::tasks;
        assert_eq!(tasks(crate::ui::Page::Backups, false)[4].0, "Remote copies");
        assert_eq!(tasks(crate::ui::Page::Backups, true)[4].0, "Test a download");
        assert!(!tasks(crate::ui::Page::Backups, true)
            .iter()
            .any(|(name, _)| *name == "Remote copies"));
    }
}
