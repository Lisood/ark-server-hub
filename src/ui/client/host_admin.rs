//! What a host's screens ask of the host beside its profiles: its folders (the in-app folder browser every host
//! path picker opens), its facts for the Launch page, its smart checks and their fixes, ArkAPI, its
//! app-wide settings as drafts, and imports. Every request goes through the host's connection worker.

use serde_json::{json, Map, Value};

use super::*;
use crate::host::api::app_settings::{self as host_app, mirror as app_mirror};
use crate::remote_host::APP_SETTINGS;
use crate::ui::title_bar::{link_button, spoken_action};
use crate::ui::wizard;

mod install;

/// How long the host may take to answer a fix before the window stops waiting for it.
const FIX_WAIT: Duration = Duration::from_secs(15);

/// This window's state for these requests, per host.
#[derive(Default)]
pub(in crate::ui) struct AdminState {
    /// The view's generation the app-wide settings were last put on the screens' copy from.
    app_seen: u64,
    /// Compare edits with the values drawn, even if a refresh arrives before the frame ends.
    app_shown: Option<Value>,
    /// When the app-wide settings were last asked for.
    app_asked: Option<Instant>,
    fix: Option<PendingFix>,
    plan: Option<AdminPlan>,
    import: Option<ImportDialog>,
    install: Option<install::HostInstall>,
    browser: Option<Browser>,
    /// What to copy into a server from a host folder, on the Overview's Manage card.
    files_from: String,
    copy_worlds: bool,
    asked: u64,
}

#[cfg(test)]
impl AdminState {
    pub(super) fn fix_for_test(&mut self, key: &str, profile: &str, server: &str) {
        self.fix = Some(PendingFix {
            key: key.to_owned(),
            profile: profile.to_owned(),
            server: server.to_owned(),
            check: "check".to_owned(),
            text: "Open link".to_owned(),
            asked: Instant::now(),
            minutes: 0,
            warning: None,
            stage: FixStage::Sent,
        });
    }
}

/// Where the quiet link `later` of a check can be used, as `on_host` says, and what happens where no window has it.
fn answered_there(on_host: &str, later: &str) -> String {
    if later == checks::Later::KeepWorld.label() {
        format!("{on_host} If it has no window, the older backups go after 30 days.")
    } else {
        on_host.into()
    }
}

/// The page of this app a host's check points at, for the server `id`.
fn open_page(kind: &str, id: &str) -> Option<checks::Fix> {
    let id = id.to_owned();
    Some(match kind {
        "open_log" => checks::Fix::OpenLog(id, None),
        "open_backups" => checks::Fix::OpenBackups(id),
        "open_backup_options" => checks::Fix::OpenBackupOptions(id),
        "open_mods" => checks::Fix::OpenMods(id),
        "open_waiting" => checks::Fix::OpenWaiting(id),
        "open_alerts" => checks::Fix::OpenAlerts(id),
        "open_remote_copies" => checks::Fix::OpenRemoteCopies,
        _ => return None,
    })
}

/// A fix sent to the host, waiting for its answer or for the person to confirm what the host asked.
struct PendingFix {
    key: String,
    profile: String,
    server: String,
    check: String,
    text: String,
    asked: Instant,
    minutes: u32,
    /// What the host wants said before the person confirms.
    warning: Option<String>,
    stage: FixStage,
}

enum FixStage {
    Sent,
    Restart { update: bool },
    Group { servers: Vec<String>, update: bool },
}

/// A destructive request the host previews first: ArkAPI's removal, an import, files copied in.
struct AdminPlan {
    key: String,
    operation: &'static str,
    profile: Option<String>,
    label: String,
    verb: String,
    execute: String,
    asked: Instant,
}

/// Says that a host takes who can join with a new server.
const CREATE_PLATFORMS: &str = "profileCreatePlatforms";

/// The question for adding servers that are already on the host.
struct ImportDialog {
    /// 0 an install folder, 1 ArkASM's settings file, 2 ASADedicatedManager's folder, 3 a new server.
    kind: usize,
    folder: String,
    name: String,
    servers: bool,
    /// The map of a new server.
    map: String,
    /// Whether players on every platform can join a new server, or on Steam only.
    every_platform: bool,
}

/// The host's folder browser: the folder listed, or the starting points when empty, and what is typed.
struct Browser {
    picker: egui::Id,
    path: String,
    typed: String,
}

/// What the Launch page shows of the machine the servers run on.
#[derive(Clone, Default)]
pub(in crate::ui) struct HostFacts {
    pub(in crate::ui) read: bool,
    pub(in crate::ui) name: String,
    pub(in crate::ui) addresses: Vec<String>,
    pub(in crate::ui) public: Option<String>,
    pub(in crate::ui) cores: Vec<u32>,
}

fn request_id() -> String {
    crate::secure::to_hex(&crate::secure::random_bytes(16))
}

/// A query value, percent-encoded.
fn query(text: &str) -> String {
    segment(text)
}

fn fetched(link: &ClientLink, key: &str) -> Option<remote_host::Fetched> {
    lock(&link.session.view).reads.get(key).cloned()
}

