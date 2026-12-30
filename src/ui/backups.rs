//! Backup settings, the list of backups, and bringing one back.
use super::dialogs::Dialog;
use super::theme::*;
use super::{put_back, App};
use crate::backup::{self, KeptFor, Retention};
use crate::config::Server;
use crate::engine::{BackupKind, State};
use crate::process;
use eframe::egui::{self, Color32, RichText, Ui};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the folders are read again while the page stays open, for what other programs change in them. They
/// are also read when it opens, after this app's own changes and when a backup ends.
const REFRESH: Duration = Duration::from_secs(60);

/// Leave room for the full date, the incomplete/manual markers and the armed "Delete it" button.
const SINGLE_LINE_BACKUP: f32 = 660.0;

/// A player's profile backup as the list shows it, its time and what a search looks in made once, as the list draws on every frame.
struct PlayerItem {
    backup: backup::PlayerBackup,
    size: u64,
    label: String,
    /// The name and the id in lower case.
    words: [String; 2],
}

impl PlayerItem {
    fn new((backup, size): (backup::PlayerBackup, u64)) -> Self {
        Self {
            label: when_text(backup.at),
            words: [backup.name.to_lowercase(), backup.id.to_lowercase()],
            backup,
            size,
        }
    }
}

struct Item {
    path: PathBuf,
    /// The backup's time as the lists show it, formatted once when the folder is read as the lists draw on every frame.
    label: String,
    size: u64,
    manual: bool,
}

#[derive(Clone, Copy)]
enum BackupOption {
    Schedule,
    Retention,
    Copies,
    Folder,
}

#[derive(Default)]
pub struct BackupsState {
    /// One-shot destination when the user opens Options from an empty list.
    open_option: Option<BackupOption>,
    items: Vec<Item>,
    loaded_at: Option<Instant>,
    listing_error: Option<String>,
    can_undo: bool,
    has_old_backups: bool,
    automatic: backup::Counts,
    shared: Option<String>,
    folder_edit: Option<FolderEdit>,
    listed: Option<ListingKey>,
    /// The folder listing being read off the interface thread.
    pending: Option<mpsc::Receiver<Listing>>,
    /// A new backup folder waiting for a yes, as (server, folder). Choosing it moves the existing backups.
    confirm_move: Option<(String, String)>,
    players: Vec<PlayerItem>,
    settings: Vec<Item>,
    /// Servers whose folders are still being read, by endpoint. One reader each, as a stalled drive would only
    /// block every new one.
    in_flight: Arc<Mutex<HashSet<String>>>,
    /// Where the folders are read.
    reader: crate::background::Background,
    /// Set by a worker once it has changed what is in the folders.
    changed: Arc<AtomicBool>,
    /// The frame the page was last drawn in, and whether a backup was being made then.
    drawn: Option<u64>,
    backing_up: bool,
    player_filter: String,
    player_page: usize,
    /// A restore or delete waiting for a yes, with the server it was asked for.
    ask: Option<(String, Ask)>,
    /// The settings zip being made, set once it is done.
    pub(super) settings_job: Option<Arc<AtomicBool>>,
    /// Per-server settings zip jobs started from this page, keyed by server endpoint.
    settings_jobs: HashMap<String, Arc<AtomicBool>>,
    /// Set before starting a restore worker, including its wait for file admission.
    restore_job: Option<Arc<AtomicBool>>,
    /// Asks for a server's waiting changes to be shown. `pending_for` is the one on screen, by its permanent
    /// name, as the list can shift while it is open.
    pub pending_open: Option<usize>,
    pub(super) pending_for: Option<String>,
}

/// Marks a background job done when it is dropped, so a panic can't leave it looking busy for ever.
pub(super) struct DoneOnDrop(pub(super) Arc<AtomicBool>);

impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        super::redraw::wake();
    }
}

/// What a yes is for. Each holds the backup file it was asked about.
#[derive(Clone, PartialEq)]
enum Ask {
    RestorePlayer(PathBuf),
    DeletePlayer(PathBuf),
    RestoreSettings(PathBuf),
    DeleteSettings(PathBuf),
}

/// What a read of the backup folders found.
struct Listing {
    items: Vec<Item>,
    listing_error: Option<String>,
    can_undo: bool,
    has_old_backups: bool,
    /// What the limits count and leave alone.
    automatic: backup::Counts,
    /// Another server whose backups land in this folder (`shared_with`).
    shared: Option<String>,
    players: Vec<PlayerItem>,
    settings: Vec<Item>,
}

#[derive(PartialEq, Eq)]
struct ListingKey {
    endpoint: String,
    map: String,
    folder: PathBuf,
    saves: PathBuf,
    save_games: PathBuf,
}

impl ListingKey {
    fn of(server: &Server) -> Self {
        Self {
            endpoint: server.endpoint.clone(),
            map: server.map.clone(),
            folder: server.backups_dir(),
            saves: server.saves_dir(),
            save_games: server.save_games_dir(),
        }
    }
}

struct FolderEdit {
    server: String,
    saved: String,
    text: String,
}

impl BackupsState {
    pub(super) fn remote_choices(&self) -> impl Iterator<Item = (&Path, &str, u64)> + Clone {
        self.items.iter().map(|item| (item.path.as_path(), item.label.as_str(), item.size))
    }

    /// Typing never changes where automatic backups go before Apply is pressed.
    fn folder_draft(&mut self, server: &Server) -> &mut String {
        if self
            .folder_edit
            .as_ref()
            .is_none_or(|edit| edit.server != server.endpoint || edit.saved != server.backup_dir)
        {
            self.confirm_move = None;
            self.folder_edit = Some(FolderEdit {
                server: server.endpoint.clone(),
                saved: server.backup_dir.clone(),
                text: server.backup_dir.clone(),
            });
        }
        &mut self.folder_edit.as_mut().unwrap().text
    }

    /// Every backup on screen that a folder change moves, which is not all of them: import backups are never listed.
    fn known_backups(&self) -> usize {
        self.items.len() + self.players.len() + self.settings.len()
    }

    /// A folder change always asks first, whatever the lists show. They may still be loading, or hold only
    /// some kinds of backup, while the worker moves world, settings, player and import backups alike.
    fn ask_to_move(&mut self, endpoint: &str, path: String) {
        self.confirm_move = Some((endpoint.to_string(), path));
    }

    /// Whether the settings zip that was being made has finished. The list is read again then, not before.
    fn settings_job_done(&mut self) -> Option<bool> {
        let done = self.settings_job.as_ref()?.load(Ordering::Acquire);
        if done {
            self.settings_job = None;
            self.reload();
        }
        Some(done)
    }

    /// Whether a settings zip started for `endpoint` is still running, pruning finished jobs and reloading when `endpoint` finishes.
    fn settings_job_running_for(&mut self, endpoint: &str) -> bool {
        let legacy_running = self.settings_job_done() == Some(false);
        let mut finished_here = false;
        self.settings_jobs.retain(|server, done| {
            let done = done.load(Ordering::Acquire);
            if done && server == endpoint {
                finished_here = true;
            }
            !done
        });
        if finished_here {
            self.reload();
        }
        legacy_running || self.settings_jobs.contains_key(endpoint)
    }

    /// Whether a settings zip started from this page is still being written, wherever the user is now.
    pub(super) fn settings_zip_running(&self) -> bool {
        self.settings_job.as_ref().is_some_and(|done| !done.load(Ordering::Acquire))
            || self.settings_jobs.values().any(|done| !done.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(super) fn begin_restore(&mut self) -> Option<DoneOnDrop> {
        if self.restore_running() {
            return None;
        }
        let done = Arc::new(AtomicBool::new(false));
        self.restore_job = Some(done.clone());
        Some(DoneOnDrop(done))
    }

    pub(super) fn track_restore(&mut self, done: Arc<AtomicBool>) {
        self.restore_job = Some(done);
    }

    pub(super) fn restore_running(&self) -> bool {
        self.restore_job.as_ref().is_some_and(|done| !done.load(Ordering::Acquire))
    }

    pub(super) fn finish_restore(&mut self) {
        if self.restore_job.is_some() && !self.restore_running() {
            self.restore_job = None;
            self.reload();
        }
    }

    pub fn reload(&mut self) {
        self.loaded_at = None;
        self.listing_error = None;
        // An answer already on its way may predate whatever asked for this.
        self.pending = None;
    }

    /// Held by a worker that changes what is in the folders, which are read again once it ends, however it ends.
    fn reload_after(&self) -> DoneOnDrop {
        DoneOnDrop(self.changed.clone())
    }

    /// Never show a pending or cached listing for different file locations or an old run's map.
    fn listing_needed(&mut self, key: ListingKey) -> bool {
        if self.listed.as_ref() != Some(&key) {
            self.reload();
            self.items.clear();
            self.players.clear();
            self.player_filter.clear();
            self.player_page = 0;
            self.ask = None;
            self.settings.clear();
            self.automatic = backup::Counts::default();
            self.shared = None;
            self.can_undo = false;
            self.has_old_backups = false;
            self.listed = Some(key);
        }
        match self.pending.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(found)) => {
                self.pending = None;
                self.can_undo = found.can_undo;
                self.automatic = found.automatic;
                self.shared = found.shared;
                self.has_old_backups = found.has_old_backups;
                self.items = found.items;
                self.listing_error = found.listing_error;
                self.players = found.players;
                self.settings = found.settings;
                self.loaded_at = Some(Instant::now());
            }
            Some(Err(mpsc::TryRecvError::Empty)) => return false,
            Some(Err(mpsc::TryRecvError::Disconnected)) => self.pending = None,
            None => {}
        }
        self.loaded_at.is_none_or(|t| t.elapsed() >= REFRESH)
    }

    /// Folders are read on another thread, so a slow or sleeping drive never freezes the window.
    fn refresh(&mut self, server: &Server, engine: &crate::engine::Engine, ctx: &egui::Context) {
        if self.changed.swap(false, Ordering::AcqRel) {
            self.reload();
        }
        let key = ListingKey::of(server);
        let (folder, saves, map) = (key.folder.clone(), key.saves.clone(), key.map.clone());
        // One still reading is out of date, and the frame it asks for when it ends starts the one that counts.
        if !self.listing_needed(key) {
            return;
        }
        // Without either folder the relative default points into the app's working directory.
        let installed_folder = !server.folder.trim().is_empty();
        if !installed_folder && server.backup_dir.trim().is_empty() {
            self.loaded_at = Some(Instant::now());
            return;
        }
        if !crate::engine::lock(&self.in_flight).insert(server.endpoint.clone()) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(receiver);
        let targets = backup::Targets::of(server);
        let (mark, seen) = (engine.world_mark(server), engine.seen_worlds(server));
        let others = other_backup_folders(engine, server);
        let base = backup::listing_base(server).to_path_buf();
        let ctx = ctx.clone();
        let (player_folder, settings_folder) = (folder.join(backup::PLAYER_FOLDER), folder.join(backup::SETTINGS_FOLDER));
        let reading = super::players::ClearInFlight(self.in_flight.clone(), server.endpoint.clone());
        self.reader.run(move |free| {
            let can_undo = installed_folder && backup::can_undo(&targets);
            let automatic = backup::counts(&folder, &map, &targets.owner, backup::Known { mark, seen: &seen });
            let shared = shared_with(&folder, &others);
            let has_old_backups = installed_folder && folder != saves && backup::has_backups(&saves);
            let mut listing_error = None;
            let items = backup::list_sized_reporting(&folder, &base, |error| {
                listing_error.get_or_insert_with(|| error.to_string());
            })
            .into_iter()
            .map(|(path, when, size)| Item {
                label: when_text(Some(when)) + if backup::is_incomplete(&path, &map) { " (incomplete)" } else { "" },
                size,
                manual: backup::is_manual(&path),
                path,
            })
            .collect();
            let players = backup::list_players_sized(&player_folder)
                .into_iter()
                .map(PlayerItem::new)
                .collect();
            let settings = backup::list_settings(&settings_folder)
                .into_iter()
                .map(|(path, when)| Item {
                    size: std::fs::metadata(&path).map_or(0, |m| m.len()),
                    manual: false,
                    label: when_text(Some(when)),
                    path,
                })
                .collect();
            drop(free);
            let _ = sender.send(Listing {
                items,
                listing_error,
                can_undo,
                has_old_backups,
                automatic,
                shared,
                players,
                settings,
            });
            drop(reading);
            ctx.request_repaint();
        });
    }
}

