//! Who's online, who has played, and who's allowed in.
pub(super) mod investigate;
pub(super) mod search;

use super::client::player_ops::{RemoteGlobalPlayers, RemoteInvestigationPoll};
use super::client::Act;
use super::dialogs::Dialog;
use super::theme::*;
use super::{App, Page, View};
use crate::banlist::{self, valid_id};
use crate::config::{HistoryEntry, Server};
use crate::engine::lock;
use crate::engine::State;
use crate::ini;
use eframe::egui::{self, RichText, Ui};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_LIST_BYTES: u64 = 1024 * 1024;
/// How long the lists are trusted while the page is open.
const READ_AGAIN: Duration = Duration::from_secs(30);
/// How long after a read that died before the lists are read again.
const READ_RETRY: Duration = Duration::from_secs(10);
const ADMIN_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const START_FIRST: &str = "Start the server first";
const WAIT_FOR_UPDATE: &str = "Wait for the update to finish";
const INVALID_PLAYER: &str = "This player doesn't have a valid ID";
const TAB_FIND_PLAYER: usize = 5;
/// The check of one player, reached from Find a player and from a player's menu. It has no tab of its own.
const TAB_CHECK_PLAYER: usize = 6;

#[derive(Default)]
pub struct PlayersState {
    loaded: bool,
    /// Whose lists are held, by endpoint. The lists are read off the interface thread.
    loaded_for: Option<String>,
    /// Counts reloads, so a read that was started before one isn't taken as current.
    generation: u64,
    /// Reads under way, by server endpoint, each with the generation it was asked in, and when one was done.
    loading: std::collections::HashMap<String, (u64, Receiver<Answer>)>,
    /// Set when the lists on hand change here, so a read under way then asks for a frame whatever it finds.
    wake: Arc<std::sync::atomic::AtomicBool>,
    /// The tab on screen shows the lists themselves, so they are read again now and then while nothing else is drawn.
    watched: bool,
    /// When a server's read last died without an answer, so the next one waits READ_RETRY.
    read_failed: std::collections::HashMap<String, Instant>,
    /// Servers with a reader thread still running, cleared by the thread itself. Never more than one each.
    in_flight: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Where the lists are read. A read stuck on one server's drive is left to it, and another takes over.
    reader: crate::background::Background,
    /// The admin list link in the settings when the list lives elsewhere, read with the lists.
    outside_link: Option<String>,
    bans: Vec<String>,
    bans_error: Option<String>,
    whitelist: Vec<String>,
    add_id: String,
    /// When Epic was last asked for names, for each server's list.
    names_asked: std::collections::HashMap<String, Instant>,
    /// When the lists on hand were read, and the frame the page was last drawn in.
    loaded_at: Option<Instant>,
    drawn: Option<u64>,
    /// Counts changes to the ban list on hand.
    bans_round: u64,
    /// The history rows that match the search, for that search and history, and the past players the ban menu
    /// offers, for that history and round, as the history can hold a thousand players.
    matching: Option<(String, Arc<Vec<HistoryEntry>>, Vec<usize>)>,
    past: Option<(u64, Arc<Vec<HistoryEntry>>, Vec<usize>)>,
    ban_labels: std::collections::HashMap<String, String>,
    ban_labels_for: (usize, usize, usize),
    search: String,
    admin_url: String,
    /// The game's settings name an admin list. Read once, as this is needed on every frame.
    admin_link_in_ini: bool,
    whitelist_error: Option<String>,
    pub(super) history_error: Option<String>,
    /// The server the link box was last filled for, by its endpoint, as list positions move when a server is removed.
    admin_url_for: Option<String>,
    /// The server an import was started for, which may not be the one on screen when it ends.
    admin_download: Option<(String, Receiver<Result<AdminImport, String>>)>,
    /// Set by a whitelist save that failed, so the page shows the file again instead of a list that isn't in it.
    whitelist_failed: Arc<std::sync::atomic::AtomicBool>,
    /// O6 global player search index and query state (in memory only, cleared on scope/host change).
    global_search: search::GlobalSearchState,
    /// O10 read-only lost character investigation state (in memory only, cleared on scope/host change).
    investigation: investigate::InvestigationState,
    /// Tracks whether `global_search` and `investigation` belong to local desktop or a specific host.
    pub(super) ops_scope: Option<String>,
}

/// What a downloaded admin list holds, and what had to be ignored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdminImport {
    pub ids: Vec<String>,
    pub blank: usize,
    pub invalid: usize,
    pub duplicate: usize,
}

impl AdminImport {
    /// Plain words for the lines left out, or nothing if there were none.
    pub fn ignored(&self) -> String {
        let counts = [(self.invalid, "invalid"), (self.duplicate, "duplicate"), (self.blank, "blank")];
        let parts: Vec<String> = counts
            .iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, kind)| format!("{count} {kind}"))
            .collect();
        if parts.is_empty() {
            String::new()
        } else {
            format!("Ignored lines: {}.", parts.join(", "))
        }
    }

    /// How many admins a merge would leave.
    pub fn merged_with(&self, current: &[String]) -> usize {
        current.len() + self.ids.iter().filter(|id| !current.contains(id)).count()
    }
}

/// Downloads a list of admin IDs, one per line.
fn download_admins(url: &str) -> Result<AdminImport, String> {
    // Over plain http, anyone on the network path could add themselves as an admin.
    if !url.starts_with("https://") {
        return Err("Use a secure link, starting with https://".into());
    }
    crate::net::validate_destination(url)?;
    let request = crate::net::direct_link_agent()
        .get(url)
        .config()
        .https_only(true)
        .timeout_global(Some(ADMIN_LIST_TIMEOUT))
        .build();
    let mut response = request.call().map_err(|e| crate::net::plain_error(&e))?;
    if response.status().is_redirection() {
        return Err("This link redirects. Paste the final secure link to the admin list.".into());
    }
    if response.status() != ureq::http::StatusCode::OK {
        return Err(format!("The admin list download returned HTTP {}", response.status()));
    }
    let text = response
        .body_mut()
        .with_config()
        .limit(MAX_LIST_BYTES)
        .read_to_string()
        .map_err(|e| crate::net::plain_error(&e))?;
    let import = parse_admins(&text);
    if import.ids.is_empty() {
        return Err("That list has no valid admin IDs, so nothing was changed".into());
    }
    Ok(import)
}

fn parse_admins(text: &str) -> AdminImport {
    let mut import = AdminImport::default();
    for line in text.lines().map(str::trim) {
        let id = line.to_lowercase();
        if line.is_empty() {
            import.blank += 1;
        } else if !valid_id(line) {
            import.invalid += 1;
        } else if import.ids.contains(&id) {
            import.duplicate += 1;
        } else {
            import.ids.push(id);
        }
    }
    import
}

/// How a player is written: `Account (Profile) [id]`, leaving out what isn't known or says the same.
fn player_text(account: &str, profile: &str, id: &str) -> String {
    let name = names_text(account, profile);
    if name.is_empty() {
        id.to_string()
    } else {
        format!("{name} [{id}]")
    }
}

fn names_text(account: &str, profile: &str) -> String {
    match (account.trim().is_empty(), profile.trim().is_empty()) {
        (false, false) if !account.eq_ignore_ascii_case(profile) => format!("{account} ({profile})"),
        (false, _) => account.to_string(),
        (true, false) => profile.to_string(),
        (true, true) => String::new(),
    }
}

/// A column of fixed width, so rows drawn on their own still line up.
fn cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, ui.spacing().interact_size.y),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            add(ui);
        },
    );
}

fn history_text(player: &HistoryEntry) -> String {
    player_text(&player.name, &player.profile, &player.id)
}

fn known_player<'a>(server: &'a Server, id: &str) -> Option<&'a HistoryEntry> {
    server.history.iter().find(|h| h.id.eq_ignore_ascii_case(id))
}

fn id_text(server: &Server, id: &str) -> String {
    known_player(server, id).map_or_else(|| id.to_string(), history_text)
}

/// How often the Banned tab asks Epic about players it can't name, and how many at a time.
const NAMES_WAIT: Duration = Duration::from_secs(60);
const MAX_NAME_LOOKUPS: usize = 100;

/// A banned player, using what Epic knows when this server has never seen them.
fn ban_text(server: &Server, id: &str, names: &std::collections::HashMap<String, Option<String>>) -> String {
    let known = known_player(server, id).filter(|h| !h.name.trim().is_empty());
    match names.get(&id.to_lowercase()).filter(|_| known.is_none()) {
        Some(Some(name)) => player_text(name, known_player(server, id).map_or("", |h| &h.profile), id),
        Some(None) => format!("Unknown [{id}]"),
        None => id_text(server, id),
    }
}

/// What was typed into the ban box: an ID, a line from the list, or a name of someone who has played here.
fn find_player(server: &Server, text: &str) -> Result<String, String> {
    let bracketed = text
        .rfind('[')
        .zip(text.rfind(']'))
        .and_then(|(open, close)| text.get(open + 1..close))
        .map(str::trim);
    if let Some(id) = bracketed.filter(|id| valid_id(id)) {
        return Ok(id.to_lowercase());
    }
    if valid_id(text) {
        return Ok(text.to_lowercase());
    }
    let same = |other: &str| other.eq_ignore_ascii_case(text);
    let found: Vec<&str> = server
        .history
        .iter()
        .filter(|h| same(&h.id) || same(&h.name) || same(&h.profile) || same(&history_text(h)))
        .map(|h| h.id.as_str())
        .collect();
    match found[..] {
        [id] => Ok(id.to_lowercase()),
        [] => Err(format!("Nobody called {text} has played here")),
        _ => Err(format!("More than one player is called {text}, so use their ID")),
    }
}

/// The admin list link in the server's settings, as written there. Reads the file, so not for the drawing thread.
fn admin_list_setting(server: &Server) -> Option<String> {
    let text = ini::read_text(&server.ini_dir().join("GameUserSettings.ini")).unwrap_or_default();
    ini::get(&text, "ServerSettings", "AdminListURL").map(|link| link.to_string())
}

/// The files the Banned, Whitelist and Admins tabs show, read together on a worker.
struct Lists {
    bans: Result<Vec<String>, String>,
    whitelist: Result<String, String>,
    admin_link_in_ini: bool,
    /// The link in the server's settings, when its admin list lives somewhere else.
    outside_link: Option<String>,
}

/// What a read found, and when it was done.
type Answer = (Instant, Lists);

/// The bans, why they couldn't be read, the same for the whitelist, whether there is an admin list link, and one elsewhere.
type OnHand = (Vec<String>, Option<String>, Vec<String>, Option<String>, bool, Option<String>);

impl Lists {
    /// As the page holds them.
    fn on_hand(&self) -> OnHand {
        let whitelist = self
            .whitelist
            .as_deref()
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        (
            self.bans.clone().unwrap_or_default(),
            self.bans.as_ref().err().cloned(),
            whitelist,
            self.whitelist.as_ref().err().cloned(),
            self.admin_link_in_ini,
            self.outside_link.clone(),
        )
    }
}

/// Reads the ban file, the whitelist and the admin settings. Any of them can be on a slow or missing drive.
fn read_lists(server: &Server) -> Lists {
    // Until the server has a folder these paths would resolve inside the app's working directory.
    if server.folder.trim().is_empty() {
        return Lists {
            bans: Ok(Vec::new()),
            whitelist: Ok(String::new()),
            admin_link_in_ini: false,
            outside_link: None,
        };
    }
    let mut bans = banlist::read(&server.ban_list()).map_err(|e| e.to_string());
    if let Ok(ids) = &mut bans {
        sort_bans(ids, server);
    }
    let setting = admin_list_setting(server);
    let admin_link_in_ini = setting.as_deref().is_some_and(|url| !url.trim().is_empty());
    let outside_link = setting
        .map(|link| link.trim().trim_matches('"').to_string())
        .filter(|link| !link.is_empty() && !server.manage_admins);
    Lists {
        bans,
        whitelist: ini::read_text(&server.join_list()).map_err(|e| e.to_string()),
        admin_link_in_ini,
        outside_link,
    }
}

impl PlayersState {
    pub(super) fn clear_add_id(&mut self) {
        self.add_id.clear();
    }

    /// On a host's screens: the ban list and whitelist as the host last served them, or why one couldn't be
    /// read. None leaves what is on hand.
    pub(super) fn show_host_lists(
        &mut self,
        endpoint: &str,
        bans: Option<Result<Vec<String>, String>>,
        whitelist: Option<Result<Vec<String>, String>>,
    ) {
        // The two requests finish independently. Only reuse a missing result for the same server.
        if self.loaded_for.as_deref() != Some(endpoint) {
            self.bans.clear();
            self.bans_round += 1;
            self.whitelist.clear();
            self.bans_error = Some("Waiting for the ban list".into());
            self.whitelist_error = Some("Waiting for the whitelist".into());
        }
        match bans {
            Some(Ok(listed)) if self.bans != listed => {
                self.bans = listed;
                self.bans_round += 1;
                self.bans_error = None;
            }
            Some(Ok(_)) => self.bans_error = None,
            Some(Err(why)) => self.bans_error = Some(why),
            None => {}
        }
        match whitelist {
            Some(Ok(listed)) => {
                if self.whitelist != listed {
                    self.whitelist = listed;
                }
                self.whitelist_error = None;
            }
            Some(Err(why)) => self.whitelist_error = Some(why),
            None => {}
        }
        self.loaded_for = Some(endpoint.to_owned());
        self.loaded = true;
    }

    /// True when `endpoint`'s host lists have not yet been applied (for example after `reload()` or server switch).
    pub(super) fn needs_host_lists(&self, endpoint: &str) -> bool {
        !self.loaded || self.loaded_for.as_deref() != Some(endpoint)
    }

    /// A failed or unfinished read must never be treated as a list to replace another server's.
    pub(super) fn can_copy_host_list(&self, endpoint: &str, bans: bool) -> bool {
        !self.needs_host_lists(endpoint)
            && if bans {
                self.bans_error.is_none()
            } else {
                self.whitelist_error.is_none()
            }
    }

    /// The ban list, or else the whitelist, as on hand.
    pub(super) fn listed(&self, bans: bool) -> Vec<String> {
        if bans {
            self.bans.clone()
        } else {
            self.whitelist.clone()
        }
    }

    /// Makes the lists on hand old, so the next frame reads them again.
    #[cfg(test)]
    pub(super) fn read_again_for_test(&mut self) {
        self.loaded_at = None;
    }

    pub fn reload(&mut self) {
        self.loaded = false;
        self.changed_here();
    }