/// The lines a host's preview names: the servers an import would add with their folders and ports, and what is
/// left out, or the server it acts on.
fn admin_plan_lines(targets: &Value) -> Vec<String> {
    let Some(profiles) = targets["profiles"].as_array() else {
        return plan_lines(targets);
    };
    let mut lines: Vec<String> = profiles
        .iter()
        .map(|p| {
            let name = p["name"].as_str().unwrap_or("A server");
            match (p["folder"].as_str(), p["port"].as_u64(), p["rconPort"].as_u64()) {
                (Some(folder), Some(port), Some(rcon)) => format!("{name}, in {folder}, game port {port}, console port {rcon}"),
                (Some(folder), ..) => format!("{name}, in {folder}"),
                _ => name.to_owned(),
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push("No servers to add".into());
    }
    if let Some(settings) = targets["settings"].as_str() {
        lines.push(format!("Settings taken: {settings}"));
    }
    for path in targets["unmapped"].as_array().map(Vec::as_slice).unwrap_or_default() {
        lines.push(format!("Left out until mapped on the host: {}", path.as_str().unwrap_or_default()));
    }
    lines
}

impl ClientLink {
    /// App settings and the server automation pages share a single refresh interval per host.
    fn request_app_settings(&mut self) -> Result<(), String> {
        if let Some(reason) = self.refusal("appSettings") {
            return Err(reason);
        }
        if self.admin.app_asked.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
            let mut view = lock(&self.session.view);
            if view.app_refresh_pending {
                return Ok(());
            }
            view.app_refresh_pending = true;
            drop(view);
            self.admin.app_asked = Some(Instant::now());
            self.session.send(Command::Load(APP_SETTINGS.into()));
        }
        Ok(())
    }

    fn retry_app_settings(&mut self) {
        lock(&self.session.view).app_load_error = None;
        self.admin.app_asked = None;
        let _ = self.request_app_settings();
    }
}

impl App {
    fn admin(&mut self) -> Option<&mut AdminState> {
        self.client.as_mut().map(|link| &mut link.admin)
    }

    /// Everything here that answers outside a page, each frame: the folder browser, a fix waiting on the host or
    /// on the person, a preview to confirm and the import question.
    pub(super) fn client_admin_frame(&mut self, ctx: &egui::Context) {
        if self.client.is_none() {
            return;
        }
        self.client_import_dialog(ctx);
        self.client_install_frame(ctx);
        self.client_fix_frame(ctx);
        self.client_admin_plan_frame(ctx);
        self.client_folder_browser(ctx);
    }

    // -----------------------------------------------------------------------------------------------------------
    // Folders

    /// The app's own browser of the host's folders, opened by any folder picker on a host's screens. It lists
    /// through the host, says when the host can't read or write a folder, and takes a typed path too.
    fn client_folder_browser(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(picker) = host_browse_open(ctx) else {
            link.admin.browser = None;
            return;
        };
        let host = link.host_name();
        let browser = link.admin.browser.get_or_insert_with(|| Browser {
            picker,
            path: String::new(),
            typed: String::new(),
        });
        if browser.picker != picker {
            *browser = Browser {
                picker,
                path: String::new(),
                typed: String::new(),
            };
        }
        let path = browser.path.clone();
        let key = format!("folders:{path}");
        let route = if path.is_empty() {
            "/api/host/1/folders".to_owned()
        } else {
            format!("/api/host/1/folders?path={}", query(&path))
        };
        link.read_now_and_then(key.clone(), "folders", route);
        let refusal = link.refusal("folders");
        let listing = fetched(link, &key);
        let mut go_to = None;
        let mut chosen = None;
        let mut close = false;
        let browser = link.admin.browser.as_mut().expect("made above");
        let answer = modal(ctx, "host-folders", |ui| {
            ui.set_width(560.0);
            close |= closable_title(ui, format!("Choose a folder on {host}"));
            if let Some(why) = &refusal {
                ui.label(RichText::new(why).color(WARN));
            }
            ui.horizontal(|ui| {
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut browser.typed)
                        .desired_width(380.0)
                        .hint_text(format!("A folder as {host} sees it")),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button("Go").clicked() || enter) && !browser.typed.trim().is_empty() {
                    go_to = Some(browser.typed.trim().to_owned());
                }
            });
            match listing.as_ref().map(|f| &f.result) {
                None if refusal.is_some() => {}
                None => busy_line(ui, format!("Asking {host} for its folders")),
                Some(Err(why)) => {
                    ui.label(RichText::new(format!("{host} didn't list that folder: {why}")).color(BAD));
                    if !path.is_empty() && ui.button("Back to the start").clicked() {
                        go_to = Some(String::new());
                    }
                }
                Some(Ok(body)) if path.is_empty() => {
                    for (title, list) in [("Folders the Hub uses", &body["places"]), ("Whole disks", &body["roots"])] {
                        let items = list.as_array().map(Vec::as_slice).unwrap_or_default();
                        if items.is_empty() {
                            continue;
                        }
                        ui.label(RichText::new(title).strong());
                        for item in items {
                            let (name, at) = (item["name"].as_str().unwrap_or_default(), item["path"].as_str().unwrap_or_default());
                            let shown = if name == at { name.to_owned() } else { format!("{name}: {at}") };
                            if ui.add(egui::Button::new(shown).frame(false)).clicked() {
                                go_to = Some(at.to_owned());
                            }
                        }
                    }
                }
                Some(Ok(body)) => {
                    ui.horizontal_wrapped(|ui| {
                        let parent = body["parent"].as_str();
                        if ui.add_enabled(parent.is_some(), egui::Button::new("Up")).clicked() {
                            go_to = parent.map(str::to_owned);
                        }
                        if ui.button("Start").clicked() {
                            go_to = Some(String::new());
                        }
                        ui.label(RichText::new(body["path"].as_str().unwrap_or_default()).monospace());
                    });
                    if body["readable"] == false {
                        ui.label(RichText::new(format!("{host}'s Hub service can't read this folder.")).color(WARN));
                    } else if body["writable"] == false {
                        ui.label(RichText::new(format!("{host}'s Hub service can't write in this folder.")).color(WARN));
                    }
                    let folders = body["folders"].as_array().map(Vec::as_slice).unwrap_or_default();
                    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                        if folders.is_empty() {
                            ui.label(RichText::new("No folders in here.").color(MUTED));
                        }
                        for folder in folders {
                            let name = folder["name"].as_str().unwrap_or_default();
                            if ui.add(egui::Button::new(format!("{name}/")).frame(false)).clicked() {
                                go_to = folder["path"].as_str().map(str::to_owned);
                            }
                        }
                    });
                    if body["truncated"] == true {
                        ui.label(
                            RichText::new("Only the first folders are listed. Type the path to go further.")
                                .small()
                                .color(MUTED),
                        );
                    }
                }
            }
            ui.add_space(6.0);
            let here = listing
                .as_ref()
                .and_then(|f| f.result.as_ref().ok())
                .and_then(|body| body["path"].as_str())
                .filter(|_| !path.is_empty())
                .map(str::to_owned);
            let typed = browser.typed.trim().to_owned();
            ui.horizontal(|ui| {
                close |= ui.add(styled("Cancel", Look::Plain)).clicked();
                if let Some(here) = &here {
                    if ui.add(styled("Use this folder", Look::Primary)).clicked() {
                        chosen = Some(here.clone());
                    }
                }
                if !typed.is_empty()
                    && here.as_deref() != Some(typed.as_str())
                    && ui.add(styled("Use the typed folder", Look::Plain)).clicked()
                {
                    chosen = Some(typed.clone());
                }
            });
        });
        if let Some(to) = go_to {
            browser.typed.clone_from(&to);
            browser.path = to;
        }
        if chosen.is_some() || close || answer.should_close() {
            host_browse_answer(ctx, picker, chosen);
            link.admin.browser = None;
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Facts

    /// The host's facts for the Launch page: None on this PC's own Hub, where the page asks this PC; on a host's
    /// screens what the host said, empty until it answers.
    pub(in crate::ui) fn client_host_facts(&mut self, again: bool) -> Option<HostFacts> {
        let link = self.client.as_mut()?;
        let key = "facts".to_owned();
        if again {
            link.asked.remove(&key);
        }
        link.read_now_and_then(key.clone(), "hostFacts", "/api/host/1/facts".into());
        let mut facts = HostFacts {
            name: link.host_name(),
            ..HostFacts::default()
        };
        if let Some(Ok(body)) = fetched(link, &key).map(|f| f.result) {
            facts.read = true;
            facts.name = body["hostName"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or(&facts.name)
                .to_owned();
            facts.addresses = body["addresses"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|a| a.as_str().map(str::to_owned))
                .collect();
            facts.public = body["publicAddress"].as_str().map(str::to_owned);
            facts.cores = body["cpus"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|c| c.as_u64().and_then(|c| u32::try_from(c).ok()))
                .collect();
        }
        Some(facts)
    }

    /// The host's operating system as its capabilities name it, `linux` or `windows`.
    pub(in crate::ui) fn client_host_os(&self) -> Option<String> {
        self.client.as_ref().map(|link| lock(&link.session.view).os.clone())
    }

    // -----------------------------------------------------------------------------------------------------------
    // Checks

    /// The host's smart checks about the server at `index` and the app-wide ones, each with its fix.
    pub(in crate::ui) fn client_checks(&mut self, ui: &mut Ui, index: usize) {
        let Some(link) = self.client.as_mut() else { return };
        let Some((id, server)) = self
            .engine
            .config()
            .servers
            .get(index)
            .map(|s| (s.endpoint.clone(), s.name.clone()))
        else {
            return;
        };
        let host = link.host_name();
        let key = format!("checks:{id}");
        link.read_now_and_then(key.clone(), "checks", format!("/api/host/1/profiles/{}/checks", segment(&id)));
        let Some(Ok(body)) = fetched(link, &key).map(|f| f.result) else {
            return;
        };
        let checks = body["checks"].as_array().cloned().unwrap_or_default();
        if checks.is_empty() {
            return;
        }
        let on_host = format!("Do this on {host} itself.");
        let keeps = lock(&link.session.view).knows("backupKeepWorld");
        let mut fix = None;
        let mut open = None;
        let mut keep = false;
        card(ui, |ui| {
            card_title(ui, &format!("Checks on {host}"));
            for check in &checks {
                ui.horizontal_wrapped(|ui| {
                    let colour = if check["level"] == "problem" { BAD } else { WARN };
                    ui.label(RichText::new(check["text"].as_str().unwrap_or_default()).color(colour));
                    let page = open_page(check["fix"]["kind"].as_str().unwrap_or_default(), &id);
                    if let Some(label) = check["fix"]["label"].as_str() {
                        let why = match &page {
                            // What this app keeps for itself, such as remote copies, opens on the host only.
                            Some(page) => {
                                (page.endpoint().is_none() || matches!(page, checks::Fix::OpenWaiting(_))).then(|| on_host.clone())
                            }
                            None => link.fix_refusal(&check["fix"], &id),
                        };
                        let button = explained(ui.add_enabled(why.is_none(), styled(label, Look::Plain)), why.as_deref());
                        let button = if page.is_some() || check["fix"]["kind"] == "start" {
                            spoken(button, &spoken_action(label, &server))
                        } else {
                            button
                        };
                        if button.clicked() && page.is_some() {
                            open = page;
                        } else if button.clicked() {
                            fix = Some(check);
                        }
                    }
                    let also = open_page(check["also"]["kind"].as_str().unwrap_or_default(), &id);
                    if let Some((page, label)) = also.zip(check["also"]["label"].as_str()) {
                        if spoken(ui.add(styled(label, Look::Plain)), &spoken_action(label, &server)).clicked() {
                            open = Some(page);
                        }
                    }
                    if let Some(later) = check["later"].as_str() {
                        if keeps && later == checks::Later::KeepWorld.label() {
                            let why = link.refusal_for("backupKeepWorld", &id);
                            let choice = explained(link_button(ui, why.is_none(), later), why.as_deref())
                                .on_hover_text("Use the normal backup limits again");
                            keep |= spoken(choice, &format!("Keep the new world for {server}")).clicked();
                        } else {
                            let link = egui::Button::new(RichText::new(later).size(scale::SMALL)).frame(false);
                            explained(ui.add_enabled(false, link), Some(&answered_there(&on_host, later)));
                        }
                    }
                });
            }
        });
        if let Some(open) = open {
            self.open_place(&open);
        }
        if let Some(check) = fix {
            self.client_start_fix(&id, &server, check);
        }
        if keep {
            self.client_send(Some(index), pages::Built::keep_world(&id, &server));
        }
    }

    /// A fix this PC's screens would make, asked of the host instead: the host's own check with the same fix for
    /// that server, as the host lists it.
    pub(in crate::ui) fn client_apply_fix(&mut self, fix: &checks::Fix) {
        if self.open_place(fix) {
            return;
        }
        let Some(link) = self.client.as_ref() else { return };
        let host = link.host_name();
        let (kind, profile) = match fix {
            checks::Fix::Update(id) => ("update", Some(id.clone())),
            checks::Fix::Restart(id) => ("restart", Some(id.clone())),
            checks::Fix::Install(id) => ("install", Some(id.clone())),
            checks::Fix::NewPassword(id) => ("new_password", Some(id.clone())),
            checks::Fix::NewPorts(id) => ("new_ports", Some(id.clone())),
            checks::Fix::RestartNeeded(ids) => ("restart_needed", ids.first().cloned()),
            checks::Fix::SetupSteamCmd => ("setup_steamcmd", None),
            checks::Fix::GetRuntime => ("get_runtime", None),
            checks::Fix::Start(ids) => ("start", ids.first().cloned()),
            checks::Fix::UpdateAnyway(ids) => ("update_anyway", ids.first().cloned()),
            // Opened above.
            checks::Fix::OpenLog(..)
            | checks::Fix::OpenBackups(_)
            | checks::Fix::OpenBackupOptions(_)
            | checks::Fix::OpenRemoteCopies
            | checks::Fix::OpenMods(_)
            | checks::Fix::OpenWaiting(_)
            | checks::Fix::OpenAlerts(_) => return,
        };
        let profile = profile.or_else(|| match self.view {
            View::Server(i) => self.engine.config().servers.get(i).map(|s| s.endpoint.clone()),
            _ => None,
        });
        let found = profile.as_ref().and_then(|id| {
            let view = lock(&link.session.view);
            let listed = view.reads.get(&format!("checks:{id}"))?.result.as_ref().ok()?.clone();
            let check = listed["checks"].as_array()?.iter().find(|c| c["fix"]["kind"] == kind)?.clone();
            let server = view
                .servers
                .iter()
                .find(|s| s.id == *id)
                .map_or_else(|| id.clone(), |s| s.name.clone());
            Some((id.clone(), server, check))
        });
        match found {
            Some((id, server, check)) => self.client_start_fix(&id, &server, &check),
            None => {
                let kept = profile.and_then(|id| lock(&link.session.view).access_refusal("checks", &id));
                self.engine.toast_error(kept.map_or_else(
                    || format!("{host} doesn't list that check now, so nothing was sent. Its checks show on the server's Overview."),
                    str::to_owned,
                ));
            }
        }
    }

    fn client_start_fix(&mut self, profile: &str, server: &str, check: &Value) {
        let minutes = self.client_minutes;
        let Some(link) = self.client.as_mut() else { return };
        if let Some(why) = link.fix_refusal(&check["fix"], profile) {
            self.engine.toast_error(why);
            return;
        }
        let [check, text] = ["id", "text"].map(|field| check[field].as_str().unwrap_or_default());
        link.admin.asked += 1;
        let key = format!("fix:{}", link.admin.asked);
        lock(&link.session.view).reads.remove(&key);
        // The first try carries its own request id: the host may answer with a question rather than act.
        link.session.send(Command::Preview {
            key: key.clone(),
            operation: "applyCheckFix",
            path: fix_path(profile, check),
            body: json!({"requestId": request_id()}),
        });
        link.admin.fix = Some(PendingFix {
            key,
            profile: profile.to_owned(),
            server: server.to_owned(),
            check: check.to_owned(),
            text: text.to_owned(),
            asked: Instant::now(),
            minutes,
            warning: None,
            stage: FixStage::Sent,
        });
    }

    pub(super) fn client_fix_frame(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let host = link.host_name();
        let Some(fix) = link.admin.fix.as_mut() else { return };
        let label = format!("Fix \"{}\" on {host}", fix.text);
        match &fix.stage {
            FixStage::Sent => {
                let Some(answer) = lock(&link.session.view).reads.remove(&fix.key) else {
                    if fix.asked.elapsed() > FIX_WAIT {
                        link.admin.fix = None;
                        self.engine.toast_error(format!(
                            "{label}: {host} didn't answer. Look at its checks again before trying once more."
                        ));
                    } else {
                        ctx.request_repaint_after(no_faster(Duration::from_millis(250)));
                    }
                    return;
                };
                match answer.result {
                    Err(why) => {
                        link.admin.fix = None;
                        self.engine.toast_error(format!("{label}: not done: {why}"));
                    }
                    Ok(body) if body["confirmationRequired"] == "restart" => {
                        fix.warning = body["warning"].as_str().map(str::to_owned);
                        fix.stage = FixStage::Restart {
                            update: body["update"] == true,
                        };
                    }
                    Ok(body) if body["confirmationRequired"] == "group" => {
                        let names = {
                            let view = lock(&link.session.view);
                            body["profiles"]
                                .as_array()
                                .map(Vec::as_slice)
                                .unwrap_or_default()
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|id| {
                                    view.servers
                                        .iter()
                                        .find(|s| s.id == id)
                                        .map_or_else(|| id.to_owned(), |s| s.name.clone())
                                })
                                .collect()
                        };
                        fix.warning = body["warning"].as_str().map(str::to_owned);
                        fix.stage = FixStage::Group {
                            servers: names,
                            update: body["update"] == true,
                        };
                    }
                    Ok(body) => {
                        link.admin.fix = None;
                        if let Some(url) = body["link"].as_str() {
                            if url == crate::checks::RUNTIME_LINK {
                                ctx.open_url(egui::OpenUrl::new_tab(url));
                            } else {
                                self.engine
                                    .toast_error(format!("{label}: {host} returned an unsupported link, so it wasn't opened."));
                            }
                        } else {
                            self.engine.toast_only_with(
                                crate::notices::Tone::Good,
                                format!("{label}: accepted by {host}. It carries on there."),
                            );
                        }
                    }
                }
            }
            FixStage::Restart { update } => {
                let update = *update;
                let verb = if update { "Update and restart" } else { "Restart" };
                let title = format!("{verb} {} on {host}?", fix.server);
                let mut minutes = fix.minutes;
                let warning = fix.warning.clone();
                let mut send = None;
                let answer = modal(ctx, "host-fix-restart", |ui| {
                    ui.set_width((ctx.content_rect().width() - 72.0).clamp(280.0, 480.0));
                    let close = closable_title(ui, &title);
                    ui.horizontal(|ui| {
                        ui.label("Minutes of warning for the players");
                        number(ui, amount(&mut minutes).range(0..=120));
                    });
                    if minutes == 0 {
                        ui.label(RichText::new("Players get no warning.").color(WARN));
                    }
                    if let Some(warning) = warning {
                        ui.label(RichText::new(warning).color(WARN));
                    }
                    let go = format!("{verb} on {host}");
                    let buttons = button_row(ui, &[("Cancel", Look::Plain), (go.as_str(), Look::Primary)]);
                    if buttons[1].clicked() {
                        send = Some(true);
                    } else if close || buttons[0].clicked() {
                        send = Some(false);
                    }
                });
                fix.minutes = minutes;
                if send == Some(true) {
                    let mut body = json!({"minutes": minutes});
                    if minutes == 0 {
                        // A restart at once names its server.
                        body["confirm"] = json!(fix.profile);
                    }
                    let call = Call {
                        profile: Some(fix.profile.clone()),
                        label: label.clone(),
                        operation: "applyCheckFix",
                        path: fix_path(&fix.profile, &fix.check),
                        body,
                    };
                    self.client_minutes = minutes;
                    link.session.send(Command::Call(call));
                }
                if send.is_some() || answer.should_close() {
                    link.admin.fix = None;
                }
            }
            FixStage::Group { servers, update } => {
                let lines = servers.clone();
                let verb = if *update { "Update" } else { "Restart" };
                let warning = fix.warning.clone();
                let mut send = None;
                let answer = modal(ctx, "host-fix-group", |ui| {
                    ui.set_width(480.0);
                    let close = closable_title(ui, format!("{verb} these servers on {host}?"));
                    egui::ScrollArea::vertical()
                        .max_height((ctx.content_rect().height() - 260.0).max(100.0))
                        .show(ui, |ui| {
                            for line in &lines {
                                ui.label(line);
                            }
                        });
                    if let Some(warning) = warning {
                        ui.label(RichText::new(warning).color(WARN));
                    }
                    let go = format!("{verb} them on {host}");
                    let buttons = button_row(ui, &[("Cancel", Look::Plain), (go.as_str(), Look::Primary)]);
                    if buttons[1].clicked() {
                        send = Some(true);
                    } else if close || buttons[0].clicked() {
                        send = Some(false);
                    }
                });
                if send == Some(true) {
                    link.session.send(Command::Call(Call {
                        profile: Some(fix.profile.clone()),
                        label: label.clone(),
                        operation: "applyCheckFix",
                        path: fix_path(&fix.profile, &fix.check),
                        body: json!({"confirmGroup": true}),
                    }));
                }
                if send.is_some() || answer.should_close() {
                    link.admin.fix = None;
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Previews

    #[allow(clippy::too_many_arguments)]
    fn client_admin_plan(
        &mut self,
        operation: &'static str,
        profile: Option<String>,
        label: String,
        verb: &str,
        preview: String,
        body: Value,
        execute: String,
    ) {
        let Some(link) = self.client.as_mut() else { return };
        if let Some(why) = link.refusal(operation) {
            self.engine.toast_error(why);
            return;
        }
        link.admin.asked += 1;
        let key = format!("admin-plan:{operation}:{}", link.admin.asked);
        lock(&link.session.view).reads.remove(&key);
        link.session.send(Command::Preview {
            key: key.clone(),
            operation,
            path: preview,
            body,
        });
        link.admin.plan = Some(AdminPlan {
            key,
            operation,
            profile,
            label,
            verb: verb.to_owned(),
            execute,
            asked: Instant::now(),
        });
    }

    fn client_admin_plan_frame(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(plan) = link.admin.plan.as_ref() else { return };
        let host = link.host_name();
        let answer = fetched(link, &plan.key);
        let mut execute = None;
        let mut close = false;
        let label = plan.label.clone();
        let shown = modal(ctx, "host-admin-plan", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(280.0, 540.0));
            close |= closable_title(ui, &label);
            match &answer {
                None if plan.asked.elapsed() < PLAN_WAIT => {
                    busy_line(ui, format!("Asking {host} what this would do"));
                    ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
                }
                None => drop(ui.label(RichText::new(format!("{host} didn't say what this would do, so nothing was done.")).color(BAD))),
                Some(fetched) => match &fetched.result {
                    Err(why) => drop(ui.label(RichText::new(format!("{host} refused it, so nothing was done: {why}")).color(BAD))),
                    Ok(body) => {
                        let doc = &body["plan"];
                        egui::ScrollArea::vertical()
                            .max_height((ctx.content_rect().height() - 290.0).max(100.0))
                            .show(ui, |ui| {
                                for line in admin_plan_lines(&doc["targets"]) {
                                    ui.label(line);
                                }
                                for warning in doc["warnings"].as_array().map(Vec::as_slice).unwrap_or_default() {
                                    ui.label(RichText::new(warning.as_str().unwrap_or_default()).color(WARN));
                                }
                            });
                        ui.label(RichText::new(format!("Jobs {host} accepts carry on there whatever this window does.")).color(MUTED));
                        if let Some(id) = doc["id"].as_str() {
                            let go = format!("{} on {host}", plan.verb);
                            let buttons = button_row(ui, &[("Cancel", Look::Plain), (go.as_str(), Look::Danger)]);
                            close |= buttons[0].clicked();
                            if buttons[1].clicked() {
                                execute = Some(id.to_owned());
                            }
                            return;
                        }
                    }
                },
            }
            close |= ui.add(styled("Close", Look::Plain)).clicked();
        });
        if let Some(plan_id) = execute {
            let plan = link.admin.plan.take().expect("shown above");
            lock(&link.session.view).reads.remove(&plan.key);
            link.session.send(Command::Call(Call {
                profile: plan.profile,
                label: plan.label,
                operation: plan.operation,
                path: plan.execute,
                body: json!({"planId": plan_id}),
            }));
        } else if close || shown.should_close() {
            if let Some(plan) = link.admin.plan.take() {
                lock(&link.session.view).reads.remove(&plan.key);
            }
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // ArkAPI

    /// The ArkAPI page on a host's screens: the host's install state, an install or update it runs, and a
    /// removal it previews first. The two switches are the server's settings and save with them.
    pub(in crate::ui) fn client_server_api(&mut self, ui: &mut Ui, index: usize) {
        use super::super::launch_options::{api_pill, LOAD_PLUGINS};
        // Copied, so the settings aren't held while the page is laid out.
        let Some((id, name, mut load, mut update)) = self
            .engine
            .config()
            .servers
            .get(index)
            .map(|s| (s.endpoint.clone(), s.name.clone(), s.use_server_api, s.auto_update_api))
        else {
            return;
        };
        let saved = (load, update);
        let stopped = self.engine.state_of(index) == Some(State::Stopped);
        let Some(link) = self.client.as_mut() else { return };
        let host = link.host_name();
        let (os, kept) = {
            let view = lock(&link.session.view);
            let field_why = |field: &str| view.field_refusal(field, &host);
            let kept = (
                view.refuses("serverApiInstall"),
                field_why("use_server_api"),
                field_why("auto_update_api"),
            );
            (view.os.to_ascii_lowercase(), kept)
        };
        let (install_there, load_why, update_why) = kept;
        let linux = os == "linux";
        let key = format!("serverApi:{id}");
        let base = format!("/api/host/1/profiles/{}/server-api", segment(&id));
        link.read_now_and_then(key.clone(), "serverApi", base.clone());
        let status = fetched(link, &key);
        let blocked = |operation: &str| {
            link.refusal(operation)
                .or_else(|| (!stopped).then(|| "Stop the server first.".to_owned()))
        };
        let install_why = blocked("serverApiInstall");
        let remove_why = blocked("serverApiRemove");
        // Without an answer yet, one is on its way unless the host refuses the question.
        let unread = if status.is_none() { link.refusal("serverApi") } else { None };
        let asking = status.is_none() && unread.is_none();
        if asking {
            ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
        }
        let api = status.as_ref().and_then(|f| f.result.as_ref().ok()).map(|body| &body["serverApi"]);
        let installed = api.map(|api| api["installed"] == true);
        let version = api.and_then(|api| api["version"].as_str()).unwrap_or_default();
        let checks = api.is_none_or(|api| api["useServerApi"] != false);
        let latest = api.and_then(|api| api["latest"].as_str()).filter(|_| checks);
        let problem = api.and_then(|api| api["problem"].as_str());
        // Drawn while asking too, so nothing moves when the host answers.
        let there = installed == Some(true) || asking;
        let label = if there { "Update ArkAPI" } else { "Install ArkAPI" };
        let mut install = false;
        let mut remove = false;
        if linux {
            banner(
                ui,
                WARN,
                &format!("The Hub only manages plugins on Windows hosts. {host} runs Linux."),
                None,
            );
        }
        if let Some(Err(why)) = status.as_ref().map(|f| &f.result) {
            banner(ui, BAD, &format!("{host} didn't say whether ArkAPI is installed: {why}"), None);
        }
        if let Some(problem) = problem {
            banner(ui, WARN, problem, None);
        }
        card(ui, |ui| {
            let (state, install_next) = api_pill(installed, version, latest.filter(|_| problem.is_none()));
            let badge = |painter: &egui::Painter, rect| paint_mark(painter, rect, icon::API, installed == Some(true));
            let about = if asking {
                format!("Asking {host} about ArkAPI…")
            } else {
                format!("Adds plugin support to {name} on {host}.")
            };
            let mut notes = vec![(MUTED, about.as_str())];
            // Said once, by the plugins card below.
            let install_note = install_why.as_deref().filter(|_| !install_there);
            notes.extend(install_note.or(unread.as_deref()).map(|why| (MUTED, why)));
            let wait = asking.then_some(about.as_str());
            let controls = if there { 210.0 } else { 150.0 };
            item_head(ui, badge, "ArkAPI", state, &notes, controls, |ui| {
                if there {
                    let why = remove_why.as_deref().or(wait);
                    row_menu(ui, "arkapi-tools", "ArkAPI", |ui| {
                        remove = menu_danger(ui, why.is_none(), "Remove...", why.unwrap_or_default());
                    });
                }
                let why = install_why.as_deref().or(wait);
                let look = if install_next && !linux { Look::Primary } else { Look::Plain };
                install = explained(icon_button_if(ui, why.is_none(), icon::UPDATE, label, look), why).clicked();
            });
            if there {
                let (version, latest) = if asking {
                    ("Checking…", "Checking…")
                } else {
                    (
                        if version.is_empty() { "Unknown" } else { version },
                        latest.unwrap_or(if checks { "Not checked yet" } else { "Not checked" }),
                    )
                };
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 28.0;
                    fact_tile(ui, "Installed", version);
                    fact_tile(ui, "Newest", latest);
                });
            }
        });
        section(ui, "When the server starts", "", |ui| {
            let why = load_why.as_deref();
            explained(option_switch(ui, why.is_none(), &mut load, LOAD_PLUGINS, &[]), why);
            ui.separator();
            let note = (MUTED, "Checks every 30 minutes. Needs automatic game updates on too.");
            let why = update_why.as_deref();
            explained(
                option_switch(ui, why.is_none(), &mut update, "Update ArkAPI automatically", &[note]),
                why,
            );
        });
        section(ui, "Server plugins", "", |ui| {
            ui.label(match os.as_str() {
                "windows" if install_there => format!("Add, update and remove ArkAPI and plugins on {host} itself."),
                "windows" => format!("To add or change plugins, open Ark Server Hub on {host}."),
                "linux" => "The Hub only manages plugins on Windows hosts, so there are none to manage here.".to_owned(),
                _ => {
                    format!("The Hub only manages plugins on Windows hosts. If {host} runs Windows, open Ark Server Hub there to add or change them.")
                }
            });
            ui.label(RichText::new("This page never touches plugin folders on this PC.").color(MUTED));
        });
        if (load, update) != saved {
            if let Some(s) = self.engine.config().servers.get_mut(index).filter(|s| s.endpoint == id) {
                (s.use_server_api, s.auto_update_api) = (load, update);
            }
            self.profile_touched();
        }
        if install {
            if let Some(link) = self.client.as_ref() {
                link.session.send(Command::Call(Call {
                    profile: Some(id.clone()),
                    label: format!("{label} on {name} on {host}"),
                    operation: "serverApiInstall",
                    path: format!("{base}/install"),
                    body: json!({}),
                }));
                link.session.send(Command::Read {
                    key: key.clone(),
                    operation: "serverApi",
                    path: base.clone(),
                });
            }
        }
        if remove {
            self.client_admin_plan(
                "serverApiRemove",
                Some(id),
                format!("Remove ArkAPI from {name} on {host}"),
                "Remove",
                format!("{base}/remove/preview"),
                json!({}),
                format!("{base}/remove/execute"),
            );
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // Imports

    /// Opens the question for adding servers already on the host: an install folder, or another manager's.
    pub(in crate::ui) fn client_open_import(&mut self, kind: usize) {
        if let Some(admin) = self.admin() {
            admin.import = Some(ImportDialog {
                kind,
                folder: String::new(),
                name: String::new(),
                servers: true,
                map: "TheIsland_WP".into(),
                every_platform: true,
            });
        }
    }

    fn client_import_dialog(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let host = link.host_name();
        let why = link.refusal("profileImport");
        let create_why = link.refusal("profileCreate");
        let found = lock(&link.session.view).has_operation(install::FOUND);
        // An older host refuses the field, and makes the new server for Steam only.
        let asks_who = lock(&link.session.view).has_operation(CREATE_PLATFORMS);
        let Some(dialog) = link.admin.import.as_mut() else { return };
        let mut preview = false;
        let mut close = false;
        let shown = modal(ctx, "host-import", |ui| {
            ui.set_width(540.0);
            close |= closable_title(ui, format!("Add a server on {host}"));
            ui.label(
                RichText::new(format!(
                    "Choose what to add on {host}. You’ll review the changes before anything is imported."
                ))
                .color(MUTED),
            );
            for (at, (mark, label)) in [
                (icon::FOLDER, "An install folder"),
                (icon::IMPORT, "ArkASM's settings file"),
                (icon::IMPORT, "ASADedicatedManager's folder"),
                (icon::ADD, "A new server"),
            ]
            .into_iter()
            .enumerate()
            {
                let radio = ui.radio_value(&mut dialog.kind, at, format!("{mark}  {label}"));
                if spoken(radio, label).changed() {
                    dialog.folder.clear();
                }
            }
            match dialog.kind {
                1 => {
                    ui.label("Close ArkASM. Enter the host path to Arkasm.db or MasterSettings.config.");
                }
                2 => {
                    ui.label("Close ASADedicatedManager. Choose the folder containing profils.json.");
                }
                0 => {
                    ui.label("Choose the existing server folder. The installation stays in place.");
                }
                _ => {}
            }
            let mut browse = false;
            form(ui, "host-import-form", |ui| {
                let what = match dialog.kind {
                    1 => "Settings file",
                    _ => "Folder",
                };
                field(ui, what, &format!("As {host} sees it."), |ui| {
                    if dialog.kind == 1 {
                        // A file: typed, as the browser lists folders.
                        ui.add(
                            egui::TextEdit::singleline(&mut dialog.folder)
                                .desired_width(380.0)
                                .hint_text("/path/to/Arkasm.db"),
                        );
                    } else {
                        drop(folder_field(ui, &mut dialog.folder, &mut browse));
                    }
                });
                // A host that says what it finds is asked first, and the name is settled in the review.
                if dialog.kind == 0 && !found {
                    field(ui, "Name", "Leave empty to use the folder's name.", |ui| {
                        drop(ui.text_edit_singleline(&mut dialog.name))
                    });
                }
                if dialog.kind == 3 {
                    field(ui, "Name", "As this app lists it, and the first session name.", |ui| {
                        drop(ui.text_edit_singleline(&mut dialog.name))
                    });
                    field(ui, "Map", "", |ui| {
                        drop(super::super::import_review::map_picker(ui, "host-new-map", &mut dialog.map));
                    });
                    if asks_who {
                        wizard::who_can_join(ui, &mut dialog.every_platform);
                    }
                }
            });
            if dialog.kind == 3 && asks_who && dialog.every_platform {
                ui.colored_label(MUTED, wizard::CONSOLE_MODS);
            }
            if dialog.kind == 1 {
                tick(ui, &mut dialog.servers, "Add the servers in its servers folder too");
            }
            if let Some(path) = pick_folder_later(ui, "host-import-folder", browse) {
                dialog.folder = path;
            }
            ui.horizontal(|ui| {
                close |= ui.add(styled("Cancel", Look::Plain)).clicked();
                let reason = if dialog.kind == 3 { create_why.clone() } else { why.clone() }
                    .or_else(|| dialog.folder.trim().is_empty().then(|| "Choose where first".to_owned()))
                    .or_else(|| (dialog.kind == 3 && dialog.name.trim().is_empty()).then(|| "Give it a name first".to_owned()));
                let go = if dialog.kind == 3 {
                    format!("Create on {host}")
                } else {
                    format!("Preview on {host}")
                };
                preview = explained(ui.add_enabled(reason.is_none(), styled(&go, Look::Primary)), reason.as_deref()).clicked();
            });
        });
        if preview && link.admin.import.as_ref().is_some_and(|d| d.kind == 3) {
            let dialog = link.admin.import.take().expect("shown above");
            let mut built = super::pages::Built::profile_create(dialog.name.trim(), dialog.folder.trim(), dialog.map.trim());
            if asks_who {
                built.body["platforms"] = json!(if dialog.every_platform {
                    wizard::every_platform()
                } else {
                    crate::config::Server::default().platforms
                });
            }
            self.client_send(None, built);
        } else if preview && found && link.admin.import.as_ref().is_some_and(|d| d.kind == 0) {
            let dialog = link.admin.import.take().expect("shown above");
            self.client_review_install(dialog.folder.trim().to_owned());
        } else if preview {
            let dialog = link.admin.import.take().expect("shown above");
            let mut body = json!({"kind": if dialog.kind == 0 { "install" } else { "manager" }, "folder": dialog.folder.trim()});
            match dialog.kind {
                0 if !dialog.name.trim().is_empty() => body["name"] = json!(dialog.name.trim()),
                1 => {
                    body["manager"] = json!("arkasm");
                    body["servers"] = json!(dialog.servers);
                }
                2 => body["manager"] = json!("asadm"),
                _ => {}
            }
            self.client_admin_plan(
                "profileImport",
                None,
                format!("Add from {} on {host}", dialog.folder.trim()),
                "Import",
                "/api/host/1/profiles/import/preview".into(),
                body,
                "/api/host/1/profiles/import/execute".into(),
            );
        } else if close || shown.should_close() {
            link.admin.import = None;
        }
    }

    /// App settings' Import tab on a host's screens: another manager's settings and servers on the host.
    pub(in crate::ui) fn client_import_tab(&mut self, ui: &mut Ui) {
        let host = self.client.as_ref().map(ClientLink::host_name).unwrap_or_default();
        let kept = self.client_why("profileImport");
        let why = kept.as_deref();
        section(
            ui,
            "Import on the host",
            &format!("Brings servers and settings that are already on {host} into its Hub. Each import is previewed by {host} first."),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (kind, name) in [
                        "An install folder...",
                        "ArkASM's settings file...",
                        "ASADedicatedManager's folder...",
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if explained(ui.add_enabled(why.is_none(), egui::Button::new(name)), why).clicked() {
                            self.client_open_import(kind);
                        }
                    }
                });
                if let Some(why) = why {
                    ui.label(RichText::new(why).color(MUTED));
                }
            },
        );
    }

    /// The Overview's Manage card on a host's screens: copy the server files of a host folder into this server.
    pub(in crate::ui) fn client_import_files(&mut self, ui: &mut Ui, index: usize, stopped: bool) {
        let Some((id, name)) = self
            .engine
            .config()
            .servers
            .get(index)
            .map(|s| (s.endpoint.clone(), s.name.clone()))
        else {
            return;
        };
        let Some(link) = self.client.as_mut() else { return };
        let host = link.host_name();
        let refusal = link.refusal("profileImportFiles");
        let mut browse = false;
        let mut copy = false;
        ui.add_space(6.0);
        ui.label(RichText::new(format!("Copy another install's server files on {host} into {name}")).strong());
        let admin = &mut link.admin;
        ui.add_enabled_ui(refusal.is_none(), |ui| {
            drop(folder_field(ui, &mut admin.files_from, &mut browse));
            ui.radio_value(&mut admin.copy_worlds, false, "Keep this server’s worlds, map and cluster");
            ui.radio_value(
                &mut admin.copy_worlds,
                true,
                "Copy worlds and use the source manager’s map and cluster",
            );
        });
        if let Some(why) = &refusal {
            ui.label(RichText::new(why).color(MUTED));
        }
        if let Some(path) = pick_folder_later(ui, ("host-import-files", id.as_str()), browse) {
            admin.files_from = path;
        }
        let why = refusal
            .or_else(|| (!stopped).then(|| "Stop the server first".to_owned()))
            .or_else(|| admin.files_from.trim().is_empty().then(|| "Choose the folder first".to_owned()));
        if explained(
            ui.add_enabled(why.is_none(), styled("Copy files in...", Look::Plain)),
            why.as_deref(),
        )
        .clicked()
        {
            copy = true;
        }
        if copy {
            let body = json!({"folder": admin.files_from.trim(), "withoutSaves": !admin.copy_worlds});
            let base = format!("/api/host/1/profiles/{}/import-files", segment(&id));
            self.client_admin_plan(
                "profileImportFiles",
                Some(id),
                format!("Copy server files into {name} on {host}"),
                "Copy files",
                format!("{base}/preview"),
                body,
                format!("{base}/execute"),
            );
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // App-wide settings

    /// Puts the host's app-wide settings, with this window's drafts on top, on the screens' copy once they changed.
    /// The fields that are this window's own (its size, text size, editor and the rest) are never touched.
    pub(super) fn sync_client_app(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let (generation, served, drafts) = {
            let view = lock(&link.session.view);
            if view.generation == link.admin.app_seen && link.admin.app_shown.is_some() == view.settings.contains_key(APP_SETTINGS) {
                return;
            }
            let drafts: Vec<remote_host::Draft> = view.drafts.iter().filter(|d| d.profile_id == APP_SETTINGS).cloned().collect();
            (view.generation, view.settings.get(APP_SETTINGS).cloned(), drafts)
        };
        link.admin.app_seen = generation;
        let Some(mut desired) = served else {
            link.admin.app_shown = None;
            return;
        };
        for draft in drafts.iter().filter(|d| d.group == host_app::APP_GROUP) {
            desired["settings"][host_app::APP_GROUP][&draft.field] = draft.value.clone();
        }
        let mut config = self.engine.config();
        let unread = app_mirror::apply(&mut config, &desired);
        // The screen shows only secrets typed here. The host returns state words for the others.
        desired["settings"][host_app::SECRETS_GROUP] = json!({});
        for draft in drafts.iter().filter(|d| d.group == host_app::SECRETS_GROUP) {
            app_mirror::set_secret(&mut config, &draft.field, draft.value.as_str().unwrap_or_default());
            if !draft.value.is_null() {
                desired["settings"][host_app::SECRETS_GROUP][&draft.field] = draft.value.clone();
            }
        }
        drop(config);
        link.admin.app_shown = Some(desired["settings"].take());
        if !unread.is_empty() {
            crate::engine::write_app_log(
                "app",
                &format!(
                    "Some app settings sent by the host couldn't be read and show their defaults: {}",
                    unread.join(", ")
                ),
            );
        }
    }

    /// Mod checks run on the host. Unsaved desktop settings cannot enable them.
    pub(in crate::ui) fn mod_checks_available(&mut self) -> Option<bool> {
        let Some(link) = self.client.as_mut() else {
            return Some(crate::mods::has_connection(&self.engine.config().curseforge_key));
        };
        link.request_app_settings().ok()?;
        let view = lock(&link.session.view);
        let app = view.settings.get(APP_SETTINGS)?;
        // Older hosts only support personal keys.
        app["modChecksAvailable"].as_bool().or_else(|| {
            app["settings"][host_app::SECRETS_GROUP]["curseforge_key"]
                .as_str()
                .map(|state| state == "set")
        })
    }

    pub(in crate::ui) fn built_in_mod_connection(&self) -> bool {
        let Some(link) = &self.client else {
            return crate::mods::has_connection("");
        };
        let view = lock(&link.session.view);
        view.settings
            .get(APP_SETTINGS)
            .is_some_and(|app| app["builtInModConnection"] == true)
    }

    pub(in crate::ui) fn host_connection_hint(&self, field: &str) -> Option<&'static str> {
        let view = lock(&self.client.as_ref()?.session.view);
        if view
            .draft(APP_SETTINGS, host_app::SECRETS_GROUP, field)
            .is_some_and(|d| d.value.is_null())
        {
            return None;
        }
        match view.settings.get(APP_SETTINGS)?["settings"][host_app::SECRETS_GROUP][field].as_str()? {
            "set" if field == "curseforge_key" => Some("Saved on the host. Leave blank to keep it, or choose Remove key."),
            "unreadable" if field == "curseforge_key" => Some("Replace or remove the unreadable key on the host."),
            "set" => Some("Saved on the host. Leave blank to keep it, or use the built-in connection to remove it."),
            "unreadable" => Some("The host cannot read the saved secret. Replace it or use the built-in connection."),
            _ => None,
        }
    }

    pub(in crate::ui) fn clear_host_connection(&self, field: &str) {
        let Some(link) = &self.client else { return };
        let mut view = lock(&link.session.view);
        if view.has_operation("appSettingsEdit") && view.set_draft(APP_SETTINGS, host_app::SECRETS_GROUP, field, Value::Null) {
            view.generation += 1;
        }
    }

    /// After a page changed the copy: each changed app-wide field becomes a draft for the host. Called with the
    /// servers' own edits.
    pub(in crate::ui) fn note_client_app_edits(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(shown) = &link.admin.app_shown else { return };
        let groups = app_mirror::groups_of(&self.engine.config());
        let mut changed = false;
        {
            let mut view = lock(&link.session.view);
            if !view.has_operation("appSettingsEdit") {
                link.admin.app_seen = u64::MAX;
                return;
            }
            let Some(served) = view.settings.get(APP_SETTINGS).cloned() else {
                return;
            };
            let app = &served["settings"][host_app::APP_GROUP];
            for (field, value) in groups[host_app::APP_GROUP].as_object().into_iter().flatten() {
                // A field the host doesn't serve is one it doesn't have, so nothing is sent for it.
                let Some(base) = app.get(field) else { continue };
                if shown[host_app::APP_GROUP].get(field).is_none_or(|before| before == value) {
                    continue;
                }
                let drafted = view.draft(APP_SETTINGS, host_app::APP_GROUP, field).map(|d| d.value.clone());
                let differs = match &drafted {
                    Some(drafted) => drafted != value,
                    None => base != value,
                };
                if differs && view.set_draft(APP_SETTINGS, host_app::APP_GROUP, field, value.clone()) {
                    changed = true;
                }
            }
            let typed: &Map<String, Value> = groups[host_app::SECRETS_GROUP].as_object().expect("made as an object");
            for field in host_app::SECRET_FIELDS {
                if shown[host_app::SECRETS_GROUP].get(field) == typed.get(field) {
                    continue;
                }
                let drafted = view.draft(APP_SETTINGS, host_app::SECRETS_GROUP, field).map(|d| d.value.clone());
                match (typed.get(field), drafted) {
                    (Some(value), drafted) if drafted.as_ref() != Some(value) => {
                        changed |= view.set_draft(APP_SETTINGS, host_app::SECRETS_GROUP, field, value.clone());
                    }
                    (None, Some(_)) => {
                        view.drafts
                            .retain(|d| !(d.profile_id == APP_SETTINGS && d.group == host_app::SECRETS_GROUP && d.field == field));
                        changed = true;
                    }
                    _ => {}
                }
            }
            if changed {
                // Keep a concurrently received update due for the next frame.
                let current = link.admin.app_seen == view.generation;
                view.generation += 1;
                if current {
                    link.admin.app_seen = view.generation;
                }
                link.admin.app_shown = Some(Value::Object(groups));
            }
        }
        if changed {
            link.session.send(Command::PersistDrafts);
        }
    }

    /// Older hosts don't publish startup settings. Never present the mirror's defaults as host policy.
    pub(in crate::ui) fn startup_settings_supported(&self) -> bool {
        let Some(link) = &self.client else { return true };
        let view = lock(&link.session.view);
        view.has_operation("appSettings")
            && view.settings.get(APP_SETTINGS).is_none_or(|served| {
                let settings = &served["settings"][host_app::APP_GROUP];
                settings["one_start_at_a_time"].is_boolean() && settings["start_memory_gib"].is_u64()
            })
    }

    /// Hosts with the original startup queue only know how to run one start at a time.
    pub(in crate::ui) fn parallel_starts_supported(&self) -> bool {
        let Some(link) = &self.client else { return true };
        let view = lock(&link.session.view);
        view.has_operation("appSettings")
            && view
                .settings
                .get(APP_SETTINGS)
                .is_some_and(|served| served["settings"][host_app::APP_GROUP]["max_parallel_starts"].is_u64())
    }

    pub(in crate::ui) fn saved_start_pause(&mut self) -> Option<u32> {
        let Some(link) = self.client.as_mut() else {
            return Some(self.engine.config().auto_start_pause_minutes);
        };
        link.request_app_settings().ok()?;
        let view = lock(&link.session.view);
        let settings = &view.settings.get(APP_SETTINGS)?["settings"][host_app::APP_GROUP];
        u32::try_from(settings["auto_start_pause_minutes"].as_u64()?).ok()
    }

    /// A profile save doesn't apply drafts in App settings. Show the countdown in effect on the host.
    pub(in crate::ui) fn update_countdown_settings(&mut self) -> Option<(u32, bool)> {
        let Some(link) = self.client.as_mut() else {
            let config = self.engine.config();
            return Some((config.restart_countdown, config.stop_countdown));
        };
        link.request_app_settings().ok()?;
        let view = lock(&link.session.view);
        let settings = &view.settings.get(APP_SETTINGS)?["settings"][host_app::APP_GROUP];
        let minutes = u32::try_from(settings["restart_countdown"].as_u64()?).ok()?;
        Some((minutes, settings["stop_countdown"].as_bool()?))
    }

    /// Whether the host's app settings are in and the host can be reached, so its own sections can be drawn.
    pub(in crate::ui) fn client_app_settings_in(&self) -> bool {
        self.client
            .as_ref()
            .is_none_or(|link| link.refusal("appSettings").is_none() && lock(&link.session.view).settings.contains_key(APP_SETTINGS))
    }

    /// The host's name when it is connected and doesn't let its app settings be read from here.
    pub(in crate::ui) fn client_app_settings_refused(&self) -> Option<String> {
        let link = self.client.as_ref()?;
        let view = lock(&link.session.view);
        let offline = view.machine.conn.reason(Instant::now(), view.machine.last_ok).is_some();
        let refused = !offline && !view.has_operation("appSettings");
        drop(view);
        refused.then(|| link.host_name())
    }

    /// Above the App settings tabs on a host's screens: reading, saving or saved, and both values of a conflict.
    /// Returns whether the host's settings are in, so the tabs show the host's values and not defaults.
    pub(in crate::ui) fn client_app_settings_card(&mut self, ui: &mut Ui) -> bool {
        let Some(link) = self.client.as_mut() else { return true };
        let host = link.host_name();
        if lock(&link.session.view).refuses("appSettings") {
            ui.label(if matches!(self.view, View::AppSettings) {
                format!("App settings for {host} can only be opened on that PC.")
            } else {
                format!("What this page takes from App settings can only be changed on {host} itself.")
            });
            return false;
        }
        if let Err(why) = link.request_app_settings() {
            banner(
                ui,
                MUTED,
                &format!("The host's app-wide settings can't be read from here. {why}"),
                None,
            );
            return false;
        }
        let now = Instant::now();
        let mut send = Vec::new();
        let (loaded, edited, load_error) = {
            let mut view = lock(&link.session.view);
            let loaded = view.settings.contains_key(APP_SETTINGS);
            let reason = view.machine.conn.reason(now, view.machine.last_ok);
            // In a scope of its own, so the card coming and going never moves the ids of the fields below it.
            let edited = ui
                .push_id("host-app-drafts", |ui| {
                    let edited = if loaded {
                        drafts_card(ui, &mut view, APP_SETTINGS, "the app settings", &host, reason.as_deref(), &mut send)
                    } else {
                        false
                    };
                    for command in super::visible_outcomes(&view, APP_SETTINGS, 2) {
                        outcome_line(ui, command, reason.as_deref(), &mut send);
                    }
                    edited
                })
                .inner;
            (loaded, edited, view.app_load_error.clone())
        };
        for command in send {
            link.session.send(command);
        }
        if let Some(why) = &load_error {
            let message = if loaded {
                format!("Couldn't refresh {host}'s app settings. Showing the last copy. {why}")
            } else {
                format!("Couldn't read {host}'s app settings. {why}")
            };
            if banner(ui, WARN, &message, Some("Try again")) {
                link.retry_app_settings();
            }
        }
        if edited {
            link.admin.app_seen = u64::MAX;
        }
        if loaded {
            // A reply can arrive after the frame's initial sync and before the tab draws.
            self.sync_client_app();
        }
        if !loaded {
            if load_error.is_none() {
                busy_line(ui, format!("Reading {host}'s app settings"));
            }
            return false;
        }
        let mut note = format!("These are {host}'s own settings and save to it.");
        // Live settings has none of these.
        if self.page != Page::Live {
            note.push_str(" Text size, the window, the editor and the other display settings are this window's own.");
        }
        ui.label(RichText::new(note).small().color(MUTED));
        true
    }
}

fn fix_path(profile: &str, check: &str) -> String {
    format!("/api/host/1/profiles/{}/checks/{}/fix", segment(profile), segment(check))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::remote_host::{Conn, HostRef, RemoteServer, SavedHost};

    #[test]
    fn a_host_without_a_window_is_said_to_let_the_older_backups_go_by_itself() {
        let said = |later: checks::Later| answered_there("Do this on Box itself.", later.label());
        assert_eq!(said(checks::Later::Dismiss), "Do this on Box itself.");
        assert_eq!(
            said(checks::Later::KeepWorld),
            "Do this on Box itself. If it has no window, the older backups go after 30 days."
        );
    }

    const OPERATIONS: &[&str] = &[
        "profiles",
        "profileEdit",
        "folders",
        "hostFacts",
        "appSettings",
        "appSettingsEdit",
        "checks",
        "applyCheckFix",
        "serverApi",
        "serverApiInstall",
        "serverApiRemove",
        "profileImport",
        "profileImportFiles",
    ];

    /// A live host named Box with one server whose settings are in.
    pub(super) fn host(address: &str) -> (App, mpsc::Receiver<Command>) {
        // Another test can be making the sealing key at the same moment, which the first try may lose.
        let saved = (0..40)
            .find_map(|_| {
                SavedHost::new("Box", address, "operator-key-fixture").or_else(|| {
                    std::thread::sleep(Duration::from_millis(25));
                    None
                })
            })
            .expect("the OS seals the key");
        let (session, commands) = Session::detached(HostRef::Saved(saved));
        {
            let mut view = lock(&session.view);
            view.host_id = Some("stub-host".into());
            view.os = "linux".into();
            view.machine.conn = Conn::Live;
            view.machine.last_ok = Some(Instant::now());
            view.operations = OPERATIONS.iter().map(|op| (op.to_string(), json!(1))).collect::<Map<_, _>>().into();
            view.servers = vec![RemoteServer {
                id: "one".into(),
                name: "The Island".into(),
                map: "TheIsland_WP".into(),
                state: "running".into(),
                players: 0,
            }];
            view.settings.insert(
                "one".into(),
                json!({"settings": {"identity_and_network": {"folder": "/srv/ark/island"}}, "revisions": {"identity_and_network": "r1"}}),
            );
            view.generation = 1;
        }
        (App::for_host(session), commands)
    }

    pub(super) fn view(app: &App) -> std::sync::MutexGuard<'_, remote_host::View> {
        lock(&app.client.as_ref().unwrap().session.view)
    }

    #[test]
    fn an_app_refresh_waits_for_the_previous_answer_even_after_its_timer_expires() {
        let (mut app, commands) = host("https://192.0.2.2:8443");
        let link = app.client.as_mut().unwrap();
        link.request_app_settings().unwrap();
        link.admin.app_asked = Some(Instant::now() - Duration::from_secs(11));
        link.request_app_settings().unwrap();
        assert_eq!(commands.try_iter().count(), 1);
        lock(&link.session.view).finish_app_load(Err("Timeout".into()));
        link.request_app_settings().unwrap();
        assert_eq!(commands.try_iter().count(), 1);
    }

    #[test]
    fn update_countdowns_load_once_and_show_saved_host_values_until_app_changes_are_saved() {
        let (mut app, commands) = host("https://192.0.2.1:8443");
        assert_eq!(app.update_countdown_settings(), None);
        assert_eq!(app.update_countdown_settings(), None);
        assert_eq!(app.saved_start_pause(), None);
        assert_eq!(
            commands
                .try_iter()
                .filter(|cmd| matches!(cmd, Command::Load(id) if id == APP_SETTINGS))
                .count(),
            1
        );
        let served = json!({"settings": {"app": {"restart_countdown": 30, "stop_countdown": false, "auto_start_pause_minutes": 17}}, "revisions": {"app": "a1"}});
        view(&app).settings.insert(APP_SETTINGS.into(), served);
        view(&app).generation += 1;
        // A reply can arrive after the frame copied the settings but before a profile edit.
        app.profile_touched();
        assert!(!view(&app).drafts.iter().any(|d| d.profile_id == APP_SETTINGS));
        app.sync_mirror();
        assert_eq!(app.update_countdown_settings(), Some((30, false)));
        app.engine.config().stop_countdown = true;
        app.engine.config().auto_start_pause_minutes = 45;
        app.touched();
        assert_eq!(app.saved_start_pause(), Some(17));
        assert_eq!(
            view(&app).draft(APP_SETTINGS, host_app::APP_GROUP, "stop_countdown").unwrap().value,
            json!(true)
        );
        assert_eq!(app.update_countdown_settings(), Some((30, false)));
        assert!(!commands.try_iter().any(|cmd| matches!(cmd, Command::Load(_) | Command::Save(_))));
    }

    #[test]
    fn update_countdowns_do_not_use_defaults_or_request_settings_without_access() {
        let (mut app, commands) = host("https://192.0.2.1:8443");
        view(&app)
            .settings
            .insert(APP_SETTINGS.into(), json!({"settings": {"app": {"restart_countdown": 30}}}));
        view(&app).machine.conn = Conn::Connecting;
        assert_eq!(app.update_countdown_settings(), None);
        view(&app).machine.conn = Conn::Live;
        view(&app).operations["appSettings"] = json!(0);
        assert_eq!(app.update_countdown_settings(), None);
        assert_eq!(app.saved_start_pause(), None);
        assert!(!commands.try_iter().any(|cmd| matches!(cmd, Command::Load(_))));
        view(&app).operations["appSettings"] = json!(1);
        assert_eq!(app.update_countdown_settings(), None);
        assert!(commands
            .try_iter()
            .any(|cmd| matches!(cmd, Command::Load(id) if id == APP_SETTINGS)));
    }

    #[test]
    fn older_hosts_do_not_show_local_startup_defaults() {
        let (mut app, _commands) = host("https://192.0.2.1:8443");
        let mut served = json!({"settings": {}, "revisions": {"app": "a1"}});
        view(&app).settings.insert(APP_SETTINGS.into(), served.clone());
        assert!(!app.startup_settings_supported());
        assert!(!app.parallel_starts_supported());
        served["settings"][host_app::APP_GROUP] = json!({"one_start_at_a_time":false, "start_memory_gib":0});
        view(&app).settings.insert(APP_SETTINGS.into(), served.clone());
        assert!(app.startup_settings_supported());
        assert!(!app.parallel_starts_supported());
        view(&app).generation += 1;
        app.sync_client_app();
        app.engine.config().max_parallel_starts = 2;
        app.note_client_app_edits();
        assert!(view(&app).draft(APP_SETTINGS, host_app::APP_GROUP, "max_parallel_starts").is_none());

        served["settings"][host_app::APP_GROUP]["max_parallel_starts"] = json!(1);
        view(&app).settings.insert(APP_SETTINGS.into(), served);
        assert!(app.parallel_starts_supported());
        view(&app).generation += 1;
        app.sync_client_app();
        app.engine.config().max_parallel_starts = 2;
        app.note_client_app_edits();
        let view = view(&app);
        let draft = view.draft(APP_SETTINGS, host_app::APP_GROUP, "max_parallel_starts").unwrap();
        assert_eq!((&draft.base, &draft.value), (&json!(1), &json!(2)));
    }

    pub(super) fn answer(app: &App, key: &str, result: Result<Value, String>) {
        view(app).reads.insert(
            key.to_owned(),
            remote_host::Fetched {
                at: Instant::now(),
                result,
            },
        );
    }

    fn texts(ctx: &egui::Context, app: &mut App) -> Vec<String> {
        rendered_text(ctx, |ui| app.client_admin_frame(ui.ctx()))
    }

    fn rendered_text(ctx: &egui::Context, mut show: impl FnMut(&mut Ui)) -> Vec<String> {
        fn walk(shape: &egui::epaint::Shape, into: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(text) => into.push(text.galley.text().to_owned()),
                egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, into)),
                _ => {}
            }
        }
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown.clear();
            let mut output = ctx.run_ui(egui::RawInput::default(), &mut show);
            output.textures_delta.clear();
            output.shapes.iter().for_each(|clipped| walk(&clipped.shape, &mut shown));
        }
        shown
    }

    #[test]
    fn app_read_errors_offer_retry_and_preserve_saved_settings_and_save_outcomes() {
        let (mut app, commands) = host("https://198.51.100.60:8443");
        let ctx = egui::Context::default();
        let read = |app: &mut App| {
            rendered_text(&ctx, |ui| {
                app.client_app_settings_card(ui);
            })
            .join(" ")
        };
        assert!(read(&mut app).contains("Reading"));
        assert!(matches!(commands.try_recv(), Ok(Command::Load(id)) if id == APP_SETTINGS));
        view(&app).finish_app_load(Err("Request timed out".into()));
        let failed = read(&mut app);
        assert!(failed.contains("Request timed out") && failed.contains("Try again"), "{failed}");
        assert!(!failed.contains("Reading"));
        app.client.as_mut().unwrap().retry_app_settings();
        assert!(read(&mut app).contains("Reading"));
        assert!(matches!(commands.try_recv(), Ok(Command::Load(id)) if id == APP_SETTINGS));
        assert!(commands.try_recv().is_err());

        let served = json!({"settings": {"app": {"cli_enabled": true}}, "revisions": {"app": "v1"}});
        view(&app).finish_app_load(Ok(served.clone()));
        let generation = view(&app).generation;
        view(&app).saves.insert(APP_SETTINGS.into(), remote_host::SaveState::Saved);
        view(&app).finish_app_load(Ok(json!({})));
        assert!(read(&mut app).contains("Showing the last copy"));
        assert_eq!(view(&app).settings[APP_SETTINGS], served);
        view(&app).finish_app_load(Ok(served));
        let current = view(&app);
        assert!(current.app_load_error.is_none());
        assert_eq!(current.generation, generation);
        assert_eq!(current.saves[APP_SETTINGS], remote_host::SaveState::Saved);
    }

    #[test]
    fn app_edits_only_draft_fields_changed_since_render_and_require_edit_support() {
        let (mut app, _) = host("https://198.51.100.63:8443");
        let served = |minutes, revision: &str| json!({"settings":{"app":{"restart_countdown":minutes,"cli_enabled":false}}, "revisions":{"app":revision}});
        view(&app).finish_app_load(Ok(served(10, "v1")));
        app.touched();
        assert!(
            view(&app).drafts.is_empty(),
            "a first reply still waiting to draw must not create drafts"
        );
        let ctx = egui::Context::default();
        rendered_text(&ctx, |ui| {
            assert!(app.client_app_settings_card(ui));
        });
        assert_eq!(app.engine.config().restart_countdown, 10);

        view(&app).finish_app_load(Ok(served(20, "v2")));
        app.engine.config().cli_enabled = true;
        app.note_client_app_edits();
        assert!(view(&app).draft(APP_SETTINGS, "app", "restart_countdown").is_none());
        assert_eq!(view(&app).draft(APP_SETTINGS, "app", "cli_enabled").unwrap().value, json!(true));
        app.sync_client_app();
        assert_eq!(app.engine.config().restart_countdown, 20);
        view(&app).operations["appSettingsEdit"] = json!(0);
        app.engine.config().restart_countdown = 30;
        app.note_client_app_edits();
        assert!(view(&app).draft(APP_SETTINGS, "app", "restart_countdown").is_none());
        app.sync_client_app();
        assert_eq!(app.engine.config().restart_countdown, 20);
    }

    #[test]
    fn host_cli_shows_host_policy_without_local_connections_or_assistant_paths() {
        let (mut app, _) = host("https://198.51.100.62:8443");
        let ctx = egui::Context::default();
        let served = json!({"settings": {"app": {"cli_enabled": true}}, "revisions": {"app": "v1"}});
        view(&app).finish_app_load(Ok(served));
        app.sync_mirror();
        let shown = rendered_text(&ctx, |ui| app.cli_tab(ui)).join(" ");
        assert!(shown.contains("Tools connect on the host"), "{shown}");
        assert!(shown.contains("AI and script access"));
        assert!(!shown.contains("No tools connected"));
        assert!(!shown.contains("Copy settings for"));
        assert!(!shown.contains("force stop"));
        assert!(view(&app).drafts.is_empty());
    }

    #[test]
    fn remote_mod_checks_follow_the_host_even_when_the_desktop_has_a_different_connection() {
        let (mut app, commands) = host("https://198.51.100.61:8443");
        app.engine.config().curseforge_key = "local-draft".into();
        assert_eq!(app.mod_checks_available(), None);
        assert!(matches!(commands.try_recv(), Ok(Command::Load(id)) if id == APP_SETTINGS));
        for available in [false, true] {
            view(&app).finish_app_load(Ok(json!({
                "settings": {"app": {}, "passwords": {"curseforge_key": "unset"}},
                "revisions": {"app": "a1", "passwords": "s1"},
                "modChecksAvailable": available,
                "builtInModConnection": available
            })));
            assert_eq!(app.mod_checks_available(), Some(available));
            assert_eq!(app.built_in_mod_connection(), available);
            app.engine.config().curseforge_key.clear();
        }
        for state in ["set", "unset", "unreadable"] {
            view(&app).finish_app_load(Ok(json!({
                "settings": {"app": {}, "passwords": {"curseforge_key": state}},
                "revisions": {"app": "a1", "passwords": "s1"}
            })));
            assert_eq!(app.mod_checks_available(), Some(state == "set"));
            assert!(!app.built_in_mod_connection());
        }
    }

    #[test]
    fn built_in_connections_explicitly_clear_host_only_secrets() {
        let (mut app, _commands) = host("https://198.51.100.61:8443");
        view(&app).settings.insert(
            APP_SETTINGS.into(),
            json!({
                "settings": {
                    "app": {"eos_client_id": "custom", "eos_deployment": "custom"},
                    "passwords": {"curseforge_key": "set", "eos_client_secret": "unreadable"}
                },
                "revisions": {"app": "a1", "passwords": "s1"}
            }),
        );
        view(&app).generation += 1;
        app.sync_mirror();
        for field in ["curseforge_key", "eos_client_secret"] {
            assert!(app.host_connection_hint(field).is_some());
            app.clear_host_connection(field);
            app.sync_mirror();
            app.note_client_app_edits();
            assert!(app.host_connection_hint(field).is_none());
            let view = view(&app);
            let draft = view.draft(APP_SETTINGS, "passwords", field).unwrap();
            assert!(draft.value.is_null());
            assert_eq!(draft.base_revision, "s1");
            assert!(!remote_host::kept_on_disk(draft));
        }
        app.engine.config().curseforge_key = "replacement".into();
        app.note_client_app_edits();
        assert_eq!(
            view(&app).draft(APP_SETTINGS, "passwords", "curseforge_key").unwrap().value,
            "replacement"
        );
    }

    #[test]
    fn the_hosts_app_wide_settings_show_on_its_screens_and_changes_draft_to_it() {
        let (mut app, commands) = host("https://198.51.100.61:8443");
        let served = json!({
            "settings": {
                "app": {
                    "restart_countdown": 15,
                    "global_messages_enabled": true,
                    "global_messages": [],
                    "shared_profiles": [{"id": "rates", "name": "Weekend", "ini": "", "tuning": ""}],
                    "hooks": [{"name": "Ops", "url": "set", "at": 0}],
                },
                "passwords": {"discord_token": "set"},
            },
            "revisions": {"app": "a1", "passwords": "s1"},
        });
        view(&app).settings.insert(APP_SETTINGS.into(), served);
        view(&app).generation += 1;
        app.sync_mirror();
        {
            let config = app.engine.config();
            // What the host has shows, where before it was taken back at once.
            assert!(config.global_messages_enabled);
            assert_eq!(config.shared_profiles[0].name, "Weekend");
            assert_eq!(config.hooks[0].name, "Ops");
            assert!(!config.hooks[0].url.contains("http"), "a link the host keeps is never shown here");
            assert!(config.discord_token.is_empty(), "secrets are write-only");
        }
        // A host-side field becomes a draft for the host; a field of this window's own does not.
        app.engine.config().restart_countdown = 30;
        app.engine.config().ui_scale = 1.5;
        app.touched();
        {
            let view = view(&app);
            let draft = view.draft(APP_SETTINGS, "app", "restart_countdown").expect("drafted for the host");
            assert_eq!(
                (&draft.base, &draft.value, draft.base_revision.as_str()),
                (&json!(15), &json!(30), "a1")
            );
            assert!(view.drafts.iter().all(|d| d.field != "ui_scale"));
            assert!(view.drafts.iter().all(|d| d.field != "hooks"), "an unchanged link list is not sent");
        }
        assert!(app.engine.config().global_messages_enabled, "nothing is taken back");
        // A typed secret is a write-only draft.
        app.engine.config().discord_token = "typed".into();
        app.touched();
        assert_eq!(
            view(&app)
                .draft(APP_SETTINGS, "passwords", "discord_token")
                .map(|d| (d.base.clone(), d.value.clone())),
            Some((Value::Null, json!("typed")))
        );
        // Typing the value back drops the draft.
        app.engine.config().restart_countdown = 15;
        app.touched();
        assert!(view(&app).draft(APP_SETTINGS, "app", "restart_countdown").is_none());
        assert!(commands.try_iter().any(|c| matches!(c, Command::PersistDrafts)));
    }

    #[test]
    fn the_launch_page_takes_the_hosts_addresses_and_cores() {
        let (mut app, commands) = host("https://198.51.100.62:8443");
        let facts = app.client_host_facts(false).expect("a host's screens");
        assert!(!facts.read);
        assert!(facts.cores.is_empty(), "never this PC's cores");
        assert!(commands
            .try_iter()
            .any(|c| matches!(c, Command::Read { operation: "hostFacts", ref path, .. } if path == "/api/host/1/facts")));
        answer(
            &app,
            "facts",
            Ok(json!({"hostName": "rack-7", "addresses": ["10.0.0.7"], "publicAddress": null, "cpuCores": 2, "cpus": [0, 1]})),
        );
        let facts = app.client_host_facts(false).unwrap();
        assert_eq!(
            (facts.name.as_str(), facts.addresses.as_slice(), facts.cores.as_slice()),
            ("rack-7", ["10.0.0.7".to_owned()].as_slice(), [0, 1].as_slice())
        );
    }

    #[test]
    fn a_page_a_hosts_check_points_at_opens_here_and_nothing_is_sent() {
        let (mut app, commands) = host("https://198.51.100.64:8443");
        let index = app.server_by_endpoint("one").unwrap();
        app.current_server = Some(index);
        for (kind, page, tab) in [
            ("open_log", Page::Console, 0),
            ("open_backups", Page::Backups, 0),
            ("open_backup_options", Page::Backups, 3),
            ("open_mods", Page::Mods, 0),
        ] {
            app.client_apply_fix(&open_page(kind, "one").unwrap());
            assert!(app.view == View::Server(index) && app.page == page, "{kind}");
            assert_eq!(app.tab, tab, "{kind}");
        }
        assert!(commands
            .try_iter()
            .all(|c| !matches!(c, Command::Preview { .. } | Command::Call(_))));
        assert!(open_page("restart", "one").is_none());
    }

    #[test]
    fn a_fix_is_asked_of_the_host_and_its_restart_question_names_the_host() {
        let (mut app, commands) = host("https://198.51.100.63:8443");
        answer(
            &app,
            "checks:one",
            Ok(
                json!({"checks": [{"id": "restart:one", "level": "advice", "text": "Restart to use the changes", "fix": {"kind": "restart", "label": "Restart"}}]}),
            ),
        );
        app.client_apply_fix(&checks::Fix::Restart("one".into()));
        let key = match commands.try_iter().find(|c| matches!(c, Command::Preview { .. })) {
            Some(Command::Preview {
                key,
                operation,
                path,
                body,
            }) => {
                assert_eq!(operation, "applyCheckFix");
                assert_eq!(path, "/api/host/1/profiles/one/checks/restart%3Aone/fix");
                assert!(body["requestId"].is_string());
                key
            }
            _ => panic!("the fix goes to the host"),
        };
        answer(&app, &key, Ok(json!({"confirmationRequired": "restart", "update": false})));
        let ctx = egui::Context::default();
        let shown = texts(&ctx, &mut app);
        assert!(shown.iter().any(|t| t == "Restart The Island on Box?"), "{shown:?}");
        assert!(shown.iter().any(|t| t == "Restart on Box"), "{shown:?}");
        assert!(
            !commands.try_iter().any(|c| matches!(c, Command::Call(_))),
            "nothing more until it is confirmed"
        );
        // A check the host doesn't list is not sent.
        app.client_apply_fix(&checks::Fix::Update("one".into()));
        assert!(!commands.try_iter().any(|c| matches!(c, Command::Preview { .. })));
    }

    #[test]
    fn a_fix_this_key_cant_have_done_is_greyed_and_never_sent() {
        use crate::ui::tests::{draw_headless, TALL};
        let (mut app, commands) = host("https://198.51.100.65:8443");
        app.view = View::Server(0);
        app.sync_mirror();
        let fix = |id: &str, kind: &str, label: &str, permission: Value| json!({"id": id, "level": "problem", "text": id, "fix": {"kind": kind, "label": label, "permission": permission}});
        let checks = json!({"checks": [
            fix("steamcmd", "setup_steamcmd", "Set up now", json!("host")),
            fix("folder", "install", "Install", json!("host")),
            fix("stale", "restart", "Restart", json!("operate")),
            fix("runtime", "get_runtime", "Get it", Value::Null),
            fix("ports", "new_ports", "Use free ports", json!("configure")),
            fix("password", "new_password", "New password", json!("configure+credentials")),
            fix("crash-loop", "open_log", "Open log", Value::Null),
        ]});
        answer(&app, "checks:one", Ok(checks));
        let greyed = |app: &mut App| {
            let ctx = egui::Context::default();
            draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_checks(ui, 0));
            let drawn = draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_checks(ui, 0));
            assert!(
                !drawn.named("Open log for The Island").unwrap().2,
                "a page opens whatever the key may do"
            );
            ["Set up now", "Install", "Restart", "Get it", "Use free ports", "New password"].map(|name| drawn.named(name).expect(name).2)
        };
        assert_eq!(greyed(&mut app), [false; 6], "a key with every permission");
        for (refused, expected) in [
            ("steamcmdSetup", [true, true, false, false, false, false]),
            ("start", [false, false, true, false, false, false]),
            ("profileEdit", [false, false, false, false, true, false]),
            ("settingsCopy", [false, false, false, false, false, true]),
        ] {
            view(&app).refused_operations = [refused.to_owned()].into();
            assert_eq!(greyed(&mut app), expected, "a Linux key refused {refused}");
        }
        view(&app).refused_operations.clear();
        view(&app).tool_controls = true;
        assert_eq!(greyed(&mut app), [true, true, false, false, false, false], "a Windows key");
        view(&app).settings.get_mut("one").unwrap()["settings"]["identity_and_network"]["tool_access"] = json!(1);
        assert_eq!(
            greyed(&mut app),
            [true, true, true, false, true, true],
            "a Windows key on a server that is Watch only"
        );
        while commands.try_recv().is_ok() {}
        for (fix, why) in [
            (checks::Fix::SetupSteamCmd, "Do this on Box itself."),
            (checks::Fix::Restart("one".into()), remote_host::NEEDS_CONTROL),
        ] {
            app.client_apply_fix(&fix);
            let toast = crate::engine::lock(&app.engine.toasts).pop_back().map(|toast| toast.text);
            assert_eq!(toast.as_deref(), Some(why));
        }
        assert!(!commands.try_iter().any(|c| matches!(c, Command::Preview { .. })));
    }

    #[test]
    fn a_greyed_folder_box_says_why_beside_it() {
        let (mut app, _commands) = host("https://198.51.100.66:8443");
        view(&app).refused_operations = ["profileImportFiles".to_owned()].into();
        let ctx = egui::Context::default();
        let shown = rendered_text(&ctx, |ui| app.client_import_files(ui, 0, true));
        assert!(shown.iter().any(|text| text == "Do this on Box itself."), "{shown:?}");
    }

    #[test]
    fn a_folder_picker_on_a_hosts_screens_lists_the_hosts_folders() {
        let (mut app, commands) = host("https://198.51.100.64:8443");
        let ctx = egui::Context::default();
        let picker = egui::Id::unique("picker-under-test");
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique("host-folder-browse"), picker));
        assert_eq!(host_browse_open(&ctx), Some(picker));
        let shown = texts(&ctx, &mut app);
        assert!(shown.iter().any(|t| t == "Choose a folder on Box"), "{shown:?}");
        assert!(commands
            .try_iter()
            .any(|c| matches!(c, Command::Read { operation: "folders", ref path, .. } if path == "/api/host/1/folders")));
        answer(
            &app,
            "folders:",
            Ok(json!({"roots": [{"name": "/", "path": "/"}], "places": [{"name": "Servers folder", "path": "/srv/ark"}]})),
        );
        let shown = texts(&ctx, &mut app);
        assert!(shown.iter().any(|t| t == "Servers folder: /srv/ark"), "{shown:?}");
        assert!(shown.iter().any(|t| t == "Whole disks"), "{shown:?}");
    }

    #[test]
    fn an_import_preview_names_each_server_its_folder_and_ports_and_what_is_left_out() {
        let lines = admin_plan_lines(&json!({
            "kind": "install",
            "profiles": [{"name": "Found", "folder": "/srv/found", "port": 7779, "rconPort": 27021}],
            "unmapped": ["ClusterDirOverride: D:\\cluster"],
            "settings": null,
        }));
        assert_eq!(
            lines,
            [
                "Found, in /srv/found, game port 7779, console port 27021",
                "Left out until mapped on the host: ClusterDirOverride: D:\\cluster",
            ]
        );
        assert_eq!(
            admin_plan_lines(&json!({"name": "Alpha", "state": "stopped", "playersOnline": 0})),
            ["Alpha, stopped, 0 players online"]
        );
    }

    #[test]
    fn a_new_server_on_a_host_asks_who_can_join_only_where_the_host_knows_it() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let ctx = egui::Context::default();
        let every = json!(["PC", "PS5", "XSX", "WINGDK"]);
        for (knows, choose, expected) in [
            (true, None, every),
            (true, Some("Steam only"), json!(["PC"])),
            (false, None, Value::Null),
        ] {
            let operations = ["profileCreate", CREATE_PLATFORMS];
            let (mut app, commands) = live_host(&operations[..1 + usize::from(knows)], json!({}));
            app.client_open_import(3);
            let dialog = app.client.as_mut().unwrap().admin.import.as_mut().unwrap();
            (dialog.name, dialog.folder) = ("Fresh".into(), "/srv/ark/fresh".into());
            let mut draw = |ui: &mut Ui| app.client_import_dialog(ui.ctx());
            for _ in 0..2 {
                draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            }
            let shown = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            assert_eq!(shown.named("Every platform").is_some(), knows, "{}", shown.text);
            assert_eq!(shown.text.contains("Who can join"), knows);
            assert_eq!(shown.text.contains(wizard::CONSOLE_MODS), knows);
            if let Some(answer) = choose {
                click_named(&ctx, TALL, answer, &mut draw);
            }
            click_named(&ctx, TALL, "Create on Box", &mut draw);
            let bodies: Vec<Value> = commands
                .try_iter()
                .filter_map(|command| match command {
                    Command::Call(call) if call.operation == "profileCreate" => Some(call.body),
                    _ => None,
                })
                .collect();
            assert_eq!(bodies.len(), 1);
            assert_eq!(bodies[0]["platforms"], expected);
        }
    }

    #[test]
    fn client_server_api_explains_the_windows_host_boundary_for_plugins() {
        use crate::ui::tests::{draw_headless, TALL};
        let (mut app, _commands) = host("https://198.51.100.65:8443");
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let draw = |app: &mut App| draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_server_api(ui, 0));
        let promise = "This page never touches plugin folders on this PC.";

        view(&app).os = "windows".into();
        let windows = draw(&mut app);
        assert!(
            windows.text.contains("Server plugins") && windows.text.contains(promise),
            "{}",
            windows.text
        );
        assert!(
            windows.text.contains("To add or change plugins, open Ark Server Hub on Box."),
            "{}",
            windows.text
        );
        assert!(!windows.text.contains("only manages plugins on Windows"), "{}", windows.text);
        assert!(windows.named("Install from ZIP").is_none() && windows.named("Add plugin").is_none());

        view(&app).os = "linux".into();
        for installed in [false, true] {
            answer(
                &app,
                "serverApi:one",
                Ok(json!({"serverApi": {"installed": installed, "version": "2.11"}})),
            );
            let linux = draw(&mut app);
            assert!(
                linux
                    .text
                    .contains("The Hub only manages plugins on Windows hosts. Box runs Linux.")
                    && linux.text.contains(promise),
                "{}",
                linux.text
            );
            assert!(linux.named("Add plugin").is_none());
            assert_eq!(
                linux.named("Install ArkAPI").is_some(),
                !installed,
                "the host decides, not this page"
            );
            assert_eq!(
                linux.named("More for ArkAPI").is_some(),
                installed,
                "what is there can still be removed"
            );
        }

        view(&app).os.clear();
        let unknown = draw(&mut app);
        assert!(
            unknown.text.contains("If Box runs Windows, open Ark Server Hub there") && unknown.text.contains(promise),
            "{}",
            unknown.text
        );
        assert!(unknown.named("Install from ZIP").is_none() && unknown.named("Add plugin").is_none());
    }

    #[test]
    fn reg_1222_o3_a_hosts_old_answer_gives_no_verdict() {
        use crate::ui::tests::{draw_headless, TALL};
        let (mut app, _commands) = host("https://198.51.100.67:8443");
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        view(&app).os = "windows".into();
        let mut said = |load: bool, latest: &str, problem: Option<&str>| {
            let api = json!({"installed": true, "version": "2.10", "latest": latest, "useServerApi": load, "problem": problem});
            answer(&app, "serverApi:one", Ok(json!({"serverApi": api})));
            draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_server_api(ui, 0)).text
        };
        assert!(said(true, "2.10", None).contains("Up to date"));
        assert!(said(true, "2.11", None).contains("Update available"));
        for latest in ["2.10", "2.11"] {
            let off = said(false, latest, None);
            assert!(!off.contains("Up to date") && !off.contains("Update available"), "{off}");
            assert!(off.contains("Not checked") && !off.contains("2.11"), "{off}");
            let failed = said(true, latest, Some("GitHub couldn't be reached"));
            assert!(!failed.contains("Up to date") && !failed.contains("Update available"), "{failed}");
        }
    }

    #[test]
    fn a_hosts_arkapi_switches_save_and_a_greyed_install_says_why() {
        use crate::ui::tests::{click_named, draw_headless, TALL};
        let (mut app, _commands) = host("https://198.51.100.66:8443");
        view(&app).os = "windows".into();
        answer(&app, "serverApi:one", Ok(json!({"serverApi": {"installed": false}})));
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let running = draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_server_api(ui, 0));
        assert!(running.named("Install ArkAPI").unwrap().2, "a running server holds the install");
        assert!(running.text.contains("Stop the server first."), "{}", running.text);
        view(&app).operations["serverApiInstall"] = json!(0);
        let refused = draw_headless(&ctx, TALL, vec![], &mut |ui| app.client_server_api(ui, 0));
        assert!(refused.named("Install ArkAPI").unwrap().2);
        assert!(
            refused.text.contains("Box needs a newer Ark Server Hub for this."),
            "{}",
            refused.text
        );
        assert!(view(&app).drafts.is_empty(), "looking changes nothing");
        for (drafts, name, field) in [
            (1, "Load plugins when this server starts", "use_server_api"),
            (2, "Update ArkAPI automatically", "auto_update_api"),
        ] {
            click_named(&ctx, TALL, name, &mut |ui| app.client_server_api(ui, 0));
            let view = view(&app);
            assert_eq!(view.draft("one", "launch_and_map", field).unwrap().value, json!(true), "{name}");
            assert_eq!(view.drafts.len(), drafts, "and nothing else");
        }
    }
}