/// Marks a backup the limits leave alone. On this PC's list and on another host's.
pub(super) fn kept_label(why: KeptFor) -> (&'static str, Color32) {
    match why {
        KeptFor::BeforeLoss => ("Kept: before the world shrank", WARN),
        KeptFor::AfterLoss => ("Kept: after the world shrank", MUTED),
        KeptFor::BeforeUpdate => ("Kept: before an update", MUTED),
    }
}

/// A backup's mark, with what it means for its owner on hover.
pub(super) fn backup_mark(ui: &mut Ui, (words, colour): (&str, Color32)) {
    let mark = ui.scope(|ui| pill(ui, words, colour)).response;
    let why = [KeptFor::BeforeLoss, KeptFor::AfterLoss, KeptFor::BeforeUpdate]
        .into_iter()
        .find(|why| kept_label(*why).0 == words);
    if let Some(why) = why {
        mark.on_hover_text(match why {
            KeptFor::BeforeLoss => "Made before the world shrank. If the world was lost, restore the newest backup from before then.",
            KeptFor::AfterLoss => "The first backup after the world shrank. It holds the smaller world.",
            KeptFor::BeforeUpdate => "Made before a game update. It is kept on top of your backup limit.",
        });
    }
}

/// What is kept on top of the limits, with the space it takes where that is known.
fn before_update_text(kept: (usize, u64)) -> String {
    let size = match kept {
        (0, _) => String::new(),
        (_, size) => format!(" They use {}.", process::format_bytes(size)),
    };
    format!(
        "The last {} made before a game update are kept as well.{size}",
        backup::BEFORE_UPDATE_KEPT
    )
}

/// What the page says will and won't be deleted: the counts of `backup::counts`, `most` the
/// fixed number kept, if that is how, and `shared` another server that keeps its backups there too.
fn retention_notes(shared: Option<&str>, (automatic, unmanaged): (usize, usize), most: Option<usize>) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(other) = shared {
        notes.push(format!("{other} keeps its backups in this folder too, or that couldn't be checked, so older whole backups here aren't deleted. Give each server its own backup folder."));
    } else if let Some(most) = most.filter(|most| automatic > *most) {
        // The new backup counts too, so one more goes than the list is over by.
        notes.push(format!("The next backup deletes the oldest {}.", automatic + 1 - most));
    }
    if unmanaged > 0 {
        notes.push(format!("{} here that you didn't make yourself won't be deleted: nothing shows this server made them for this map, or they are damaged or dated in the future. Delete them yourself if you don't need them.", plural(unmanaged, "backup")));
    }
    notes
}

/// The other servers' names and the folders their backups land in, as set now and as their runs began.
fn other_backup_folders(engine: &crate::engine::Engine, server: &Server) -> Vec<(String, PathBuf)> {
    let servers = engine.config().servers.clone();
    let others = servers
        .into_iter()
        .enumerate()
        .filter(|(_, other)| other.endpoint != server.endpoint);
    others
        .flat_map(|(index, other)| [engine.backup_profile(index, &other.endpoint).ok(), Some(other)])
        .flatten()
        .filter(|other| !other.folder.trim().is_empty() || !other.backup_dir.trim().is_empty())
        .map(|other| {
            let folder = other.backups_dir();
            (other.name, folder)
        })
        .collect()
}

/// The other server, if any, whose backups land in `mine`, so that nothing there is pruned, as
/// `Engine::shares_backups` finds it. Reads the disk.
fn shared_with(mine: &Path, others: &[(String, PathBuf)]) -> Option<String> {
    let unchecked = others.iter().find(|(_, folder)| crate::paths::Real::of(folder).is_err());
    unchecked
        .map(|(name, _)| name.clone())
        .or_else(|| crate::config::backup_sharer(mine, others).0)
}

/// The question before a folder change. `known` counts the backups on screen, which may not be all there are.
fn move_question(known: usize, path: &str) -> String {
    let to = if path.is_empty() { "the save folder" } else { path };
    if known == 0 {
        format!("Move any backups kept here to {to}?")
    } else {
        format!("Move your {} and any others kept here to {to}?", plural(known, "backup"))
    }
}

/// Points the server's backups at `path` and takes its backups along. Refused when another server's
/// backups would land in the same folder, as their pruning would delete each other's. When the old
/// folder is already shared, nothing is moved, as whose backup is whose can't be told from the names.
impl App {
    fn open_backup_option(&mut self, option: BackupOption) {
        self.backups.open_option = Some(option);
        self.tab = 3;
    }

    /// Shows the folder among the backup options of the server that is open.
    pub(super) fn show_backup_folder(&mut self) {
        self.open_backup_option(BackupOption::Folder);
    }

    pub(super) fn open_backup_schedule(&mut self) {
        self.open_page(super::Page::Backups);
        self.open_backup_option(BackupOption::Schedule);
    }

    pub(super) fn backup_shortcuts(&mut self, ui: &mut Ui, schedule: bool) {
        ui.horizontal_wrapped(|ui| {
            if icon_button(ui, icon::FOLDER, "Choose backup folder", Look::Plain).clicked() {
                self.open_backup_option(BackupOption::Folder);
            }
            if schedule && icon_button(ui, icon::SCHEDULE, "Review backup schedule", Look::Plain).clicked() {
                self.open_backup_option(BackupOption::Schedule);
            }
        });
    }

    fn backup_option_links(&mut self, ui: &mut Ui) {
        let options = [
            BackupOption::Schedule,
            BackupOption::Retention,
            BackupOption::Copies,
            BackupOption::Folder,
        ];
        if let Some(i) = jump_bar(ui, &["Schedule", "Retention", "Extra copies", "Folder"]) {
            self.backups.open_option = Some(options[i]);
        }
    }