    /// A list on hand was changed and its file is about to be, so an answer already on its way may predate that.
    fn changed_here(&mut self) {
        self.generation += 1;
        self.bans_round += 1;
        self.wake.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn on_hand(&self) -> OnHand {
        (
            self.bans.clone(),
            self.bans_error.clone(),
            self.whitelist.clone(),
            self.whitelist_error.clone(),
            self.admin_link_in_ini,
            self.outside_link.clone(),
        )
    }

    /// Whether the lists on hand are this server's, so a tab that needs them can be drawn.
    fn ready(&self, server: &Server) -> bool {
        self.loaded_for.as_deref() == Some(server.endpoint.as_str())
    }

    /// Whether the lists are this server's and up to date, so a change made to one can be written whole. During a
    /// reload the list on screen may lack what a ban or another save just put in the file, and saving it would undo that.
    fn editable(&self, server: &Server) -> bool {
        self.loaded && self.ready(server)
    }

    /// Takes in a finished read and starts the next one when the lists are out of date. Never waits for a disk.
    fn refresh(&mut self, server: &Server, ctx: &egui::Context) {
        self.refresh_with(server, ctx, read_lists);
    }

    fn refresh_with(&mut self, server: &Server, ctx: &egui::Context, read: fn(&Server) -> Lists) {
        // Reads are kept per server, so one stuck on a dead drive never holds up another's.
        let finished: Vec<(String, u64, Result<Answer, mpsc::TryRecvError>)> = self
            .loading
            .iter()
            .filter_map(|(endpoint, (generation, rx))| match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => None,
                other => Some((endpoint.clone(), *generation, other)),
            })
            .collect();
        for (endpoint, generation, result) in finished {
            self.loading.remove(&endpoint);
            match result {
                // The worker died without answering. Asked again only after a wait, not on every frame.
                Err(_) => {
                    self.read_failed.insert(endpoint, Instant::now());
                }
                // A read that was asked for before the last reload, or for another server, is left out.
                Ok((at, found)) if generation == self.generation && endpoint == server.endpoint => {
                    (
                        self.bans,
                        self.bans_error,
                        self.whitelist,
                        self.whitelist_error,
                        self.admin_link_in_ini,
                        self.outside_link,
                    ) = found.on_hand();
                    self.bans_round += 1;
                    self.read_failed.remove(&endpoint);
                    self.loaded_for = Some(endpoint);
                    self.loaded = true;
                    // It may have waited a while for a frame to take it.
                    self.loaded_at = Some(at);
                }
                Ok(_) => {}
            }
        }
        let waiting = self.read_failed.get(&server.endpoint).is_some_and(|at| at.elapsed() < READ_RETRY);
        if waiting && self.watched {
            ctx.request_repaint_after(READ_RETRY);
        }
        // One reader per server at a time. A read started before the last reload is not asked for again until it
        // ends, as on a stalled drive each new one would only add another blocked thread. Its answer is dropped
        // as out of date, and the next frame starts the read that counts.
        let under_way = self.loading.contains_key(&server.endpoint) || lock(&self.in_flight).contains(&server.endpoint);
        // Read again now and then, as the game and other programs change these files too. Those on hand stay meanwhile.
        let old = self.loaded_at.is_none_or(|at| at.elapsed() >= READ_AGAIN);
        if self.loaded && self.watched {
            // Past the age they are read again at, as a read that finds nothing new has no frame of its own and is
            // taken in by this one, which starts the next.
            ctx.request_repaint_after(no_faster(READ_AGAIN + Duration::from_secs(1)));
        }
        if (!self.editable(server) || old) && !under_way && !waiting {
            self.read_failed.remove(&server.endpoint);
            let (sender, receiver) = mpsc::channel();
            self.loading.insert(server.endpoint.clone(), (self.generation, receiver));
            lock(&self.in_flight).insert(server.endpoint.clone());
            self.wake.store(false, std::sync::atomic::Ordering::SeqCst);
            let before = self.editable(server).then(|| self.on_hand());
            let (server, ctx, in_flight, wake) = (server.clone(), ctx.clone(), Arc::clone(&self.in_flight), Arc::clone(&self.wake));
            self.reader.run(move |free| {
                // Cleared by the worker itself, even if the read panics, and before the window is told.
                let _clear = ClearInFlight(in_flight, server.endpoint.clone());
                let found = read(&server);
                let same = before.is_some_and(|before| before == found.on_hand());
                drop(free);
                let _ = sender.send((Instant::now(), found));
                drop(_clear);
                // The same again is no reason to draw.
                if !same || wake.load(std::sync::atomic::Ordering::SeqCst) {
                    ctx.request_repaint();
                }
            });
        }
    }
}

/// Marks a server's read as ended when dropped, so a worker that panics doesn't leave it marked.
pub(super) struct ClearInFlight(
    pub(super) Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    pub(super) String,
);

impl Drop for ClearInFlight {
    fn drop(&mut self) {
        lock(&self.0).remove(&self.1);
    }
}

fn name_for(server: &Server, id: &str) -> String {
    known_player(server, id).map_or_else(|| id.to_string(), |h| h.name.clone())
}

/// Named players first, by name then ID. A bare ID says little.
fn sort_bans(bans: &mut [String], server: &Server) {
    let names: std::collections::HashMap<String, String> = server
        .history
        .iter()
        .filter(|h| !h.name.trim().is_empty())
        .map(|h| (h.id.to_lowercase(), h.name.to_lowercase()))
        .collect();
    bans.sort_by_cached_key(|id| {
        let id = id.to_lowercase();
        let name = names.get(&id).cloned();
        (name.is_none(), name, id)
    });
}

/// Past players for the ban list's menu, by name, then in-game name, then ID, as places in the history.
fn past_players(history: &[HistoryEntry], banned: &[String]) -> Vec<usize> {
    let banned: std::collections::HashSet<String> = banned.iter().map(|id| id.to_ascii_lowercase()).collect();
    let mut players: Vec<usize> = (0..history.len())
        .filter(|at| !history[*at].id.trim().is_empty() && !banned.contains(&history[*at].id.to_ascii_lowercase()))
        .collect();
    players.sort_by_cached_key(|at| {
        (
            history[*at].name.to_lowercase(),
            history[*at].profile.to_lowercase(),
            history[*at].id.to_lowercase(),
        )
    });
    players
}

/// The history rows whose account name, in-game name or ID holds what was typed.
fn matching_history(history: &[HistoryEntry], text: &str) -> Vec<usize> {
    let term = text.trim().to_lowercase();
    let hit = |h: &HistoryEntry| term.is_empty() || [&h.name, &h.profile, &h.id].iter().any(|part| part.to_lowercase().contains(&term));
    (0..history.len()).filter(|at| hit(&history[*at])).collect()
}

/// How a player is shown in the history: `Account (Profile)`, or the ID when neither is known.
fn history_name(player: &HistoryEntry) -> String {
    let name = names_text(player.name.trim(), player.profile.trim());
    if name.is_empty() {
        player.id.clone()
    } else {
        name
    }
}

pub(super) fn live_player_refusal(state: State, down: bool, online: bool, id: &str) -> Option<&'static str> {
    if state != State::Running {
        Some(START_FIRST)
    } else if down {
        Some("Wait for the console to reconnect")
    } else if !online {
        Some("This player is offline")
    } else if !crate::rcon::safe_player_id(id) {
        Some(INVALID_PLAYER)
    } else {
        None
    }
}

fn ban_dialog(banned: bool, index: usize, id: &str, name: &str) -> Dialog {
    let (id, name) = (id.to_string(), name.to_string());
    if banned {
        Dialog::ConfirmUnban { index, id, name }
    } else {
        Dialog::ConfirmBan { index, id, name }
    }
}

/// When a player was seen, as the other pages write times. Text that isn't a time is shown as it is.
fn seen_text(seen: &str) -> String {
    let trimmed = seen.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return moment_text(dt.with_timezone(&chrono::Local).naive_local());
    }
    chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M").map_or_else(|_| seen.to_string(), moment_text)
}

