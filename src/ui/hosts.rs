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
use crate::host_client;
use crate::remote_host::{self, choose_target, lock, Command, Conn, HostList, HostRef, Outcome, SaveState, SavedHost, Session, Target};

/// How long closing waits for a save it asked for.
const SAVE_BEFORE_CLOSE: Duration = Duration::from_secs(10);
/// How long a confirmed close lets the local close checks run without asking about the remote host again.
const CLOSE_CONFIRMED_FOR: Duration = Duration::from_secs(5);
/// How long the app waits on exit for the worker to finish what it was asked, such as a discard.
const WORKER_EXIT: Duration = Duration::from_secs(2);

/// An address as the other PC shows it, with the port both systems start with.
const EXAMPLE_ADDRESS: &str = "https://192.168.1.20:8766";

#[derive(Default)]
struct AddForm {
    /// The other PC runs Linux, which only changes the steps shown.
    linux: bool,
    name: String,
    address: String,
    key: String,
    error: Option<String>,
}

/// The box a problem is about, in the order they are drawn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Entry {
    Name,
    Address,
    Key,
}

impl AddForm {
    fn host(&self, list: &HostList) -> Result<SavedHost, (Entry, String)> {
        let (name, address, key) = (self.name.trim(), self.address.trim(), self.key.trim());
        if name.is_empty() {
            return Err((Entry::Name, "Give this host a name.".into()));
        }
        if name.eq_ignore_ascii_case(remote_host::THIS_PC) || name.eq_ignore_ascii_case(remote_host::THIS_PC_NAME) {
            return Err((Entry::Name, "Give this host a name other than This PC.".into()));
        }
        if list.find(name).is_some() {
            return Err((Entry::Name, "That name is already saved. Choose another name.".into()));
        }
        if address.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://")) {
            let why = "The other PC must allow network access first, which gives an https:// address.";
            return Err((Entry::Address, why.into()));
        }
        // Use the connection's own parser. It makes no connection until a request is sent.
        let client = Some(address)
            .filter(|address| address.starts_with("https://"))
            .and_then(|address| host_client::Client::new(address, None).ok())
            .ok_or_else(|| {
                let why = format!(
                    "Use https:// and a port, as in {}. Put brackets around an IPv6 address.",
                    EXAMPLE_ADDRESS
                );
                (Entry::Address, why)
            })?;
        if client.with_token(key).is_err() {
            return Err((Entry::Key, "Paste the access key from the other PC.".into()));
        }
        SavedHost::new(name, address, key).ok_or_else(|| {
            (
                Entry::Key,
                "This account couldn't protect the key, so the host wasn't saved.".into(),
            )
        })
    }
}