    fn backup_settings(&mut self, ui: &mut Ui, index: usize) {
        let mut changed = false;
        let mut browse = false;
        let mut folder_change = None;
        let (automatic, shared) = (&self.backups.automatic, self.backups.shared.clone());
        let (automatic, before_update) = ((automatic.counted, automatic.unmanaged), automatic.before_update);
        let restore_running = !self.on_client()
            && (self.backups.restore_running() || self.view_of(index).is_some_and(|s| self.engine.restore_running(Some(&s.endpoint))));
        let folder_held = self.client_field_refusal("backup_dir");
        let folder_free = !restore_running
            && self
                .engine
                .live()
                .get(index)
                .is_some_and(|live| live.state == State::Stopped && !live.backing_up);
        let Some((base, mut server)) = self.edit_copy(index) else { return };
        let s = &mut server;
        let endpoint = s.endpoint.clone();
        let client = self.on_client();
        let count = self.backups.known_backups();
        let mut answer = None;
        let asking = self
            .backups
            .confirm_move
            .clone()
            .filter(|(server, _)| {
                *server == endpoint
                    && self
                        .backups
                        .folder_edit
                        .as_ref()
                        .is_some_and(|e| e.server == endpoint && e.saved == s.backup_dir)
            })
            .map(|(_, path)| path);
        let target = self.backups.open_option.take();
        let folder_draft = self.backups.folder_draft(s);
        let held = folder_held.as_deref();
        let folder_free = folder_free && held.is_none();
        if matches!(target, Some(BackupOption::Schedule)) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        section(
            ui,
            "Automatic world backups",
            "These run while the server is up. Automatic cleanup keeps all manual backups.",
            |ui| {
                ui.horizontal(|ui| {
                    ui.label("Back up every");
                    let longest = s.longest_backup_period();
                    changed |= number(ui, amount(&mut s.backup_minutes).range(15..=longest).suffix(" min")).changed();
                });
                if s.advanced_backups {
                    ui.label(
                        RichText::new(format!(
                            "{} minutes at most while Everything in the save folder is on.",
                            s.longest_backup_period()
                        ))
                        .color(MUTED),
                    );
                }
                changed |= tick(ui, &mut s.advanced_backups, "Everything in the save folder, not only the world").changed();
                changed |= tick_if(ui, s.advanced_backups, &mut s.include_profiles, "Include player profiles")
                    .on_disabled_hover_text("Needs the box above ticked")
                    .changed();
                changed |= tick(ui, &mut s.include_cluster, "Include cluster data").changed();
                ui.label(
                    RichText::new("Cluster data is the characters and dinos players uploaded to move between your servers.").color(MUTED),
                );
            },
        );
        if matches!(target, Some(BackupOption::Retention)) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        section(
            ui,
            "Backup retention",
            "Older automatic backups are deleted so they don't fill your drive.",
            |ui| {
                changed |= tick(ui, &mut s.tiered_backups, "Thin out older backups to save space").changed();
                if s.tiered_backups {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Keep all for");
                        changed |= number(ui, amount(&mut s.keep_all_hours).range(0..=720).suffix(" hours")).changed();
                        ui.label("then");
                        changed |= number(ui, amount(&mut s.per_day).range(1..=96)).changed();
                        ui.label("a day for");
                        changed |= number(ui, amount(&mut s.per_day_days).range(0..=365).suffix(" days")).changed();
                        ui.label("then one a day for");
                        changed |= number(ui, amount(&mut s.daily_days).range(0..=3650).suffix(" days")).changed();
                    });
                    let policy = Retention {
                        keep_all_hours: s.keep_all_hours,
                        per_day_days: s.per_day_days,
                        per_day: s.per_day,
                        daily_days: s.daily_days,
                    };
                    ui.label(
                        RichText::new(format!(
                            "Keeps up to {} backups.",
                            backup::policy_maximum(&policy, s.backup_period())
                        ))
                        .color(MUTED),
                    );
                } else {
                    ui.horizontal(|ui| {
                        ui.label("Keep the newest");
                        changed |= number(ui, amount(&mut s.max_backups).range(1..=1000)).changed();
                    });
                }
                ui.label(RichText::new(before_update_text(before_update)).color(MUTED));
                for note in retention_notes(shared.as_deref(), automatic, (!s.tiered_backups).then_some(s.max_backups as usize)) {
                    ui.label(RichText::new(note).color(WARN));
                }
            },
        );
        if matches!(target, Some(BackupOption::Copies)) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        section(ui, "Extra copies", "Small separate backups you can restore on their own.", |ui| {
            changed |= tick(ui, &mut s.settings_backup, "Also back up the settings files on their own").changed();
            ui.label(RichText::new("Zips Game.ini and GameUserSettings.ini into a ConfigBackups folder inside the backup folder, even while the server is stopped.").color(MUTED));
            if s.settings_backup {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Every");
                    changed |= number(
                        ui,
                        amount(&mut s.settings_backup_minutes)
                            .range(backup::SETTINGS_MINUTES)
                            .suffix(" min"),
                    )
                    .changed();
                    ui.label("keep the newest");
                    changed |= number(ui, amount(&mut s.settings_backup_keep).range(backup::SETTINGS_KEEP)).changed();
                });
            }
            ui.add_space(4.0);
            changed |= tick(ui, &mut s.player_backup, "Back up a player's profile when they join or leave").changed();
            ui.label(RichText::new("Zips that player's profile file into a PlayerProfile folder inside the backup folder, a short while after they join or leave.").color(MUTED));
            if s.player_backup {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Keep the newest");
                    changed |= number(ui, amount(&mut s.player_backup_keep).range(backup::PLAYER_KEEP)).changed();
                    ui.label("for each player");
                });
            }
        });
        if matches!(target, Some(BackupOption::Folder)) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
        section(ui, "Where backups are kept", "Choose the base folder. The Hub adds the map folder. Leave empty to keep backups with your saves. Stop the server before moving backups.", |ui| {
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 90.0).clamp(120.0, 420.0);
                let edit = egui::TextEdit::singleline(folder_draft).hint_text("Use the server's save folder").desired_width(width);
                super::client::explained(ui.add_enabled(held.is_none(), edit), held);
                let no_chooser = (!client).then(chooser_missing).flatten();
                let why = held
                    .or(no_chooser.as_deref())
                    .unwrap_or("Stop the server and wait for its backup to finish first");
                let free = folder_free && no_chooser.is_none();
                browse = super::client::explained(ui.add_enabled(free, egui::Button::new("Browse")), (!free).then_some(why)).clicked();
            });
            let path = folder_draft.trim();
            if !client && path.is_empty() && s.folder.trim().is_empty() {
                ui.label(RichText::new("Choose a backup folder here or set an install folder in Overview.").color(MUTED));
            } else if !client {
                ui.label(format!("Backup destination: {}", s.backups_dir_in(path).display()));
            }
            if path != s.backup_dir && asking.as_deref() != Some(path) {
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(folder_free, egui::Button::new("Apply folder")).on_disabled_hover_text("Stop the server and wait for its backup to finish first").clicked() {
                        folder_change = Some(folder_draft.trim().to_string());
                    }
                    ui.label(RichText::new("Apply to use this folder and move existing backups.").color(MUTED));
                });
            }
            if let Some(pending) = &asking {
                if path != pending || !folder_free {
                    answer = Some(false);
                } else {
                    let text = if client {
                        move_question(count, path)
                    } else {
                        move_question(count, &s.backups_dir_in(path).to_string_lossy())
                    };
                    answer = ask_row(ui, &text, "Move backups", false);
                }
            }
        });
        if let Some(path) = pick_folder_later(ui, ("backup-folder", endpoint.as_str()), browse) {
            folder_draft.clone_from(&path);
            if path.trim() != s.backup_dir && folder_free {
                folder_change = Some(path);
            }
            answer = None;
        }
        let copy_why = if client {
            Some("Open Backups on the host computer to copy settings between servers.")
        } else {
            (!self.has_other_servers()).then_some(super::menus::NO_OTHERS)
        };
        let copy = super::client::explained(
            ui.add_enabled(copy_why.is_none(), egui::Button::new("Copy these settings to all servers")),
            copy_why,
        )
        .on_hover_text("Copies everything above except the backup folder.")
        .clicked();
        self.keep_edits(index, base, server, changed, |before, after, stored| {
            put_back!(before, after => stored; backup_minutes, advanced_backups, include_profiles, include_cluster, tiered_backups, keep_all_hours, per_day, per_day_days,
                daily_days, max_backups, settings_backup, settings_backup_minutes, settings_backup_keep, player_backup, player_backup_keep);
        });
        if copy {
            self.copy_backup_settings(index);
        }
        // Moving backups can't be undone, so a folder change always asks first.
        if let Some(path) = folder_change.take() {
            answer = None;
            self.backups.ask_to_move(&endpoint, path);
            // The question sits in the card above, so it shows on the next frame.
            ui.ctx().request_repaint();
        }
        match answer {
            Some(true) => folder_change = asking,
            Some(false) => self.backups.confirm_move = None,
            None => {}
        }
        if let Some(path) = folder_change {
            self.backups.confirm_move = None;
            if let Some(server) = self.engine.server(index) {
                if self.on_client() {
                    // The host previews the move, naming both folders, before anything is moved.
                    self.client_send(
                        Some(index),
                        super::client::pages::Built::backup_folder(&server.endpoint, &server.name, &path),
                    );
                } else {
                    let done = self.backups.reload_after();
                    self.engine.change_backup_folder_as(index, Some(&server.endpoint), path, done, None);
                }
            }
            self.backups.reload();
        }
    }

    /// Takes existing backups along to a new folder. They stay put while the server runs, as a backup may be under way.
    fn move_backups(&mut self, index: usize, server: &Server) {
        if server.backup_dir.trim().is_empty() {
            return;
        }
        let backing_up = self.engine.live().get(index).is_some_and(|live| live.backing_up);
        if backing_up || self.engine.state_of(index) != Some(State::Stopped) {
            self.engine.toast(format!(
                "Your old backups stayed in {} because the server is busy.",
                server.saves_dir().display()
            ));
            return;
        }
        // The folders are read on the worker, as a slow drive would freeze the window.
        let done = self.backups.reload_after();
        self.engine
            .run_busy_as(index, Some(&server.endpoint), "Moving backups", move |engine| {
                let _done = done;
                let server = engine.server(index).ok_or("That server is gone")?;
                let (from, to) = (server.saves_dir(), server.backups_dir());
                if crate::paths::Real::of(&from)
                    .ok()
                    .zip(crate::paths::Real::of(&to).ok())
                    .is_some_and(|(a, b)| a == b)
                {
                    return Ok("The backups already use that folder".into());
                }
                // The old folder is the saves folder, where backups go without a folder of their own.
                if let Some(other) = engine.shares_backups(
                    index,
                    &Server {
                        backup_dir: String::new(),
                        ..server
                    },
                ) {
                    return Err(format!(
                        "The old backups stayed in {}, as {other} keeps its backups there too and whose is whose can't be told apart.",
                        from.display()
                    ));
                }
                let _files = crate::engine::FileClaim::take(&[&from, &to])?;
                backup::move_all(&from, &to)
                    .map(|n| format!("Moved {}", plural(n, "backup")))
                    .map_err(|e| format!("Could not move them all, so some are still in {}: {e}", from.display()))
            });
        self.backups.reload();
    }

    /// `problem` is why the files of the run aren't known, so nothing can be restored into them.
    fn backup_list(&mut self, ui: &mut Ui, index: usize, server: &Server, stopped: bool, backing_up: bool, problem: Option<&str>) {
        let restore_running = self.backups.restore_running() || self.engine.restore_running(Some(&server.endpoint));
        let can_restore = problem.is_none() && !restore_running && (stopped || self.engine.state_of(index) == Some(State::Running));
        let restore_wait = problem.unwrap_or(if restore_running {
            "Wait for the current restore to finish"
        } else {
            "Wait for the server to start or stop"
        });
        let mut chosen: Option<PathBuf> = None;
        if let Some(error) = &self.backups.listing_error {
            banner(
                ui,
                WARN,
                &format!("Could not read all world backups. Check the backup folder. {error}"),
                None,
            );
            if self.backups.items.is_empty() {
                if icon_button(ui, icon::FOLDER, "Choose backup folder", Look::Plain).clicked() {
                    self.open_backup_option(BackupOption::Folder);
                }
                return;
            }
        }
        if self.backups.items.is_empty() {
            if self.backups.loaded_at.is_some()
                && !backing_up
                && !restore_running
                && problem.is_none()
                && backup_wait(self.engine.state_of(index)).is_none()
                && !server.folder.trim().is_empty()
                && ui.available_width() >= 600.0
            {
                Art::WorldBackup.beside(ui, 72.0);
            }
            let hint = if self.backups.loaded_at.is_none() {
                "Looking for world backups…"
            } else if backing_up {
                "Creating the first world backup…"
            } else if self.engine.live().get(index).is_some_and(|entry| entry.backup_waiting.is_some()) {
                "No world backups yet. The first one is waiting for its turn."
            } else if server.folder.trim().is_empty() && server.backup_dir.trim().is_empty() {
                "Choose a folder in Options to browse existing backups."
            } else if problem.is_some() {
                "No world backups found in the current backup folder."
            } else {
                "No world backups yet. Choose Back up now for a one-time copy."
            };
            ui.label(RichText::new(hint).color(MUTED));
            if problem.is_none() && self.backups.loaded_at.is_some() && !backing_up {
                let no_room = self.engine.live().get(index).and_then(|entry| entry.no_room.clone());
                ui.label(match no_room {
                    Some(room) => {
                        RichText::new(crate::checks::backup_space_text(&server.name, &room.drive, room.free, room.need)).color(WARN)
                    }
                    None => RichText::new(format!(
                        "Automatic backups run every {} minutes while the server is running.",
                        server.backup_period()
                    )),
                });
            }
            if self.backups.loaded_at.is_some() && !backing_up {
                self.backup_shortcuts(ui, problem.is_none());
            }
            return;
        }
        // Up to a thousand can be kept, so rows scrolled out of view are only given their space, at the height
        // the last drawn row took.
        let width = ui.available_width();
        // All rows switch together so a resize never reuses the height of a different layout.
        let compact = width < SINGLE_LINE_BACKUP;
        let height_id = egui::Id::unique("backup-row-height").with(compact);
        let known: Option<f32> = ui.data(|d| d.get_temp(height_id));
        let clip = ui.clip_rect();
        // Read in place with the date already formatted when the list was read, as this runs on every frame.
        for (
            row,
            Item {
                path, label, size, manual, ..
            },
        ) in self.backups.items.iter().enumerate()
        {
            let (size, manual) = (*size, *manual);
            let top = ui.cursor().top();
            if let Some(height) = known.filter(|h| row > 0 && (top + h < clip.top() || top > clip.bottom())) {
                ui.allocate_space(egui::vec2(width, height));
                continue;
            }
            if row > 0 {
                ui.separator();
            }
            // Key each virtualized row by backup path so context menus and buttons stay bound when scrolling.
            let row_id = ui.make_persistent_id(("backup-row", path));
            ui.scope_builder(egui::UiBuilder::new().scope_id(row_id), |ui| {
                let mut details = |ui: &mut Ui| {
                    let row = ui.add(egui::Label::new(label).sense(egui::Sense::click()));
                    let mut menu = |ui: &mut Ui| {
                        if menu_item_if(ui, can_restore, "Restore...", restore_wait) {
                            self.dialog = Some(Dialog::restore(index, &server.endpoint, path));
                        }
                        if menu_item_if(ui, problem.is_none(), "Upload copy...", problem.unwrap_or_default()) {
                            self.offsite.select_world(server, path);
                            self.tab = 4;
                        }
                        if menu_item(ui, "Show in folder") {
                            crate::desktop::show_in_folder(path);
                        }
                        if menu_item(ui, "Copy file path") {
                            ui.ctx().copy_text(path.to_string_lossy().into_owned());
                        }
                    };
                    context_menu(&row, &mut menu);
                    row_menu(ui, path, label, &mut menu);
                    if manual {
                        pill(ui, "Manual", ACCENT);
                    } else if let Some(why) = self.backups.automatic.kept_for(path) {
                        backup_mark(ui, kept_label(why));
                    }
                };
                if compact {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.horizontal(&mut details);
                }
                let restore = ui.horizontal(|ui| {
                    if !compact {
                        details(ui);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if backing_up {
                            ui.add_enabled(false, egui::Button::new("Delete"))
                                .on_disabled_hover_text("Wait for the backup being made to finish");
                        } else if second_click(ui, ("delete-backup", path), "Delete", "Delete it") {
                            chosen = Some(path.clone());
                        }
                        let restore = icon_button_if(ui, can_restore, icon::BACKUP_RESTORE, "Restore", Look::Plain);
                        ui.label(RichText::new(process::format_bytes(size)).monospace().color(MUTED));
                        restore.on_disabled_hover_text(restore_wait).clicked()
                    })
                    .inner
                });
                if restore.inner {
                    self.dialog = Some(Dialog::restore(index, &server.endpoint, path));
                }
            });
            if row > 0 {
                let used = ui.cursor().top() - top - ui.spacing().item_spacing.y;
                ui.data_mut(|d| d.insert_temp(height_id, used));
            }
        }
        if let Some(path) = chosen {
            let folder = server.backups_dir();
            self.delete_later(move || backup::delete_backup_file(&folder, &path));
        }
    }

    /// Deletes a backup off this thread, as it can be on a slow drive, and reads the folders again after it.
    fn delete_later<T>(&self, delete: impl FnOnce() -> std::io::Result<T> + Send + 'static) {
        let (engine, changed) = (self.engine.clone(), self.backups.reload_after());
        std::thread::spawn(move || {
            let _changed = changed;
            let done = delete();
            engine.toast(done.map_or_else(|error| format!("Could not delete it: {error}"), |_| "Backup deleted".to_string()));
        });
    }

    fn copy_backup_settings(&mut self, index: usize) {
        self.copy_to_all(index, "Backup settings", |source, target| {
            target.backup_minutes = source.backup_minutes;
            target.max_backups = source.max_backups;
            target.settings_backup = source.settings_backup;
            target.settings_backup_minutes = source.settings_backup_minutes;
            target.settings_backup_keep = source.settings_backup_keep;
            target.player_backup = source.player_backup;
            target.player_backup_keep = source.player_backup_keep;
            target.advanced_backups = source.advanced_backups;
            target.include_profiles = source.include_profiles;
            target.include_cluster = source.include_cluster;
            target.tiered_backups = source.tiered_backups;
            target.keep_all_hours = source.keep_all_hours;
            target.per_day_days = source.per_day_days;
            target.per_day = source.per_day;
            target.daily_days = source.daily_days;
        });
    }

    pub(super) fn backups_page(&mut self, ui: &mut Ui, index: usize) {
        let Some(planned) = self.view_of(index) else { return };
        let frame = ui.ctx().cumulative_frame_nr();
        let backing_up = self.engine.live().get(index).is_some_and(|l| l.backing_up);
        // Read again as the page opens and as a backup ends.
        if self.backups.drawn.is_none_or(|drawn| drawn + 1 < frame) || (self.backups.backing_up && !backing_up) {
            self.backups.reload();
        }
        (self.backups.drawn, self.backups.backing_up) = (Some(frame), backing_up);
        if self.tab != 4 {
            ui.label(RichText::new("Restoring settings keeps local passwords. Keep backups private. Older ZIPs and import safety copies can contain passwords.").small().color(WARN));
        }
        if self.on_client() {
            marked_tabs(
                ui,
                &mut self.tab,
                &["World backups", "Player profiles", "Settings files", "Options", "Test a download"],
                &[icon::BACKUPS, icon::PEOPLE, icon::DOCUMENT, icon::SETTINGS, icon::BACKUP_RESTORE],
            );
            // The backups are files on the host: it lists them and restores them itself.
            if self.tab == 3 {
                self.backup_option_links(ui);
            }
            match self.tab {
                0 => self.client_backups(ui, index),
                tab => {
                    egui::ScrollArea::vertical()
                        .id_salt(tab)
                        .auto_shrink(false)
                        .show(ui, |ui| match tab {
                            1 => self.client_side_backups(ui, index, true),
                            2 => self.client_side_backups(ui, index, false),
                            4 => {
                                let profile = self.client.as_ref().and_then(|link| link.recovery_profile(&planned.endpoint));
                                self.offsite.client_verifier(ui, profile);
                            }
                            _ => self.backup_settings(ui, index),
                        });
                }
            }
            return;
        }
        marked_tabs(
            ui,
            &mut self.tab,
            &["World backups", "Player profiles", "Settings files", "Options", "Remote copies"],
            &[icon::BACKUPS, icon::PEOPLE, icon::DOCUMENT, icon::SETTINGS, icon::HOSTS],
        );
        if self.tab == 3 {
            self.backups.refresh(&planned, &self.engine, ui.ctx());
            self.backup_option_links(ui);
            egui::ScrollArea::vertical()
                .id_salt(self.tab)
                .auto_shrink(false)
                .show(ui, |ui| self.backup_settings(ui, index));
            return;
        }
        // Looking at the backups never needs the run's own files, only working on them does.
        let (server, problem) = match self.backup_view(index, &planned) {
            Ok(server) => (server, None),
            Err(why) => (planned.clone(), Some(why)),
        };
        let problem = problem.as_deref();
        if let Some(why) = problem.filter(|_| self.tab != 4) {
            banner(ui, WARN, &format!("{why}. The backups here are those of its settings as they are now. Nothing can be backed up or restored until it restarts."), None);
        }
        let needs_folder = server.folder.trim().is_empty();
        let setup = "Choose an install folder before making or restoring backups.";
        if self.tab != 4 && needs_folder && banner(ui, WARN, setup, Some("Open Overview")) {
            self.open_page(super::Page::Overview);
            return;
        }
        let problem = problem.or(needs_folder.then_some(setup));
        self.backups.refresh(&server, &self.engine, ui.ctx());
        if self.tab == 4 {
            self.offsite.show(ui, &self.engine.offsite, Some((&server, &self.backups, problem)));
            match self.offsite.handoff.take() {
                Some(super::offsite::Handoff::World) => {
                    self.backups.reload();
                    self.tab = 0;
                }
                Some(super::offsite::Handoff::Settings) => self.dialog = Some(super::dialogs::Dialog::settings_history()),
                None => {}
            }
            return;
        }
        let stopped = self.engine.live().get(index).is_some_and(|l| l.state == State::Stopped);
        let restore_running = self.backups.restore_running() || self.engine.restore_running(Some(&server.endpoint));
        if restore_running {
            super::theme::busy_line(ui, "Restoring a backup...");
        }
        let waiting = {
            let live = self.engine.live();
            live.get(index)
                .and_then(|entry| entry.backup_waiting.as_ref())
                .map(|waiting| waiting.kind)
        };
        if waiting.is_some() {
            ui.horizontal_wrapped(|ui| {
                super::theme::busy(ui);
                ui.label("This server's backup starts when the ones being made have finished.");
                if ui.button("Cancel backup").clicked() && self.engine.cancel_waiting_backup(index) {
                    self.engine.toast("Backup cancelled");
                }
            });
        }
        if self.tab != 0 {
            // Each tab keeps its own place in the scroll.
            egui::ScrollArea::vertical()
                .id_salt(self.tab)
                .auto_shrink(false)
                .show(ui, |ui| match self.tab {
                    1 => self.player_backups(ui, index, &server, stopped, restore_running),
                    2 => self.settings_backups(ui, index, &server, stopped, restore_running),
                    _ => self.backup_settings(ui, index),
                });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let label = if backing_up { "Backing up..." } else { "Back up now" };
            let wait = problem
                .or(restore_running.then_some("Wait for the current restore to finish"))
                // One asked for takes the place of the timer's.
                .or(waiting
                    .filter(|kind| *kind != BackupKind::Timed)
                    .map(|_| "A backup is already waiting to start"))
                .or(backup_wait(self.engine.state_of(index)));
            if icon_button_if(ui, !backing_up && wait.is_none(), icon::BACKUPS, label, Look::Primary)
                .on_disabled_hover_text(wait.unwrap_or("A backup is being made"))
                .clicked()
            {
                self.engine.backup_now(index, true);
                self.backups.reload();
            }
            let folder = server.backups_dir();
            let has_path = !needs_folder || !server.backup_dir.trim().is_empty();
            if icon_button_if(ui, has_path, icon::FOLDER, "Open folder", Look::Plain)
                .on_disabled_hover_text(setup)
                .clicked()
            {
                self.open_folder(&folder.to_string_lossy());
            }
            self.restore_player_button(ui);
            if self.backups.has_old_backups
                && ui
                    .add_enabled(stopped, egui::Button::new("Move old backups here"))
                    .on_disabled_hover_text("Stop the server first")
                    .clicked()
            {
                self.move_backups(index, &server);
            }
            if self.backups.can_undo
                && icon_button_if(
                    ui,
                    stopped && !restore_running,
                    icon::BACKUP_RESTORE,
                    "Undo last restore",
                    Look::Plain,
                )
                .on_disabled_hover_text(if restore_running {
                    "Wait for the current restore to finish"
                } else {
                    "Stop the server first"
                })
                .clicked()
            {
                self.dialog = Some(Dialog::UndoRestore {
                    index,
                    endpoint: server.endpoint.clone(),
                });
            }
            let waiting = server.pending_ini.len() + server.pending_files.len();
            if waiting > 0
                && ui
                    .button(format!("Waiting changes ({waiting})"))
                    .on_hover_text("Settings changed while the server ran, written at its next start")
                    .clicked()
            {
                self.backups.pending_open = Some(index);
            }
            if self.backups.items.is_empty() {
                return;
            }
            let total: u64 = self.backups.items.iter().map(|i| i.size).sum();
            ui.label(
                RichText::new(format!(
                    "{}, {}",
                    plural(self.backups.items.len(), "backup"),
                    process::format_bytes(total)
                ))
                .color(MUTED),
            );
        });
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            section(ui, "Your backups", "", |ui| {
                self.backup_list(ui, index, &server, stopped, backing_up, problem)
            });
        });
    }
}

