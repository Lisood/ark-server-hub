//! Which Hub the window shows: this PC's own, or a saved remote host. On Linux this PC's own is the Hub
//! service, reached over its socket, as the desktop never runs a host itself. A host other than the one this
//! window runs gets the same screens as this PC (`client.rs`), each with UI state of its own. A host shown
//! before stays connected when another is shown, until the person disconnects it, so its outcomes, problems
//! and countdowns still reach the bell and the title bar.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};
use serde_json::Value;

use super::theme::*;
use super::App;
use crate::remote_host::{self, choose_target, lock, Command, Conn, HostList, HostRef, Outcome, SaveState, SavedHost, Session, Target};

/// How long closing waits for a save it asked for.
const SAVE_BEFORE_CLOSE: Duration = Duration::from_secs(10);
/// How long a confirmed close lets the local close checks run without asking about the remote host again.
const CLOSE_CONFIRMED_FOR: Duration = Duration::from_secs(5);
/// How long the app waits on exit for the worker to finish what it was asked, such as a discard.
const WORKER_EXIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct AddForm {
    name: String,
    address: String,
    key: String,
    error: Option<String>,
}

impl AddForm {
    fn host(&self, list: &HostList) -> Result<SavedHost, &'static str> {
        let (name, address, key) = (self.name.trim(), self.address.trim(), self.key.trim());
        if name.is_empty() || name.eq_ignore_ascii_case(remote_host::THIS_PC) || name.eq_ignore_ascii_case(remote_host::THIS_PC_NAME) {
            return Err("Give the remote host a name other than This PC.");
        }
        if list.find(name).is_some() {
            return Err("That host name is already saved. Choose another name.");
        }
        // Use the connection's own parser. It makes no connection until a request is sent.
        let invalid = "Include https:// and a port, as in https://host:8443. Put brackets around IPv6 addresses.";
        if !address.starts_with("https://") {
            return Err(invalid);
        }
        let client = crate::host_client::Client::new(address, None).map_err(|_| invalid)?;
        client.with_token(key).map_err(|_| "Enter the operator key from the host.")?;
        SavedHost::new(name, address, key).ok_or("This account couldn't protect the key, so the host wasn't saved.")
    }
}

/// A problem or countdown on a connected host, for the bell and the title bar.
pub(super) struct HostMark {
    pub(super) target: Target,
    /// The host is the one shown now.
    pub(super) on_screen: bool,
    /// A connection problem rather than a countdown.
    pub(super) problem: bool,
    /// Names the host first.
    pub(super) text: String,
}

struct CloseAsk {
    lines: Vec<String>,
    saving_until: Option<Instant>,
    note: Option<String>,
}

pub(super) struct Hosts {
    dir: PathBuf,
    list: HostList,
    /// Why the saved hosts couldn't be read. Nothing is written over that file while it is set.
    list_error: Option<String>,
    target: Target,
    /// The screens of the host shown, when it isn't the one this window runs. One connection per host, so
    /// switching never starts a second worker for a host already connected.
    client: Option<Box<App>>,
    /// Hosts shown before and still connected, with their screens as they were left.
    others: Vec<(Target, Box<App>)>,
    wake: Option<remote_host::Wake>,
    window_open: bool,
    form: AddForm,
    close: Option<CloseAsk>,
    close_confirmed: Option<Instant>,
}

/// Every connected host's connection, the one shown first. Borrows only these two fields, so the close question
/// can change its own while it holds them.
fn sessions_of<'a>(client: &'a Option<Box<App>>, others: &'a [(Target, Box<App>)]) -> Vec<&'a Session> {
    client
        .iter()
        .chain(others.iter().map(|(_, app)| app))
        .filter_map(|app| app.client.as_ref())
        .map(|link| &link.session)
        .collect()
}

/// What closing would leave behind on every connected host, each line naming its host when there are several.
fn blockers_of(client: &Option<Box<App>>, others: &[(Target, Box<App>)]) -> Vec<String> {
    let apps: Vec<&App> = client.iter().chain(others.iter().map(|(_, app)| app)).map(|app| &**app).collect();
    let several = apps.len() > 1;
    apps.iter()
        .flat_map(|app| {
            let host = app.client.as_ref().map(super::client::ClientLink::host_name).unwrap_or_default();
            app.client_close_blockers()
                .into_iter()
                .map(move |line| if several { format!("{host}: {line}") } else { line })
        })
        .collect()
}