/// A connection fingerprint as both PCs show it: one run of text, always broken at the same place.
pub(super) fn fingerprint_text(fingerprint: &str) -> RichText {
    let (first, second) = fingerprint.split_at_checked(32).unwrap_or((fingerprint, ""));
    RichText::new(format!("{first}\n{second}").trim_end().to_owned()).monospace()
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
                    text: format!("{host}: {}", view.machine.conn.words(now)),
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
        if let Some(mut old) = self.client.take() {
            if previous == target {
                self.client = Some(old);
            } else {
                old.end_unlock();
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
        let mut state = view.machine.conn.short().to_owned();
        state[..1].make_ascii_lowercase();
        let name = session.host.name();
        // It says which system it has once it has answered.
        Some(match view.os.as_str() {
            "" => format!("{name}, {state}"),
            os => format!("{name}, {} host, {state}", os_name(os)),
        })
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

    /// Forgets the fingerprint accepted for `host`, unless another saved host is at the same address.
    fn forget(&self, host: &SavedHost) -> Result<(), String> {
        let others = self.list.hosts.iter().filter(|other| other.name != host.name);
        let others: Vec<&str> = others.map(|other| other.address.as_str()).collect();
        self.forget_address(host, &others)
    }

    fn forget_address(&self, host: &SavedHost, others: &[&str]) -> Result<(), String> {
        host_client::forget(&self.dir, &host.address, others).map_err(|error| {
            crate::engine::write_app_log("app", &format!("{}: {}", host.name, error.body["message"]));
            "The fingerprint saved for its address couldn't be removed from this PC. Close other programs using the Hub's folder and try again."
                .into()
        })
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
        let mut add = None;
        let connected: Vec<Target> = self.others.iter().map(|(target, _)| target.clone()).collect();
        let mut focus = None;
        let shown = modal(ctx, "remote-hosts", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(300.0, 560.0));
            let close = closable_title(ui, "Hosts");
            ui.label(RichText::new("Switching hosts keeps your servers running.").color(MUTED));
            if let Some(why) = &self.list_error {
                banner(ui, BAD, why, None);
            }
            ui.add_space(6.0);
            // The list gives way, so the form below it stays on screen with many saved hosts.
            egui::ScrollArea::vertical()
                .id_salt("saved-hosts")
                .auto_shrink([false, true])
                .max_height((ctx.content_rect().height() - 520.0).clamp(96.0, 260.0))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let about = remote_host::this_pc_about();
                    let rows = std::iter::once((Target::ThisPc, remote_host::THIS_PC_NAME, about)).chain(
                        self.list
                            .hosts
                            .iter()
                            .map(|host| (Target::Remote(host.name.clone()), host.name.as_str(), host.address.as_str())),
                    );
                    for (target, name, about) in rows {
                        let away = connected.contains(&target);
                        let controls = if away { 262.0 } else { 162.0 };
                        ui.push_id(("host-row", name), |ui| {
                            option_row(ui, name, &[(MUTED, about)], controls, |ui| {
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    if self.target == target {
                                        pill(ui, "Current", GOOD);
                                    } else if ui.add(styled("Show", Look::Plain)).clicked() {
                                        pick = Some(target.clone());
                                    }
                                    if away && ui.add(styled("Disconnect", Look::Plain)).clicked() {
                                        disconnect = Some(target.clone());
                                    }
                                    let saved = target != Target::ThisPc && self.list_error.is_none();
                                    if saved && remove_button(ui, ("remote-host", name)) {
                                        remove = Some(name.to_owned());
                                    }
                                });
                            });
                        });
                    }
                });
            ui.add_space(10.0);
            if self.list_error.is_some() {
                return button_row(ui, &[("Close", Look::Plain)])[0].clicked() || close;
            }
            card_title(ui, "Add a host");
            ui.horizontal(|ui| {
                ui.label("The other PC runs");
                let mut system = usize::from(self.form.linux);
                named_tabs(
                    ui,
                    &mut system,
                    &["Windows", "Linux"],
                    &[icon::HOSTS, icon::CONSOLE],
                    &["Host runs Windows", "Host runs Linux"],
                );
                self.form.linux = system == 1;
            });
            let mut boxes = [egui::Id::NULL; 3];
            let mut entered = false;
            let in_view = |entry: egui::Response| {
                if entry.gained_focus() {
                    entry.scroll_to_me(None);
                }
                entry.id
            };
            // On a short window the steps and boxes scroll, so what's wrong and the buttons stay on screen.
            let used = ui.cursor().top() - ui.min_rect().top();
            let below = if self.form.error.is_some() { 150.0 } else { 98.0 };
            egui::ScrollArea::vertical()
                .id_salt("add-host")
                .auto_shrink([false, true])
                .max_height((ctx.content_rect().height() - used - below).max(120.0))
                .show(ui, |ui| {
                    // Fit the pairing diagram beside the steps, without moving the key field or the action buttons on
                    // short displays.
                    let top = ui.cursor().min;
                    let room = self.list.hosts.is_empty()
                        && self.form.error.is_none()
                        && ui.available_width() >= 520.0
                        && ctx.content_rect().height() >= 700.0;
                    let steps = ui
                        .vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            if self.form.linux {
                                ui.label("1. On that PC, run this and copy the key it prints:");
                                let command = host_client::key_command();
                                ui.monospace(&command);
                                if icon_button(ui, icon::COPY, "Copy command", Look::Plain).clicked() {
                                    ui.ctx().copy_text(command);
                                }
                                ui.label(format!(
                                    "2. The key works for {} days. Make a new one the same way.",
                                    host_client::KEY_DAYS
                                ));
                            } else {
                                if room {
                                    ui.set_max_width(ui.available_width() - 80.0);
                                }
                                ui.label("1. On that PC, open App settings, then Web page.");
                                ui.label(format!(
                                    "2. Set a password of at least {} characters. Turn on the web page and Let other devices on my network connect.",
                                    crate::web::MIN_LAN_PASSWORD
                                ));
                                ui.label("3. Under Access keys, make a key with Control access and copy it.");
                                ui.label("4. In App settings, CLI and MCP, set each server to Control.");
                            }
                        })
                        .response
                        .rect;
                    let rect = egui::Rect::from_min_size(top + egui::vec2(ui.available_width() - 72.0, 0.0), egui::Vec2::splat(72.0));
                    if room && steps.right() + 8.0 <= rect.left() && rect.bottom() <= ui.cursor().top() {
                        if let Some(id) = Art::RemoteHost.texture(ctx) {
                            super::illustrations::paint(ui, rect, id);
                        }
                    }
                    form(ui, "add-remote-host", |ui| {
                        field(ui, "Name", "", |ui| {
                            boxes[Entry::Name as usize] = in_view(spoken(wide_text(ui, &mut self.form.name), "Name"));
                        });
                        field(ui, "Address", "", |ui| {
                            ui.vertical(|ui| {
                                let address = ui.add(
                                    egui::TextEdit::singleline(&mut self.form.address)
                                        .desired_width(ui.available_width().min(420.0))
                                        .hint_text(EXAMPLE_ADDRESS),
                                );
                                boxes[Entry::Address as usize] = in_view(spoken(address, "Address"));
                                if !self.form.linux {
                                    ui.label(RichText::new("That PC shows its address on the same page.").color(MUTED));
                                }
                            });
                        });
                        field(ui, "Access key", "", |ui| {
                            let key = password_hinted(ui, &mut self.form.key, "", "Access key");
                            entered = key.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            boxes[Entry::Key as usize] = in_view(key);
                        });
                    });
                    ui.label(
                        RichText::new(
                            "The key is stored encrypted on this PC. Next you compare a fingerprint, and the key is sent only after that.",
                        )
                        .color(MUTED),
                    );
                });
            if let Some(why) = &self.form.error {
                ui.label(RichText::new(why).color(BAD));
            }
            let buttons = button_row(ui, &[("Close", Look::Plain), ("Add and connect", Look::Primary)]);
            if buttons[1].clicked() || entered {
                match self.form.host(&self.list) {
                    Ok(host) => add = Some(host),
                    Err((entry, why)) => {
                        self.form.error = Some(why);
                        focus = Some(boxes[entry as usize]);
                    }
                }
            }
            buttons[0].clicked() || close
        });
        if let Some(entry) = focus {
            ctx.memory_mut(|memory| memory.request_focus(entry));
        }
        if let Some(host) = add {
            // A key left by an earlier host at this address would refuse the new one before it could be compared,
            // even while another name still has the address: that one compares again too.
            match self.forget_address(&host, &[]) {
                Ok(()) => {
                    pick = Some(Target::Remote(host.name.clone()));
                    self.list.hosts.push(host);
                    self.form = AddForm::default();
                }
                Err(why) => self.form.error = Some(format!("The host wasn't added. {why}")),
            }
        }
        if let Some(target) = disconnect {
            self.disconnect(&target);
        }
        if let Some(name) = remove.filter(|name| self.disconnect(&Target::Remote(name.clone()))) {
            let current = self.target == Target::Remote(name.clone());
            let forgotten = self.list.find(&name).cloned().map_or(Ok(()), |host| self.forget(&host));
            if let Err(why) = forgotten {
                self.form.error = Some(format!("{name} is still in the list. {why}"));
                if current {
                    self.show(Target::Remote(name), false);
                }
            } else {
                self.list.hosts.retain(|host| host.name != name);
                if current {
                    pick = Some(Target::ThisPc);
                } else {
                    self.save_list();
                }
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
        for address in ["https://", "https://host", "https://host:0", "https://host:8443/path"] {
            let form = AddForm {
                name: "Box".into(),
                address: address.into(),
                key: "operator-key-fixture".into(),
                ..Default::default()
            };
            let (entry, why) = form.host(&HostList::default()).unwrap_err();
            assert!(entry == Entry::Address && why.contains(EXAMPLE_ADDRESS), "{address}: {why}");
        }
    }

    #[test]
    fn each_problem_with_a_new_host_names_its_box() {
        let mut list = HostList::default();
        list.hosts
            .push(SavedHost::new("Attic", "https://192.0.2.1:8766", "access-key-fixture").expect("the OS seals the key"));
        let try_host = |name: &str, address: &str, key: &str| {
            let form = AddForm {
                name: name.into(),
                address: address.into(),
                key: key.into(),
                ..Default::default()
            };
            form.host(&list).map(|host| host.address)
        };
        let good = "https://192.0.2.2:8766";
        for (name, address, key, entry, words) in [
            ("", good, "key", Entry::Name, "Give this host a name."),
            ("this pc", good, "key", Entry::Name, "a name other than This PC"),
            ("Attic", good, "key", Entry::Name, "already saved"),
            (
                "Box",
                "http://192.0.2.2:8766",
                "key",
                Entry::Address,
                "must allow network access first",
            ),
            ("Box", "192.0.2.2:8766", "key", Entry::Address, EXAMPLE_ADDRESS),
            ("Box", "https://2001:db8::1:8766", "key", Entry::Address, "brackets"),
            ("Box", good, " ", Entry::Key, "Paste the access key"),
        ] {
            let (at, why) = try_host(name, address, key).unwrap_err();
            assert!(at == entry && why.contains(words), "{name} {address}: {why}");
        }
        for address in [
            good,
            "https://[2001:db8::1]:8766",
            "https://localhost:8766",
            "https://127.0.0.1:8766",
        ] {
            assert_eq!(try_host("Box", address, "access-key-fixture").as_deref(), Ok(address));
        }
    }

    #[test]
    fn removing_a_host_forgets_its_fingerprint_and_so_does_adding_it_again() {
        let dir = crate::paths::TestDir::new("hub-forget-host");
        let mut hosts = Hosts::this_pc();
        hosts.dir = dir.to_path_buf();
        let saved = |name: &str| SavedHost::new(name, "https://192.0.2.1:8766", "access-key-fixture").expect("the OS seals the key");
        let pins = dir.join("host-pins");
        let left = || std::fs::read_dir(&pins).map_or(0, Iterator::count);
        let remember = || {
            let client = host_client::Client::new("https://192.0.2.1:8766", None).unwrap().with_pin_dir(&dir);
            client.save_pin_for_test();
        };
        let other = SavedHost::new("Other", "https://192.0.2.9:8766", "access-key-fixture").unwrap();
        host_client::Client::new(&other.address, None)
            .unwrap()
            .with_pin_dir(&dir)
            .save_pin_for_test();
        remember();
        assert_eq!(left(), 4);
        // The same address under a second name still needs it.
        hosts.list.hosts = vec![saved("Box"), saved("Box again"), other];
        hosts.forget(&saved("Box")).unwrap();
        assert_eq!(left(), 4);
        hosts.list.hosts.remove(1);
        hosts.forget(&saved("Box")).unwrap();
        assert_eq!(left(), 2, "only the other host's files are left");
        // Nothing saved is nothing to forget.
        hosts.forget(&saved("Box")).unwrap();
        // One left behind by an earlier version is forgotten when the host is added again.
        hosts.list.hosts.remove(0);
        remember();
        hosts.forget(&saved("Box")).unwrap();
        assert_eq!(left(), 2);
    }

    #[test]
    fn the_windows_steps_end_with_opening_the_servers_to_the_other_pc() {
        let ctx = egui::Context::default();
        let mut hosts = Hosts::this_pc();
        hosts.open_window();
        let mut draw = |ui: &mut Ui| hosts.windows(ui.ctx());
        crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut draw);
        let text = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut draw).text;
        assert!(text.contains("2. Set a password of at least 12 characters."), "{text}");
        assert!(
            text.contains("4. In App settings, CLI and MCP, set each server to Control."),
            "{text}"
        );
    }

    #[test]
    fn a_changed_host_can_be_added_again_while_another_name_has_its_address() {
        let dir = crate::paths::TestDir::new("hub-host-two-names");
        let ctx = egui::Context::default();
        let mut hosts = Hosts::this_pc();
        hosts.dir = dir.to_path_buf();
        let address = "https://192.0.2.1:8766";
        hosts.list.hosts = vec![SavedHost::new("Old name", address, "access-key-fixture").expect("the OS seals the key")];
        host_client::Client::new(address, None)
            .unwrap()
            .with_pin_dir(&dir)
            .save_pin_for_test();
        hosts.open_window();
        (hosts.form.name, hosts.form.address, hosts.form.key) = ("Box".into(), address.into(), "access-key-fixture".into());
        let mut draw = |ui: &mut Ui| hosts.windows(ui.ctx());
        crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, Vec::new(), &mut draw);
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Add and connect", &mut draw);
        assert_eq!(hosts.list.hosts.len(), 2, "{:?}", hosts.form.error);
        let left = std::fs::read_dir(dir.join("host-pins")).map_or(0, Iterator::count);
        assert_eq!(left, 0, "the next connection compares the fingerprint, whichever name makes it");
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
        assert_eq!(hosts.title().as_deref(), Some("Box, live"), "no system until it says which");
        let shown: Vec<String> = hosts.marks().into_iter().filter(|m| m.on_screen).map(|m| m.text).collect();
        assert_eq!(shown, ["Box: The Island stops in 2:05"]);

        // Another host is shown: Box stays connected behind it, and its countdown and problems are still marked. What was
        // unlocked there is locked again, so a save made when this app closes passes no lock.
        hosts.client.as_mut().unwrap().unlocked = Some("one".into());
        lock(&view).unlocked = Some("one".into());
        hosts.show(Target::Remote("Den".into()), false);
        assert!(hosts.others[0].1.unlocked.is_none() && lock(&view).unlocked.is_none());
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
                .any(|m| m.problem && !m.on_screen && m.text == "Box: Key not accepted"),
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

    /// The window of the second PC in `a_second_pc_pairs_with_a_windows_host_and_manages_it`.
    #[cfg(windows)]
    struct SecondPc {
        ctx: egui::Context,
        app: App,
    }

    #[cfg(windows)]
    impl SecondPc {
        fn draw(&mut self) -> crate::ui::tests::Drawn {
            let Self { ctx, app } = self;
            crate::ui::tests::draw_headless(ctx, crate::ui::tests::TALL, Vec::new(), &mut |ui| app.draw(ui))
        }

        fn click(&mut self, name: &str) {
            for _ in 0..4 {
                self.draw();
            }
            let Self { ctx, app } = self;
            crate::ui::tests::click_named(ctx, crate::ui::tests::TALL, name, &mut |ui| app.draw(ui));
        }

        fn view(&self) -> std::sync::MutexGuard<'_, crate::remote_host::View> {
            lock(&self.app.hosts.session().expect("connected").view)
        }

        /// Draws until the host's answers bring the screen where `done` wants it.
        fn until(&mut self, what: &str, done: impl Fn(&crate::remote_host::View) -> bool) {
            let end = Instant::now() + Duration::from_secs(30);
            loop {
                let view = self.view();
                if done(&view) {
                    return;
                }
                assert!(Instant::now() < end, "waiting for {what}: {:?}", view.machine);
                drop(view);
                std::thread::sleep(Duration::from_millis(20));
                self.draw();
            }
        }

        /// Types the host into the window and accepts its fingerprint after comparing it with the one it shows.
        fn pair(&mut self, address: &str, key: &str) {
            self.app.hosts.open_window();
            let form = &mut self.app.hosts.form;
            (form.name, form.address, form.key) = ("Box".into(), address.to_owned(), key.to_owned());
            self.click("Add and connect");
            self.until("the fingerprint", |view| matches!(view.machine.conn, Conn::NeedsTrust { .. }));
            let shown = crate::tls::connection_fingerprint().expect("the host shows one");
            assert_eq!(
                self.view().machine.conn,
                Conn::NeedsTrust {
                    fingerprint: shown.clone()
                }
            );
            assert!(self.view().servers.is_empty(), "nothing was asked yet");
            let drawn = self.draw();
            assert!(drawn.text.replace(['\n', ' '], "").contains(&shown), "{}", drawn.text);
            self.click("It matches, connect");
            self.until("the server's settings", |view| {
                view.machine.conn.is_live() && !view.settings.is_empty()
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_second_pc_pairs_with_a_windows_host_and_manages_it() {
        use crate::ui::{Page, View};
        // A host has its folder to itself, so another run of this test in the same one waits here.
        let folder = crate::config::Config::folder();
        std::fs::create_dir_all(&folder).unwrap();
        let alone = std::fs::File::create(folder.join("second-pc-test.lock")).unwrap();
        alone.lock().unwrap();
        // The certificate stays there between runs and names each address asked for so far.
        let new_address = || {
            let id = crate::secure::to_hex(&crate::secure::random_bytes(4));
            let address = format!("2001:db8::{}:{}", &id[..4], &id[4..]);
            assert!(crate::tls::want_address(address.parse().unwrap()));
        };
        // Another run may have replaced it since this one read it.
        new_address();
        let _ = crate::tls::identity().unwrap();
        let key = crate::config::random_password();
        let config = crate::config::Config {
            servers: vec![crate::config::Server {
                name: "The Island".into(),
                endpoint: "island".into(),
                extra_args: "-kept".into(),
                ..Default::default()
            }],
            web_enabled: true,
            web_lan: true,
            web_password: crate::config::random_password(),
            api_keys: vec![crate::config::ApiKey {
                description: "Second PC".into(),
                key: key.clone(),
                created: 1,
                last_used: 0,
                access: crate::config::CONTROL,
                kept: String::new(),
            }],
            no_save: true,
            ..Default::default()
        };
        let engine = crate::engine::Engine::new(config, false);
        let address = format!("https://{}", crate::web::serve_on_loopback(engine.clone()));

        let dir = crate::paths::TestDir::new("hub-second-pc");
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        app.wizard = None;
        app.hosts.dir = dir.to_path_buf();
        app.hosts.wake = Some(Arc::new(|| {}));
        let mut pc = SecondPc { ctx, app };
        pc.pair(&address, &key);

        // An ordinary setting goes through, and one the host keeps to itself is refused before it is tried.
        let island = pc.view().servers[0].id.clone();
        assert!(pc.view().refuses("serverApiInstall"));
        assert!(pc.view().has_operation("start"));
        // The settings reach the screens with the next frame, and would replace an edit made before it.
        pc.draw();
        pc.app.hosts.client_app().unwrap().edit(0, |server| {
            server.max_players = 33;
            server.extra_args = "-changed-from-afar".into();
            true
        });
        assert!(
            pc.view().draft(&island, "launch_and_map", "extra_args").is_none(),
            "nothing to save"
        );
        let save = pc.view().save_command(&island, None);
        pc.app.hosts.session().unwrap().send(save);
        pc.until("the save", |view| view.drafts.is_empty());
        {
            let config = engine.config();
            assert_eq!(
                (config.servers[0].max_players, config.servers[0].extra_args.as_str()),
                (33, "-kept")
            );
        }
        let client = pc.app.hosts.client_app().unwrap();
        client.view = View::Server(0);
        client.page = Page::Launch;
        for _ in 0..4 {
            pc.draw();
        }
        let page = pc.draw();
        let rule = page
            .nodes
            .iter()
            .find(|(_, name, ..)| name == "Add a Windows Firewall rule on start")
            .expect("the switch is there");
        assert!(rule.2, "greyed: {rule:?}");

        // A new server is hidden from this key. Its page says so, and works once the owner gives it Control.
        pc.app.hosts.client_app().unwrap().page = Page::GameSettings;
        let page = pc.draw();
        assert!(
            page.text.contains("set it to Control in App settings, CLI and MCP"),
            "{}",
            page.text
        );
        assert!(!page.text.contains("not found"), "{}", page.text);
        engine.config().servers[0].tool_access = crate::config::CONTROL;
        pc.app.hosts.session().unwrap().send(Command::Retry);
        let files = format!("ini:{island}");
        pc.until("the server's new access", |view| view.access_refusal("iniRead", &island).is_none());
        pc.until("its settings files", |view| view.reads.contains_key(&files));
        let read = pc.view().reads[&files].result.clone();
        let answer = "This server has no install folder set yet";
        assert_eq!(read, Err(answer.into()), "the host looks for its files now");
        assert!(!pc.draw().text.contains("set it to Control"));

        // A new certificate for a new address keeps the key, so the second PC goes on without being asked.
        let before = crate::tls::fingerprint();
        new_address();
        pc.app.hosts.session().unwrap().send(Command::Retry);
        let renewed = Instant::now();
        pc.until("an answer over the new certificate", |view| {
            view.machine.last_ok.is_some_and(|at| at > renewed) && crate::tls::fingerprint() != before
        });
        assert!(pc.view().machine.conn.is_live());
        assert!(pc.app.hosts.disconnect(&Target::Remote("Box".into())));
        pc.app.hosts.show(Target::Remote("Box".into()), false);
        pc.until("the host again", |view| view.machine.conn.is_live() || view.machine.conn.ended());
        assert!(pc.view().machine.conn.is_live(), "{:?}", pc.view().machine);

        // Removing it forgets the fingerprint, so adding it again compares again.
        pc.app.hosts.open_window();
        pc.click("Remove");
        pc.click("Remove it");
        assert!(pc.app.hosts.list.hosts.is_empty() && !pc.app.hosts.on_remote());
        assert_eq!(std::fs::read_dir(dir.join("host-pins")).unwrap().count(), 0);
        pc.pair(&address, &key);
        pc.app.hosts.shut();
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