/// Takes one waiting change out of the list.
fn remove_waiting(server: &mut Server, entry: &[String; 4]) {
    let mut removed = false;
    server.retain_pending_ini(|row| {
        if !removed && row == entry {
            removed = true;
            return false;
        }
        true
    });
}

/// Takes a whole waiting file out of the list.
fn remove_waiting_file(server: &mut Server, file: &str) {
    server.retain_pending_files(|row| row[0] != file);
}

/// A question with a yes and a cancel. Some(true) is yes.
fn ask_row(ui: &mut Ui, text: &str, yes: &str, risky: bool) -> Option<bool> {
    let mut answer = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(text);
        if ui.button("Cancel").clicked() {
            answer = Some(false);
        }
        let go = if risky { danger(ui, yes) } else { primary(ui, yes) };
        if go.clicked() {
            answer = Some(true);
        }
    });
    answer
}

/// What to wait for before a backup by hand, if anything, as `Engine::backup_as` refuses it.
pub(super) fn backup_wait(state: Option<State>) -> Option<&'static str> {
    match state {
        Some(State::Starting) => Some("Wait until the server has started"),
        Some(State::Stopping) => Some("Wait until the server has stopped"),
        _ => None,
    }
}

fn visit_text(status: &str) -> &'static str {
    match status {
        "connect" => "Joined",
        "disconnect" => "Left",
        "restore" => "Before a restore",
        _ => "Saved",
    }
}

/// Players whose name or id holds every typed word. Empty text shows everyone.
fn matching_players<'a>(all: &'a [PlayerItem], text: &str) -> Vec<&'a PlayerItem> {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    all.iter()
        .filter(|player| words.iter().all(|w| player.words.iter().any(|own| own.contains(w))))
        .collect()
}

/// A long history stays readable: only this many rows are drawn, newest first.
const MOST_SHOWN: usize = 100;

impl App {
    fn ask_for(&self, endpoint: &str, path: &Path) -> Option<Ask> {
        let (server, ask) = self.backups.ask.as_ref()?;
        let same = match ask {
            Ask::RestorePlayer(p) | Ask::DeletePlayer(p) | Ask::RestoreSettings(p) | Ask::DeleteSettings(p) => p == path,
        };
        (server == endpoint && same).then(|| ask.clone())
    }