pub(super) fn os_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "windows" => "Windows",
        "" => "unknown system",
        other => other,
    }
}

pub(super) fn words(name: &str) -> String {
    // Wire names are ASCII snake_case, so the first letter is the only one raised.
    let mut text = name.replace('_', " ");
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text
}

pub(super) fn shown_value(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{text}\""),
        Value::Null => "nothing".into(),
        other => {
            let text = other.to_string();
            if text.chars().count() > 80 {
                format!("{}...", text.chars().take(80).collect::<String>())
            } else {
                text
            }
        }
    }
}

impl Hosts {
    /// This PC only, with nothing read or started: for tests and screenshot runs.
    pub(super) fn this_pc() -> Self {
        Self {
            dir: crate::roots::folder("APPDATA"),
            list: HostList::default(),
            list_error: None,
            target: Target::ThisPc,
            client: None,
            others: Vec::new(),
            wake: None,
            window_open: false,
            form: AddForm::default(),
            close: None,
            close_confirmed: None,
        }
    }

    /// The host named with `--host` or `ARK_HUB_HOST`, else the one used last, else this PC.
    pub(super) fn start(flag: Option<&str>, ctx: &egui::Context) -> Self {
        let mut hosts = Self::this_pc();
        let repaint = ctx.clone();
        hosts.wake = Some(Arc::new(move || repaint.request_repaint()));
        match HostList::load(&hosts.dir) {
            Ok(list) => hosts.list = list,
            Err(why) => {
                crate::engine::write_app_log("app", &why);
                hosts.list_error = Some(why);
            }
        }
        let env = std::env::var(remote_host::HOST_ENV).ok();
        let target = choose_target(flag, env.as_deref(), &hosts.list);
        hosts.show(target, false);
        hosts
    }

    /// A remote host is chosen, saved or not.
    pub(super) fn on_remote(&self) -> bool {
        matches!(self.target, Target::Remote(_))
    }

    /// The screens of the host shown, unless that is the Hub this window runs.
    pub(super) fn client_app(&mut self) -> Option<&mut App> {
        self.client.as_deref_mut()
    }

    fn session(&self) -> Option<&Session> {
        self.client.as_ref().and_then(|app| app.client.as_ref()).map(|link| &link.session)
    }

    /// Every connected host's connection, the one shown first.
    fn sessions(&self) -> Vec<&Session> {
        sessions_of(&self.client, &self.others)
    }

    /// Ends every connection worker, waiting a moment so a discard reaches the drafts file.
    pub(super) fn shut(&mut self) {
        for session in self.sessions() {
            session.send(Command::Stop);
        }
        for session in self.sessions() {
            session.stop(WORKER_EXIT);
        }
        self.client = None;
        self.others.clear();
    }