/// What the box for adding a player asks for.
impl App {
    fn online_tab(&mut self, ui: &mut Ui, index: usize) {
        let (players, state, down) = {
            let live = self.engine.live();
            let Some(l) = live.get(index) else { return };
            (l.players.clone(), l.state, l.console_down)
        };
        let stopped = state == State::Stopped;
        let problem = self.local_console_problem(index);
        if let Some(count) = self.remote_online(index).filter(|&n| n > 0 && players.is_empty() && !stopped) {
            card(ui, |ui| {
                card_title(ui, &format!("{count} online"));
                ui.label(RichText::new("The host has not provided player names yet.").color(MUTED));
                if self.client_has_history() && ui.button("View player history").clicked() {
                    self.players.clear_add_id();
                    self.tab = 1;
                }
            });
            return;
        }
        if players.is_empty() {
            let unavailable = problem.or_else(|| self.remote_roster_problem(index));
            card(ui, |ui| {
                card_title(
                    ui,
                    if stopped {
                        "Server offline"
                    } else if unavailable.is_some() {
                        "Player list unavailable"
                    } else if down {
                        "Waiting for the console"
                    } else {
                        "No players online"
                    },
                );
                let why = if stopped {
                    "The server is stopped. Start it to see who's online."
                } else if let Some(reason) = unavailable {
                    reason
                } else if down {
                    "The player list will refresh when the server console reconnects."
                } else {
                    "Nobody is online yet. Players show here as they join."
                };
                ui.label(RichText::new(why).color(MUTED));
                ui.horizontal_wrapped(|ui| {
                    if problem.is_some() && !stopped && ui.button("Open Launch options").clicked() {
                        self.open_page(super::Page::Launch);
                    } else if (stopped || (problem.is_none() && down)) && ui.button("Open Overview").clicked() {
                        self.open_page(super::Page::Overview);
                    }
                    if (!self.on_client() || self.client_has_history()) && ui.button("View player history").clicked() {
                        self.players.clear_add_id();
                        self.tab = 1;
                    }
                });
            });
            return;
        }
        if let Some(problem) = problem {
            banner(ui, WARN, &format!("{problem} This list may be out of date."), None);
        } else if down {
            banner(ui, WARN, "The console is disconnected. This list may be out of date.", None);
        }
        let kick_refusal = self.client_why("playerKick");
        let ban_refusal = self.client_why("bansEdit").and_then(|_| self.client_why("playerBan"));
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for player in players {
                // A refresh can put another player under the pointer or an open context menu.
                ui.push_id(("online-player", &player.id), |ui| {
                    card(ui, |ui| {
                        ui.horizontal(|ui| {
                            let width = (ui.available_width() - 195.0).max(80.0);
                            ui.allocate_ui_with_layout(egui::vec2(width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                                ui.set_width(width);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let name = ui
                                    .add(
                                        egui::Label::new(both_ways(ui, RichText::new(&player.name).strong()))
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                    )
                                    .on_hover_text("Right-click for more");
                                context_menu(&name, |ui| self.player_menu(ui, index, &player.id, &player.name));
                                ui.add(egui::Label::new(RichText::new(&player.id).monospace().color(MUTED)).truncate());
                            });
                            row_menu(ui, &player.id, &player.name, |ui| {
                                self.player_menu(ui, index, &player.id, &player.name)
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let valid = valid_id(&player.id);
                                let ban_why = (!valid).then_some(INVALID_PLAYER).or(ban_refusal.as_deref());
                                if danger_if(ui, ban_why.is_none(), "Ban")
                                    .on_disabled_hover_text(ban_why.unwrap_or_default())
                                    .clicked()
                                {
                                    self.dialog = Some(ban_dialog(false, index, &player.id, &player.name));
                                }
                                let why = problem
                                    .or_else(|| live_player_refusal(state, down, true, &player.id))
                                    .or(kick_refusal.as_deref());
                                if ui
                                    .add_enabled(why.is_none(), egui::Button::new("Kick"))
                                    .on_disabled_hover_text(why.unwrap_or_default())
                                    .clicked()
                                {
                                    self.kick_player(index, &player.id, &player.name);
                                }
                            });
                        });
                    })
                });
            }
        });
    }

    /// True when the server's admin list lives somewhere else, so this app mustn't replace it.
    fn has_outside_admin_list(&self, server: &Server) -> bool {
        !server.manage_admins && self.players.admin_link_in_ini
    }

    fn history_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let outside_list = self.has_outside_admin_list(server);
        let history = Arc::clone(&server.history);
        if history.is_empty() {
            card(ui, |ui| {
                card_title(ui, "No player history yet");
                ui.label(RichText::new("Once someone joins, you can look up their name, player ID and previous visits here.").color(MUTED));
                if (!self.on_client() || self.client_can_global_search()) && ui.button("Search all servers").clicked() {
                    self.players.clear_add_id();
                    self.tab = TAB_FIND_PLAYER;
                }
            });
            return;
        }
        let mut open_all_servers = false;
        let (term, matching) = ui
            .horizontal_wrapped(|ui| {
                ui.add(
                    search_field(&mut self.players.search)
                        .hint_text("Search by name or ID")
                        .desired_width(280.0),
                );
                if !self.players.search.is_empty() && ui.button("Clear search").clicked() {
                    self.players.search.clear();
                }
                if (!self.on_client() || self.client_can_global_search()) && ui.button("Search all servers").clicked() {
                    open_all_servers = true;
                }
                let search = &self.players.search;
                let (term, _, matching) = match self
                    .players
                    .matching
                    .take()
                    .filter(|(term, of, _)| term == search && Arc::ptr_eq(of, &history))
                {
                    Some(known) => known,
                    None => (search.clone(), history.clone(), matching_history(&history, search)),
                };
                let count = if search.trim().is_empty() {
                    plural(history.len(), "player")
                } else {
                    format!("{} of {} players", matching.len(), history.len())
                };
                ui.label(RichText::new(count).color(MUTED));
                (term, matching)
            })
            .inner;
        if open_all_servers {
            if !self.players.search.trim().is_empty() {
                self.players.global_search.set_term(self.players.search.clone());
            }
            self.players.matching = Some((term, history, matching));
            self.players.clear_add_id();
            self.tab = TAB_FIND_PLAYER;
            return;
        }
        if matching.is_empty() {
            self.players.matching = Some((term, history, matching));
            ui.label(RichText::new("Nobody matches that search.").color(MUTED));
            return;
        }
        // Fixed columns, so the rows in view line up with the titles however far the list is scrolled.
        const VISITS: f32 = 60.0;
        const SEEN: f32 = 165.0;
        const ACTIONS: f32 = 255.0;
        /// What a time takes, the menu on its own, and the least a name gets.
        const SEEN_LEAST: f32 = 150.0;
        const MENU: f32 = 40.0;
        const PLAYER_LEAST: f32 = 120.0;
        let gap = ui.spacing().item_spacing.x;
        let room = ui.available_width() - VISITS - gap * 5.0 - 20.0;
        // With no room for the two buttons, what they do is in the row's menu.
        let buttons = room >= PLAYER_LEAST + SEEN_LEAST * 2.0 + ACTIONS;
        let actions = if buttons { ACTIONS } else { MENU };
        let seen = ((room - PLAYER_LEAST - actions) / 2.0).clamp(60.0, SEEN);
        let player = (room - seen * 2.0 - actions).max(PLAYER_LEAST);
        ui.horizontal(|ui| {
            for (title, width) in [("Player", player), ("Visits", VISITS), ("First seen", seen), ("Last seen", seen)] {
                cell(ui, width, |ui| {
                    ui.label(RichText::new(title).small().strong().color(MUTED));
                });
            }
        });
        let ban_refusal = self.client_why("bansEdit").and_then(|_| self.client_why("playerBan"));
        let unban_refusal = self.client_why("bansEdit").and_then(|_| self.client_why("playerUnban"));
        let admin_refusal = self.client_why("adminsEdit");
        let row_height = ui.spacing().interact_size.y;
        // The history can hold 1000 players, so only the rows in view are laid out.
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, row_height, matching.len(), |ui, rows| {
                for entry in matching[rows].iter().map(|at| &history[*at]) {
                    ui.push_id(("history-player", &entry.id), |ui| {
                        ui.horizontal(|ui| {
                            // A player who never gave a name would be an empty cell with nothing to right click.
                            let shown = history_name(entry);
                            cell(ui, player, |ui| {
                                let name = ui
                                    .add(
                                        egui::Label::new(both_ways(ui, RichText::new(&shown)))
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                    )
                                    .on_hover_text(&entry.id);
                                context_menu(&name, |ui| self.player_menu(ui, index, &entry.id, &entry.name));
                            });
                            cell(ui, VISITS, |ui| {
                                ui.label(entry.sessions.to_string());
                            });
                            cell(ui, seen, |ui| {
                                ui.add(egui::Label::new(seen_text(&entry.first_seen)).truncate());
                            });
                            cell(ui, seen, |ui| {
                                ui.add(egui::Label::new(seen_text(&entry.last_seen)).truncate());
                            });
                            row_menu(ui, &entry.id, &shown, |ui| self.player_menu(ui, index, &entry.id, &entry.name));
                            if !buttons {
                                return;
                            }
                            let valid = valid_id(&entry.id);
                            let readable = self.players.ready(server) && self.players.bans_error.is_none();
                            let banned = readable && self.players.bans.iter().any(|b| b.eq_ignore_ascii_case(&entry.id));
                            let ban_why = if !valid {
                                Some(INVALID_PLAYER)
                            } else if banned {
                                unban_refusal.as_deref()
                            } else if !readable {
                                Some("Ban list unavailable")
                            } else {
                                ban_refusal.as_deref()
                            };
                            let button = if banned {
                                ui.add_enabled(ban_why.is_none(), egui::Button::new("Unban"))
                            } else {
                                danger_if(ui, ban_why.is_none(), "Ban")
                            };
                            if button.on_disabled_hover_text(ban_why.unwrap_or_default()).clicked() {
                                self.dialog = Some(ban_dialog(banned, index, &entry.id, &entry.name));
                            }
                            let admin = server.manage_admins && server.admins.iter().any(|a| a.eq_ignore_ascii_case(&entry.id));
                            let admin_why = (!valid).then_some(INVALID_PLAYER).or(admin_refusal.as_deref());
                            if !outside_list
                                && ui
                                    .add_enabled(
                                        admin_why.is_none(),
                                        egui::Button::new(if admin { "Remove admin" } else { "Make admin" }),
                                    )
                                    .on_disabled_hover_text(admin_why.unwrap_or_default())
                                    .clicked()
                            {
                                self.ask_admin(index, server, &entry.id, !admin);
                            }
                        })
                    });
                }
            });
        self.players.matching = Some((term, history, matching));
    }

    /// An editable list of player IDs. Returns the ID to remove and whether one was added.
    /// `asks_first` says the caller confirms a removal, so the button doesn't have to.
    #[allow(clippy::too_many_arguments)]
    fn id_list(
        ui: &mut Ui,
        text: &dyn Fn(&str) -> String,
        ids: &[String],
        add_id: Option<&mut String>,
        add_label: &str,
        history_picker: Option<&[HistoryEntry]>,
        asks_first: bool,
    ) -> (Option<String>, bool) {
        let by_name = history_picker.is_none();
        let editable = add_id.is_some();
        let mut removed = None;
        let mut added = false;
        ui.horizontal_wrapped(|ui| {
            let Some(add_id) = add_id else { return };
            let hint = if by_name { "Player ID or name" } else { "Player ID" };
            let input = ui.add(egui::TextEdit::singleline(add_id).hint_text(hint).desired_width(320.0));
            let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let id = add_id.trim();
            let duplicate = !id.is_empty() && ids.iter().any(|i| i.eq_ignore_ascii_case(id));
            let usable = !id.is_empty() && (by_name || valid_id(id)) && !duplicate;
            added = ui
                .add_enabled(usable, egui::Button::new(add_label))
                .on_disabled_hover_text("Enter a player who isn't on the list yet")
                .clicked()
                || (enter && usable);
            if enter {
                input.request_focus();
            }
            if let Some(history) = history_picker.filter(|history| !history.is_empty()) {
                ui.menu_button("Choose from history", |ui| {
                    ui.set_width((ui.ctx().content_rect().width() - 32.0).clamp(120.0, 460.0));
                    egui::ScrollArea::vertical().max_height(300.0).show_rows(
                        ui,
                        ui.spacing().interact_size.y,
                        history.len(),
                        |ui, rows| {
                            for player in &history[rows] {
                                let usable = valid_id(&player.id) && !ids.iter().any(|id| id.eq_ignore_ascii_case(&player.id));
                                let name = history_text(player);
                                if ui
                                    .add_enabled(
                                        usable,
                                        egui::Button::selectable(false, both_ways(ui, RichText::new(&name))).truncate(),
                                    )
                                    .on_hover_text(&name)
                                    .on_disabled_hover_text("Already on the list or missing a valid player ID")
                                    .clicked()
                                {
                                    add_id.clone_from(&player.id);
                                    // Choosing a player only fills the field. Adding still takes a separate action.
                                    added = false;
                                    ui.close();
                                }
                            }
                        },
                    );
                });
            }
            if duplicate {
                ui.label(RichText::new("This player is already on the list.").color(MUTED));
            } else if !by_name && !add_id.trim().is_empty() && !valid_id(add_id.trim()) {
                ui.label(RichText::new(banlist::ID_HELP).color(BAD));
            }
        });
        if ids.is_empty() {
            let hint = if !editable {
                "Nobody is on this list yet."
            } else if by_name {
                "Nobody is banned. Enter a player ID or an exact name from History."
            } else {
                "Nobody is on this list yet. You can copy a player ID from the menu beside a name in Online or History."
            };
            ui.label(RichText::new(hint).color(MUTED));
        }
        // A ban list can hold a thousand players, so only the rows in view are laid out.
        let row_height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, row_height, ids.len(), |ui, rows| {
                for id in &ids[rows] {
                    ui.horizontal(|ui| {
                        // Keep each virtual row one line tall, with space for the longer confirmation label.
                        let width = (ui.available_width() - if editable { 114.0 } else { 0.0 }).max(60.0);
                        cell(ui, width, |ui| {
                            let label = text(id);
                            ui.add(egui::Label::new(both_ways(ui, RichText::new(&label))).truncate())
                                .on_hover_text(label);
                        });
                        if !editable {
                            return;
                        }
                        let clicked = ui
                            .push_id(id, |ui| {
                                if asks_first {
                                    ui.button(if by_name { "Unban" } else { "Remove" }).clicked()
                                } else {
                                    remove_button(ui, id)
                                }
                            })
                            .inner;
                        if clicked {
                            removed = Some(id.clone());
                        }
                    });
                }
            });
        (removed, added)
    }

    fn needs_list_folder(&mut self, ui: &mut Ui, server: &Server, message: &str) -> bool {
        // A connected host owns the files and may omit its local paths.
        if self.on_client() || !server.folder.trim().is_empty() {
            return false;
        }
        if banner(ui, WARN, message, Some("Open Overview")) {
            self.open_page(super::Page::Overview);
        }
        true
    }

    fn bans_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        if self.needs_list_folder(ui, server, "Choose an install folder to view and manage banned players.") {
            return;
        }
        // An empty list here would look as if the bans had gone.
        if let Some(error) = self.players.bans_error.clone() {
            banner(
                ui,
                BAD,
                &format!("The ban list couldn't be read, so it can't be shown right now: {error}"),
                None,
            );
            return;
        }
        let copy_refusal = self.client_why("bansEdit");
        let ban_refusal = copy_refusal.as_ref().and_then(|_| self.client_why("playerBan"));
        let unban_refusal = copy_refusal.as_ref().and_then(|_| self.client_why("playerUnban"));
        let read_only = ban_refusal.is_some() && unban_refusal.is_some();
        if read_only {
            if let Some(why) = ban_refusal.as_deref().or(copy_refusal.as_deref()) {
                banner(ui, MUTED, &format!("This ban list is read-only. {why}"), None);
            }
        }
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &format!("Banned players: {}", self.players.bans.len()));
            if icon_button_if(
                ui,
                copy_refusal.is_none() && self.has_other_servers(),
                icon::COPY,
                "Copy the ban list to other servers",
                Look::Plain,
            )
            .on_disabled_hover_text(copy_refusal.as_deref().unwrap_or(super::menus::NO_OTHERS))
            .clicked()
            {
                self.copy_list(index, "ban list", Server::ban_list);
            }
        });
        // Borrowed, not copied, as this list can hold a thousand players and is drawn on every frame.
        let ids = &self.players.bans;
        let (state, down) = self
            .engine
            .live()
            .get(index)
            .map_or((State::Stopped, false), |live| (live.state, live.console_down));
        let how = if state.is_steam_job() {
            "The server is updating, so the ban list can't be changed right now."
        } else if state == State::Stopped {
            "Bans and unbans go straight into the ban file."
        } else if down {
            "The console isn't connected. Offline players can still be changed, but anyone online needs the console."
        } else {
            "Players who are online are banned through the console. Offline players are changed in the ban file."
        };
        ui.label(RichText::new(how).color(MUTED));
        let mut picked = None;
        if ban_refusal.is_none() && !server.history.is_empty() {
            let (known, round) = (&mut self.players.past, self.players.bans_round);
            ui.menu_button("Pick a past player", |ui| {
                if !known
                    .as_ref()
                    .is_some_and(|(of, history, _)| *of == round && Arc::ptr_eq(history, &server.history))
                {
                    *known = Some((round, server.history.clone(), past_players(&server.history, ids)));
                }
                let players = known.as_ref().map_or(&[][..], |(.., players)| players.as_slice());
                if players.is_empty() {
                    ui.label("No more players from History to ban.");
                    return;
                }
                ui.set_width((ui.ctx().content_rect().width() - 32.0).clamp(120.0, 460.0));
                // The history can hold 1000 players, so only the rows in view are laid out.
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show_rows(ui, ui.spacing().interact_size.y, players.len(), |ui, rows| {
                        for player in players[rows].iter().map(|at| &server.history[*at]) {
                            ui.push_id(&player.id, |ui| {
                                let name = history_text(player);
                                if ui
                                    .add_enabled(
                                        valid_id(&player.id),
                                        egui::Button::selectable(false, both_ways(ui, RichText::new(&name))).truncate(),
                                    )
                                    .on_hover_text(&name)
                                    .on_disabled_hover_text(INVALID_PLAYER)
                                    .clicked()
                                {
                                    picked = Some(player);
                                    ui.close();
                                }
                            });
                        }
                    });
            });
        }
        if let Some(player) = picked {
            self.dialog = Some(Dialog::ConfirmBan {
                index,
                name: history_text(player),
                id: player.id.to_lowercase(),
            });
        }
        if self
            .players
            .names_asked
            .get(&server.endpoint)
            .is_none_or(|at| at.elapsed() >= NAMES_WAIT)
        {
            self.players.names_asked.insert(server.endpoint.clone(), Instant::now());
            let found = lock(&self.engine.eos_names);
            let missing = ids
                .iter()
                .filter(|id| !found.contains_key(&id.to_lowercase()) && known_player(server, id).is_none_or(|h| h.name.trim().is_empty()));
            let missing: Vec<String> = missing.take(MAX_NAME_LOOKUPS).cloned().collect();
            drop(found);
            self.engine.look_up_names(missing);
        }
        let names = lock(&self.engine.eos_names);
        // Only worked out when something changes, as this list can hold a thousand players.
        let source = (index, names.len(), Arc::as_ptr(&server.history) as usize);
        if self.players.ban_labels_for != source {
            self.players.ban_labels_for = source;
            self.players.ban_labels.clear();
        }
        for id in ids
            .iter()
            .filter(|id| !self.players.ban_labels.contains_key(*id))
            .collect::<Vec<_>>()
        {
            self.players.ban_labels.insert(id.clone(), ban_text(server, id, &names));
        }
        drop(names);
        let labels = &self.players.ban_labels;
        let (removed, added) = Self::id_list(
            ui,
            &|id: &str| labels.get(id).cloned().unwrap_or_else(|| id.to_string()),
            ids,
            (!read_only).then_some(&mut self.players.add_id),
            "Ban",
            None,
            true,
        );
        if let Some(id) = removed {
            self.dialog = Some(Dialog::ConfirmUnban {
                index,
                name: id_text(server, &id),
                id,
            });
        }
        if added {
            // What was typed stays when it isn't found, so it can be corrected.
            let typed = self.players.add_id.trim().to_string();
            match find_player(server, &typed) {
                Ok(id) if !valid_id(&id) => self.engine.toast(banlist::ID_HELP),
                Ok(id) if ids.iter().any(|i| i.eq_ignore_ascii_case(&id)) => {
                    self.engine.toast(format!("{} is already in the ban list", id_text(server, &id)))
                }
                Ok(id) => {
                    self.players.add_id.clear();
                    self.dialog = Some(Dialog::ConfirmBan {
                        index,
                        name: id_text(server, &id),
                        id,
                    });
                }
                Err(why) => self.engine.toast(why),
            }
        }
    }

    fn whitelist_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        let mut exclusive = server.exclusive_join;
        if tick(ui, &mut exclusive, "Only let these players join").changed() {
            self.edit(index, |s| {
                s.exclusive_join = exclusive;
                true
            });
        }
        ui.label(RichText::new("Players on this list can also join when the server is full. Changes apply after a restart.").color(MUTED));
        let setup = if exclusive {
            "Choose an install folder and add players to the whitelist before starting the server, or nobody may be able to join."
        } else {
            "Choose an install folder to view and manage the whitelist."
        };
        if self.needs_list_folder(ui, server, setup) {
            return;
        }
        // An empty list here would look real, and the next change would overwrite the file.
        if let Some(error) = self.players.whitelist_error.clone() {
            banner(
                ui,
                BAD,
                &format!("The whitelist couldn't be read, so it can't be changed right now: {error}"),
                None,
            );
            return;
        }
        // While the file is read again the list shown may be older than the file, and saving it would undo newer entries.
        if !self.players.editable(server) {
            super::theme::busy_line(ui, RichText::new("Reading the whitelist again...").color(MUTED));
            return;
        }
        if exclusive && self.players.whitelist.is_empty() {
            banner(ui, WARN, "The list is empty, so nobody may be able to join while this is on.", None);
        }
        let refusal = self.client_why("playerWhitelistEdit");
        if let Some(why) = &refusal {
            banner(ui, MUTED, &format!("This whitelist is read-only. {why}"), None);
        }
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &format!("Whitelisted players: {}", self.players.whitelist.len()));
            if icon_button_if(
                ui,
                refusal.is_none() && self.has_other_servers(),
                icon::COPY,
                "Copy the whitelist to other servers",
                Look::Plain,
            )
            .on_disabled_hover_text(refusal.as_deref().unwrap_or(super::menus::NO_OTHERS))
            .clicked()
            {
                self.copy_list(index, "whitelist", Server::join_list);
            }
        });
        let (removed, added) = Self::id_list(
            ui,
            &|id: &str| id_text(server, id),
            &self.players.whitelist,
            refusal.is_none().then_some(&mut self.players.add_id),
            "Add",
            Some(&server.history),
            false,
        );
        let mut edits = Vec::new();
        if let Some(id) = removed {
            edits.push((id, false));
        }
        if added {
            let id = std::mem::take(&mut self.players.add_id).trim().to_string();
            edits.push((id, true));
        }
        if !edits.is_empty() {
            if !self.on_client() {
                for (id, add) in &edits {
                    if *add {
                        self.players.whitelist.push(id.clone());
                    } else {
                        self.players.whitelist.retain(|b| b != id);
                    }
                }
                self.players.changed_here();
            }
            self.save_whitelist(ui.ctx(), server, edits, None);
        }
    }

    /// Applies just the chosen differences, in order with bulk copies. `done` is said once the change is in
    /// the file. If the write fails, that is said instead and the page reads the file again.
    fn save_whitelist(&mut self, ctx: &egui::Context, server: &Server, edits: Vec<(String, bool)>, done: Option<String>) {
        if !self.players.editable(server) {
            return;
        }
        // On a host's screens the host changes its own file.
        if self.on_client() {
            let index = self.engine.config().servers.iter().position(|s| s.endpoint == server.endpoint);
            if let Some(index) = index {
                self.client_whitelist(index, &edits);
            }
            return;
        }
        if !self.engine.has_folder(server) {
            self.players.whitelist_failed.store(true, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        let (engine, failed, ctx) = (self.engine.clone(), self.players.whitelist_failed.clone(), ctx.clone());
        self.engine.change_whitelist(server, edits, move |result| {
            match result {
                Ok(()) => done.into_iter().for_each(|message| engine.toast(message)),
                Err(error) => {
                    engine.toast(error);
                    failed.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            ctx.request_repaint();
        });
    }

    /// Buttons that ban or unban on this server's cluster or on every server, for the question about one. True
    /// when one was pressed.
    pub(super) fn ban_everywhere(&mut self, ui: &mut Ui, index: usize, id: &str, name: &str, banned: bool) -> bool {
        let (cluster, members, all, here, partial) = {
            let config = self.engine.config();
            let cluster = config.servers.get(index).map(|s| s.cluster_id.clone()).unwrap_or_default();
            let configured = |s: &Server| !s.folder.trim().is_empty();
            let all = config.servers.iter().filter(|s| configured(s)).count();
            (
                cluster.clone(),
                config
                    .servers
                    .iter()
                    .filter(|s| !cluster.is_empty() && s.cluster_id == cluster && configured(s))
                    .count(),
                all,
                config.servers.get(index).is_some_and(configured),
                all < config.servers.len(),
            )
        };
        let verb = if banned { "Ban" } else { "Unban" };
        let mut chosen = None;
        if members > 1 && members < all && ui.button(format!("{verb} on this cluster")).clicked() {
            chosen = Some(Some(cluster.as_str()));
        }
        let scope = if partial { "all configured servers" } else { "every server" };
        if all > usize::from(here)
            && ui
                .button(format!("{verb} on {scope}"))
                .on_hover_text("Running servers are told straight away")
                .clicked()
        {
            chosen = Some(None);
        }
        let Some(cluster) = chosen else { return false };
        self.engine.set_banned_on_all(cluster, id, name, banned);
        if !here {
            return true;
        }
        self.players.bans.retain(|b| !b.eq_ignore_ascii_case(id));
        if banned {
            self.players.bans.push(id.to_string());
        }
        self.players.changed_here();
        true
    }

    pub(super) fn unban_player(&mut self, index: usize, id: &str) {
        self.engine.set_banned(index, id, false);
        self.players.bans.retain(|b| !b.eq_ignore_ascii_case(id));
        self.players.changed_here();
    }

    pub(super) fn ban_player(&mut self, index: usize, id: &str) {
        self.engine.set_banned(index, id, true);
        if !self.players.bans.iter().any(|b| b.eq_ignore_ascii_case(id)) {
            self.players.bans.push(id.to_string());
        }
        self.players.changed_here();
    }

    /// Admin rights matter, so changes are confirmed first.
    fn ask_admin(&mut self, index: usize, server: &Server, id: &str, admin: bool) {
        self.dialog = Some(Dialog::ConfirmAdmin {
            index,
            id: id.to_string(),
            name: name_for(server, id),
            admin,
        });
    }

    pub(super) fn finish_admin_import(&mut self, index: usize, import: &AdminImport, replace: bool) {
        self.edit(index, |s| {
            s.manage_admins = true;
            if replace {
                s.admins.clear();
            }
            for id in &import.ids {
                if !s.admins.iter().any(|a| a.eq_ignore_ascii_case(id)) {
                    s.admins.push(id.clone());
                }
            }
            true
        });
        self.engine.toast(
            format!("Imported {} admins. {}", import.ids.len(), import.ignored())
                .trim_end()
                .to_string(),
        );
    }

    pub(super) fn set_admin(&mut self, index: usize, id: &str, admin: bool) {
        self.edit(index, |s| {
            s.manage_admins = true;
            s.admins.retain(|a| !a.eq_ignore_ascii_case(id));
            if admin {
                s.admins.push(id.to_string());
            }
            true
        });
    }

    fn admin_row(&mut self, ui: &mut Ui, index: usize, server: &Server, id: &str) {
        if !valid_id(id) {
            menu_item_if(ui, false, "Admin status unavailable", INVALID_PLAYER);
        } else if self.has_outside_admin_list(server) {
            if menu_item(ui, "Manage admin status...") {
                self.view = View::Server(index);
                self.page = Page::Players;
                self.players.clear_add_id();
                self.tab = 4;
            }
        } else {
            let admin = server.manage_admins && server.admins.iter().any(|a| a.eq_ignore_ascii_case(id));
            if menu_item(ui, if admin { "Revoke admin status" } else { "Grant admin status" }) {
                self.ask_admin(index, server, id, !admin);
            }
        }
    }

    /// Reads the lists again when one was changed elsewhere or a save of one failed.
    fn sync_player_lists(&mut self) {
        if self.engine.bans_changed.swap(false, Relaxed) | self.players.whitelist_failed.swap(false, Relaxed) {
            self.players.reload();
        }
    }

    pub(super) fn local_player_problem(&self, index: usize, id: &str) -> Option<&'static str> {
        self.local_console_problem(index).or_else(|| {
            let live = self.engine.live();
            let Some(entry) = live.get(index) else { return Some(START_FIRST) };
            let online = entry.players.iter().any(|p| p.id.eq_ignore_ascii_case(id));
            live_player_refusal(entry.state, entry.console_down, online, id)
        })
    }

    fn kick_player(&mut self, index: usize, id: &str, name: &str) {
        if !self.on_client() {
            if let Some(reason) = self.local_player_problem(index, id) {
                self.engine.toast_error(reason);
                return;
            }
        }
        if !self.client_act(Some(index), Act::Kick(id.to_owned())) {
            self.engine.send_command(index, format!("KickPlayer {id}"));
            self.engine.toast(format!("Kicking {name}"));
        }
    }

    /// Everything you can do to one player, online or not.
    pub(super) fn player_menu(&mut self, ui: &mut Ui, index: usize, id: &str, name: &str) {
        if self.on_client() {
            self.client_player_menu(ui, index, id, name);
            return;
        }
        let Some(server) = self.view_of(index) else { return };
        self.sync_player_lists();
        self.players.watched = false;
        self.players.refresh(&server, ui.ctx());
        let (state, down, online) = self.engine.live().get(index).map_or((State::Stopped, false, false), |l| {
            (l.state, l.console_down, l.players.iter().any(|p| p.id.eq_ignore_ascii_case(id)))
        });
        let updating = matches!(state, State::Updating | State::Installing);
        menu_header(
            ui,
            name,
            if online { "Online" } else { "Offline" },
            if online { GOOD } else { MUTED },
        );
        menu_line(ui);
        let valid = valid_id(id);
        let live_why = self
            .local_console_problem(index)
            .or_else(|| live_player_refusal(state, down, online, id));
        if menu_item_if(ui, live_why.is_none(), "Send message...", live_why.unwrap_or_default()) {
            self.dialog = Some(Dialog::MessagePlayer {
                index,
                id: id.to_string(),
                name: name.to_string(),
                text: String::new(),
            });
        }
        let has_folder = !server.folder.trim().is_empty();
        if menu_item_if(
            ui,
            has_folder || !server.backup_dir.trim().is_empty(),
            "Find in backups...",
            "Choose an install or backup folder first",
        ) {
            self.dialog = Some(Dialog::find_player(index, &server.endpoint, id));
        }
        if menu_item_if(ui, valid, "Check and restore...", INVALID_PLAYER) {
            self.start_survivor_investigation(id, vec![name.to_string()], Some(server.endpoint.clone()), None);
        }
        if menu_item(ui, "Copy player ID") {
            ui.ctx().copy_text(id.to_string());
        }
        if menu_item(ui, "Copy name") {
            ui.ctx().copy_text(name.to_string());
        }
        menu_line(ui);
        if menu_item_if(ui, live_why.is_none(), "Kick", live_why.unwrap_or_default()) {
            self.kick_player(index, id, name);
        }
        if !self.players.ready(&server) {
            // The ban, whitelist and admin files are still being read, which can take a while on a slow drive.
            menu_line(ui);
            menu_item_if(ui, false, "Ban, whitelist and admin...", "Still reading the player lists");
            return;
        }
        let banned = self.players.bans.iter().any(|b| b.eq_ignore_ascii_case(id));
        let why = if !valid { INVALID_PLAYER } else { WAIT_FOR_UPDATE };
        let clicked = if banned {
            menu_item_if(ui, valid && !updating, "Unban", why)
        } else {
            menu_danger(ui, valid && !updating, "Ban", why)
        };
        if clicked {
            self.dialog = Some(ban_dialog(banned, index, id, name));
        }
        menu_line(ui);
        let listed = self.players.whitelist.iter().any(|w| w.eq_ignore_ascii_case(id));
        let readable = self.players.whitelist_error.is_none();
        let fresh = self.players.editable(&server);
        let why = if !has_folder {
            "Choose an install folder first"
        } else if !valid {
            INVALID_PLAYER
        } else if !readable {
            "The whitelist couldn't be read"
        } else if !fresh {
            "Reading the whitelist again"
        } else {
            "Already on the whitelist"
        };
        if menu_item_if(ui, has_folder && valid && !listed && readable && fresh, "Add to whitelist", why) {
            self.players.whitelist.push(id.to_string());
            self.players.changed_here();
            // Said once the file is written. If it can't be, the page shows the file's list again.
            self.save_whitelist(
                ui.ctx(),
                &server,
                vec![(id.to_string(), true)],
                Some(format!("{name} added to the whitelist")),
            );
        }
        self.admin_row(ui, index, &server, id);
    }

    fn admins_tab(&mut self, ui: &mut Ui, index: usize, server: &Server) {
        if self.has_outside_admin_list(server) {
            banner(
                ui,
                WARN,
                "This server uses an admin list from somewhere else. Adding an admin here replaces that list.",
                None,
            );
        }
        ui.horizontal_wrapped(|ui| {
            card_title(ui, &format!("Admins: {}", server.admins.len()));
            if icon_button_if(
                ui,
                self.has_other_servers(),
                icon::COPY,
                "Copy the admin list to all servers",
                Look::Plain,
            )
            .on_disabled_hover_text(super::menus::NO_OTHERS)
            .clicked()
            {
                self.copy_to_all(index, "Admin list", |source, target| {
                    target.manage_admins = source.manage_admins;
                    target.admins.clone_from(&source.admins);
                });
            }
        });
        let mut managed = server.manage_admins;
        if tick(ui, &mut managed, "Let this app manage the admin list").changed() {
            let port = self.engine.config().dynamic_port;
            self.edit(index, |s| {
                s.manage_admins = managed;
                // Turning it off keeps a record of the address written, so the next start takes out exactly that.
                if !managed && s.admin_link_written && s.admin_list_written.is_empty() {
                    s.admin_list_written = crate::launch::admin_list_url(s, index, port);
                }
                s.admin_link_written &= managed;
                true
            });
        }
        ui.label(
            RichText::new("The game checks this list every 30 seconds, so changes apply without a restart once it's on.").color(MUTED),
        );
        let reply = self.players.admin_download.as_ref().and_then(|(target, rx)| {
            if self.dialog.is_some() {
                return None;
            }
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => Err("The download stopped. Try again.".into()),
            };
            Some((target.clone(), result))
        });
        if let Some((target, result)) = reply {
            self.players.admin_download = None;
            // The list may have changed while it downloaded, so the server is found again by its endpoint.
            let target = self.engine.config().servers.iter().position(|s| s.endpoint == target);
            match (result, target) {
                (_, None) => self.engine.toast("The server was removed before the list arrived"),
                (Ok(import), Some(target)) => self.dialog = Some(Dialog::ImportAdmins { index: target, import }),
                (Err(error), _) => self.engine.toast(format!("Could not import the list: {error}")),
            }
        }
        ui.horizontal_wrapped(|ui| {
            // Once per server, so the box can be cleared and one server's link can't be used on another.
            if self.players.admin_url_for.as_ref() != Some(&server.endpoint) {
                self.players.admin_url_for = Some(server.endpoint.clone());
                // Read with the other lists, as the settings file can be on a slow drive. This tab is only drawn once they're in.
                // Whether it is this app's own address depends on the port it serves on now, so that is settled here.
                self.players.admin_url = self
                    .players
                    .outside_link
                    .clone()
                    .filter(|link| !crate::launch::owned_admin_link(link, server))
                    .unwrap_or_default();
            }
            let link = password_hinted(ui, &mut self.players.admin_url, "Direct https:// link", "Admin list link");
            let enter = link.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let idle = self.players.admin_download.is_none();
            let url = self.players.admin_url.trim();
            let can_import = idle && url.starts_with("https://") && url.len() > "https://".len();
            let pressed = icon_button_if(ui, can_import, icon::IMPORT, "Import", Look::Plain)
                .on_disabled_hover_text(if idle {
                    "Paste a direct admin list link starting with https:// first"
                } else {
                    "A list is downloading"
                })
                .clicked();
            if !idle {
                super::theme::busy_line(ui, "Downloading admin list…");
            } else if !url.is_empty() && !can_import {
                ui.label(RichText::new("Use a secure link starting with https://").color(WARN));
            }
            if pressed || (enter && can_import) {
                let (tx, rx) = mpsc::channel();
                let (url, ctx) = (self.players.admin_url.trim().to_string(), ui.ctx().clone());
                std::thread::spawn(move || {
                    let _ = tx.send(download_admins(&url));
                    ctx.request_repaint();
                });
                self.players.admin_download = Some((server.endpoint.clone(), rx));
            }
        });
        let (removed, added) = Self::id_list(
            ui,
            &|id: &str| id_text(server, id),
            &server.admins,
            Some(&mut self.players.add_id),
            "Add",
            Some(&server.history),
            true,
        );
        if let Some(id) = removed {
            self.ask_admin(index, server, &id, false);
        }
        if added {
            let id = std::mem::take(&mut self.players.add_id).trim().to_lowercase();
            self.ask_admin(index, server, &id, true);
        }
    }

    pub(super) fn sync_player_ops_scope(&mut self) {
        let scope = self.player_ops_scope_key();
        let changed = match self.players.ops_scope.as_deref() {
            Some(prev) => prev != scope,
            None => scope != "local",
        };
        if changed {
            self.players.global_search.clear_for_access_change();
            self.players.investigation.clear_for_access_change();
            if self.on_client() {
                self.client_clear_player_ops();
            }
        }
        if self.players.ops_scope.as_deref() != Some(scope.as_str()) {
            self.players.ops_scope = Some(scope);
        }
    }

    pub(super) fn start_survivor_investigation(
        &mut self,
        eos_id: &str,
        names: Vec<String>,
        source_endpoint: Option<String>,
        destination_endpoint: Option<String>,
    ) -> bool {
        self.sync_player_ops_scope();
        if self.on_client() {
            if let Some(why) = self.client_why("survivorInvestigate") {
                self.engine.toast_error(why);
                return false;
            }
            self.client_cancel_survivor_investigation();
        }
        self.players
            .investigation
            .prefill(eos_id.to_string(), names, source_endpoint, destination_endpoint);
        self.page = Page::Players;
        self.tab = TAB_CHECK_PLAYER;
        self.players.clear_add_id();
        true
    }

    /// Back to the search, at the player who was open.
    fn back_to_find_player(&mut self) {
        self.players.global_search.came_from = Some(self.players.investigation.eos_id_input.trim().to_lowercase());
        self.tab = TAB_FIND_PLAYER;
    }

    /// Opens Find a player with the cursor in its search box.
    pub(super) fn open_find_player(&mut self) {
        self.select_destination(Some((Page::Players, TAB_FIND_PLAYER)));
        self.players.global_search.focus = true;
    }

    /// The way from Backups to one player's restore. It needs no backup folder on this server.
    pub(super) fn restore_player_button(&mut self, ui: &mut Ui) {
        if icon_button(ui, icon::SEARCH, "Restore a player", Look::Plain)
            .on_hover_text("Find a player on any server and bring them back")
            .clicked()
        {
            self.open_find_player();
        }
    }

    /// Looks for a name or ID in one server's backups, in the pop-up that does so.
    fn find_in_local_backups(&mut self, endpoint: &str, term: &str) {
        let target = {
            let config = self.engine.config();
            config.servers.iter().position(|s| s.endpoint == endpoint).map(|i| {
                let s = &config.servers[i];
                (i, !s.folder.trim().is_empty() || !s.backup_dir.trim().is_empty())
            })
        };
        match target {
            Some((index, true)) => self.dialog = Some(Dialog::find_player(index, endpoint, term)),
            Some((_, false)) => self.engine.toast("Choose an install or backup folder for that server first"),
            None => self.engine.toast("That server is no longer available"),
        }
    }

    /// The same on a host, where the search is on the server's Backups page.
    fn find_in_host_backups(&mut self, endpoint: &str, term: &str) {
        if let Some(why) = self.client_why("backups") {
            self.engine.toast_error(why);
            return;
        }
        let target = self.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
        match target {
            Some(index) => {
                if self.open_server_at(index, Some((Page::Backups, 0))) {
                    self.client_search_backups_for(term);
                }
            }
            None => self.engine.toast("That server is no longer available on the host"),
        }
    }

    fn all_servers_tab(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            self.host_all_servers_tab(ui, index);
            return;
        }
        let now = chrono::Local::now();
        let snapshots = {
            let config = self.engine.config();
            let live = self.engine.live();
            search::ProfileSnapshot::capture_all(&config.servers, &live, now)
        };
        let Some(action) = self.players.global_search.show(ui, &snapshots, now) else {
            return;
        };
        match action {
            search::GlobalSearchAction::Refresh => {}
            search::GlobalSearchAction::OpenMapPlayers { endpoint, online_tab } => {
                let target = self.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
                match target {
                    Some(target_index) => {
                        let tab = usize::from(!online_tab);
                        self.open_server_at(target_index, Some((Page::Players, tab)));
                    }
                    None => self.engine.toast("That server is no longer available"),
                }
            }
            search::GlobalSearchAction::FindInBackups { endpoint, id } => self.find_in_local_backups(&endpoint, &id),
            search::GlobalSearchAction::SearchBackups { term } => {
                let open = self.engine.config().servers.get(index).map(|s| s.endpoint.clone());
                self.find_in_local_backups(&open.unwrap_or_default(), &term);
            }
            search::GlobalSearchAction::InvestigateSurvivor {
                eos_id,
                names,
                source_endpoint,
                destination_endpoint,
            } => {
                if self.start_survivor_investigation(&eos_id, names, source_endpoint, destination_endpoint) {
                    self.players.investigation.seen_there = true;
                }
            }
        }
    }

    fn host_all_servers_tab(&mut self, ui: &mut Ui, index: usize) {
        let now = chrono::Local::now();
        let view = self.client_global_player_snapshots(now, false);
        let RemoteGlobalPlayers::Ready {
            host_name,
            snapshots,
            history_incomplete,
            loading_count,
        } = view
        else {
            match view {
                // The connection is coming back: what was last found can still be read.
                RemoteGlobalPlayers::Waiting(why) => {
                    banner(ui, MUTED, &why, None);
                    if !self.players.global_search.index.records.is_empty() {
                        let ctx = search::GlobalSearchContext {
                            offline: true,
                            ..Default::default()
                        };
                        ui.scope(|ui| {
                            ui.disable();
                            self.players.global_search.show_with_context(ui, &[], now, &ctx);
                        });
                    }
                }
                RemoteGlobalPlayers::Unavailable(why) => {
                    self.players.global_search.clear_for_access_change();
                    banner(ui, MUTED, &why, None);
                }
                RemoteGlobalPlayers::Ready { .. } => {}
            }
            return;
        };
        if loading_count > 0 {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
        let investigate_why = self.client_why("survivorInvestigate");
        let backups_why = self.client_why("backups");
        let ctx = search::GlobalSearchContext {
            remote_host: Some(&host_name),
            history_incomplete: &history_incomplete,
            loading_count,
            can_investigate: investigate_why.is_none(),
            investigate_why: investigate_why.as_deref(),
            can_find_in_backups: backups_why.is_none(),
            backups_why: backups_why.as_deref(),
            show_refresh: true,
            offline: false,
        };
        let Some(action) = self.players.global_search.show_with_context(ui, &snapshots, now, &ctx) else {
            return;
        };
        match action {
            search::GlobalSearchAction::Refresh => {
                let _ = self.client_global_player_snapshots(now, true);
            }
            search::GlobalSearchAction::OpenMapPlayers { endpoint, online_tab } => {
                let target = self.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
                match target {
                    Some(target_index) => {
                        let tab = usize::from(!online_tab && self.client_has_history());
                        self.open_server_at(target_index, Some((Page::Players, tab)));
                    }
                    None => self.engine.toast("That server is no longer available on the host"),
                }
            }
            search::GlobalSearchAction::FindInBackups { endpoint, id } => self.find_in_host_backups(&endpoint, &id),
            search::GlobalSearchAction::SearchBackups { term } => {
                let open = self.engine.config().servers.get(index).map(|s| s.endpoint.clone());
                self.find_in_host_backups(&open.unwrap_or_default(), &term);
            }
            search::GlobalSearchAction::InvestigateSurvivor {
                eos_id,
                names,
                source_endpoint,
                destination_endpoint,
            } => {
                if self.start_survivor_investigation(&eos_id, names, source_endpoint, destination_endpoint) {
                    self.players.investigation.seen_there = true;
                }
            }
        }
    }

    fn find_survivor_tab(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            self.host_find_survivor_tab(ui, index);
            return;
        }
        let profiles_list: Vec<(String, String, String)> = {
            let config = self.engine.config();
            config
                .servers
                .iter()
                .map(|s| (s.endpoint.clone(), s.name.clone(), s.map.clone()))
                .collect()
        };
        self.players
            .investigation
            .set_sidebar(profiles_list.get(index).map(|p| p.0.as_str()));
        let Some(action) = self.players.investigation.show(ui, &profiles_list) else {
            return;
        };
        match action {
            investigate::InvestigationAction::Back => self.back_to_find_player(),
            investigate::InvestigationAction::SearchBackups => {
                let open = profiles_list.get(index).map(|p| p.0.clone()).unwrap_or_default();
                let id = self.players.investigation.eos_id_input.trim().to_owned();
                self.find_in_local_backups(&open, &id);
            }
            investigate::InvestigationAction::ConfirmRecovery => {
                if self.removal_preparing() || self.backups.restore_running() {
                    self.players.investigation.invalidate_report();
                    self.engine.toast("Wait for the current file operation to finish before restoring.");
                    return;
                }
                match self.players.investigation.confirm_recovery(&self.engine) {
                    Ok(done) => self.backups.track_restore(done),
                    Err(why) => {
                        self.players.investigation.invalidate_report();
                        self.players.investigation.input_error = Some(why);
                    }
                }
            }
            investigate::InvestigationAction::CancelScan => {
                self.players.investigation.cancel_in_flight();
            }
            investigate::InvestigationAction::RunScan => {
                let eos_id = self.players.investigation.eos_id_input.trim().to_lowercase();
                if !valid_id(&eos_id) {
                    self.players.investigation.input_error = Some(banlist::ID_HELP.into());
                    return;
                }
                let incident_time = match investigate::parse_incident_time(&self.players.investigation.incident_time_input) {
                    Ok(ts) => ts,
                    Err(why) => {
                        self.players.investigation.input_error = Some(why);
                        return;
                    }
                };
                self.players.investigation.input_error = None;
                let source_ep = self.players.investigation.source_endpoint.clone();
                let dest_ep = self.players.investigation.destination_endpoint.clone();
                let scope = self.players.investigation.scope;
                let known_names = self.players.investigation.known_names.clone();
                let (profiles, backup_claims) = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    let mut profiles = config
                        .servers
                        .iter()
                        .enumerate()
                        .map(|(i, s)| investigate::ProfileTarget::capture(s, live.get(i), &eos_id))
                        .collect::<Vec<_>>();
                    if matches!(scope, investigate::InvestigationScope::ClusterOrAll) {
                        investigate::retain_transfer_cluster(
                            &mut profiles,
                            source_ep.as_deref(),
                            dest_ep.as_deref(),
                            config.servers.get(index).map(|s| s.endpoint.as_str()),
                        );
                    }
                    (profiles, investigate::backup_claims(&config.servers, &live))
                };
                let request = investigate::InvestigationRequest {
                    eos_id,
                    known_names,
                    source_endpoint: source_ep,
                    destination_endpoint: dest_ep,
                    incident_time,
                    profiles,
                    backup_claims,
                    requested_at: chrono::Local::now(),
                };
                self.players.investigation.start_worker(request, ui.ctx());
            }
            investigate::InvestigationAction::VerifyLocalArchive {
                endpoint,
                map,
                archive_path,
            } => {
                let matches_profile = self.engine.config().servers.iter().any(|s| s.endpoint == endpoint && s.map == map);
                if matches_profile {
                    self.players.investigation.start_candidate_verification(archive_path, endpoint, map);
                } else {
                    self.players.investigation.invalidate_report();
                    self.engine
                        .toast("That server changed or is no longer available. Check again before you test a backup");
                }
            }
            investigate::InvestigationAction::OpenDownloadVerifier { .. } | investigate::InvestigationAction::ReviewHost { .. } => {}
            investigate::InvestigationAction::OpenServerBackups { endpoint, map, player_tab } => {
                let check = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    config.servers.iter().position(|s| s.endpoint == endpoint).map(|i| {
                        let map_ok = config.servers[i].map == map;
                        let active = live.get(i).is_none_or(|l| l.state != State::Stopped);
                        (i, map_ok, active)
                    })
                };
                if !matches!(check, Some((_, true, false))) {
                    self.players.investigation.invalidate_report();
                }
                match check {
                    Some((target_index, true, false)) => {
                        let tab = usize::from(player_tab);
                        self.open_server_at(target_index, Some((Page::Backups, tab)));
                    }
                    Some((_, false, _)) => self.engine.toast("That server's map changed. Check again first"),
                    Some((_, true, true)) => self.engine.toast("Stop this server and check again before you restore"),
                    None => self.engine.toast("That server is no longer available"),
                }
            }
        }
    }

    pub(super) fn rescan_recovered_survivor(&mut self, inputs: &investigate::InvestigationInputs, anchor: &str) -> bool {
        self.sync_player_ops_scope();
        if self.page != Page::Players
            || self.tab != TAB_CHECK_PLAYER
            || self.players.investigation.current_inputs() != *inputs
            || self.client_why("survivorInvestigate").is_some()
        {
            return false;
        }
        self.client_cancel_survivor_investigation();
        self.players.investigation.begin_host_scan();
        self.players.investigation.restored = self.players.investigation.restoring.take();
        self.run_host_scan(Some(anchor.to_owned()));
        self.players.investigation.input_error.is_none()
    }

    fn run_host_scan(&mut self, anchor_ep: Option<String>) {
        let eos_id = self.players.investigation.eos_id_input.trim().to_lowercase();
        if !valid_id(&eos_id) {
            self.players.investigation.input_error = Some(banlist::ID_HELP.into());
            return;
        }
        let incident_time = match investigate::parse_incident_time(&self.players.investigation.incident_time_input) {
            Ok(ts) => ts,
            Err(why) => {
                self.players.investigation.input_error = Some(why);
                return;
            }
        };
        self.players.investigation.input_error = None;
        let source_ep = self.players.investigation.source_endpoint.clone();
        let dest_ep = self.players.investigation.destination_endpoint.clone();
        let scope = self.players.investigation.scope;
        if let Err(why) = self.client_start_survivor_investigation(
            &eos_id,
            source_ep.as_deref(),
            dest_ep.as_deref(),
            incident_time,
            scope,
            anchor_ep.as_deref(),
        ) {
            self.players.investigation.input_error = Some(why);
        }
    }

    fn host_find_survivor_tab(&mut self, ui: &mut Ui, index: usize) {
        let sidebar = self.engine.config().servers.get(index).map(|s| s.endpoint.clone());
        if self.players.investigation.set_sidebar(sidebar.as_deref()) {
            self.client_cancel_survivor_investigation();
        }
        let capability_refusal = self.client_why("survivorInvestigate");
        let offline = self.host_coming_back();
        let mut remote_busy = None;
        if capability_refusal.is_some() {
            self.client_cancel_survivor_investigation();
            // A connection that is coming back keeps the last result, greyed. Anything else may be a loss of access.
            if !offline {
                self.players.investigation.clear_for_access_change();
            }
        } else {
            match self.client_poll_survivor_investigation() {
                RemoteInvestigationPoll::Idle => {}
                RemoteInvestigationPoll::Pending(status) => {
                    remote_busy = Some(status);
                    ui.ctx().request_repaint_after(Duration::from_millis(150));
                }
                RemoteInvestigationPoll::Done(report) => {
                    self.players.investigation.report = Some(*report);
                }
                RemoteInvestigationPoll::Failed => {}
            }
        }
        let remote_error = if capability_refusal.is_some() {
            None
        } else {
            self.client.as_ref().and_then(|link| link.player_ops.investigation_error.clone())
        };
        let host_name = self.client_host();
        let backups_refusal = self.client_why("backups");
        let player_backups_refusal = self.client_why("playerBackups");
        let profiles_list: Vec<(String, String, String)> = {
            let config = self.engine.config();
            config
                .servers
                .iter()
                .map(|s| (s.endpoint.clone(), s.name.clone(), s.map.clone()))
                .collect()
        };
        let ui_ctx = investigate::InvestigationUiContext {
            remote_host: Some(&host_name),
            remote_busy: remote_busy.as_deref(),
            remote_error: remote_error.as_deref(),
            capability_refusal: capability_refusal.as_deref(),
            backups_refusal: backups_refusal.as_deref(),
            player_backups_refusal: player_backups_refusal.as_deref(),
            can_verify_download: backups_refusal.is_none(),
            can_review_host: backups_refusal.is_none()
                && self.client_why("survivorRecovery").is_none()
                && self.client_why("backupRestore").is_none()
                && self.client_why("jobs").is_none()
                && !self.client.as_ref().is_some_and(|link| link.tracking_survivor()),
            offline,
        };
        let Some(action) = self.players.investigation.show_with_context(ui, &profiles_list, &ui_ctx) else {
            return;
        };
        match action {
            investigate::InvestigationAction::Back => self.back_to_find_player(),
            investigate::InvestigationAction::SearchBackups => {
                let id = self.players.investigation.eos_id_input.trim().to_owned();
                self.find_in_host_backups(&sidebar.unwrap_or_default(), &id);
            }
            investigate::InvestigationAction::ConfirmRecovery => self.players.investigation.clear_for_access_change(),
            investigate::InvestigationAction::CancelScan => {
                self.client_cancel_survivor_investigation();
            }
            investigate::InvestigationAction::RunScan => self.run_host_scan(sidebar),
            investigate::InvestigationAction::VerifyLocalArchive { .. } => {}
            investigate::InvestigationAction::ReviewHost {
                endpoint,
                map,
                archive,
                entry,
                revision,
                crc,
                incident,
                made,
                restoring,
            } => {
                if self.client.as_ref().is_some_and(|link| link.tracking_survivor()) {
                    self.engine.toast_error("Wait for the current restore to finish.");
                    return;
                }
                if let Some(why) = self
                    .client_why("survivorRecovery")
                    .or_else(|| self.client_why("backupRestore"))
                    .or_else(|| self.client_why("jobs"))
                {
                    self.engine.toast_error(why);
                    return;
                }
                // Only use the local mirror for routing, never its unsaved name or map.
                let target = self.client.as_ref().and_then(|link| {
                    let index = self.engine.config().servers.iter().position(|s| s.endpoint == endpoint)?;
                    let view = crate::remote_host::lock(&link.session.view);
                    let mut profiles = view.servers.iter().filter(|s| s.id == endpoint);
                    let s = profiles.next()?;
                    (profiles.next().is_none() && s.map == map && s.state == "stopped" && s.players == 0).then(|| (index, s.name.clone()))
                });
                // Before the report goes, as only that may know the name.
                let investigation = &mut self.players.investigation;
                let player = investigation
                    .name()
                    .unwrap_or_else(|| format!("Player {}", investigation.eos_id_input.trim()));
                investigation.invalidate_report();
                self.client_cancel_survivor_investigation();
                let Some((index, name)) = target else {
                    self.engine
                        .toast_error("The selected server changed. Check again before you restore.");
                    return;
                };
                let mut built = super::client::Built::restore(&endpoint, &name, &archive, "survivor", Some(&entry));
                let Some((_, body)) = &mut built.preview else { return };
                body["recoveryRevision"] = serde_json::json!(revision);
                built.what = format!("Restore {player} on {name}");
                let Some(host) = self
                    .client
                    .as_ref()
                    .and_then(|link| crate::remote_host::lock(&link.session.view).host_id.clone())
                else {
                    self.engine
                        .toast_error("The host identity is unavailable. Reconnect and check again.");
                    return;
                };
                built.survivor = Some(Box::new(super::client::survivor::Review {
                    host,
                    map,
                    crc,
                    anchor: sidebar.unwrap_or_default(),
                    inputs: self.players.investigation.current_inputs(),
                    player,
                    backup: made,
                    incident: incident.trim().to_owned(),
                }));
                self.players.investigation.restoring = Some(restoring);
                self.client_send(Some(index), built);
            }
            investigate::InvestigationAction::OpenDownloadVerifier { endpoint, map } => {
                if let Some(why) = self.client_why("backups") {
                    self.engine.toast_error(why);
                    return;
                }
                let target = {
                    let config = self.engine.config();
                    config
                        .servers
                        .iter()
                        .position(|s| s.endpoint == endpoint)
                        .map(|i| (i, config.servers[i].map == map))
                };
                match target {
                    Some((target_index, true)) => {
                        self.open_server_at(target_index, Some((Page::Backups, 4)));
                    }
                    Some((_, false)) => self.engine.toast("That server's map changed on the host. Check again first"),
                    None => self.engine.toast("That server is no longer available on the host"),
                }
            }
            investigate::InvestigationAction::OpenServerBackups { endpoint, map, player_tab } => {
                let required_op = if player_tab { "playerBackups" } else { "backups" };
                if let Some(why) = self.client_why(required_op) {
                    self.engine.toast_error(why);
                    return;
                }
                let check = {
                    let config = self.engine.config();
                    let live = self.engine.live();
                    config.servers.iter().position(|s| s.endpoint == endpoint).map(|i| {
                        let map_ok = config.servers[i].map == map;
                        let active = live.get(i).is_none_or(|l| l.state != State::Stopped);
                        (i, map_ok, active)
                    })
                };
                if !matches!(check, Some((_, true, false))) {
                    self.players.investigation.invalidate_report();
                    self.client_cancel_survivor_investigation();
                }
                match check {
                    Some((target_index, true, false)) => {
                        let tab = usize::from(player_tab);
                        self.open_server_at(target_index, Some((Page::Backups, tab)));
                    }
                    Some((_, false, _)) => self.engine.toast("That server's map changed on the host. Check again first"),
                    Some((_, true, true)) => self.engine.toast("Stop this server on the host and check again before you restore"),
                    None => self.engine.toast("That server is no longer available on the host"),
                }
            }
        }
    }

    /// The Players page on a host's screens: the lists, global search, and survivor investigation all
    /// use authorized host API routes and never touch local server files.
    fn host_players_page(&mut self, ui: &mut Ui, index: usize) {
        self.sync_player_ops_scope();
        let before = self.tab;
        all_player_tabs(ui, &mut self.tab);
        if before != self.tab {
            self.players.clear_add_id();
        }
        if self.tab == TAB_FIND_PLAYER {
            self.host_all_servers_tab(ui, index);
            return;
        }
        if self.tab == TAB_CHECK_PLAYER {
            self.host_find_survivor_tab(ui, index);
            return;
        }
        let problem = self.client_player_lists(index);
        let Some(server) = self.view_of(index) else { return };
        let operation = match self.tab {
            1 => Some("playerHistory"),
            2 => Some("bans"),
            3 => Some("playerWhitelist"),
            _ => None,
        };
        if let Some(reason) = operation.and_then(|op| self.client_why(op)) {
            banner(ui, MUTED, &reason, None);
            return;
        }
        if let Some(waiting) = problem {
            super::theme::busy_line(ui, RichText::new(waiting).color(MUTED));
            return;
        }
        match self.tab {
            0 => self.online_tab(ui, index),
            1 => {
                if let Some(error) = &self.players.history_error {
                    banner(ui, WARN, &format!("Player history could not be refreshed. {error}"), None);
                    return;
                }
                self.history_tab(ui, index, &server);
            }
            2 => self.bans_tab(ui, index, &server),
            3 => self.whitelist_tab(ui, index, &server),
            _ => self.admins_tab(ui, index, &server),
        }
    }

    pub(super) fn players_page(&mut self, ui: &mut Ui, index: usize) {
        if self.on_client() {
            self.host_players_page(ui, index);
            return;
        }
        self.sync_player_ops_scope();
        let Some(server) = self.view_of(index) else { return };
        self.sync_player_lists();
        // Read again as the page opens. What is on hand stays until that is in.
        let frame = ui.ctx().cumulative_frame_nr();
        if self.players.drawn.replace(frame).is_none_or(|drawn| drawn + 1 < frame) {
            self.players.loaded_at = None;
        }
        // Online, Find a player and the check of one do not need this server's ban or whitelist files.
        self.players.watched = matches!(self.tab, 2..=4) || (self.tab == 1 && !self.players.ready(&server));
        self.players.refresh(&server, ui.ctx());
        let before = self.tab;
        all_player_tabs(ui, &mut self.tab);
        if before != self.tab {
            self.players.clear_add_id();
        }
        if matches!(self.tab, 1..=4) && !self.players.ready(&server) {
            if self.players.read_failed.contains_key(&server.endpoint) {
                banner(
                    ui,
                    BAD,
                    "The player lists couldn't be read, so they can't be shown. Trying again in a few seconds.",
                    None,
                );
            } else {
                super::theme::busy_line(ui, RichText::new("Reading the player lists...").color(MUTED));
            }
            return;
        }
        match self.tab {
            0 => self.online_tab(ui, index),
            1 => self.history_tab(ui, index, &server),
            2 => self.bans_tab(ui, index, &server),
            3 => self.whitelist_tab(ui, index, &server),
            4 => self.admins_tab(ui, index, &server),
            TAB_FIND_PLAYER => self.all_servers_tab(ui, index),
            TAB_CHECK_PLAYER => self.find_survivor_tab(ui, index),
            _ => self.admins_tab(ui, index, &server),
        }
    }
}