    fn player_backups(&mut self, ui: &mut Ui, index: usize, server: &Server, stopped: bool, restore_running: bool) {
        let endpoint = server.endpoint.clone();
        if (!stopped || restore_running) && matches!(&self.backups.ask, Some((ep, Ask::RestorePlayer(_))) if ep == &endpoint) {
            self.backups.ask = None;
        }
        let mut chosen: Option<Ask> = None;
        let mut answered: Option<(Ask, bool)> = None;
        section(
            ui,
            "Player profile backups",
            "Restore one player without rolling back the rest of the world.",
            |ui| {
                if self.backups.players.is_empty() {
                    if self.backups.loaded_at.is_none() {
                        ui.label(RichText::new("Looking for player backups…").color(MUTED));
                    } else if server.player_backup {
                        ui.label(
                            RichText::new("Profile backups are on. The first copy will appear after a player joins or leaves.")
                                .color(MUTED),
                        );
                    } else {
                        ui.label(
                            RichText::new("Profile backups are off. Turn them on in Options to save a copy when a player joins or leaves.")
                                .color(MUTED),
                        );
                        if ui.button("Open backup options").clicked() {
                            self.open_backup_option(BackupOption::Copies);
                        }
                    }
                    return;
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.backups.player_filter)
                                .hint_text("Search by player name or ID")
                                .desired_width(260.0),
                        )
                        .changed()
                    {
                        self.backups.player_page = 0;
                        self.backups.ask = None;
                    }
                    if !self.backups.player_filter.is_empty() && ui.button("Clear search").clicked() {
                        self.backups.player_filter.clear();
                        self.backups.player_page = 0;
                        self.backups.ask = None;
                    }
                });
                // Unfiltered pages can index the loaded list directly, even with thousands of copies.
                let rows = (!self.backups.player_filter.trim().is_empty())
                    .then(|| matching_players(&self.backups.players, &self.backups.player_filter));
                let total = rows.as_ref().map_or(self.backups.players.len(), Vec::len);
                let last_page = total.saturating_sub(1) / MOST_SHOWN;
                let page = &mut self.backups.player_page;
                *page = (*page).min(last_page);
                if last_page > 0 {
                    ui.horizontal_wrapped(|ui| {
                        if ui.add_enabled(*page > 0, egui::Button::new("Newer")).clicked() {
                            *page -= 1;
                            self.backups.ask = None;
                        }
                        if ui.add_enabled(*page < last_page, egui::Button::new("Older")).clicked() {
                            *page += 1;
                            self.backups.ask = None;
                        }
                        ui.label(format!("Page {} of {} ({} backups)", *page + 1, last_page + 1, total));
                    });
                }
                let start = *page * MOST_SHOWN;
                if total == 0 {
                    ui.label(RichText::new("No player matches. Clear the search to see everyone.").color(MUTED));
                }
                let visible = (start..(start + MOST_SHOWN).min(total))
                    .map(|i| rows.as_ref().map_or_else(|| &self.backups.players[i], |rows| rows[i]));
                for (
                    row,
                    PlayerItem {
                        backup: player,
                        size,
                        label,
                        ..
                    },
                ) in visible.enumerate()
                {
                    if row > 0 {
                        ui.separator();
                    }
                    let stamp = |ui: &mut Ui| {
                        ui.label(label.as_str());
                        pill(ui, visit_text(&player.status), MUTED);
                    };
                    let compact = ui.available_width() < SINGLE_LINE_BACKUP;
                    if compact {
                        ui.horizontal(stamp);
                    }
                    ui.horizontal(|ui| {
                        if !compact {
                            stamp(ui);
                        }
                        let name_room = (ui.available_width() - 291.0).max(50.0);
                        ui.add_sized(
                            [name_room, ui.spacing().interact_size.y],
                            egui::Label::new(RichText::new(&player.name).strong()).truncate(),
                        )
                        .on_hover_text(format!("{} ({})", player.name, player.id));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Delete").clicked() {
                                chosen = Some(Ask::DeletePlayer(player.path.clone()));
                            }
                            let has_folder = !server.folder.trim().is_empty();
                            let can_restore = stopped && has_folder && !restore_running;
                            let restore = icon_button_if(ui, can_restore, icon::BACKUP_RESTORE, "Restore", Look::Plain);
                            if restore
                                .on_disabled_hover_text(if !has_folder {
                                    "Choose an install folder first"
                                } else if restore_running {
                                    "Wait for the current restore to finish"
                                } else {
                                    "Stop the server first. A profile can't be swapped while the game runs."
                                })
                                .clicked()
                            {
                                chosen = Some(Ask::RestorePlayer(player.path.clone()));
                            }
                            ui.label(RichText::new(process::format_bytes(*size)).monospace().color(MUTED));
                        });
                    });
                    match self.ask_for(&endpoint, &player.path) {
                        Some(Ask::RestorePlayer(_)) if !stopped || restore_running => {
                            answered = Some((Ask::RestorePlayer(player.path.clone()), false));
                        }
                        Some(Ask::RestorePlayer(_)) => {
                            let text = format!(
                                "Put {} back as they were on {}? Their current profile is saved first, so you can go back.",
                                player.name, label
                            );
                            answered = ask_row(ui, &text, "Restore", true).map(|yes| (Ask::RestorePlayer(player.path.clone()), yes));
                        }
                        Some(Ask::DeletePlayer(_)) => {
                            answered = ask_row(ui, "Delete this backup for good?", "Delete", true)
                                .map(|yes| (Ask::DeletePlayer(player.path.clone()), yes));
                        }
                        _ => {}
                    }
                }
            },
        );
        self.settle_ask(index, server, &endpoint, chosen, answered);
    }

    fn settings_backups(&mut self, ui: &mut Ui, index: usize, server: &Server, stopped: bool, restore_running: bool) {
        let endpoint = server.endpoint.clone();
        if (!stopped || restore_running) && matches!(&self.backups.ask, Some((ep, Ask::RestoreSettings(_))) if ep == &endpoint) {
            self.backups.ask = None;
        }
        let mut chosen: Option<Ask> = None;
        let mut answered: Option<(Ask, bool)> = None;
        let mut now = false;
        let backing_up = self.backups.settings_job_running_for(&endpoint);
        let has_folder = !server.folder.trim().is_empty();
        if backing_up {
            ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
        }
        section(
            ui,
            "Settings file backups",
            "Zips of Game.ini and GameUserSettings.ini. Restoring puts both files back.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    now = icon_button_if(ui, has_folder && !backing_up, icon::BACKUPS, "Back up settings now", Look::Primary)
                        .on_disabled_hover_text(if has_folder {
                            "A settings backup is already being made"
                        } else {
                            "Choose an install folder first"
                        })
                        .clicked();
                    if !self.backups.settings.is_empty() {
                        ui.label(RichText::new(plural(self.backups.settings.len(), "settings backup")).color(MUTED));
                    }
                });
                if self.backups.settings.is_empty() {
                    let hint = if self.backups.loaded_at.is_none() {
                        "Looking for settings backups…"
                    } else if backing_up {
                        "Creating the first settings backup…"
                    } else if !has_folder && server.backup_dir.trim().is_empty() {
                        "Choose a backup folder to browse existing settings backups."
                    } else if !has_folder {
                        "No settings backups found."
                    } else if server.settings_backup {
                        "Automatic settings backups are on. You can also make a copy now."
                    } else {
                        "No settings backups yet. Make a copy now or turn on automatic settings backups in Options."
                    };
                    ui.label(RichText::new(hint).color(MUTED));
                    if self.backups.loaded_at.is_some() && !backing_up {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Choose backup folder").clicked() {
                                self.open_backup_option(BackupOption::Folder);
                            }
                            if !server.settings_backup && ui.button("Open backup options").clicked() {
                                self.open_backup_option(BackupOption::Copies);
                            }
                        });
                    }
                }
                for (
                    row,
                    Item {
                        path, label: when, size, ..
                    },
                ) in self.backups.settings.iter().enumerate()
                {
                    if row > 0 {
                        ui.separator();
                    }
                    ui.horizontal(|ui| {
                        ui.label(when.as_str());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Delete").clicked() {
                                chosen = Some(Ask::DeleteSettings(path.clone()));
                            }
                            let can_restore = stopped && has_folder && !restore_running;
                            let restore = icon_button_if(ui, can_restore, icon::BACKUP_RESTORE, "Restore", Look::Plain);
                            if restore
                                .on_disabled_hover_text(if !has_folder {
                                    "Choose an install folder first"
                                } else if restore_running {
                                    "Wait for the current restore to finish"
                                } else {
                                    "Stop the server first, or it may write the old settings back over these."
                                })
                                .clicked()
                            {
                                chosen = Some(Ask::RestoreSettings(path.clone()));
                            }
                            ui.label(RichText::new(process::format_bytes(*size)).monospace().color(MUTED));
                        });
                    });
                    match self.ask_for(&endpoint, path) {
                        Some(Ask::RestoreSettings(_)) if !stopped || restore_running => {
                            answered = Some((Ask::RestoreSettings(path.clone()), false));
                        }
                        Some(Ask::RestoreSettings(_)) => {
                            let text =
                                format!("Replace your settings files with the ones from {when}? The ones you have now are saved first.");
                            answered = ask_row(ui, &text, "Restore", true).map(|yes| (Ask::RestoreSettings(path.clone()), yes));
                        }
                        Some(Ask::DeleteSettings(_)) => {
                            answered = ask_row(ui, "Delete this backup for good?", "Delete", true)
                                .map(|yes| (Ask::DeleteSettings(path.clone()), yes));
                        }
                        _ => {}
                    }
                }
            },
        );
        if now {
            let finished = Arc::new(AtomicBool::new(false));
            match self
                .engine
                .create_settings_backup(index, &endpoint, DoneOnDrop(finished.clone()), None)
            {
                Ok(()) => {
                    self.backups.settings_jobs.insert(endpoint.clone(), finished);
                }
                Err(why) => self.engine.toast(why),
            }
        }
        self.settle_ask(index, server, &endpoint, chosen, answered);
    }

    /// Carries out a yes, or remembers the question a button asked.
    fn settle_ask(&mut self, index: usize, server: &Server, endpoint: &str, chosen: Option<Ask>, answered: Option<(Ask, bool)>) {
        if let Some(ask) = chosen {
            self.backups.ask = Some((endpoint.to_string(), ask));
        }
        let Some((ask, yes)) = answered else { return };
        self.backups.ask = None;
        if !yes {
            return;
        }
        if self.removal_preparing() && matches!(&ask, Ask::RestorePlayer(_) | Ask::RestoreSettings(_)) {
            self.engine.toast_only_with(
                crate::notices::Tone::Info,
                "Wait for the install removal check to finish or cancel it first",
            );
            return;
        }
        match ask {
            Ask::RestorePlayer(path) => {
                let done = self.backups.reload_after();
                self.engine.restore_player_backup(index, Some(endpoint), path, done, None);
            }
            Ask::DeletePlayer(path) => {
                self.engine
                    .delete_side_backup(server, path, true, self.backups.reload_after(), None);
            }
            Ask::RestoreSettings(path) => {
                let done = self.backups.reload_after();
                self.engine.restore_settings_backup(index, Some(endpoint), path, done, None);
            }
            Ask::DeleteSettings(path) => {
                self.engine
                    .delete_side_backup(server, path, false, self.backups.reload_after(), None);
            }
        }
        self.backups.reload();
    }

    /// The changes made while the server ran, which are written again at its next start. Opened by
    /// setting `backups.pending_open` to the server's number.
    pub(super) fn pending_changes_window(&mut self, ctx: &egui::Context) {
        if let Some(index) = self.backups.pending_open.take() {
            self.backups.pending_for = self.view_of(index).map(|s| s.endpoint.clone());
        }
        let Some(endpoint) = self.backups.pending_for.clone() else { return };
        let found = self.engine.config().servers.iter().position(|s| s.endpoint == endpoint);
        let Some((index, server)) = found.and_then(|index| Some((index, self.view_of(index)?))) else {
            self.backups.pending_for = None;
            return;
        };
        let stopped = self.engine.state_of(index) == Some(State::Stopped);
        let (mut open, mut apply, mut clear) = (true, false, false);
        let (mut drop_entry, mut drop_file) = (None, None);
        // Its own id, as one taken from the title would start a new window each time the server is renamed.
        egui::Window::new(format!("Changes waiting for the next start: {}", server.name)).id(egui::Id::unique("pending-changes")).collapsible(false).resizable(true).default_width(540.0).anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO).open(&mut open).show(ctx, |ui| {
            if server.pending_ini.is_empty() && server.pending_files.is_empty() {
                ui.label(RichText::new("Nothing is waiting. Settings you change while the server runs are listed here until it starts again.").color(MUTED));
                return;
            }
            ui.label(RichText::new("These were saved while the server was running and are written to the settings files when it starts. Removing one only stops it being written then.").color(MUTED));
            egui::ScrollArea::vertical().max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
                for file in &server.pending_files {
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if remove_button(ui, ("waiting-file", &endpoint, &file[0])) {
                                drop_file = Some(file[0].clone());
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.label(RichText::new(&file[0]).strong());
                                let line = "the whole file, with all your changes";
                                ui.add(egui::Label::new(line).truncate()).on_hover_text(line);
                            });
                        });
                    });
                    ui.separator();
                }
                for (i, entry) in server.pending_ini.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if remove_button(ui, ("waiting", &endpoint, i, entry)) {
                                drop_entry = Some(entry.clone());
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.label(RichText::new(&entry[0]).strong());
                                let value = if crate::ini::hidden_setting(&entry[2], &entry[3]) {
                                    "(hidden)"
                                } else {
                                    &entry[3]
                                };
                                let line = format!("[{}] {} = {value}", entry[1], entry[2]);
                                ui.add(egui::Label::new(RichText::new(&line).monospace()).truncate())
                                    .on_hover_text(line);
                            });
                        });
                    });
                    ui.separator();
                }
            });
            ui.horizontal_wrapped(|ui| {
                if stopped {
                    apply = second_click(ui, ("waiting-apply", &endpoint), "Apply now", "Click again to write them now");
                } else {
                    ui.add_enabled(false, egui::Button::new("Apply now")).on_disabled_hover_text("Stop the server to write them now");
                }
                clear = second_click(ui, ("waiting-clear", &endpoint), "Clear all", "Click again to forget them all");
            });
        });
        if !open {
            self.backups.pending_for = None;
        }
        if drop_entry.is_some() || drop_file.is_some() || clear {
            // So a tool's undo can't put one back or take a newer one.
            let engine = self.engine.clone();
            let _turn = super::game_settings::files_turn(&engine);
            if let Some(stored) = self.engine.config().servers.iter_mut().find(|s| s.endpoint == endpoint) {
                if let Some(entry) = &drop_entry {
                    remove_waiting(stored, entry);
                }
                if let Some(file) = &drop_file {
                    remove_waiting_file(stored, file);
                }
                if clear {
                    stored.retain_pending_ini(|_| false);
                    stored.retain_pending_files(|_| false);
                }
            }
            self.engine.save_soon();
        }
        if apply && stopped {
            let target_endpoint = endpoint.clone();
            self.engine
                .run_busy_as(index, Some(&endpoint), "Writing waiting changes", move |engine| {
                    // As a page save, over the write and the queue change, so no tool edit or bot upload lands between them.
                    let _turn = super::game_settings::files_turn(engine);
                    let pos = engine
                        .config()
                        .servers
                        .iter()
                        .position(|s| s.endpoint == target_endpoint)
                        .ok_or("That server is gone")?;
                    let server = engine.server(pos).ok_or("That server is gone")?;
                    let _sharing = engine.hold_ini_sharing(pos)?;
                    let written =
                        crate::launch::apply_waiting(&server).map_err(|error| format!("The waiting changes were not written: {error}"))?;
                    // Only what was written goes, so a change saved while this ran still waits for the next start.
                    engine.acknowledge_ini_write(pos, &server).map_err(|error| {
                        format!("Files written. Could not clear the waiting changes. Retry after fixing settings storage. {error}")
                    })?;
                    Ok(format!("Wrote {} to the settings files", plural(written, "waiting change")))
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::change_backup_folder;

    #[test]
    fn copying_backup_settings_is_only_offered_on_the_host_computer() {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let (mut remote, _commands) = crate::ui::client::live_host(&["profileEdit"], serde_json::json!({}));
        let mut local = crate::ui::tests::test_app(&ctx);
        for (app, disabled) in [(&mut local, false), (&mut remote, true)] {
            let frame = crate::ui::tests::draw_headless(&ctx, crate::ui::tests::TALL, vec![], &mut |ui| app.backup_settings(ui, 0));
            assert_eq!(frame.named("Copy these settings to all servers").map(|n| n.2), Some(disabled));
        }
    }

    #[test]
    fn no_deletion_is_promised_in_a_folder_another_server_shares() {
        assert_eq!(retention_notes(None, (5, 0), Some(4)), ["The next backup deletes the oldest 2."]);
        assert!(retention_notes(None, (5, 0), None).is_empty() && retention_notes(None, (4, 0), Some(4)).is_empty());
        let notes = retention_notes(Some("Other"), (5, 0), Some(4));
        assert!(!notes.iter().any(|n| n.contains("next backup deletes")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("Other")), "{notes:?}");
        assert_eq!(retention_notes(None, (0, 3), None).len(), 1);
        assert_eq!(before_update_text((0, 0)), "The last 3 made before a game update are kept as well.");
        assert!(
            before_update_text((2, 5 << 30)).ends_with("They use 5.0 GB."),
            "{}",
            before_update_text((2, 5 << 30))
        );
        let dir = crate::paths::own_dir("page-shared");
        let dir = &dir.0;
        std::fs::create_dir_all(dir.join("mine")).unwrap();
        std::fs::create_dir_all(dir.join("theirs")).unwrap();
        let other = |folder: &str| vec![("Other".to_string(), dir.join(folder))];
        assert_eq!(shared_with(&dir.join("mine"), &other("mine")).as_deref(), Some("Other"));
        assert_eq!(shared_with(&dir.join("mine"), &other("theirs")), None);
    }

    #[test]
    fn an_old_run_listing_is_not_shown_for_a_new_location_or_map() {
        let planned = Server {
            endpoint: "my-server".into(),
            folder: "install".into(),
            backup_dir: "backups".into(),
            ..Server::default()
        };
        let active = Server {
            map: "Ragnarok_WP".into(),
            ..planned.clone()
        };
        let moved = Server {
            backup_dir: "archive".into(),
            ..active.clone()
        };
        let mut backups = BackupsState::default();
        assert!(backups.listing_needed(ListingKey::of(&planned)));
        let (old_tx, old_rx) = mpsc::channel();
        backups.pending = Some(old_rx);
        assert!(!backups.listing_needed(ListingKey::of(&planned)));
        let listing = |name: &str| Listing {
            listing_error: None,
            items: vec![Item {
                path: name.into(),
                label: name.into(),
                size: 1,
                manual: false,
            }],
            can_undo: true,
            has_old_backups: true,
            automatic: backup::Counts {
                counted: 1,
                ..Default::default()
            },
            shared: None,
            players: Vec::new(),
            settings: Vec::new(),
        };
        assert!(old_tx.send(listing("old.zip")).is_ok());
        assert!(
            backups.listing_needed(ListingKey::of(&active)),
            "sharing the folder doesn't make the old map's response current"
        );
        assert!(backups.items.is_empty() && !backups.can_undo);
        let (active_tx, active_rx) = mpsc::channel();
        assert!(active_tx.send(listing("active.zip")).is_ok());
        backups.pending = Some(active_rx);
        assert!(!backups.listing_needed(ListingKey::of(&active)));
        assert_eq!(backups.items[0].path.as_path(), Path::new("active.zip"));
        assert!(backups.listing_needed(ListingKey::of(&moved)));
        assert!(backups.items.is_empty() && !backups.can_undo);
    }

    #[test]
    fn a_folder_change_asks_whatever_the_world_list_holds() {
        let player = backup::PlayerBackup {
            path: "p.zip".into(),
            status: String::new(),
            at: None,
            name: "Rex".into(),
            id: "1".into(),
        };
        let setting = Item {
            label: String::new(),
            size: 1,
            manual: false,
            path: "s.zip".into(),
        };
        let mut state = BackupsState::default();
        // Nothing listed yet, as while the folder is still being read.
        state.ask_to_move("one", "D:\\B".into());
        assert_eq!(state.confirm_move, Some(("one".to_string(), "D:\\B".to_string())));
        assert_eq!(state.known_backups(), 0);
        // Only player and settings backups, with no world backup listed.
        state.confirm_move = None;
        state.players = vec![PlayerItem::new((player, 1))];
        state.settings = vec![setting];
        assert!(state.items.is_empty());
        state.ask_to_move("one", String::new());
        assert_eq!(
            state.confirm_move,
            Some(("one".to_string(), String::new())),
            "back to the save folder asks too"
        );
        assert_eq!(
            state.known_backups(),
            2,
            "the question counts what the worker moves, not only world backups"
        );
    }

    #[test]
    fn the_move_question_says_when_the_list_is_empty() {
        // Nothing listed yet, or only player and settings backups, still moves files, so it still asks.
        assert_eq!(move_question(0, "D:\\Backups"), "Move any backups kept here to D:\\Backups?");
        assert_eq!(move_question(0, ""), "Move any backups kept here to the save folder?");
        assert_eq!(move_question(2, "D:\\B"), "Move your 2 backups and any others kept here to D:\\B?");
    }

    #[test]
    fn a_panicking_settings_zip_still_counts_as_done() {
        let flag = Arc::new(AtomicBool::new(false));
        let state = BackupsState {
            settings_job: Some(flag.clone()),
            ..Default::default()
        };
        assert!(state.settings_zip_running());
        let worker = flag.clone();
        let result = std::thread::spawn(move || {
            let _done = DoneOnDrop(worker);
            panic!("the zip failed");
        })
        .join();
        assert!(result.is_err());
        assert!(!state.settings_zip_running(), "closing doesn't wait for a worker that panicked");
    }

    #[test]
    fn the_settings_list_is_read_again_only_when_the_zip_is_done() {
        let mut state = BackupsState::default();
        assert_eq!(state.settings_job_done(), None);
        let flag = Arc::new(AtomicBool::new(false));
        state.settings_job = Some(flag.clone());
        state.loaded_at = Some(Instant::now());
        assert_eq!(state.settings_job_done(), Some(false));
        assert!(state.loaded_at.is_some(), "not reloaded while the zip is being made");
        flag.store(true, Ordering::Release);
        assert_eq!(state.settings_job_done(), Some(true));
        assert!(state.loaded_at.is_none() && state.settings_job.is_none());
    }

    #[test]
    fn a_backup_folder_draft_does_not_redirect_backups_and_follows_the_selected_server() {
        let mut state = BackupsState::default();
        let mut server = Server {
            endpoint: "server-one".into(),
            folder: "shared-install".into(),
            backup_dir: "old-backups".into(),
            ..Server::default()
        };
        *state.folder_draft(&server) = "unfinished-path".into();
        state.reload();
        assert_eq!(state.folder_draft(&server).as_str(), "unfinished-path");
        assert_eq!(server.backup_dir, "old-backups");
        server.endpoint = "server-two".into();
        assert_eq!(
            state.folder_draft(&server).as_str(),
            "old-backups",
            "servers sharing an install and backup folder must not share drafts"
        );
        *state.folder_draft(&server) = "another draft".into();
        state.ask_to_move(&server.endpoint, "another draft".into());
        server.backup_dir = "restored-backups".into();
        assert_eq!(
            state.folder_draft(&server).as_str(),
            "restored-backups",
            "restoring settings must replace a stale folder draft"
        );
        assert!(state.confirm_move.is_none(), "a restored folder cancels the pending move");
    }

    #[test]
    fn leaving_a_shared_backup_folder_takes_no_other_servers_backups() {
        let root = crate::paths::own_dir("leave-shared");
        let root = &root.0;
        let shared = root.join("shared").to_string_lossy().into_owned();
        let server = |name: &str| Server {
            name: name.into(),
            endpoint: name.into(),
            folder: root.join(name).to_string_lossy().into_owned(),
            backup_dir: shared.clone(),
            ..Server::default()
        };
        let (a, b) = (server("a"), server("b"));
        std::fs::create_dir_all(a.backups_dir()).unwrap();
        let theirs = a.backups_dir().join(format!("{}_01.11.2026_10.00.00.zip", a.map));
        std::fs::write(&theirs, "a's backup").unwrap();
        let engine = crate::engine::Engine::new(
            crate::config::Config {
                servers: vec![a, b],
                ..Default::default()
            },
            false,
        );
        let new = root.join("own").to_string_lossy().into_owned();
        let said = change_backup_folder(&engine, 1, new.clone()).unwrap();
        assert!(theirs.exists(), "a's backup stays where a looks for it: {said}");
        assert_eq!(engine.config().servers[1].backup_dir, new);
        assert!(change_backup_folder(&engine, 1, shared).is_err(), "going back would share it again");
    }

    #[test]
    fn backups_never_go_inside_what_they_copy() {
        let root = crate::paths::own_dir("backup-inside");
        let root = &root.0;
        let server = Server {
            endpoint: "a".into(),
            folder: root.join("a").to_string_lossy().into_owned(),
            include_cluster: true,
            cluster_id: "c1".into(),
            cluster_dir: root.join("cl").to_string_lossy().into_owned(),
            ..Server::default()
        };
        std::fs::create_dir_all(server.save_games_dir()).unwrap();
        std::fs::create_dir_all(server.backups_dir().parent().unwrap()).unwrap();
        let engine = crate::engine::Engine::new(
            crate::config::Config {
                servers: vec![server.clone()],
                ..Default::default()
            },
            false,
        );
        // Another spelling of the same folder doesn't get past.
        assert!(change_backup_folder(&engine, 0, "relative/backups".into()).is_err());
        assert!(change_backup_folder(&engine, 0, root.join("elsewhere/../backup").display().to_string()).is_err());
        let saves = server.save_games_dir();
        let mod_saves = if cfg!(windows) {
            saves.to_string_lossy().to_uppercase()
        } else {
            saves.join(".").to_string_lossy().into_owned()
        };
        assert!(change_backup_folder(&engine, 0, mod_saves)
            .unwrap_err()
            .contains("which backups copy"));
        let cluster = root.join("cl").join("clusters").join("c1").join("not-made-yet");
        assert!(change_backup_folder(&engine, 0, cluster.to_string_lossy().into_owned())
            .unwrap_err()
            .contains("which backups copy"));
        assert!(engine.config().servers[0].backup_dir.is_empty(), "the folder was not changed");
        change_backup_folder(&engine, 0, root.join("own").to_string_lossy().into_owned()).unwrap();
    }

    #[test]
    fn the_launched_cluster_is_the_one_checked() {
        let root = crate::paths::own_dir("backup-launched-cluster");
        let root = &root.0;
        let launched = root.join("launched");
        let extra_args = format!("-clusterid=c2 -ClusterDirOverride=\"{}\"", launched.display());
        let server = Server {
            endpoint: "a".into(),
            folder: root.join("a").to_string_lossy().into_owned(),
            include_cluster: true,
            extra_args,
            ..Server::default()
        };
        assert_eq!(crate::launch::cluster_place(&server).0, "c2", "the launch options set the cluster");
        let engine = crate::engine::Engine::new(
            crate::config::Config {
                servers: vec![server],
                ..Default::default()
            },
            false,
        );
        let inside = launched.join("clusters").join("c2").join("backups");
        assert!(
            change_backup_folder(&engine, 0, inside.to_string_lossy().into_owned()).is_err(),
            "inside the cluster the backup copies"
        );
        assert!(engine.config().servers[0].backup_dir.is_empty());
    }

    fn entry(file: &str, key: &str, value: &str) -> [String; 4] {
        [file.into(), "ServerSettings".into(), key.into(), value.into()]
    }

    #[test]
    fn removing_one_waiting_change_leaves_the_rest() {
        let mut server = Server {
            pending_ini: vec![
                entry("Game.ini", "A", "1"),
                entry("Game.ini", "B", "2"),
                entry("GameUserSettings.ini", "A", "1"),
            ],
            pending_files: vec![
                ["Game.ini".to_string(), "x".to_string()],
                ["GameUserSettings.ini".to_string(), "y".to_string()],
            ],
            ..Server::default()
        };
        remove_waiting(&mut server, &entry("Game.ini", "A", "1"));
        assert_eq!(server.pending_ini.len(), 2);
        assert_eq!(server.pending_ini[0][2], "B");
        remove_waiting(&mut server, &entry("Game.ini", "A", "1"));
        assert_eq!(server.pending_ini.len(), 2);
        remove_waiting_file(&mut server, "Game.ini");
        remove_waiting_file(&mut server, "Game.ini");
        assert_eq!(server.pending_files.len(), 1);
        assert_eq!(server.pending_files[0][0], "GameUserSettings.ini");
    }

    #[test]
    fn applying_writes_files_and_values_and_refuses_odd_paths() {
        let root = crate::paths::own_dir("waiting");
        let mut server = Server {
            folder: root.0.to_string_lossy().into_owned(),
            pending_files: vec![["Game.ini".to_string(), "[Old]\nKept=1\n".to_string()]],
            pending_ini: vec![entry("Game.ini", "Rate", "2"), entry("GameUserSettings.ini", "Port", "7777")],
            ..Server::default()
        };
        let dir = server.ini_dir();
        assert_eq!(crate::launch::apply_waiting(&server).unwrap(), 3);
        let game = std::fs::read_to_string(dir.join("Game.ini")).unwrap();
        assert!(game.contains("Kept=1") && crate::ini::get(&game, "ServerSettings", "Rate").as_deref() == Some("2"));
        let user = std::fs::read_to_string(dir.join("GameUserSettings.ini")).unwrap();
        assert_eq!(crate::ini::get(&user, "ServerSettings", "Port").as_deref(), Some("7777"));
        server.pending_ini.push(entry("..\\Game.ini", "A", "1"));
        assert!(crate::launch::apply_waiting(&server).is_err());
    }

    #[test]
    fn the_player_search_matches_names_and_ids_and_keeps_sizes_in_step() {
        let make = |name: &str, id: &str| backup::PlayerBackup {
            path: PathBuf::from(format!("{name}.zip")),
            status: "connect".into(),
            at: None,
            name: name.into(),
            id: id.into(),
        };
        let all = [
            PlayerItem::new((make("Rex", "0002abc"), 10)),
            PlayerItem::new((make("Mia", "0003def"), 20)),
        ];
        assert_eq!(matching_players(&all, "").len(), 2);
        let found = matching_players(&all, " MIA ");
        assert_eq!((found.len(), found[0].size), (1, 20));
        assert_eq!(matching_players(&all, "0002").len(), 1);
        assert!(matching_players(&all, "zzz").is_empty());
    }

    use crate::ui::tests::{click_named, draw_headless, test_app, TALL};

    #[test]
    fn compact_backup_rows_keep_dates_and_actions_inside_the_card() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let server = app.engine.server(0).unwrap();
        let stamp = "Wed 30 Sep 2026, 23:59";
        // The page left after the rail, server navigation and margins in an 860-point window.
        let size = egui::vec2(524.0, 620.0);
        app.backups.items = (0..3)
            .map(|i| Item {
                path: format!("world-{i}.zip").into(),
                label: if i == 0 { format!("{stamp} (incomplete)") } else { stamp.into() },
                size: 100_000_000_000,
                manual: i != 1,
            })
            .collect();
        let mut draw = |ui: &mut Ui| section(ui, "Your backups", "", |ui| app.backup_list(ui, 0, &server, true, false, None));
        let world = click_named(&ctx, size, "Delete", &mut draw);
        assert!(world.text.contains("(incomplete)") && world.text.contains("Manual"));
        let mut restores: Vec<_> = world.nodes.iter().filter(|n| n.1 == "Restore").map(|n| n.3.unwrap()).collect();
        restores.sort_by(|a, b| a.top().total_cmp(&b.top()));
        assert_eq!(restores.len(), 3);
        assert!((restores[2].top() - 2.0 * restores[1].top() + restores[0].top()).abs() < 1.1);
        let armed = world.named("Delete it").unwrap().3.unwrap();
        assert!(restores[0].right() <= armed.left() && armed.right() <= size.x - 16.0);

        let mut player = PlayerItem::new((
            backup::PlayerBackup {
                path: "player.zip".into(),
                status: "restore".into(),
                at: None,
                name: "Long player name ".repeat(8),
                id: "123".into(),
            },
            100_000_000,
        ));
        player.label = stamp.into();
        app.backups.players.push(player);
        let profiles = draw_headless(&ctx, size, Vec::new(), &mut |ui| app.player_backups(ui, 0, &server, true, false));
        assert!(profiles.text.contains(stamp) && profiles.text.contains("Before a restore"));
        let restore = profiles.named("Restore").unwrap().3.unwrap();
        let delete = profiles.named("Delete").unwrap().3.unwrap();
        assert!(restore.right() <= delete.left() && delete.right() <= size.x - 16.0);
    }

    #[test]
    fn the_settings_are_not_held_while_the_backup_options_are_laid_out() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.tab = 3;
        crate::hang::drawing::rows();
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0));
        let (rows, held) = crate::hang::drawing::rows();
        assert!(rows > 0 && held == 0, "{held} of {rows} rows were laid out with the settings held");
        let was = app.engine.server(0).unwrap().include_cluster;
        click_named(&ctx, TALL, "Include cluster data", &mut |ui| app.backups_page(ui, 0));
        assert_eq!(app.engine.server(0).unwrap().include_cluster, !was);
    }

    #[test]
    fn the_folders_are_read_on_opening_and_after_changes_and_not_every_few_seconds() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("backup-refresh");
        app.engine.config().servers[0].folder = root.0.display().to_string();
        let mut draw = |app: &mut App| drop(draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0)));
        let settled = |app: &mut App, draw: &mut dyn FnMut(&mut App)| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while app.backups.loaded_at.is_none() || app.backups.pending.is_some() {
                assert!(Instant::now() < deadline, "never read");
                std::thread::sleep(Duration::from_millis(5));
                draw(app);
            }
        };
        draw(&mut app);
        settled(&mut app, &mut draw);
        // Ten seconds on, on the same page.
        app.backups.loaded_at = Instant::now().checked_sub(Duration::from_secs(10));
        draw(&mut app);
        assert!(app.backups.pending.is_none(), "the list is still good");
        // A backup starts and ends.
        app.engine.live()[0].backing_up = true;
        draw(&mut app);
        assert!(app.backups.pending.is_none());
        app.engine.live()[0].backing_up = false;
        draw(&mut app);
        assert!(app.backups.pending.is_some(), "a finished backup is looked for");
        settled(&mut app, &mut draw);
        // Another page for a while, then back.
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |_| {});
        }
        draw(&mut app);
        assert!(app.backups.pending.is_some(), "read as it opens");
        settled(&mut app, &mut draw);
        // One still blocked on its drive is not joined by others, however often a new read is asked for.
        crate::engine::lock(&app.backups.in_flight).insert(app.engine.server(0).unwrap().endpoint);
        for _ in 0..5 {
            app.backups.reload();
            draw(&mut app);
        }
        assert!(app.backups.pending.is_none(), "one blocked reader, not one per request");
        crate::engine::lock(&app.backups.in_flight).clear();
        draw(&mut app);
        assert!(app.backups.pending.is_some(), "and the next frame after it ends reads again");
    }

    #[test]
    fn the_folders_are_read_again_once_a_worker_that_moves_backups_ends() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("moved-backups");
        let server = {
            let mut config = app.engine.config();
            config.servers[0].folder = root.0.join("server").to_string_lossy().into_owned();
            config.servers[0].backup_dir = root.0.join("backups").to_string_lossy().into_owned();
            config.servers[0].clone()
        };
        std::fs::create_dir_all(server.saves_dir()).unwrap();
        std::fs::write(server.saves_dir().join(format!("{}_01.11.2026_10.00.00.zip", server.map)), "zip").unwrap();
        let draw = |app: &mut App| drop(draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0)));
        let until = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done(app) && Instant::now() < deadline {
                draw(app);
                std::thread::sleep(Duration::from_millis(5));
            }
            done(app)
        };
        assert!(until(&mut app, &|app| app.backups.loaded_at.is_some()) && app.backups.items.is_empty());
        app.move_backups(0, &server);
        // The read asked for at the click ends while the files are still where they were.
        app.backups.loaded_at = Some(Instant::now());
        assert!(until(&mut app, &|app| app.engine.state_of(0) == Some(State::Stopped)));
        assert!(
            until(&mut app, &|app| app.backups.items.len() == 1),
            "the moved backup shows: {:?}",
            crate::engine::lock(&app.engine.toasts)
        );
    }

    #[test]
    fn a_delete_on_a_drive_that_does_not_answer_never_holds_up_the_window() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("backup-delete");
        app.engine.config().servers[0].folder = root.0.display().to_string();
        let (answer, drive) = mpsc::channel::<()>();
        let began = Instant::now();
        app.delete_later(move || {
            let _ = drive.recv_timeout(Duration::from_secs(6));
            Ok(())
        });
        assert!(began.elapsed() < Duration::from_secs(4), "the window waited for the drive");
        assert!(!app.backups.changed.load(Ordering::Acquire));
        answer.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !app.backups.changed.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0));
        assert!(
            !app.backups.changed.load(Ordering::Acquire) && app.backups.pending.is_some(),
            "read again once it is done"
        );
    }

    #[test]
    fn older_profile_backups_are_reachable_and_changing_page_cancels_confirmation() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let server = app.engine.server(0).unwrap();
        app.backups.players = (0..=MOST_SHOWN)
            .map(|i| {
                PlayerItem::new((
                    backup::PlayerBackup {
                        path: format!("{i}.zip").into(),
                        status: "connect".into(),
                        at: None,
                        name: format!("Rex{i}"),
                        id: i.to_string(),
                    },
                    7,
                ))
            })
            .collect();
        app.backups.ask = Some((server.endpoint.clone(), Ask::DeletePlayer("0.zip".into())));
        click_named(&ctx, TALL, "Older", &mut |ui| app.player_backups(ui, 0, &server, true, false));
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_backups(ui, 0, &server, true, false));
        assert_eq!(app.backups.player_page, 1);
        assert!(app.backups.ask.is_none());
        assert!(drawn.text.contains(&format!("Rex{MOST_SHOWN}")), "{}", drawn.text);
    }

    #[test]
    fn the_player_list_draws_the_label_made_when_the_folder_was_read() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.tab = 1;
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.backups.loaded_at.is_none() && Instant::now() < deadline {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0));
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut item = PlayerItem::new((
            backup::PlayerBackup {
                path: "p.zip".into(),
                status: "connect".into(),
                at: None,
                name: "Rex".into(),
                id: "0002ABC".into(),
            },
            7,
        ));
        assert_eq!(
            (item.label.as_str(), item.words.clone()),
            ("Unknown time", ["rex".to_string(), "0002abc".to_string()])
        );
        // Marked, so one made again for the frame would be seen.
        item.label = "made once".into();
        app.backups.players = vec![item];
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0));
        assert!(drawn.text.contains("made once") && drawn.text.contains("Rex"), "{}", drawn.text);
    }

    #[test]
    fn a_running_restore_says_so() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let _done = app.backups.begin_restore().unwrap();
        for tab in 0..3 {
            app.tab = tab;
            let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0)).text;
            assert!(said.contains("Restoring a backup..."), "tab {tab}: {said}");
        }
    }

    #[test]
    fn the_waiting_changes_stay_those_of_the_server_they_were_opened_for() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.add_server(Server {
            name: "Third".into(),
            endpoint: crate::config::new_id(),
            ..Server::default()
        });
        for (n, server) in app.engine.config().servers.iter_mut().enumerate() {
            server.pending_ini = vec![entry("Game.ini", &format!("Key{n}"), "1")];
        }
        let draw = |app: &mut App| draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.pending_changes_window(ui.ctx())).text;
        app.backups.pending_open = Some(1);
        for _ in 0..3 {
            draw(&mut app);
        }
        assert!(draw(&mut app).contains("Key1"));
        app.engine.remove_server(0).unwrap();
        let shown = draw(&mut app);
        assert!(shown.contains("Key1") && !shown.contains("Key2"), "{shown}");
        app.engine.remove_server(0).unwrap();
        for _ in 0..2 {
            draw(&mut app);
        }
        assert!(!draw(&mut app).contains("Key"), "it closes when that server is gone");
    }

    #[test]
    fn the_smart_check_about_a_waiting_edit_opens_that_servers_waiting_changes() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let id = app.engine.config().servers[1].endpoint.clone();
        app.engine.config().servers[1].pending_ini = vec![entry("Game.ini", "Key1", "1")];
        let fix = crate::checks::Fix::OpenWaiting(id);
        assert_eq!(fix.label(), "See waiting changes");
        assert!(app.open_place(&fix));
        assert!(app.view == crate::ui::View::Server(1) && app.page == crate::ui::Page::GameSettings);
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.pending_changes_window(ui.ctx()));
        }
        let shown = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.pending_changes_window(ui.ctx())).text;
        assert!(shown.contains("Key1"), "{shown}");
    }

    #[test]
    fn the_waiting_changes_window_waits_out_a_tool_write_then_removes() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().servers[0].pending_ini = vec![entry("Game.ini", "Key0", "1"), entry("Game.ini", "Key1", "1")];
        app.backups.pending_open = Some(0);
        for _ in 0..3 {
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.pending_changes_window(ui.ctx()));
        }
        // A tool's write and queue change, which hold the files' turn until the window asks for it.
        let engine = app.engine.clone();
        let (tool, go) = crate::ui::tests::paused(move |pause| {
            let _turn = crate::engine::lock(&engine.ini_turn);
            pause();
        });
        *crate::engine::lock(&app.engine.before_turn) = Some(Box::new(move || {
            let _ = go.send(());
        }));
        click_named(&ctx, TALL, "Remove", &mut |ui| app.pending_changes_window(ui.ctx()));
        click_named(&ctx, TALL, "Remove it", &mut |ui| app.pending_changes_window(ui.ctx()));
        assert_eq!(
            app.engine.config().servers[0].pending_ini.len(),
            1,
            "removed once the tool's turn was over"
        );
        click_named(&ctx, TALL, "Clear all", &mut |ui| app.pending_changes_window(ui.ctx()));
        click_named(&ctx, TALL, "Click again to forget them all", &mut |ui| {
            app.pending_changes_window(ui.ctx())
        });
        assert!(app.engine.config().servers[0].pending_ini.is_empty());
        tool.join().unwrap();
    }

    #[test]
    fn the_backups_of_a_run_that_cannot_be_verified_are_still_shown() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let root = crate::paths::own_dir("unverified");
        let server = {
            let mut config = app.engine.config();
            config.servers[0].folder = root.0.to_string_lossy().into_owned();
            config.servers[0].clone()
        };
        std::fs::create_dir_all(server.backups_dir()).unwrap();
        std::fs::write(server.backups_dir().join(format!("{}_01.11.2026_10.00.00.zip", server.map)), "zip").unwrap();
        {
            let mut live = app.engine.live();
            live[0].state = State::Running;
            let mut binds = crate::launch::effective(&server);
            binds.guessed = true;
            live[0].run_binds = Some(binds);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let drawn = loop {
            let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.backups_page(ui, 0));
            if drawn.text.contains("1 Nov 2026, 10:00") || Instant::now() > deadline {
                break drawn;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(drawn.text.contains("Sun 1 Nov 2026, 10:00"), "{}", drawn.text);
        assert!(drawn.text.contains("launch options are unknown"), "with the reason: {}", drawn.text);
        assert!(
            drawn.named("Back up now").is_some_and(|node| node.2) && drawn.named("Restore").is_some_and(|node| node.2),
            "what needs the run's own files is greyed"
        );
        assert!(drawn.named("Open folder").is_some_and(|node| !node.2));
    }

    #[test]
    fn the_backup_button_is_off_while_the_server_starts_or_stops() {
        fn place(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| place(shape, label)),
                egui::Shape::Text(text) => {
                    let shown = text.galley.text();
                    let title = shown.strip_prefix(icon::BACKUPS).unwrap_or(shown).trim_start();
                    (title == label).then(|| egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                }
                _ => None,
            }
        }
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = std::env::temp_dir().join(format!("hub-dif107-ui-{}", crate::config::new_id()));
        app.engine.config().servers[0].folder = root.display().to_string();
        let server = app.engine.server(0).unwrap();
        {
            let mut live = app.engine.live();
            live[0].applied_line = crate::launch::arguments(&server);
            live[0].recovery_run = crate::engine::RunFiles::capture(&server, &live[0].applied_line);
            live[0].run_binds = Some(crate::launch::effective(&server));
        }
        let draw = |app: &mut App, events: Vec<egui::Event>| {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 900.0));
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.backups_page(ui, 0),
            );
            output.textures_delta.clear();
            output.shapes.iter().find_map(|shape| place(&shape.shape, "Back up now"))
        };
        let press = |app: &mut App| {
            for _ in 0..3 {
                draw(app, Vec::new());
            }
            let pos = draw(app, Vec::new()).expect("the button is there");
            draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                draw(
                    app,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    }],
                );
            }
            crate::engine::lock(&app.engine.toasts).len()
        };
        for state in [State::Starting, State::Stopping] {
            app.engine.live()[0].state = state;
            assert_eq!(press(&mut app), 0, "{state:?}: a press that can only be refused isn't offered");
        }
        // Off only then: the same press reaches the engine once it has started.
        app.engine.live()[0].state = State::Running;
        assert!(press(&mut app) > 0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_backup_job_is_scoped_per_server_and_restore_running_cancels_inline_restore() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let ep0 = app.engine.server(0).unwrap().endpoint;
        let ep1 = app.engine.server(1).unwrap().endpoint;
        let flag = Arc::new(AtomicBool::new(false));
        app.backups.settings_jobs.insert(ep0.clone(), flag.clone());
        assert!(app.backups.settings_job_running_for(&ep0));
        assert!(
            !app.backups.settings_job_running_for(&ep1),
            "job on server 0 must not block server 1"
        );
        flag.store(true, Ordering::Release);
        assert!(!app.backups.settings_job_running_for(&ep0));

        let server = app.engine.server(0).unwrap();
        app.backups.ask = Some((ep0.clone(), Ask::RestorePlayer("p.zip".into())));
        draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.player_backups(ui, 0, &server, true, true));
        assert!(
            app.backups.ask.is_none(),
            "active restore must cancel armed inline player restore prompt"
        );
    }
}