    /// Removing a saved host also disconnects it. Protect edits that can't be restored from disk.
    fn disconnect(&mut self, target: &Target) -> bool {
        let at = self.others.iter().position(|(t, _)| t == target);
        let current = *target == self.target;
        let app = if current {
            self.client.as_deref()
        } else {
            at.map(|i| self.others[i].1.as_ref())
        };
        let Some(app) = app else {
            return true;
        };
        let reason = if app.settings.drafts_unsaved() {
            Some("unsaved rows on a Game data or Raw files tab. Save or discard them before disconnecting.")
        } else if app.web_drafts.pending() {
            Some("unfinished Web settings. Finish editing the password or port before disconnecting.")
        } else if let Some(link) = &app.client {
            let view = lock(&link.session.view);
            if view.drafts.iter().any(|draft| !remote_host::kept_on_disk(draft)) {
                Some("unsaved passwords, alert links or private settings. Save or discard those changes before disconnecting.")
            } else if view.draft_write_failed && !view.drafts.is_empty() {
                Some("edits this PC couldn't keep. Save or discard them before disconnecting.")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(reason) = reason {
            let name = match target {
                Target::Remote(name) => name.as_str(),
                Target::ThisPc => remote_host::THIS_PC_NAME,
            };
            self.form.error = Some(format!("{name} has {reason}"));
            return false;
        }
        if let Some(link) = app.client.as_ref() {
            link.session.send(Command::Stop);
        }
        if current {
            self.client = None;
        } else if let Some(at) = at {
            self.others.remove(at);
        }
        true
    }

    /// The hosts not on screen, kept current: the outcomes of what was sent from their screens come back as
    /// toasts here, as each already names its host.
    pub(super) fn tend_others(&mut self) -> Vec<crate::notices::Toast> {
        let mut toasts = Vec::new();
        for (_, app) in &mut self.others {
            app.client_toasts();
            toasts.extend(crate::engine::lock(&app.engine.toasts).drain(..));
        }
        toasts
    }

    /// A problem or countdown on each connected host, each naming the host, for the bell and the title bar.
    pub(super) fn marks(&self) -> Vec<HostMark> {
        let now = Instant::now();
        let mut marks = Vec::new();
        let shown = self.client.iter().map(|app| (&self.target, app, true));
        let others = self.others.iter().map(|(target, app)| (target, app, false));
        for (target, app, on_screen) in shown.chain(others) {
            let Some(link) = app.client.as_ref() else { continue };
            let host = link.host_name();
            let view = lock(&link.session.view);
            if !matches!(view.machine.conn, Conn::Live | Conn::Connecting) {
                marks.push(HostMark {
                    target: target.clone(),
                    on_screen,
                    problem: true,
                    text: format!("{host}: {}", view.machine.conn.words(now, view.machine.last_ok)),
                });
            }
            for server in &view.servers {
                if let Some(left) = view.countdowns.get(&server.id) {
                    marks.push(HostMark {
                        target: target.clone(),
                        on_screen,
                        problem: false,
                        text: format!("{host}: {} stops in {}:{:02}", server.name, left / 60, left % 60),
                    });
                }
            }
        }
        marks
    }

    /// Shows `target` from the bell or the title bar.
    pub(super) fn show_from_mark(&mut self, target: Target) {
        self.show(target, true);
    }

    /// The connection to `target`, or None where this window runs that Hub itself or it isn't saved.
    fn connect(&self, target: &Target) -> Option<HostRef> {
        match target {
            Target::Remote(name) => self.list.find(name).cloned().map(HostRef::Saved),
            Target::ThisPc => remote_host::this_pc(),
        }
    }

    /// Switches what the window shows. The host shown before stays connected, and never a second worker starts
    /// for a host already connected.
    fn show(&mut self, target: Target, remember: bool) {
        self.close = None;
        let previous = std::mem::replace(&mut self.target, target.clone());
        if let Some(old) = self.client.take() {
            if previous == target {
                self.client = Some(old);
            } else {
                self.others.push((previous, old));
            }
        }
        if self.client.is_none() {
            if let Some(at) = self.others.iter().position(|(t, _)| *t == target) {
                self.client = Some(self.others.remove(at).1);
            } else if let (Some(host), Some(wake)) = (self.connect(&target), self.wake.clone()) {
                self.client = Some(Box::new(App::for_host(Session::start(host, self.dir.clone(), wake))));
            }
        }
        if remember && self.list_error.is_none() {
            self.list.last_used = match &target {
                Target::ThisPc => None,
                Target::Remote(name) => Some(name.clone()),
            };
            self.save_list();
        }
    }

    pub(super) fn hide_public_ip(&self) -> bool {
        self.list_error.is_some() || self.list.hide_public_ip
    }

    pub(super) fn set_hide_public_ip(&mut self, hide: bool) {
        self.list.hide_public_ip = hide;
        if self.list_error.is_none() {
            self.save_list();
        } else {
            self.window_open = true;
        }
    }

    fn save_list(&mut self) {
        if let Err(why) = self.list.save(&self.dir) {
            crate::engine::write_app_log("app", &why);
            self.form.error = Some(format!("The host list changed in this window, but couldn't be saved. {why}"));
            self.window_open = true;
        }
    }

    /// The host's name, system and state for the title bar, or None for the Hub in this window.
    pub(super) fn title(&self) -> Option<String> {
        let Some(session) = self.session() else {
            return match &self.target {
                Target::Remote(name) => Some(format!("{name}, not a saved host")),
                Target::ThisPc => None,
            };
        };
        let view = lock(&session.view);
        let state = match &view.machine.conn {
            Conn::Live => "live".to_string(),
            Conn::Connecting => "connecting".into(),
            Conn::Stale { .. } => "stale".into(),
            Conn::Reconnecting { .. } => "reconnecting".into(),
            Conn::NotRunning { .. } => "service not running".into(),
            Conn::Denied(_) => "denied".into(),
            Conn::NoPermission(_) => "no permission".into(),
            Conn::CertificateChanged(_) => "certificate changed".into(),
            Conn::HostChanged(_) => "a different Hub answered".into(),
            Conn::Incompatible(_) => "incompatible version".into(),
            Conn::NeedsTrust { .. } => "key not confirmed".into(),
        };
        Some(format!("{}, {} host, {state}", session.host.name(), os_name(&view.os)))
    }

    pub(super) fn button_label(&self) -> String {
        match &self.target {
            Target::ThisPc => "Hosts: showing this PC".into(),
            Target::Remote(name) => format!("Hosts: showing {name}"),
        }
    }

    pub(super) fn open_window(&mut self) {
        self.window_open = true;
    }

    /// Everything that floats: the host list and the close question.
    pub(super) fn windows(&mut self, ctx: &egui::Context) {
        if self.window_open {
            self.host_window(ctx);
        }
        self.close_question(ctx);
    }

    fn host_window(&mut self, ctx: &egui::Context) {
        let mut pick = None;
        let mut remove = None;
        let mut disconnect = None;
        let connected: Vec<Target> = self.others.iter().map(|(target, _)| target.clone()).collect();
        let shown = modal(ctx, "remote-hosts", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(300.0, 560.0));
            let close = closable_title(ui, "Hosts");
            ui.label(RichText::new("Switching hosts keeps your servers running.").color(MUTED));
            if let Some(why) = &self.list_error {
                banner(ui, BAD, why, None);
            }
            ui.add_space(6.0);
            // Keep the actions reachable with long addresses or many saved hosts.
            egui::ScrollArea::both()
                .id_salt("saved-hosts")
                .auto_shrink([false, true])
                .max_height((ctx.content_rect().height() - 430.0).clamp(100.0, 260.0))
                .show(ui, |ui| {
                    egui::Grid::new("host-rows").num_columns(3).spacing([16.0, 8.0]).show(ui, |ui| {
                        ui.label("This PC");
                        ui.label(RichText::new(remote_host::this_pc_about()).color(MUTED));
                        ui.horizontal(|ui| {
                            if !self.on_remote() {
                                pill(ui, "Current", GOOD);
                            } else if ui.add(styled("Show", Look::Plain)).clicked() {
                                pick = Some(Target::ThisPc);
                            }
                            if connected.contains(&Target::ThisPc) && ui.add(styled("Disconnect", Look::Plain)).clicked() {
                                disconnect = Some(Target::ThisPc);
                            }
                        });
                        ui.end_row();
                        for host in &self.list.hosts {
                            ui.label(&host.name);
                            ui.label(RichText::new(&host.address).color(MUTED));
                            ui.horizontal(|ui| {
                                let current = self.target == Target::Remote(host.name.clone());
                                if current {
                                    pill(ui, "Current", GOOD);
                                } else if ui.add(styled("Show", Look::Plain)).clicked() {
                                    pick = Some(Target::Remote(host.name.clone()));
                                }
                                let target = Target::Remote(host.name.clone());
                                if connected.contains(&target) && ui.add(styled("Disconnect", Look::Plain)).clicked() {
                                    disconnect = Some(target);
                                }
                                if self.list_error.is_none() && remove_button(ui, ("remote-host", &host.name)) {
                                    remove = Some(host.name.clone());
                                }
                            });
                            ui.end_row();
                        }
                    });
                });
            ui.add_space(10.0);
            if self.list_error.is_some() {
                return button_row(ui, &[("Close", Look::Plain)])[0].clicked() || close;
            }
            // Fit the pairing diagram beside the existing instructions, without
            // moving the key field or the action buttons on short displays.
            let top = ui.cursor().min;
            card_title(ui, "Add a host");
            let help = ui.label(RichText::new("Run this command on the host, then paste the operator key below.").color(MUTED));
            let command = ui.horizontal_wrapped(|ui| {
                let command = "ark-server-hubctl key create";
                let code = ui.monospace(command);
                let copy = icon_button(ui, icon::COPY, "Copy command", Look::Plain);
                if copy.clicked() {
                    ui.ctx().copy_text(command.into());
                }
                code.rect.union(copy.rect)
            });
            let rect = egui::Rect::from_min_size(top + egui::vec2(ui.available_width() - 80.0, 0.0), egui::Vec2::splat(72.0));
            if self.list.hosts.is_empty()
                && self.form.error.is_none()
                && ui.available_width() >= 520.0
                && ctx.content_rect().height() >= 700.0
                && help.rect.right().max(command.inner.right()) + 8.0 <= rect.left()
                && rect.bottom() <= ui.cursor().top()
            {
                if let Some(id) = Art::RemoteHost.texture(ctx) {
                    super::illustrations::paint(ui, rect, id);
                }
            }
            ui.label(
                RichText::new(
                    "The key is encrypted for this account. Check the host fingerprint before sending the key on first connection.",
                )
                .color(MUTED),
            );
            form(ui, "add-remote-host", |ui| {
                field(ui, "Name", "", |ui| {
                    wide_text(ui, &mut self.form.name);
                });
                field(ui, "Address", "For example, https://host:8443", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form.address)
                            .desired_width(ui.available_width().min(420.0))
                            .hint_text("https://host:8443"),
                    );
                });
                field(ui, "Operator key", "", |ui| {
                    password_hinted(ui, &mut self.form.key, "", "Operator key");
                });
            });
            if let Some(why) = &self.form.error {
                ui.label(RichText::new(why).color(BAD));
            }
            let name = self.form.name.trim().to_owned();
            let buttons = button_row(ui, &[("Close", Look::Plain), ("Add and connect", Look::Primary)]);
            if buttons[1].clicked() {
                match self.form.host(&self.list) {
                    Ok(host) => {
                        self.list.hosts.push(host);
                        self.form = AddForm::default();
                        pick = Some(Target::Remote(name));
                    }
                    Err(why) => self.form.error = Some(why.into()),
                }
            }
            buttons[0].clicked() || close
        });
        if let Some(target) = disconnect {
            self.disconnect(&target);
        }
        if let Some(name) = remove.filter(|name| self.disconnect(&Target::Remote(name.clone()))) {
            self.list.hosts.retain(|host| host.name != name);
            if self.target == Target::Remote(name) {
                pick = Some(Target::ThisPc);
            } else {
                self.save_list();
            }
        }
        if let Some(target) = pick {
            self.window_open = false;
            self.show(target, true);
        }
        if !self.window_open || shown.inner || shown.should_close() {
            self.window_open = false;
            self.form.key.clear();
            self.form.error = None;
        }
    }

    /// Drawn where the pages go when the host named at start isn't saved: nothing of this PC shows in its place.
    pub(super) fn page(&mut self, ui: &mut Ui) {
        let Target::Remote(name) = self.target.clone() else { return };
        ui.push_id(("remote-host", &name), |ui| {
            page_title(ui, &name, "");
            banner(
                ui,
                BAD,
                &format!("No saved host is named {name}, so nothing is shown. This PC's servers are not shown in its place."),
                None,
            );
            ui.add_space(8.0);
            let buttons = button_row(ui, &[("Add a host", Look::Primary), ("Show this PC", Look::Plain)]);
            if buttons[0].clicked() {
                self.window_open = true;
            }
            if buttons[1].clicked() {
                self.show(Target::ThisPc, true);
            }
        });
    }

    /// Holds a close while the host shown has unsaved edits or unanswered commands, and asks first.
    pub(super) fn hold_close(&mut self, ctx: &egui::Context) -> bool {
        if self.close_confirmed.is_some_and(|at| at.elapsed() < CLOSE_CONFIRMED_FOR) {
            return false;
        }
        let lines = blockers_of(&self.client, &self.others);
        if lines.is_empty() {
            return false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        crate::desktop::bring_forward(ctx);
        self.close = Some(CloseAsk {
            lines,
            saving_until: None,
            note: None,
        });
        true
    }

    /// After "Save, then close": closes once every save has an answer, and stays open if one failed.
    pub(super) fn close_when_saved(&mut self, ctx: &egui::Context) {
        let sessions = sessions_of(&self.client, &self.others);
        let Some(ask) = &mut self.close else { return };
        if sessions.is_empty() {
            return;
        }
        let Some(until) = ask.saving_until else { return };
        let waiting = sessions.iter().any(|session| {
            let view = lock(&session.view);
            view.saves.values().any(|s| *s == SaveState::Saving) || view.commands.iter().any(|c| c.outcome == Outcome::Sending)
        });
        if waiting && Instant::now() < until {
            ctx.request_repaint_after(super::theme::no_faster(Duration::from_millis(200)));
            return;
        }
        ask.saving_until = None;
        let lines = blockers_of(&self.client, &self.others);
        if waiting || !lines.is_empty() {
            ask.lines = lines;
            ask.note = Some("Not everything was saved. The app stays open so nothing is lost.".into());
            return;
        }
        self.close = None;
        self.close_confirmed = Some(Instant::now());
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn close_question(&mut self, ctx: &egui::Context) {
        let sessions = sessions_of(&self.client, &self.others);
        let Some(ask) = &mut self.close else { return };
        if sessions.is_empty() {
            return;
        }
        let names: Vec<String> = sessions.iter().map(|session| session.host.name()).collect();
        let host = match names.as_slice() {
            [one] => one.clone(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
            [] => String::new(),
        };
        let apps = self.client.iter().chain(self.others.iter().map(|(_, app)| app));
        let unsaved_rows = apps.clone().any(|app| app.settings.drafts_unsaved());
        let pending_web = apps.clone().any(|app| app.web_drafts.pending());
        let has_savable_drafts = sessions.iter().any(|session| !lock(&session.view).drafts.is_empty());
        let save_why = if unsaved_rows {
            Some("Save the Game data or Raw files tab first before closing")
        } else if pending_web {
            Some("Finish editing the Web password or port before closing")
        } else if !has_savable_drafts {
            Some("Nothing can be saved from here right now")
        } else {
            None
        };
        let saving = ask.saving_until.is_some();
        let choice = modal(ctx, "remote-close", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(300.0, 520.0));
            let keep_open = closable_title(ui, format!("Close with work open on {host}?"));
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 340.0).max(100.0))
                .show(ui, |ui| {
                    for line in &ask.lines {
                        ui.label(line);
                    }
                });
            let mut after = format!("Jobs {host} already accepted carry on there whatever you choose.");
            if remote_host::this_pc().is_none() {
                after.push_str(" This PC's own servers are asked about next.");
            }
            ui.label(RichText::new(after).color(MUTED));
            if let Some(note) = &ask.note {
                ui.label(RichText::new(note).color(WARN));
            }
            if saving {
                busy_line(ui, format!("Saving to {host}"));
                // Dismissing the question cancels only the pending exit. Submitted saves continue.
                ui.label(RichText::new("Keep this window open to let the saves finish in the background.").color(MUTED));
                return (ui.button("Keep it open").clicked() || keep_open).then_some(0);
            }
            let mut clicked = None;
            ui.horizontal_wrapped(|ui| {
                if ui.add(styled("Keep it open", Look::Plain)).clicked() {
                    clicked = Some(0);
                }
                if super::client::explained(
                    ui.add_enabled(save_why.is_none(), styled("Save, then close", Look::Primary)),
                    save_why,
                )
                .clicked()
                {
                    clicked = Some(1);
                }
                if ui.add(styled("Discard and close", Look::Danger)).clicked() {
                    clicked = Some(2);
                }
            });
            keep_open.then_some(0).or(clicked)
        });
        match choice.inner {
            Some(0) => self.close = None,
            Some(1) => {
                for session in &sessions {
                    let view = lock(&session.view);
                    let profiles: std::collections::BTreeSet<&str> = view.drafts.iter().map(|d| d.profile_id.as_str()).collect();
                    for profile in profiles {
                        session.send(view.save_command(profile, None));
                    }
                }
                ask.saving_until = Some(Instant::now() + SAVE_BEFORE_CLOSE);
                ask.note = None;
            }
            Some(_) => {
                for session in &sessions {
                    session.send(Command::DiscardDrafts);
                }
                self.close = None;
                self.close_confirmed = Some(Instant::now());
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None if choice.should_close() && !saving => self.close = None,
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_host::RemoteServer;

    #[test]
    fn client_address_privacy_persists_locally_and_fails_closed_on_a_damaged_list() {
        let dir = crate::paths::TestDir::new("hub-client-address-privacy");
        let mut hosts = Hosts::this_pc();
        hosts.dir = dir.to_path_buf();
        hosts.set_hide_public_ip(true);
        assert!(HostList::load(&dir).unwrap().hide_public_ip);
        hosts.list_error = Some("Unreadable host list".into());
        hosts.set_hide_public_ip(false);
        assert!(hosts.hide_public_ip());
        assert!(HostList::load(&dir).unwrap().hide_public_ip);
    }

    #[test]
    fn invalid_addresses_are_rejected_before_saving_a_host() {
        for address in [
            "https://",
            "https://host",
            "https://host:0",
            "https://host:8443/path",
            "http://host:8443",
        ] {
            let form = AddForm {
                name: "Box".into(),
                address: address.into(),
                key: "operator-key-fixture".into(),
                ..Default::default()
            };
            assert!(form.host(&HostList::default()).unwrap_err().contains("port"), "{address}");
        }
    }

    #[test]
    fn a_host_shown_before_stays_connected_and_marks_its_countdowns_and_problems() {
        let mut hosts = Hosts::this_pc();
        let saved = SavedHost::new("Box", "https://192.0.2.1:8443", "operator-key-fixture").expect("the OS seals the key");
        let (session, commands) = Session::detached(HostRef::Saved(saved));
        let view = session.view.clone();
        {
            let mut view = lock(&view);
            view.machine.conn = Conn::Live;
            view.machine.last_ok = Some(Instant::now());
            view.servers = vec![RemoteServer {
                id: "one".into(),
                name: "The Island".into(),
                map: "TheIsland_WP".into(),
                state: "stopping".into(),
                players: 0,
            }];
            view.countdowns.insert("one".into(), 125);
        }
        hosts.client = Some(Box::new(App::for_host(session)));
        hosts.target = Target::Remote("Box".into());
        let shown: Vec<String> = hosts.marks().into_iter().filter(|m| m.on_screen).map(|m| m.text).collect();
        assert_eq!(shown, ["Box: The Island stops in 2:05"]);

        // Another host is shown: Box stays connected behind it, and its countdown and problems are still marked.
        hosts.show(Target::Remote("Den".into()), false);
        assert_eq!(hosts.others.len(), 1);
        let away: Vec<(bool, String)> = hosts
            .marks()
            .into_iter()
            .filter(|m| !m.on_screen)
            .map(|m| (m.problem, m.text))
            .collect();
        assert_eq!(away, [(false, "Box: The Island stops in 2:05".to_string())]);
        lock(&view).machine.conn = Conn::Denied("the key was revoked".into());
        assert!(
            hosts
                .marks()
                .iter()
                .any(|m| m.problem && !m.on_screen && m.text == "Box: Denied: the key was revoked"),
            "{:?}",
            hosts.marks().iter().map(|m| &m.text).collect::<Vec<_>>()
        );
        // What its screens had to say still reaches the window.
        hosts.others[0]
            .1
            .engine
            .toast_error("Back up The Island on Box: failed".to_string());
        assert_eq!(hosts.tend_others().len(), 1);

        // Shown again, it is the same connection: nothing was stopped or started.
        hosts.show(Target::Remote("Box".into()), false);
        assert!(hosts.others.is_empty() && hosts.client.is_some());
        assert!(!commands.try_iter().any(|c| matches!(c, Command::Stop)));

        // Alert links do not go to the drafts file. Neither removal nor a background disconnect can drop them.
        {
            let mut view = lock(&view);
            view.host_id = Some("fixture".into());
            view.settings.insert(
                remote_host::APP_SETTINGS.into(),
                serde_json::json!({
                    "settings": {"app":{"hooks":[]}}, "revisions":{"app":"r1"}
                }),
            );
            assert!(view.set_draft(remote_host::APP_SETTINGS, "app", "hooks", serde_json::json!([{"name":"new"}])));
        }
        assert!(!hosts.disconnect(&Target::Remote("Box".into())));
        assert!(hosts.form.error.as_deref().unwrap().contains("alert links"));
        hosts.show(Target::ThisPc, false);
        assert!(!hosts.disconnect(&Target::Remote("Box".into())));
        assert!(!commands.try_iter().any(|c| matches!(c, Command::Stop)));
        {
            let mut view = lock(&view);
            view.drafts[0].field = "web_port".into();
            view.draft_write_failed = true;
        }
        assert!(!hosts.disconnect(&Target::Remote("Box".into())));
        assert!(hosts.form.error.as_deref().unwrap().contains("couldn't keep"));
        lock(&view).drafts.clear();
        hosts.show(Target::Remote("Box".into()), false);

        // Removing the currently shown host must protect exactly the same unsaved rows.
        hosts.client.as_mut().unwrap().settings.draft_for_test();
        assert!(!hosts.disconnect(&Target::Remote("Box".into())));
        assert!(hosts.client.is_some());
        assert!(!commands.try_iter().any(|c| matches!(c, Command::Stop)));

        // A row typed on its Game data or Raw files tab holds the disconnect, saying why.
        hosts.show(Target::ThisPc, false);
        assert!(!hosts.disconnect(&Target::Remote("Box".into())));
        assert_eq!(hosts.others.len(), 1, "its unsaved row is still there");
        assert!(hosts.form.error.as_deref().is_some_and(|e| e.starts_with("Box has unsaved rows")));
        hosts.others[0].1.settings.discard_drafts();
        // Disconnecting a host that isn't shown ends its worker.
        assert!(hosts.disconnect(&Target::Remote("Box".into())));
        assert!(hosts.others.is_empty());
        assert!(commands.try_iter().any(|c| matches!(c, Command::Stop)));
    }

    #[test]
    fn a_host_named_at_start_that_is_not_saved_is_shown_as_missing_never_as_this_pc() {
        let ctx = egui::Context::default();
        let mut hosts = Hosts::start(Some("missing-host"), &ctx);
        assert!(hosts.on_remote());
        assert!(hosts.client.is_none());
        assert_eq!(hosts.title().as_deref(), Some("missing-host, not a saved host"));
        ctx.run_ui(egui::RawInput::default(), |ui| hosts.page(ui)).textures_delta.clear();
        assert!(hosts.on_remote(), "drawing the page doesn't switch to this PC by itself");
    }

    /// On Windows this PC is the Hub in the window: nothing connects, nothing is added to the title or the close.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn this_pc_alone_adds_nothing_to_the_title_or_the_close() {
        let ctx = egui::Context::default();
        let mut hosts = Hosts::start(Some(remote_host::THIS_PC), &ctx);
        assert!(!hosts.on_remote());
        assert!(hosts.client.is_none());
        assert_eq!(hosts.title(), None);
        assert!(!hosts.hold_close(&ctx));
        assert_eq!(hosts.button_label(), "Hosts: showing this PC");
    }

    /// On Linux this PC is the Hub service: the window shows it through its socket, never a host of its own.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_this_pc_is_the_hub_service_over_its_socket() {
        let ctx = egui::Context::default();
        let mut hosts = Hosts::start(Some(remote_host::THIS_PC), &ctx);
        assert!(!hosts.on_remote());
        let session = hosts.session().expect("this PC is a connection on Linux");
        assert_eq!(session.host, HostRef::LocalSocket);
        assert!(
            hosts.title().is_some_and(|title| title.starts_with("This PC, ")),
            "{:?}",
            hosts.title()
        );
        assert_eq!(hosts.button_label(), "Hosts: showing this PC");
        hosts.shut();
        assert!(hosts.client.is_none());
    }

    #[test]
    fn close_question_disables_save_when_only_raw_drafts_are_unsaved() {
        let ctx = egui::Context::default();
        let mut hosts = Hosts::this_pc();
        let saved = SavedHost::new("Box", "https://192.0.2.1:8443", "operator-key-fixture").expect("the OS seals the key");
        let (session, _commands) = Session::detached(HostRef::Saved(saved));
        let mut app = App::for_host(session);
        app.settings.draft_for_test();
        hosts.client = Some(Box::new(app));
        hosts.target = Target::Remote("Box".into());
        assert!(hosts.hold_close(&ctx));
        // Modal measures on frame 1 and lays out controls on frame 2.
        let _ = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
            hosts.close_question(ui.ctx());
        });
        let drawn = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| {
            hosts.close_question(ui.ctx());
        });
        assert!(
            drawn
                .nodes
                .iter()
                .any(|(_, name, disabled, _)| name.starts_with("Save, then close") && *disabled),
            "Save, then close must be disabled when raw/game-data drafts cannot be saved from close modal: {:?}",
            drawn.nodes.iter().map(|(_, n, d, _)| (n, d)).collect::<Vec<_>>()
        );
    }
}