/// The check of one player is part of Find a player, so that tab shows as chosen and leads back to the search.
fn all_player_tabs(ui: &mut Ui, selected: &mut usize) {
    let mut shown = (*selected).min(TAB_FIND_PLAYER);
    if marked_tabs(
        ui,
        &mut shown,
        &["Online", "History", "Banned", "Whitelist", "Admins", "Find a player"],
        &[
            icon::PEOPLE,
            icon::BACKUP_RESTORE,
            icon::BANNED,
            icon::CHECK,
            icon::ADMIN,
            icon::SEARCH,
        ],
    ) {
        *selected = shown;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `refresh` until the lists are in, as the window would over a few frames.
    fn until_ready(state: &mut PlayersState, server: &Server, ctx: &egui::Context) {
        for _ in 0..500 {
            state.refresh(server, ctx);
            if state.ready(server) && state.loaded {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the lists were never read");
    }

    #[test]
    fn the_player_lists_are_read_off_the_drawing_thread() {
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "one".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        // The first frame only starts the read, so the Online tab never waits for a disk.
        state.refresh(&server, &ctx);
        assert!(!state.ready(&server) && state.loading.contains_key("one"));
        until_ready(&mut state, &server, &ctx);
        assert!(
            !state.ready(&Server {
                endpoint: "two".into(),
                ..Server::default()
            }),
            "another server's page doesn't show these lists"
        );
        // A read already under way when the lists are asked for again is not taken as the answer.
        state.reload();
        state.refresh(&server, &ctx);
        state.reload();
        until_ready(&mut state, &server, &ctx);
        assert_eq!(state.generation, 2);
    }

    #[test]
    fn a_read_that_dies_is_not_restarted_every_frame() {
        static STARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        fn dies(_: &Server) -> Lists {
            STARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("the drive vanished");
        }
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "one".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        // Frames until the worker has died and the window has noticed, however slow the machine is.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !state.read_failed.contains_key("one") && Instant::now() < deadline {
            state.refresh_with(&server, &ctx, dies);
            std::thread::sleep(Duration::from_millis(2));
        }
        // Then many more frames, which must not start another.
        for _ in 0..40 {
            state.refresh_with(&server, &ctx, dies);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(state.read_failed.contains_key("one"), "the failure is kept, for the page to say");
        assert_eq!(STARTS.load(std::sync::atomic::Ordering::SeqCst), 1, "one read, then a wait");
        assert!(!state.ready(&server));
    }

    #[test]
    fn the_list_is_not_editable_while_it_is_read_again() {
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "one".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        until_ready(&mut state, &server, &ctx);
        assert!(state.editable(&server));
        // A ban or a failed save asks for a fresh read. The old list is still shown, but a save of it would
        // put back whatever the file has lost or leave out what it has gained.
        state.reload();
        assert!(state.ready(&server) && !state.editable(&server));
        until_ready(&mut state, &server, &ctx);
        assert!(state.editable(&server));
    }

    #[test]
    fn revisiting_a_stalled_server_adds_no_reader_threads() {
        static STARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn stalled(_: &Server) -> Lists {
            STARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(60);
            while !RELEASE.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            Lists {
                bans: Ok(Vec::new()),
                whitelist: Ok(String::new()),
                admin_link_in_ini: false,
                outside_link: None,
            }
        }
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "a".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        // The page is opened again and again while the drive doesn't answer.
        for _ in 0..20 {
            state.reload();
            state.refresh_with(&server, &ctx, stalled);
            std::thread::sleep(Duration::from_millis(2));
        }
        // The reader starts on its own thread, which a loaded machine may be slow to run: wait (bounded) for the
        // first one, and give any further ones, if the code made them, a moment to start, before counting.
        let started = Instant::now() + Duration::from_secs(10);
        while STARTS.load(std::sync::atomic::Ordering::SeqCst) == 0 && Instant::now() < started {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            STARTS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one blocked reader, not one per visit"
        );
        assert!(!state.ready(&server), "still reading");
        // The drive answers: that old read is dropped as out of date, and one more read gives the lists.
        RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !state.ready(&server) && Instant::now() < deadline {
            state.refresh_with(&server, &ctx, stalled);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(state.ready(&server) && state.editable(&server));
        assert_eq!(STARTS.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a_stuck_read_for_one_server_does_not_hold_up_another() {
        fn stuck(server: &Server) -> Lists {
            if server.endpoint == "a" {
                std::thread::sleep(Duration::from_secs(5));
            }
            Lists {
                bans: Ok(Vec::new()),
                whitelist: Ok(String::new()),
                admin_link_in_ini: false,
                outside_link: None,
            }
        }
        let ctx = egui::Context::default();
        let (a, b) = (
            Server {
                endpoint: "a".into(),
                ..Server::default()
            },
            Server {
                endpoint: "b".into(),
                ..Server::default()
            },
        );
        let mut state = PlayersState::default();
        state.refresh_with(&a, &ctx, stuck);
        // Another server is opened while a's drive is still not answering.
        state.reload();
        for _ in 0..300 {
            state.refresh_with(&b, &ctx, stuck);
            if state.ready(&b) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(state.ready(&b), "b's lists were read while a's read was still pending");
        assert!(state.loading.contains_key("a"));
    }

    #[test]
    fn a_change_made_while_the_same_lists_are_read_again_is_followed_by_a_frame() {
        fn slow(_: &Server) -> Lists {
            std::thread::sleep(Duration::from_millis(300));
            Lists {
                bans: Ok(vec!["one".into()]),
                whitelist: Ok(String::new()),
                admin_link_in_ini: false,
                outside_link: None,
            }
        }
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "one".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        let ended = |state: &PlayersState| {
            while lock(&state.in_flight).contains("one") {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        state.refresh_with(&server, &ctx, slow);
        ended(&state);
        state.refresh_with(&server, &ctx, slow);
        assert!(state.editable(&server));
        // Past the frames egui asks for by itself.
        for _ in 0..4 {
            ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        }
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        ctx.set_request_repaint_callback(move |_| _ = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        for (changed, frames) in [(false, 0), (true, 1)] {
            state.loaded_at = None;
            state.refresh_with(&server, &ctx, slow);
            if changed {
                state.reload();
                state.refresh_with(&server, &ctx, slow);
            }
            ended(&state);
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), frames, "changed here: {changed}");
            state.refresh_with(&server, &ctx, slow);
            ended(&state);
        }
    }

    use crate::ui::tests::{click_named, draw_headless, test_app, TALL};

    /// Both views of players read the lists again, once, when a list was changed elsewhere or a save failed.
    #[test]
    fn both_player_views_reload_once_when_a_list_changed() {
        use std::sync::atomic::Ordering;
        for menu in [false, true] {
            for (bans, whitelist) in [(true, false), (false, true), (true, true)] {
                let ctx = egui::Context::default();
                let mut app = test_app(&ctx);
                let draw = |app: &mut App| {
                    draw_headless(&ctx, TALL, Vec::new(), &mut |ui| {
                        if menu {
                            app.player_menu(ui, 0, "0002abc", "Bob")
                        } else {
                            app.players_page(ui, 0)
                        }
                    });
                    app.players.generation
                };
                let before = draw(&mut app);
                assert_eq!(draw(&mut app), before, "nothing changed");
                app.engine.bans_changed.store(bans, Ordering::Relaxed);
                app.players.whitelist_failed.store(whitelist, Ordering::Relaxed);
                assert_eq!(draw(&mut app), before + 1, "menu: {menu}, bans: {bans}, whitelist: {whitelist}");
                assert!(!app.engine.bans_changed.load(Ordering::Relaxed) && !app.players.whitelist_failed.load(Ordering::Relaxed));
                assert_eq!(draw(&mut app), before + 1);
            }
        }
    }

    /// Draws a players tab until the lists are in.
    fn drawn_tab(ctx: &egui::Context, app: &mut App, tab: usize) -> crate::ui::tests::Drawn {
        app.tab = tab;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let drawn = draw_headless(ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
            if !drawn.text.contains("Reading the player lists") || Instant::now() > deadline {
                return drawn;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn lists_changed_outside_the_app_show_up_while_the_page_is_open() {
        fn one(_: &Server) -> Lists {
            static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let n = READS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Lists {
                bans: Ok(vec![format!("ban{n}")]),
                whitelist: Ok(String::new()),
                admin_link_in_ini: false,
                outside_link: None,
            }
        }
        let ctx = egui::Context::default();
        let server = Server {
            endpoint: "one".into(),
            ..Server::default()
        };
        let mut state = PlayersState::default();
        let until = |state: &mut PlayersState, ban: &str| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while state.bans != [ban] && Instant::now() < deadline {
                state.refresh_with(&server, &ctx, one);
                std::thread::sleep(Duration::from_millis(5));
            }
            state.bans.clone()
        };
        assert_eq!(until(&mut state, "ban0"), ["ban0"]);
        for _ in 0..20 {
            state.refresh_with(&server, &ctx, one);
        }
        assert!(state.loading.is_empty(), "not read again at once");
        state.loaded_at = Instant::now().checked_sub(READ_AGAIN);
        state.refresh_with(&server, &ctx, one);
        assert!(state.editable(&server), "those on hand can be used meanwhile");
        assert_eq!(until(&mut state, "ban1"), ["ban1"]);
        // A change made here while a read is under way isn't put back by it.
        state.loaded_at = None;
        state.refresh_with(&server, &ctx, one);
        state.bans = vec!["mine".into()];
        state.changed_here();
        while lock(&state.in_flight).contains("one") {
            std::thread::sleep(Duration::from_millis(5));
        }
        state.loaded_at = Some(Instant::now());
        state.refresh_with(&server, &ctx, one);
        assert_eq!(state.bans, ["mine"]);
        // Two servers' lists each get Epic's names.
        let mut app = test_app(&ctx);
        for server in &mut app.engine.config().servers {
            server.folder = server.endpoint.clone();
        }
        drawn_tab(&ctx, &mut app, 2);
        app.players.reload();
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 1));
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.players.names_asked.len() < 2 && Instant::now() < deadline {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 1));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.players.names_asked.len(), 2);
    }

    #[test]
    fn ui240_history_is_searched_by_in_game_name_and_shows_it_and_its_dates() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].history = Arc::new(vec![
            HistoryEntry {
                name: "Amy".into(),
                profile: "Dino Queen".into(),
                id: "aa".into(),
                first_seen: "2026-11-24 02:50".into(),
                last_seen: "odd text".into(),
                sessions: 1,
            },
            HistoryEntry {
                name: "Zed".into(),
                id: "bb".into(),
                ..HistoryEntry::default()
            },
        ]);
        app.players.search = "queen".into();
        let drawn = drawn_tab(&ctx, &mut app, 1);
        assert!(
            drawn.text.contains("Amy (Dino Queen)") && !drawn.text.contains("Zed"),
            "{}",
            drawn.text
        );
        assert!(
            drawn.text.contains("Tue 24 Nov 2026, 02:50") && drawn.text.contains("odd text"),
            "{}",
            drawn.text
        );
        // Typed on, the rows follow.
        app.players.search = "zed".into();
        assert!(drawn_tab(&ctx, &mut app, 1).text.contains("Zed"));
    }

    #[test]
    fn a_player_row_has_its_menu_on_a_button() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].history = Arc::new(vec![HistoryEntry {
            name: "Amy".into(),
            id: "a".repeat(32),
            ..HistoryEntry::default()
        }]);
        app.engine.live()[0].players = vec![crate::logwatch::Player {
            name: "Rex".into(),
            id: "b".repeat(32),
            profile: String::new(),
        }];
        for (tab, name) in [(0, "Rex"), (1, "Amy")] {
            drawn_tab(&ctx, &mut app, tab);
            let menu = click_named(&ctx, TALL, &format!("More for {name}"), &mut |ui| app.players_page(ui, 0));
            assert!(
                menu.named("Copy player ID").is_some() && menu.named("Find in backups...").is_some(),
                "{name}"
            );
            click_named(&ctx, TALL, "Copy name", &mut |ui| app.players_page(ui, 0));
        }
    }

    #[test]
    fn a_disconnected_admin_download_can_be_retried() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        let (tx, rx) = mpsc::channel();
        app.players.admin_download = Some((endpoint, rx));
        drop(tx);
        drawn_tab(&ctx, &mut app, 4);
        assert!(app.players.admin_download.is_none());
    }

    #[test]
    fn local_lists_need_a_folder_but_admins_and_the_join_preference_do_not() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder = "  ".into();
        let bans = drawn_tab(&ctx, &mut app, 2);
        assert!(bans.named("Open Overview").is_some() && bans.named("Pick a past player").is_none());
        let whitelist = drawn_tab(&ctx, &mut app, 3);
        assert!(whitelist.named("Open Overview").is_some() && whitelist.named("Add").is_none());
        assert!(whitelist.text.contains("Only let these players join"), "{}", whitelist.text);
        let admins = drawn_tab(&ctx, &mut app, 4);
        assert!(admins.named("Import").is_some() && admins.named("Add").is_some());
    }

    #[test]
    fn the_id_rule_says_which_letters() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder = crate::config::new_id();
        drawn_tab(&ctx, &mut app, 3);
        app.players.add_id = "g".repeat(32);
        let said = drawn_tab(&ctx, &mut app, 3).text;
        assert!(said.contains("letters a to f"), "{said}");
    }

    #[test]
    fn the_past_players_are_worked_out_again_only_when_something_changed() {
        let history = Arc::new(vec![
            HistoryEntry {
                name: "Amy".into(),
                id: "aa".into(),
                ..HistoryEntry::default()
            },
            HistoryEntry {
                id: "BB".into(),
                ..HistoryEntry::default()
            },
        ]);
        assert_eq!(
            past_players(&history, &["AA".into()]),
            [1],
            "banned players are left out, however their ID is written"
        );
        assert_eq!(matching_history(&history, " AMY "), [0]);
        assert_eq!(matching_history(&history, ""), [0, 1]);
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].history = history.clone();
        app.players.search = "amy".into();
        drawn_tab(&ctx, &mut app, 1);
        // Marked, so a second working out would be seen.
        app.players.matching.as_mut().expect("kept for the next frame").2 = vec![1];
        drawn_tab(&ctx, &mut app, 1);
        assert_eq!(app.players.matching.as_ref().unwrap().2, [1]);
        app.players.search = "am".into();
        drawn_tab(&ctx, &mut app, 1);
        assert_eq!(app.players.matching.as_ref().unwrap().2, [0]);
    }

    #[test]
    fn the_past_player_menu_is_sorted_once_until_the_bans_change() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].folder = crate::config::new_id();
        let entry = |name: &str, id: &str| HistoryEntry {
            name: name.into(),
            id: id.repeat(32),
            ..HistoryEntry::default()
        };
        app.engine.config().servers[0].history = Arc::new(vec![entry("Amy", "a"), entry("Bob", "b")]);
        drawn_tab(&ctx, &mut app, 2);
        click_named(&ctx, TALL, "Pick a past player", &mut |ui| app.players_page(ui, 0));
        // Marked, so one sorted again for the frame would be seen.
        app.players.past.as_mut().expect("kept while the menu is open").2 = vec![1];
        let drawn = drawn_tab(&ctx, &mut app, 2);
        assert!(drawn.text.contains("Bob") && !drawn.text.contains("Amy"), "{}", drawn.text);
        app.players.bans.push("b".repeat(32));
        app.players.changed_here();
        let drawn = drawn_tab(&ctx, &mut app, 2);
        assert!(drawn.text.contains("Amy"), "a ban changes who is offered: {}", drawn.text);
        assert_eq!(app.players.past.as_ref().unwrap().2, [0]);
    }

    #[test]
    fn past_player_bans_need_a_full_id_even_when_found_by_name() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let server = Server {
            folder: crate::config::new_id(),
            history: Arc::new(vec![HistoryEntry {
                name: "Amy".into(),
                id: "player42".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        app.players.add_id = "Amy".into();
        click_named(&ctx, TALL, "Ban", &mut |ui| app.bans_tab(ui, 0, &server));
        assert!(app.dialog.is_none());
        assert_eq!(app.players.add_id, "Amy");
        let menu = click_named(&ctx, TALL, "Pick a past player", &mut |ui| app.bans_tab(ui, 0, &server));
        assert!(
            menu.named(&history_text(&server.history[0])).is_some_and(|node| node.2),
            "{}",
            menu.text
        );
    }

    #[test]
    fn the_ban_box_takes_an_id_or_a_name_nobody_else_has() {
        let entry = |name: &str, id: &str| HistoryEntry {
            name: name.into(),
            id: id.into(),
            ..Default::default()
        };
        let server = Server {
            history: Arc::new(vec![entry("Rex", "aa"), entry("Twin", "bb"), entry("twin", "cc")]),
            ..Server::default()
        };
        let id = "000E11A3B2C4D5E6F708192A3B4C5D6E";
        assert_eq!(find_player(&server, id), Ok(id.to_lowercase()));
        assert_eq!(find_player(&server, "rex"), Ok("aa".to_string()));
        assert!(find_player(&server, "Twin").unwrap_err().contains("More than one"));
        assert!(find_player(&server, "Nobody").unwrap_err().contains("played here"));
        assert_eq!(
            find_player(&server, &format!("Rex (Tek) [{id}]")),
            Ok(id.to_lowercase()),
            "a line from the list"
        );
        assert_eq!(find_player(&server, "AA"), Ok("aa".to_string()), "an ID from history");
        assert!(find_player(&server, "] odd [").is_err());
    }

    #[test]
    fn epic_only_names_players_with_no_history() {
        let id = "a".repeat(32);
        let history = HistoryEntry {
            name: "Rex".into(),
            id: id.clone(),
            ..Default::default()
        };
        let names = std::collections::HashMap::from([
            (id.clone(), Some("Epic name".to_string())),
            ("bb".to_string(), None),
            ("cc".to_string(), Some("Cleo".to_string())),
        ]);
        let server = Server {
            history: Arc::new(vec![history]),
            ..Server::default()
        };
        assert_eq!(ban_text(&server, &id, &names), format!("Rex [{id}]"));
        assert_eq!(ban_text(&server, "BB", &names), "Unknown [BB]");
        assert_eq!(ban_text(&server, "cc", &names), "Cleo [cc]");
        assert_eq!(ban_text(&server, "dd", &names), "dd", "not asked yet");
    }

    #[test]
    fn players_are_written_the_same_way_everywhere() {
        assert_eq!(player_text("Rex", "Tek", "aa"), "Rex (Tek) [aa]");
        assert_eq!(player_text("Rex", "rex", "aa"), "Rex [aa]");
        assert_eq!(player_text("Rex", " ", "aa"), "Rex [aa]");
        assert_eq!(player_text("", "Tek", "aa"), "Tek [aa]");
        assert_eq!(player_text("", "", "aa"), "aa");
    }

    #[test]
    fn in_game_names_find_a_player_and_order_follows_names() {
        let entry = |name: &str, profile: &str, id: &str| HistoryEntry {
            name: name.into(),
            profile: profile.into(),
            id: id.into(),
            ..Default::default()
        };
        let server = Server {
            history: Arc::new(vec![entry("zed", "Tek", "aa"), entry("Amy", "", "BB"), entry("Amy", "Bob", "cc")]),
            ..Server::default()
        };
        assert_eq!(find_player(&server, "tek"), Ok("aa".to_string()));
        assert_eq!(find_player(&server, "Amy (Bob) [cc]"), Ok("cc".to_string()));
        let mut bans = vec!["ff".to_string(), "aa".to_string(), "bb".to_string(), "ee".to_string()];
        sort_bans(&mut bans, &server);
        assert_eq!(bans, ["bb", "aa", "ee", "ff"], "named players first, then bare IDs");
        let order: Vec<&str> = past_players(&server.history, &["aa".to_string()])
            .iter()
            .map(|at| server.history[*at].id.as_str())
            .collect();
        assert_eq!(order, ["BB", "cc"], "banned players are left out");
    }

    #[test]
    fn admin_lists_keep_only_real_ids() {
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let import = parse_admins(&format!("{id}\n\n  {id} \n<html>\n00063f39\n"));
        assert_eq!(
            import,
            AdminImport {
                ids: vec![id.to_string()],
                blank: 1,
                invalid: 2,
                duplicate: 1
            }
        );
        assert_eq!(import.ignored(), "Ignored lines: 2 invalid, 1 duplicate, 1 blank.");
        assert_eq!(AdminImport::default().ignored(), "");
        assert_eq!(import.merged_with(&["other".to_string()]), 2);
        assert_eq!(import.merged_with(&import.ids), 1);
        assert!(!valid_id("000e11a3b2c4d5e6f708192a3b4c5dxx"));
        assert!(download_admins("ftp://example.com/list").is_err());
        assert!(download_admins("http://example.com/list").is_err());
        assert!(download_admins("https://user@example.invalid/list").is_err());
        assert!(download_admins("https://[fd00:ec2::254]/list").is_err());
    }

    #[test]
    fn partial_host_replies_cannot_reuse_or_copy_another_servers_player_lists() {
        let mut players = PlayersState::default();
        players.show_host_lists("a", Some(Ok(vec!["ban-a".into()])), Some(Ok(vec!["whitelist-a".into()])));
        players.show_host_lists("b", None, Some(Ok(vec!["whitelist-b".into()])));
        assert!(players.bans.is_empty());
        assert!(!players.can_copy_host_list("b", true));
        assert!(!players.can_copy_host_list("a", false));
        assert!(players.can_copy_host_list("b", false));
        players.show_host_lists("b", Some(Ok(vec!["ban-b".into()])), None);
        assert_eq!(players.whitelist, ["whitelist-b"]);
        assert!(players.can_copy_host_list("b", true));
        players.show_host_lists("b", None, Some(Err("Disconnected".into())));
        assert!(!players.can_copy_host_list("b", false));
        players.show_host_lists("c", Some(Ok(Vec::new())), None);
        assert!(players.whitelist.is_empty());
        assert!(!players.can_copy_host_list("c", false));
        assert!(players.can_copy_host_list("c", true), "an empty, successfully read list is valid");
    }

    #[test]
    fn an_online_row_replaced_mid_click_cannot_ban_the_new_player() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].players = vec![crate::logwatch::Player {
            name: "Rex".into(),
            profile: String::new(),
            id: "a".repeat(32),
        }];
        let replacement = "b".repeat(32);
        click_named(&ctx, TALL, "Ban", &mut |ui| {
            if ui.input(|i| i.pointer.primary_released()) {
                app.engine.live()[0].players[0].id.clone_from(&replacement);
            }
            app.online_tab(ui, 0);
        });
        assert_eq!(app.engine.live()[0].players[0].id, replacement);
        assert!(app.dialog.is_none());
        click_named(&ctx, TALL, "Ban", &mut |ui| app.online_tab(ui, 0));
        assert!(matches!(app.dialog, Some(Dialog::ConfirmBan { ref id, .. }) if id == &replacement));
    }

    #[test]
    fn online_actions_require_a_valid_player_and_kicking_requires_a_live_console() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].players = vec![crate::logwatch::Player {
            name: "Rex".into(),
            profile: String::new(),
            id: String::new(),
        }];
        app.engine.live()[0].state = State::Running;
        let check = |app: &mut App, kick_disabled: bool, ban_disabled: bool| {
            let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.online_tab(ui, 0));
            assert!(drawn.nodes.iter().any(|(_, n, d, _)| n == "Kick" && *d == kick_disabled));
            assert!(drawn.nodes.iter().any(|(_, n, d, _)| n == "Ban" && *d == ban_disabled));
        };
        check(&mut app, true, true);
        app.engine.live()[0].players[0].id = "player42".into();
        check(&mut app, false, true);
        app.engine.live()[0].players[0].id = "a".repeat(32);
        app.engine.live()[0].console_down = true;
        check(&mut app, true, false);
        app.engine.live()[0].console_down = false;
        check(&mut app, false, false);
        app.engine.live()[0].state = State::Stopped;
        check(&mut app, true, false);
    }

    #[test]
    fn remote_player_menu_uses_the_hosts_id_rules_for_each_action() {
        let ctx = egui::Context::default();
        let (mut app, _commands) = crate::ui::client::live_host(&["playerKick", "bansEdit"], serde_json::json!({}));
        for (id, kick, ban) in [
            ("bad id", false, false),
            ("player42", true, false),
            ("000e11a3b2c4d5e6f708192a3b4c5d6e", true, true),
        ] {
            app.engine.live()[0].players = vec![crate::logwatch::Player {
                name: "Rex".into(),
                profile: String::new(),
                id: id.into(),
            }];
            let frame = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_menu(ui, 0, id, "Rex"));
            for (action, enabled) in [("Kick", kick), ("Ban...", ban), ("Unban...", ban)] {
                assert!(
                    frame
                        .nodes
                        .iter()
                        .any(|(_, name, disabled, _)| name == action && *disabled != enabled),
                    "{id} {action}: {}",
                    frame.text
                );
            }
        }
    }

    #[test]
    fn player_actions_require_a_verified_console_for_the_current_run() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let mut binds = crate::launch::effective(&app.engine.server(0).unwrap());
        app.engine.live()[0].state = State::Running;
        for (enabled, guessed) in [(false, false), (true, true)] {
            binds.rcon_enabled = enabled;
            binds.guessed = guessed;
            app.engine.live()[0].run_binds = Some(binds.clone());
            app.engine.live()[0].players.clear();
            let empty = draw_headless(&ctx, TALL, vec![], &mut |ui| app.online_tab(ui, 0));
            assert!(empty.text.contains("Player list unavailable"), "{}", empty.text);
            app.engine.live()[0].players.push(crate::logwatch::Player {
                name: "Rex".into(),
                profile: String::new(),
                id: id.into(),
            });
            let roster = draw_headless(&ctx, TALL, vec![], &mut |ui| app.online_tab(ui, 0));
            assert!(roster.named("Kick").unwrap().2);
            assert!(app.local_player_problem(0, id).is_some());
        }
        binds.guessed = false;
        app.engine.live()[0].run_binds = Some(binds);
        assert!(app.local_player_problem(0, id).is_none());
        app.engine.live()[0].players.clear();
        assert!(app.local_player_problem(0, id).is_some());
    }

    #[test]
    fn player_menu_disables_live_actions_when_offline_or_id_invalid() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].state = State::Running;
        let valid = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        // Offline player with valid ID: Kick and Send message... must be disabled.
        let offline = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_menu(ui, 0, valid, "Rex"));
        assert!(offline.nodes.iter().any(|(_, n, d, _)| n == "Kick" && *d));
        assert!(offline.nodes.iter().any(|(_, n, d, _)| n == "Send message..." && *d));
        // Online player with valid ID: Kick and Send message... must be enabled.
        app.engine.live()[0].players.push(crate::logwatch::Player {
            name: "Rex".into(),
            profile: String::new(),
            id: valid.into(),
        });
        let online = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_menu(ui, 0, valid, "Rex"));
        assert!(online.nodes.iter().any(|(_, n, d, _)| n == "Kick" && !*d));
        assert!(online.nodes.iter().any(|(_, n, d, _)| n == "Send message..." && !*d));
        // Online entry with invalid ID: Kick and Send message... stay disabled.
        let bad_id = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_menu(ui, 0, "bad id", "Rex"));
        assert!(bad_id.nodes.iter().any(|(_, n, d, _)| n == "Kick" && *d));
        assert!(bad_id.nodes.iter().any(|(_, n, d, _)| n == "Send message..." && *d));
    }

    #[test]
    fn o6_global_player_search_groups_across_servers_and_opens_target_players_page() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        {
            let mut config = app.engine.config();
            config.servers[0].cluster_id = "alpha".into();
            config.servers[1].cluster_id = "alpha".into();
            config.servers[0].history = Arc::new(vec![HistoryEntry {
                name: "Rex".into(),
                profile: "IslandBob".into(),
                id: id.into(),
                first_seen: "2026-11-20 10:00".into(),
                last_seen: "2026-11-22 10:00".into(),
                sessions: 2,
            }]);
            config.servers[1].history = Arc::new(vec![HistoryEntry {
                name: "Rex".into(),
                profile: "RagBob".into(),
                id: id.into(),
                first_seen: "2026-11-21 10:00".into(),
                last_seen: "2026-11-24 12:00".into(),
                sessions: 5,
            }]);
        }
        app.tab = TAB_FIND_PLAYER;
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(drawn.text.contains("2 servers"), "{}", drawn.text);
        assert!(drawn.text.contains("IslandBob"), "{}", drawn.text);
        assert!(drawn.text.contains("Rex"), "{}", drawn.text);
        let details = click_named(&ctx, TALL, "Details of Rex (RagBob, IslandBob)", &mut |ui| app.players_page(ui, 0));
        assert!(
            details.text.contains("Ragnarok Cluster") && details.text.contains("The Island PvE"),
            "{}",
            details.text
        );
        // Click Open Players on the newest sighting (Ragnarok Cluster, index 1).
        click_named(&ctx, TALL, "Open Players", &mut |ui| app.players_page(ui, 0));
        assert!(app.view == View::Server(1) && app.page == Page::Players);
    }

    #[test]
    fn o6_and_o10_clear_local_state_on_remote_switch_and_handle_missing_capabilities_safely() {
        let ctx = egui::Context::default();
        let (mut app, commands) = crate::ui::client::live_host(&[], serde_json::json!({}));
        app.players.global_search.set_term("secret-local-term".into());
        app.players.investigation.eos_id_input = "000e11a3b2c4d5e6f708192a3b4c5d6e".into();

        app.tab = TAB_FIND_PLAYER;
        let o6 = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(o6.text.contains("Find a player"), "{}", o6.text);
        assert!(o6.text.contains("needs a newer Ark Server Hub for this"), "{}", o6.text);
        assert!(app.players.global_search.draft_term.is_empty(), "local term cleared on host switch");
        assert!(app.players.investigation.eos_id_input.is_empty(), "local id cleared on host switch");

        app.tab = TAB_CHECK_PLAYER;
        let o10 = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(o10.text.contains("Find a player"), "{}", o10.text);
        assert!(o10.text.contains("needs a newer Ark Server Hub for this"), "{}", o10.text);
        assert!(o10.named("Check now").unwrap().2, "Check now disabled when unsupported");
        assert!(commands.try_recv().is_err(), "no unsupported host commands sent");
    }

    #[test]
    fn o6_and_o10_work_remotely_using_authorized_host_reads_and_investigate_route() {
        use crate::remote_host::{lock as rlock, Command, Fetched};
        let ctx = egui::Context::default();
        let (mut app, commands) = crate::ui::client::live_host(
            &["playerHistory", "players", "survivorInvestigate", "backups"],
            serde_json::json!({}),
        );
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";

        // Open Find a player on connected host and answer the authorized host reads.
        app.tab = TAB_FIND_PLAYER;
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        let reads: Vec<Command> = commands.try_iter().collect();
        assert_eq!(reads.len(), 3, "expected 2 history reads + 1 running roster read");
        {
            let mut view = rlock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            for cmd in reads {
                let Command::Read { key, path, .. } = cmd else {
                    panic!("expected Read");
                };
                let body = if path.ends_with("/one/players/history") {
                    serde_json::json!({
                        "profileId": "one",
                        "players": [{
                            "id": id,
                            "name": "RemoteRex",
                            "profile": "HostSurvivor",
                            "firstSeen": "2026-11-20T10:00:00Z",
                            "lastSeen": "2026-11-24T12:00:00Z",
                            "sessions": 3
                        }]
                    })
                } else if path.ends_with("/two/players/history") {
                    serde_json::json!({"profileId": "two", "players": []})
                } else {
                    serde_json::json!({
                        "profileId": "one",
                        "partial": false,
                        "players": [{"id": id, "name": "RemoteRex", "profile": "HostSurvivor"}]
                    })
                };
                view.reads.insert(key, Fetched { at: now, result: Ok(body) });
            }
        }
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(drawn.text.contains("RemoteRex"), "{}", drawn.text);
        assert!(drawn.text.contains("Online"), "{}", drawn.text);

        // Hand off from O6 -> O10 and run remote investigation via host API.
        click_named(&ctx, TALL, "Check and restore RemoteRex (HostSurvivor)", &mut |ui| {
            app.players_page(ui, 0)
        });
        assert_eq!(app.tab, TAB_CHECK_PLAYER);
        assert_eq!(app.players.investigation.eos_id_input, id);
        click_named(&ctx, TALL, "Check now", &mut |ui| app.players_page(ui, 0));
        let Command::Preview {
            key,
            operation,
            path,
            body,
        } = commands.try_recv().expect("expected investigate preview command")
        else {
            panic!("expected Preview command");
        };
        assert_eq!(operation, "survivorInvestigate");
        assert_eq!(path, "/api/host/1/players/investigate");
        assert_eq!(body["eosId"], id);

        // Deliver validated host report and confirm UI displays it without touching local disk.
        rlock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key,
            Fetched {
                at: Instant::now(),
                result: Ok(serde_json::json!({
                    "eosId": id,
                    "accountNames": ["RemoteRex"],
                    "survivorNames": ["HostSurvivor"],
                    "scannedAtUtc": "2026-11-24T15:00:00Z",
                    "timedOut": false,
                    "profilesChecked": 2,
                    "saveRootsChecked": 2,
                    "clusterRootsChecked": 1,
                    "backupRootsChecked": 2,
                    "archivesInspected": 1,
                    "unreadableArchives": 0,
                    "truncated": false,
                    "tribeFilesSeen": 0,
                    "liveProfiles": [],
                    "transferClues": [],
                    "candidates": [{
                        "profileId": "one",
                        "serverName": "The Island",
                        "map": "TheIsland_WP",
                        "clusterId": "alpha",
                        "source": "world_backup",
                        "archiveName": "TheIsland_WP_24.11.2026_14.00.00.zip",
                        "entryName": format!("{id}.arkprofile"),
                        "entrySizeBytes": 512,
                        "archiveSizeBytes": 2048,
                        "timestampUtc": "2026-11-24T14:00:00Z",
                        "manual": false,
                        "relevance": "expected_source",
                        "selectionReason": "Matches expected source map",
                        "elapsedText": "1h ago",
                        "progressNote": "Progress saved after may be absent."
                    }],
                    "uncertainLeads": [],
                    "timeline": [],
                    "issues": [],
                    "readiness": {"blocked": false, "blockers": []}
                })),
            },
        );
        let report_ui = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(
            report_ui.text.contains("Backups that can bring this player back (1)"),
            "{}",
            report_ui.text
        );
        click_named(&ctx, TALL, "What was checked", &mut |ui| app.players_page(ui, 0));
        let report_ui = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(
            report_ui.text.contains("TheIsland_WP_24.11.2026_14.00.00.zip"),
            "{}",
            report_ui.text
        );
    }

    #[test]
    fn o10_hands_off_from_o6_runs_worker_read_only_and_finds_verified_backup() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("o10-ui-handoff");
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let (island_dir, island_ep) = {
            let mut config = app.engine.config();
            config.servers[0].folder = root.join("island").to_string_lossy().into_owned();
            config.servers[1].folder = root.join("rag").to_string_lossy().into_owned();
            config.servers[0].cluster_id = "alpha".into();
            config.servers[1].cluster_id = "alpha".into();
            config.servers[0].history = Arc::new(vec![HistoryEntry {
                name: "Rex".into(),
                profile: "SurvivorRex".into(),
                id: id.into(),
                first_seen: "2026-11-20 10:00".into(),
                last_seen: "2026-11-24 14:00".into(),
                sessions: 4,
            }]);
            (config.servers[0].clone(), config.servers[0].endpoint.clone())
        };
        let saves = island_dir.saves_dir();
        std::fs::create_dir_all(&saves).unwrap();
        let live_file = saves.join(format!("{id}.arkprofile"));
        std::fs::write(&live_file, b"untouched-live").unwrap();
        let backups = island_dir.backups_dir();
        std::fs::create_dir_all(&backups).unwrap();
        let archive = backups.join("TheIsland_WP_24.11.2026_13.55.00.zip");
        let profile_entry = format!("{id}.arkprofile");
        crate::backup::zip_of(
            &archive,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_entry.as_str(), b"verified-backup-bytes".as_slice()),
            ],
            Some(format!("ArkServerHub backup v1 owner={island_ep}")),
            zip::write::SimpleFileOptions::default(),
        );

        // Start on Find a player and go on to the check of one.
        app.tab = TAB_FIND_PLAYER;
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        click_named(&ctx, TALL, "Check and restore Rex (SurvivorRex)", &mut |ui| app.players_page(ui, 0));
        assert_eq!(app.tab, TAB_CHECK_PLAYER);
        assert_eq!(app.players.investigation.eos_id_input, id);

        // Run the read-only worker scan via the UI button.
        click_named(&ctx, TALL, "Check now", &mut |ui| app.players_page(ui, 0));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        while app.players.investigation.report.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            last = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        }
        let report = app
            .players
            .investigation
            .report
            .as_ref()
            .expect("worker produced investigation report");
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.live_profiles.len(), 1);
        assert!(last.text.contains("Backups that can bring this player back (1)"), "{}", last.text);
        assert_eq!(std::fs::read(&live_file).unwrap(), b"untouched-live", "strictly read-only");
    }

    #[test]
    fn o6_and_o10_clear_cached_ui_state_when_host_permissions_are_revoked() {
        use crate::remote_host::{lock as rlock, Command, Fetched};
        let ctx = egui::Context::default();
        let (mut app, commands) = crate::ui::client::live_host(
            &["playerHistory", "players", "survivorInvestigate", "backups"],
            serde_json::json!({}),
        );
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";

        // Populate O6 search cache.
        app.tab = TAB_FIND_PLAYER;
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        let reads: Vec<Command> = commands.try_iter().collect();
        {
            let mut view = rlock(&app.client.as_ref().unwrap().session.view);
            let now = Instant::now();
            for cmd in reads {
                let Command::Read { key, path, .. } = cmd else { continue };
                let body = if path.ends_with("/one/players/history") {
                    serde_json::json!({
                        "profileId": "one",
                        "players": [{"id": id, "name": "SecretName", "profile": "HiddenChar", "sessions": 1}]
                    })
                } else if path.ends_with("/two/players/history") {
                    serde_json::json!({"profileId": "two", "players": []})
                } else {
                    serde_json::json!({"profileId": "one", "partial": false, "players": []})
                };
                view.reads.insert(key, Fetched { at: now, result: Ok(body) });
            }
        }
        let populated = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(populated.text.contains("SecretName"), "{}", populated.text);
        assert_eq!(app.players.global_search.index.records.len(), 1);

        // Populate O10 report on host.
        click_named(&ctx, TALL, "Check and restore SecretName (HiddenChar)", &mut |ui| {
            app.players_page(ui, 0)
        });
        click_named(&ctx, TALL, "Check now", &mut |ui| app.players_page(ui, 0));
        let Command::Preview { key, .. } = commands.try_recv().unwrap() else {
            panic!("expected Preview");
        };
        rlock(&app.client.as_ref().unwrap().session.view).reads.insert(
            key,
            Fetched {
                at: Instant::now(),
                result: Ok(serde_json::json!({
                    "eosId": id,
                    "accountNames": ["SecretName"],
                    "survivorNames": ["HiddenChar"],
                    "scannedAtUtc": "2026-11-24T15:00:00Z",
                    "timedOut": false,
                    "profilesChecked": 2,
                    "saveRootsChecked": 2,
                    "clusterRootsChecked": 1,
                    "backupRootsChecked": 2,
                    "archivesInspected": 1,
                    "unreadableArchives": 0,
                    "truncated": false,
                    "tribeFilesSeen": 0,
                    "liveProfiles": [],
                    "transferClues": [],
                    "candidates": [{
                        "profileId": "two",
                        "serverName": "Ragnarok",
                        "map": "Ragnarok_WP",
                        "clusterId": "alpha",
                        "source": "world_backup",
                        "archiveName": "Ragnarok_WP_24.11.2026_14.00.00.zip",
                        "entryName": format!("{id}.arkprofile"),
                        "entrySizeBytes": 256,
                        "archiveSizeBytes": 1024,
                        "profileCrc32": "01020304",
                        "timestampUtc": "2026-11-24T14:00:00Z",
                        "manual": false,
                        "relevance": "expected_source",
                        "selectionReason": "Matches expected source map",
                        "elapsedText": "1h ago",
                        "progressNote": "Progress saved after may be absent."
                    }],
                    "uncertainLeads": [],
                    "timeline": [],
                    "issues": [],
                    "readiness": {"blocked": false, "blockers": []}
                })),
            },
        );
        click_named(&ctx, TALL, "What was checked", &mut |ui| app.players_page(ui, 0));
        let report_ui = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(report_ui.text.contains("Ragnarok_WP_24.11.2026_14.00.00.zip"), "{}", report_ui.text);

        // Verify connected-host handoff into Backups -> Test a download (tab 4).
        click_named(&ctx, TALL, "Test a downloaded copy", &mut |ui| app.players_page(ui, 0));
        assert!(app.view == View::Server(1) && app.page == Page::Backups && app.tab == 4);

        // Return to Players and revoke all O6/O10 capabilities -> cached UI data must vanish immediately.
        app.page = Page::Players;
        {
            let mut view = rlock(&app.client.as_ref().unwrap().session.view);
            let ops = view.operations.as_object_mut().unwrap();
            ops.remove("playerHistory");
            ops.remove("players");
            ops.remove("survivorInvestigate");
        }
        app.tab = TAB_FIND_PLAYER;
        let revoked_o6 = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(!revoked_o6.text.contains("SecretName"), "{}", revoked_o6.text);
        assert!(app.players.global_search.index.records.is_empty());

        app.tab = TAB_CHECK_PLAYER;
        let revoked_o10 = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        assert!(
            !revoked_o10.text.contains("Ragnarok_WP_24.11.2026_14.00.00.zip"),
            "{}",
            revoked_o10.text
        );
        assert!(app.players.investigation.report.is_none());
    }

    #[test]
    fn o10_local_handoff_runs_o4_verification_and_rechecks_running_state_before_opening_backups() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("o10-ui-verify-recheck");
        let id = "000e11a3b2c4d5e6f708192a3b4c5d6e";
        let (island_dir, island_ep) = {
            let mut config = app.engine.config();
            config.servers[0].folder = root.join("island").to_string_lossy().into_owned();
            config.servers[0].cluster_id = "alpha".into();
            (config.servers[0].clone(), config.servers[0].endpoint.clone())
        };
        let backups = island_dir.backups_dir();
        std::fs::create_dir_all(&backups).unwrap();
        let archive = backups.join("TheIsland_WP_24.11.2026_13.55.00.zip");
        let profile_entry = format!("{id}.arkprofile");
        crate::backup::zip_of(
            &archive,
            [
                ("TheIsland_WP.ark", b"world".as_slice()),
                (profile_entry.as_str(), b"verified-backup-bytes".as_slice()),
            ],
            Some(format!("ArkServerHub backup v1 owner={island_ep}")),
            zip::write::SimpleFileOptions::default(),
        );

        app.start_survivor_investigation(id, vec!["Rex".into()], Some(island_ep), None);
        click_named(&ctx, TALL, "Check now", &mut |ui| app.players_page(ui, 0));
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.players.investigation.report.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        }

        // Trigger read-only O4 verification directly from the candidate card.
        // Named after the time of the backup, which is a few minutes ago.
        let shown = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        let test = shown.nodes.iter().find(|n| n.1.starts_with("Test backup from ")).unwrap().1.clone();
        click_named(&ctx, TALL, &test, &mut |ui| app.players_page(ui, 0));
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut verified_ui = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        while !verified_ui.text.contains("Tested, OK") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            verified_ui = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        }
        assert!(verified_ui.text.contains("Tested, OK"), "{}", verified_ui.text);
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 1, "no files written by O4 check");

        // If the server starts running after the scan, Open Backups to review must refuse navigation.
        app.engine.live()[0].state = State::Running;
        click_named(&ctx, TALL, "Open in Backups", &mut |ui| app.players_page(ui, 0));
        assert!(app.page == Page::Players, "must not hand off while server is running");

        // Stopping again does not make the invalidated report current.
        assert!(app.players.investigation.report.is_none());
        app.engine.live()[0].state = State::Stopped;
        click_named(&ctx, TALL, "Check now", &mut |ui| app.players_page(ui, 0));
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.players.investigation.report.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.players_page(ui, 0));
        }
        click_named(&ctx, TALL, "Open in Backups", &mut |ui| app.players_page(ui, 0));
        assert!(app.view == View::Server(0) && app.page == Page::Backups && app.tab == 0);
    }
}
