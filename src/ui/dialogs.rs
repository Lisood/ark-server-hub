//! Pop-up questions: stopping servers and confirming anything that can't be undone.
use super::theme::*;
use super::{App, Page, View};
use crate::backup::{self, Looked, Pick, Targets};
#[cfg(test)]
use crate::config::HistoryEntry;
use crate::config::{Config, SavedSettings, Server, StopTexts};
use crate::engine::{all_names, countdown_text, After, CopyTarget, PreparedDeletion, State};
use crate::schedule;
use eframe::egui::{self, RichText};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

mod restore;
#[cfg(test)]
mod variant_tests;
#[cfg(test)]
use crate::engine::restore::{found_label, restored_message, search_words};
use crate::engine::restore::{safe_while_running, BackupSearch as Searching};
#[cfg(test)]
use restore::{keep_set_aside, set_aside_waiting, undo_last_restore};

/// How long after Steam's answer came Update all may still act on it, however long Steam took.
const UPDATE_ALL_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
const LOOKING_AT_SAVES: &str = "Looking at where this server's saves are";

/// Warns when a junction or link leads the server's saves somewhere else, as that place is what a wipe or restore
/// changes (`what` is done to it). Looked up off the window's thread; false until it is known.
fn saves_led_elsewhere(ui: &mut egui::Ui, server: &Server, what: &str) -> bool {
    type Look = std::sync::Arc<std::sync::OnceLock<Option<PathBuf>>>;
    let id = egui::Id::unique(("saves place", server.saves_dir()));
    let pass = ui.ctx().cumulative_pass_nr();
    // Kept only while it's asked for, so a question opened later looks again.
    let kept = ui
        .data(|data| data.get_temp::<(u64, Look)>(id))
        .filter(|(last, _)| pass.saturating_sub(*last) <= 3)
        .map(|(_, look)| look);
    let look = kept.unwrap_or_else(|| {
        let (look, server, ctx) = (Look::default(), server.clone(), ui.ctx().clone());
        let found = look.clone();
        std::thread::spawn(move || {
            let _ = found.set(crate::paths::led_elsewhere(&server.saves_dir(), Path::new(&server.folder)));
            ctx.request_repaint();
        });
        look
    });
    ui.data_mut(|data| data.insert_temp(id, (pass, look.clone())));
    if let Some(Some(real)) = look.get() {
        banner(
            ui,
            WARN,
            &format!(
                "This server's save folder leads somewhere else on disk. Files are {what} {}",
                real.display()
            ),
            None,
        );
    }
    look.get().is_some()
}

#[derive(Default)]
pub struct RestorePreview {
    pub(super) files: Vec<String>,
    pub(super) inventory: Option<String>,
    pub(super) owner: Option<String>,
    /// Worked out from `files` once, as they never change: which choices they fill, and the single players and
    /// tribes in them, named for a server that runs or not. They go with the pop-up.
    pub(super) held: Option<[bool; RESTORE_CHOICES.len()]>,
    pub(super) singles: Option<(bool, Singles)>,
}

/// A backup's single files: the file, its name in lower case to search, and its name.
type Singles = std::sync::Arc<Vec<(String, String, String)>>;

#[derive(Default)]
pub enum RemovalPreview {
    #[default]
    NotAsked,
    Reading(mpsc::Receiver<Vec<(PathBuf, bool)>>),
    Ready(Vec<(PathBuf, bool)>),
    Failed,
}

impl RemovalPreview {
    fn read(&mut self, ctx: &egui::Context, server: &Server) {
        if matches!(self, Self::NotAsked) {
            let (tx, rx) = mpsc::channel();
            let (ctx, server) = (ctx.clone(), server.clone());
            std::thread::spawn(move || {
                let _ = tx.send(crate::engine::removal_preview(&server));
                ctx.request_repaint();
            });
            *self = Self::Reading(rx);
        }
        if let Self::Reading(rx) = self {
            match rx.try_recv() {
                Ok(paths) => *self = Self::Ready(paths),
                Err(mpsc::TryRecvError::Disconnected) => *self = Self::Failed,
                Err(mpsc::TryRecvError::Empty) => ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(200))),
            }
        }
    }
}

pub struct RemovalPreparation {
    reply: mpsc::Receiver<Result<PreparedDeletion, String>>,
    discard_drafts: bool,
}

impl RemovalPreparation {
    fn start(
        ctx: &egui::Context,
        engine: &std::sync::Arc<crate::engine::Engine>,
        server: &Server,
        discard_drafts: bool,
    ) -> Result<Self, String> {
        let wake = ctx.clone();
        let reply = engine.start_install_deletion_preparation(server.clone(), move || wake.request_repaint())?;
        ctx.request_repaint();
        Ok(Self { reply, discard_drafts })
    }
}

fn removal_locations(server: &Server) -> (&str, &str, bool, &str, &str, &str, &str) {
    (
        &server.folder,
        &server.map,
        server.custom_map,
        &server.extra_args,
        &server.backup_dir,
        &server.cluster_dir,
        &server.cluster_id,
    )
}

#[derive(Clone)]
pub struct StopPlan {
    /// One server, or every server when empty.
    pub target: Option<usize>,
    check: Option<crate::checks::Fix>,
    pub cluster: Option<String>,
    pub countdown: bool,
    pub minutes: u32,
    pub reason: String,
    pub restart: bool,
    pub update: bool,
    /// Only change the saved choices, without stopping anything.
    pub edit_only: bool,
    /// Opened to install an update, so this one choice isn't taken from last time.
    force_update: bool,
    loaded: bool,
    texts: StopTexts,
    chat: bool,
    broadcast: bool,
    skip_if_empty: bool,
    quiet_if_empty: bool,
    automatic_minutes: u32,
    mod_findings: Vec<crate::engine::ModFinding>,
    mod_hold: Option<String>,
    mod_revision: Option<String>,
    mod_notice: Option<String>,
}

impl StopPlan {
    fn new(target: Option<usize>, cluster: Option<String>, restart: bool) -> Self {
        Self {
            target,
            check: None,
            cluster,
            countdown: true,
            minutes: 15,
            reason: String::new(),
            restart,
            update: false,
            edit_only: false,
            force_update: false,
            loaded: false,
            texts: StopTexts::default(),
            chat: true,
            broadcast: false,
            skip_if_empty: false,
            quiet_if_empty: false,
            automatic_minutes: 15,
            mod_findings: Vec::new(),
            mod_hold: None,
            mod_revision: None,
            mod_notice: None,
        }
    }
}

/// Work that can be refused, asked for on another thread. The pop-up stays up, with what was typed, until it is taken.
#[derive(Default)]
pub struct Asking {
    reply: Option<mpsc::Receiver<Result<(), String>>>,
    problem: Option<String>,
    /// Set when the pop-up goes before its answer came, so the work is called off if it can still be.
    off: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Asking {
    fn drop(&mut self) {
        if self.waiting() {
            self.off.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Asking {
    /// Does `work`, which says itself when it went well, and looks at the flag before it changes anything. Why it was
    /// refused goes to the pop-up, or to a toast once that is gone.
    fn start(
        &mut self,
        ctx: &egui::Context,
        engine: &std::sync::Arc<crate::engine::Engine>,
        work: impl FnOnce(&std::sync::Arc<crate::engine::Engine>, &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<(), String>
            + Send
            + 'static,
    ) {
        let (tx, reply) = mpsc::channel();
        let (ctx, engine) = (ctx.clone(), engine.clone());
        *self = Self {
            reply: Some(reply),
            problem: None,
            off: Default::default(),
        };
        let off = self.off.clone();
        std::thread::spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&engine, &off)))
                .unwrap_or_else(|_| Err("It stopped unexpectedly".into()));
            match tx.send(done) {
                Err(mpsc::SendError(Err(why))) if why == crate::engine::TRANSFER_OFF => {
                    engine.toast_only_with(crate::notices::Tone::Info, why)
                }
                Err(mpsc::SendError(Err(why))) => engine.toast_error(why),
                _ => {}
            }
            ctx.request_repaint();
        });
    }

    fn waiting(&self) -> bool {
        self.reply.is_some()
    }

    /// Draws how it is going. True once the work was taken.
    fn show(&mut self, ui: &mut egui::Ui) -> bool {
        match self.reply.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(Ok(()))) => {
                // Taken, so closing the pop-up doesn't call it off.
                self.reply = None;
                return true;
            }
            Some(Ok(Err(why))) => (self.reply, self.problem) = (None, Some(why)),
            Some(Err(mpsc::TryRecvError::Disconnected)) => (self.reply, self.problem) = (None, Some("It stopped unexpectedly".into())),
            _ => {}
        }
        if self.waiting() {
            super::theme::busy_line(ui, "Checking the folders...");
        }
        if let Some(why) = &self.problem {
            banner(ui, BAD, why, None);
        }
        false
    }
}

/// A recovery screen choice waiting for a yes.
#[derive(Clone, Copy)]
pub enum RecoveryChoice {
    Copy,
    Defaults,
    Clean,
}

pub(super) enum Dialog {
    Stop(StopPlan),
    Kill(usize),
    NoRcon(crate::engine::RunKey),
    ConfirmClose,
    Notice(String),
    /// `endpoint` is the server it was chosen for. `index` is looked up from it again when the question is shown.
    ImportIni {
        index: usize,
        endpoint: String,
        file: &'static str,
        text: String,
        review: Box<super::game_settings::IniReview>,
        approvals: [bool; 2],
    },
    /// `first` is the month and day picked for the first wipe, when one was.
    StartWipes {
        index: usize,
        first: Option<(u32, u32)>,
    },
    ConfirmBan {
        index: usize,
        id: String,
        name: String,
    },
    ConfirmUnban {
        index: usize,
        id: String,
        name: String,
    },
    ConfirmPreset {
        index: usize,
        which: usize,
        review: super::game_settings::PresetReview,
    },
    ClearDownloads(usize),
    Rollback {
        index: usize,
        manifest: String,
        stop_auto: bool,
    },
    RemoveHook(usize),
    SwitchAll {
        switch: super::home::Switch,
        cluster: Option<String>,
    },
    ResetEvents(usize),
    RemoveProfile {
        server: String,
        id: String,
    },
    RemoveShared {
        id: String,
    },
    UnsavedRaw {
        endpoint: String,
        destination: Option<(Page, usize)>,
    },
    DeleteCache,
    CleanMods(usize),
    UndoRestore {
        index: usize,
        endpoint: String,
    },
    /// `check` is the notice it was chosen on, of the loss `lost`.
    KeepWorld {
        endpoint: String,
        check: String,
        lost: backup::Shrank,
    },
    Stagger {
        index: usize,
        cluster_only: bool,
    },
    ConfirmDinoWipe {
        index: usize,
        endpoint: String,
    },
    KillAll,
    Wipe(usize),
    Remove {
        index: usize,
        server: Box<Server>,
        with_files: bool,
        preview: RemovalPreview,
        pending: Option<RemovalPreparation>,
        problem: Option<String>,
    },
    MoveFolder {
        index: usize,
        target: String,
        asked: Asking,
    },
    CopyServer {
        index: usize,
        name: String,
        folder: String,
        with_files: bool,
        asked: Asking,
    },
    RemoveApi(usize, Box<Server>),
    Restore {
        index: usize,
        endpoint: String,
        path: PathBuf,
        preview: Result<RestorePreview, String>,
        pick: usize,
        one: String,
        search: String,
        allow_other: bool,
        loading: Option<mpsc::Receiver<Result<RestorePreview, String>>>,
    },
    ResetMods {
        index: usize,
        endpoint: String,
    },
    RemoveMods(usize),
    RemoveMod {
        index: usize,
        id: u64,
        name: String,
    },
    ImportMods {
        index: usize,
        endpoint: String,
        list: Vec<(u64, String)>,
        marks: crate::mods::ModMarks,
        source: Option<PathBuf>,
        with_files: bool,
    },
    CopyList {
        index: usize,
        what: &'static str,
        path: fn(&Server) -> PathBuf,
        targets: Vec<(usize, String, bool)>,
    },
    KillCluster(String),
    ResetPage {
        index: usize,
        group: usize,
    },
    MessagePlayer {
        index: usize,
        id: String,
        name: String,
        text: String,
    },
    /// `link` also gives alerts' webhook link to servers with none.
    CopyToAll {
        index: usize,
        what: &'static str,
        copy: fn(&Server, &mut Server),
        targets: Vec<(usize, String, bool)>,
        link: bool,
    },
    Monitor {
        index: usize,
        players: bool,
    },
    ImportAdmins {
        index: usize,
        import: super::players::AdminImport,
    },
    ConfirmAdmin {
        index: usize,
        id: String,
        name: String,
        admin: bool,
    },
    UpdateAll {
        cluster: Option<String>,
        running: usize,
        /// None when there is one installation to update.
        one_first: Option<bool>,
    },
    Bulk {
        kind: super::home::Bulk,
        cluster: Option<String>,
    },
    ImportFiles {
        endpoint: String,
        source: PathBuf,
        details: String,
        fingerprint: [u8; 32],
        without_saves: bool,
        problem: Option<String>,
    },
    CopySettings {
        from: usize,
        to: usize,
    },
    CopyGameSettings {
        index: usize,
        targets: Vec<(usize, String, bool)>,
    },
    CopyMods {
        index: usize,
        endpoint: String,
        from: Option<String>,
        options: crate::mods::ModCopyOptions,
        confirm_replace: Option<String>,
        worker: Option<std::thread::JoinHandle<Result<String, String>>>,
        notice: Option<String>,
    },
    FindPlayer {
        index: usize,
        endpoint: String,
        term: String,
        search_now: bool,
        found: Option<backup::Search>,
        problem: Option<String>,
        pending: Option<Searching>,
    },
    SettingsHistory {
        items: Vec<SavedSettings>,
        picked: Option<usize>,
        pending: Option<mpsc::Receiver<Vec<SavedSettings>>>,
    },
    /// Local desktop mod warning review before one unchanged launch.
    ModWarning {
        index: usize,
        endpoint: String,
        findings: Vec<crate::engine::ModFinding>,
        revision: Option<String>,
        hold_empty_mods: bool,
        backup_age: Option<String>,
        backup_age_rx: Option<mpsc::Receiver<String>>,
        backing_up: Option<mpsc::Receiver<bool>>,
        problem: Option<String>,
    },
    /// No settings could be loaded, so this stays up until one of its choices is made.
    Recovery {
        problem: String,
        note: Option<String>,
        items: Vec<SavedSettings>,
        picked: Option<usize>,
        pending: Option<mpsc::Receiver<Vec<SavedSettings>>>,
        asking: Option<RecoveryChoice>,
        cleaning: Option<mpsc::Receiver<std::io::Result<()>>>,
    },
}

impl Dialog {
    pub fn stop(target: Option<usize>, restart: bool) -> Self {
        Dialog::Stop(StopPlan::new(target, None, restart))
    }

    pub fn stop_cluster(cluster: &str) -> Self {
        Dialog::Stop(StopPlan::new(None, Some(cluster.to_string()), false))
    }

    /// The server whose settings or mods this pop-up changes when confirmed.
    fn changes_settings_of(&self) -> Option<usize> {
        match self {
            Dialog::ImportIni { index, .. }
            | Dialog::ConfirmPreset { index, .. }
            | Dialog::ResetPage { index, .. }
            | Dialog::RemoveMod { index, .. }
            | Dialog::ImportMods { index, .. }
            | Dialog::CopyMods { index, .. } => Some(*index),
            Dialog::CleanMods(index) | Dialog::ResetMods { index, .. } | Dialog::RemoveMods(index) => Some(*index),
            Dialog::CopySettings { to, .. } => Some(*to),
            _ => None,
        }
    }

    pub(super) fn check_restart(index: usize, update: bool, fix: crate::checks::Fix) -> Self {
        Dialog::Stop(StopPlan {
            force_update: update,
            check: Some(fix),
            ..StopPlan::new(Some(index), None, true)
        })
    }

    /// The same choices, saved for next time without stopping anything.
    pub fn stop_options() -> Self {
        Dialog::Stop(StopPlan {
            edit_only: true,
            ..StopPlan::new(None, None, false)
        })
    }

    pub fn remove(index: usize, server: &Server) -> Self {
        Dialog::Remove {
            index,
            server: Box::new(server.clone()),
            with_files: false,
            preview: RemovalPreview::default(),
            pending: None,
            problem: None,
        }
    }

    /// Read both the contents and owner off the window thread.
    fn read_restore_preview(path: &Path) -> mpsc::Receiver<Result<RestorePreview, String>> {
        let (sender, receiver) = mpsc::channel();
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let read = || {
                Ok(RestorePreview {
                    files: backup::entries(&path)?,
                    owner: backup::archive_owner(&path)?,
                    ..Default::default()
                })
            };
            let result: std::io::Result<_> = read();
            let _ = sender.send(result.map_err(|error| format!("The backup couldn't be read: {error}")));
        });
        receiver
    }

    pub fn restore(index: usize, endpoint: &str, path: &Path) -> Self {
        Dialog::Restore {
            index,
            endpoint: endpoint.into(),
            path: path.to_path_buf(),
            preview: Ok(RestorePreview::default()),
            pick: 0,
            one: String::new(),
            search: String::new(),
            allow_other: false,
            loading: Some(Self::read_restore_preview(path)),
        }
    }

    /// The restore box with one player or tribe already chosen.
    fn restore_one(index: usize, endpoint: &str, path: &Path, file: &str) -> Self {
        let mut dialog = Self::restore(index, endpoint, path);
        if let Dialog::Restore { pick, one, .. } = &mut dialog {
            *pick = RESTORE_ONE;
            file.clone_into(one);
        }
        dialog
    }

    pub fn find_player(index: usize, endpoint: &str, term: &str) -> Self {
        Dialog::FindPlayer {
            index,
            endpoint: endpoint.into(),
            term: term.to_string(),
            search_now: !term.is_empty(),
            found: None,
            problem: None,
            pending: None,
        }
    }

    pub fn copy_mods(index: usize, endpoint: impl Into<String>, from: Option<String>) -> Self {
        Dialog::CopyMods {
            index,
            endpoint: endpoint.into(),
            from,
            options: crate::mods::ModCopyOptions::default(),
            confirm_replace: None,
            worker: None,
            notice: None,
        }
    }

    pub fn settings_history() -> Self {
        Dialog::SettingsHistory {
            items: Vec::new(),
            picked: None,
            pending: Some(read_history()),
        }
    }

    pub(super) fn mod_warning(index: usize, server: &Server, findings: Vec<crate::engine::ModFinding>, revision: Option<String>) -> Self {
        Dialog::ModWarning {
            index,
            endpoint: server.endpoint.clone(),
            findings,
            revision,
            hold_empty_mods: server.hold_empty_mods,
            backup_age: None,
            backup_age_rx: Some(read_backup_age(server)),
            backing_up: None,
            problem: None,
        }
    }

    pub fn recovery(problem: String) -> Self {
        Dialog::Recovery {
            problem,
            note: None,
            items: Vec::new(),
            picked: None,
            pending: Some(read_history()),
            asking: None,
            cleaning: None,
        }
    }
}

fn read_backup_age(server: &Server) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let dir = server.backups_dir();
    let base = backup::listing_base(server).to_path_buf();
    std::thread::spawn(move || {
        let mut failed = false;
        let list = backup::list_sized_reporting(&dir, &base, |_| failed = true);
        let text = match list.first() {
            Some((_, at, _)) => {
                let secs = (chrono::Local::now() - *at).num_seconds().max(0) as u64;
                let age = if secs < 60 {
                    "just now".to_string()
                } else {
                    format!("{} ago", duration_text(secs))
                };
                format!("Latest world backup: {age}.")
            }
            None if failed => "Latest world backup: backup folder could not be read.".into(),
            None => "No world backup found yet.".into(),
        };
        let _ = tx.send(text);
    });
    rx
}

/// Read in the background, as each copy holds every server's settings.
pub(super) fn read_history() -> mpsc::Receiver<Vec<SavedSettings>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(Config::settings_history()));
    receiver
}

/// What a picker thread runs: it opens a file or folder dialog and gives back the choice.
pub(super) type Picker = Box<dyn FnOnce() -> Option<PathBuf> + Send>;

type PickSlot = std::sync::Arc<std::sync::Mutex<Option<Option<PathBuf>>>>;

fn pick_id(key: impl std::hash::Hash + std::fmt::Debug) -> egui::Id {
    egui::Id::unique(("pick-later", key))
}

/// Whether a dialog, or the question for a typed path, is already open for this key.
fn picking(ctx: &egui::Context, id: egui::Id) -> bool {
    ctx.data(|d| d.get_temp::<TypedSlot>(id).is_some() || d.get_temp::<PickSlot>(id).is_some())
}

fn spawn_pick(ctx: &egui::Context, id: egui::Id, open: Picker) {
    let slot = PickSlot::default();
    ctx.data_mut(|d| d.insert_temp(id, slot.clone()));
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let chosen = open();
        *crate::engine::lock(&slot) = Some(chosen);
        ctx.request_repaint();
    });
}

/// Opens a file or folder dialog on its own thread, so the window keeps drawing while it is up. The
/// choice is collected by `finished_pick` with the same key, from any place that is drawn every frame.
/// Returns whether it was opened. A second start while one is open is ignored. Where the dialog is
/// the desktop portal's or zenity's (Linux), a question for the path opens first, where it can be
/// typed or chosen with Browse: that dialog may not be there, and failing looks like being cancelled.
pub(super) fn start_pick(ctx: &egui::Context, key: impl std::hash::Hash + std::fmt::Debug, picker: Picker) -> bool {
    let id = pick_id(key);
    if picking(ctx, id) {
        return false;
    }
    if crate::desktop::PORTAL_PICKERS {
        ask_typed(ctx, id, picker);
    } else {
        spawn_pick(ctx, id, picker);
    }
    true
}

/// As `start_pick`, straight to the dialog, for a place that already has a box to type the path in.
pub(super) fn start_dialog(ctx: &egui::Context, key: impl std::hash::Hash + std::fmt::Debug, picker: Picker) -> bool {
    let id = pick_id(key);
    if picking(ctx, id) {
        return false;
    }
    spawn_pick(ctx, id, picker);
    true
}

/// The choice from `start_pick`, on the frame after the dialog closes. Nothing when it was cancelled.
/// This also draws the question for the path while it is open.
pub(super) fn finished_pick(ctx: &egui::Context, key: impl std::hash::Hash + std::fmt::Debug) -> Option<PathBuf> {
    let id = pick_id(key);
    if let Some(typed) = ctx.data(|d| d.get_temp::<TypedSlot>(id)) {
        return typed_pick(ctx, id, &typed);
    }
    let slot = ctx.data(|d| d.get_temp::<PickSlot>(id))?;
    let answer = crate::engine::lock(&slot).take()?;
    ctx.data_mut(|d| d.remove::<PickSlot>(id));
    answer
}

/// The question for a path that is typed, with Browse beside it while there is a chooser (Linux).
#[derive(Default)]
struct Typed {
    text: String,
    /// The dialog, until Browse is pressed.
    picker: Option<Picker>,
    /// While Browse's dialog is open.
    browsing: bool,
    /// What it chose, once it closed: None when nothing was.
    browsed: Option<Option<PathBuf>>,
    /// Browse's dialog closed with nothing.
    nothing_chosen: bool,
    shown: bool,
}

type TypedSlot = std::sync::Arc<std::sync::Mutex<Typed>>;

fn ask_typed(ctx: &egui::Context, id: egui::Id, picker: Picker) {
    let typed = Typed {
        picker: Some(picker),
        ..Typed::default()
    };
    ctx.data_mut(|d| d.insert_temp(id, TypedSlot::new(std::sync::Mutex::new(typed))));
}

/// A typed path as people write it: spaces and quotes around it, `~/` for home, or a file:// address
/// pasted from a file manager. None when nothing is typed.
pub(super) fn typed_path(text: &str, home: Option<&Path>) -> Option<PathBuf> {
    let text = text.trim();
    let text = ['"', '\'']
        .iter()
        .find_map(|quote| text.strip_prefix(*quote).and_then(|rest| rest.strip_suffix(*quote)))
        .unwrap_or(text)
        .trim();
    if text.is_empty() {
        return None;
    }
    if let Some(address) = text.strip_prefix("file://") {
        let mut bytes = Vec::new();
        let mut rest = address.as_bytes().iter();
        while let Some(&byte) = rest.next() {
            let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
            if byte == b'%' {
                let mut ahead = rest.clone();
                if let (Some(high), Some(low)) = (hex(ahead.next()), hex(ahead.next())) {
                    bytes.push((high * 16 + low) as u8);
                    rest = ahead;
                    continue;
                }
            }
            bytes.push(byte);
        }
        return Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()));
    }
    match (text.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => Some(home.join(rest)),
        _ if text == "~" => home.map(Path::to_path_buf),
        _ => Some(PathBuf::from(text)),
    }
}

/// Draws the question while it is open, and gives the path once it is chosen or typed and OK'd.
fn typed_pick(ctx: &egui::Context, id: egui::Id, slot: &TypedSlot) -> Option<PathBuf> {
    let missing = super::theme::chooser_missing();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut answer = None;
    {
        let mut typed = crate::engine::lock(slot);
        match typed.browsed.take() {
            Some(Some(path)) => answer = Some(Some(path)),
            Some(None) => typed.nothing_chosen = true,
            None => {}
        }
        if answer.is_none() {
            let first = !std::mem::replace(&mut typed.shown, true);
            let modal = egui::Modal::new(id.with("typed-path")).show(ctx, |ui| {
                ui.set_width(460.0);
                if closable_title(ui, "Which file or folder?") {
                    return Some(None);
                }
                ui.label("Type its full path, or choose it with Browse.");
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut typed.text)
                        .desired_width(f32::INFINITY)
                        .hint_text("/home/you/file"),
                );
                if first {
                    edit.request_focus();
                }
                let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if let Some(why) = &missing {
                    ui.label(RichText::new(why).color(MUTED));
                } else if typed.nothing_chosen {
                    ui.label(RichText::new("Nothing was chosen. Type the path, or try Browse again from the start.").color(MUTED));
                }
                let mut chosen = None;
                ui.horizontal(|ui| {
                    let path = typed_path(&typed.text, home.as_deref());
                    if ui.add_enabled(path.is_some(), egui::Button::new("OK")).clicked() || entered && path.is_some() {
                        chosen = Some(path);
                    }
                    let can_browse = missing.is_none() && typed.picker.is_some() && !typed.browsing;
                    let browse = ui.add_enabled(can_browse, egui::Button::new(if typed.browsing { "Choosing..." } else { "Browse" }));
                    let browse = match &missing {
                        Some(why) => browse.on_disabled_hover_text(why.as_str()),
                        None => browse,
                    };
                    if browse.clicked() {
                        if let Some(open) = typed.picker.take() {
                            typed.browsing = true;
                            let (slot, ctx) = (slot.clone(), ui.ctx().clone());
                            std::thread::spawn(move || {
                                let chosen = open();
                                let mut typed = crate::engine::lock(&slot);
                                (typed.browsing, typed.browsed) = (false, Some(chosen));
                                drop(typed);
                                ctx.request_repaint();
                            });
                        }
                    }
                    if ui.button("Cancel").clicked() {
                        chosen = Some(None);
                    }
                });
                chosen
            });
            if let Some(chosen) = modal.inner {
                answer = Some(chosen);
            } else if modal.should_close() && !typed.browsing {
                answer = Some(None);
            }
        }
    }
    let answer = answer?;
    ctx.data_mut(|d| d.remove::<TypedSlot>(id));
    answer
}

/// The earlier copies of the settings to choose from, once they've been read.
fn settings_copies(
    ui: &mut egui::Ui,
    items: &mut Vec<SavedSettings>,
    picked: &mut Option<usize>,
    pending: &mut Option<mpsc::Receiver<Vec<SavedSettings>>>,
    height: f32,
) {
    match pending.as_ref().map(mpsc::Receiver::try_recv) {
        Some(Ok(copies)) => {
            *items = copies;
            *pending = None;
        }
        Some(Err(mpsc::TryRecvError::Disconnected)) => *pending = None,
        _ => {}
    }
    if pending.is_some() {
        super::theme::busy(ui);
    } else if items.is_empty() {
        ui.label(RichText::new("There are no earlier copies yet. One is kept each hour while settings change.").color(MUTED));
    }
    egui::ScrollArea::vertical()
        .id_salt("settings-copies")
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (i, item) in items.iter().enumerate() {
                ui.radio_value(
                    picked,
                    Some(i),
                    format!(
                        "{}, {}, {}",
                        moment_text(item.when),
                        plural(item.servers, "server"),
                        crate::process::format_bytes(item.size)
                    ),
                );
            }
        });
}

/// Where the server with this permanent id is in the list now.
fn index_of(servers: &[Server], endpoint: &str) -> Option<usize> {
    servers.iter().position(|s| !endpoint.is_empty() && s.endpoint == endpoint)
}

/// The choice in Update all's question, here and on a host. True when it was changed.
pub(super) fn one_first_tick(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let changed = tick(ui, on, "Update one installation first").changed();
    ui.label(RichText::new("The rest wait until it runs. If it doesn't come up, they keep the old version.").color(MUTED));
    changed
}

/// How long ago the restore that can be undone was, None when its file couldn't be read.
fn undo_age_text(age: Option<std::time::Duration>) -> String {
    match age.map(|age| age.as_secs() / 60) {
        None => "at an unknown time".into(),
        Some(0) => "less than a minute ago".into(),
        Some(minutes @ 1..60) => format!("{} ago", plural(minutes as usize, "minute")),
        Some(minutes) => format!("{} ago", plural(minutes as usize / 60, "hour")),
    }
}

/// The other servers that run from the same install, as their folders are written.
fn install_sharers(config: &Config, index: usize) -> Vec<String> {
    let tidy = |folder: &str| folder.trim().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let Some(folder) = config
        .servers
        .get(index)
        .map(|s| tidy(&s.folder))
        .filter(|folder| !folder.is_empty())
    else {
        return Vec::new();
    };
    config
        .servers
        .iter()
        .enumerate()
        .filter(|(i, s)| *i != index && tidy(&s.folder) == folder)
        .map(|(_, s)| s.name.clone())
        .collect()
}

/// What the restore pop-up says Undo will cover.
fn undo_note(pick: &Pick) -> &'static str {
    if *pick == Pick::ModData {
        "The files it replaces are saved first, so you can undo them once the server is stopped. The mod list it replaces can't be undone."
    } else {
        "What it replaces is saved first, so you can undo this once the server is stopped."
    }
}

fn restore_consent(ui: &mut egui::Ui, endpoint: &str, owner: Option<&str>, allow_other: &mut bool) -> (bool, Option<egui::Response>) {
    if owner == Some(endpoint) && !endpoint.is_empty() {
        return (true, None);
    }
    let reason = if owner.is_some() {
        "This backup was made by another server."
    } else {
        "This backup has no recorded owner."
    };
    ui.label(RichText::new(reason).color(WARN));
    let response = tick(ui, allow_other, "Allow restoring this backup to this server");
    (*allow_other, Some(response))
}

/// What a restore can bring back, as a title and what it covers. The place in this list is the choice's number.
const RESTORE_CHOICES: [(&str, &str); 11] = [
    ("Everything", "World, players, tribes and settings files"),
    ("World only", "The map and everything built on it"),
    ("All player and tribe data", "Every profile, tribe and tribute file"),
    ("One player or tribe", "Choose who from this backup"),
    ("Settings files", "Game.ini and GameUserSettings.ini"),
    ("Cluster data", "Transfers, shared by the whole cluster"),
    ("Mod data and mod list", "Mod save data and the mods in use"),
    ("This app's server settings", "Launch options, mods and schedules"),
    ("All player profiles", "Characters, levels and engrams"),
    ("All tribes", "Members, ranks and tribe logs"),
    ("All tribute data", "Uploaded items and creatures"),
];
/// The choice that brings back one player or tribe, the only one open while the server runs.
const RESTORE_ONE: usize = 3;
/// The choices in groups, so related ones sit side by side.
const RESTORE_GROUPS: [(&str, &[usize]); 3] = [
    ("Whole server", &[0, 1]),
    ("Players and tribes", &[2, 3, 8, 9, 10]),
    ("Settings and other files", &[4, 7, 5, 6]),
];

/// The restore a choice in `RESTORE_CHOICES` makes. One player or tribe is filled in by the pop-up.
fn pick_of(choice: usize) -> Pick {
    match choice {
        0 => Pick::Everything,
        1 => Pick::World,
        2 => Pick::Players,
        RESTORE_ONE => Pick::One(String::new()),
        4 => Pick::Settings,
        5 => Pick::Cluster,
        6 => Pick::ModData,
        7 => Pick::ServerSetup,
        8 => Pick::Profiles,
        9 => Pick::Tribes,
        _ => Pick::Tributes,
    }
}

/// Which choices a backup's files can fill. One player or tribe is always offered, as it is picked from a list.
/// Mod data is offered for the saved mod list alone too, which that choice brings back as well.
fn held_choices(files: &[String]) -> [bool; RESTORE_CHOICES.len()] {
    let mod_list = files.iter().any(|f| !f.contains('/') && f.ends_with(".mods"));
    std::array::from_fn(|c| {
        c == RESTORE_ONE || (mod_list && pick_of(c) == Pick::ModData) || files.iter().any(|f| backup::would_restore(f, &pick_of(c)))
    })
}

/// What kind of save a single restorable file is.
fn save_kind(file: &str) -> &'static str {
    if file.ends_with(".arktributetribe") {
        "Tribute data"
    } else if file.ends_with(".arktribe") {
        "Tribe"
    } else {
        "Player"
    }
}

/// A pop-up's buttons along its right edge: the main choice is added first and lands last, with Cancel before it.
/// Cancel is added last, so it has the keyboard when the pop-up opens, rather than Tab reaching the main choice first.
/// Those that don't fit beside the rest go on a line below.
pub(super) fn actions(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), BUTTON_HEIGHT),
        egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
        |ui| {
            add(ui);
            let layer = ui.layer_id();
            let last = ui.ctx().viewport(|viewport| {
                viewport
                    .this_pass
                    .widgets
                    .get_layer(layer)
                    .filter(|widget| widget.sense.is_focusable())
                    .last()
                    .map(|widget| widget.id)
            });
            focus_on_open(ui, last);
        },
    );
}

fn confirm(ui: &mut egui::Ui, main: impl FnOnce(&mut egui::Ui) -> egui::Response, go: impl FnOnce()) -> bool {
    let mut close = false;
    actions(ui, |ui| {
        if main(ui).clicked() {
            go();
            close = true;
        }
        close |= ui.button("Cancel").clicked();
    });
    close
}

/// A server's name as a pop-up's button holds it, cut to fit on one line. The pop-up says the whole name.
pub(super) fn button_name(name: &str) -> String {
    const MOST: usize = 22;
    if name.chars().count() <= MOST {
        name.to_string()
    } else {
        name.chars().take(MOST - 1).chain(['…']).collect()
    }
}

/// Gives the keyboard to the button that backs out, as a pop-up opens or turns into another one.
fn focus_on_open(ui: &egui::Ui, safe: Option<egui::Id>) {
    // The first pass only measures, and nothing in it can take the keyboard.
    if ui.is_sizing_pass() || !ui.is_visible() {
        return;
    }
    let (layer, pass, id) = (ui.layer_id(), ui.ctx().cumulative_pass_nr(), ui.scope_id().with("actions-drawn-at"));
    let drawn = ui.data_mut(|d| d.get_temp_mut_or::<Option<u64>>(id, None).replace(pass));
    let opened = ui.data(|d| d.get_temp::<u64>(opened_id(layer.id))).unwrap_or(0);
    // Not over a box the pop-up itself put the cursor in, nor over what has the keyboard in it already.
    let focused = ui.memory(|m| m.focused());
    let taken = ui.ctx().viewport(|viewport| {
        focused
            .and_then(|id| viewport.this_pass.widgets.get(id))
            .is_some_and(|widget| widget.layer_id == layer)
    });
    if let Some(safe) = safe.filter(|_| drawn.is_none_or(|drawn| drawn + 1 < pass || opened > drawn) && !taken) {
        ui.memory_mut(|m| m.request_focus(safe));
    }
}

/// Where the pass is kept in which a pop-up took the place of another in the same layer.
fn opened_id(layer: egui::Id) -> egui::Id {
    layer.with("opened-at")
}

/// What a copied restart schedule holds, for the questions before one.
const COPIED_SCHEDULE: &str =
    "Copied are the days and times, updating, replacing wild dinos and the warning minutes. A wipe set to run keeps its restart day.";

/// Tick boxes for the servers a copy goes to, with one for all of them.
/// `current` is where each is now, and `kept` why one can't be chosen.
fn choose_servers(ui: &mut egui::Ui, targets: &mut [(usize, String, bool)], current: &[Option<usize>], kept: &[Option<&str>]) {
    let free: Vec<bool> = current.iter().zip(kept).map(|(at, why)| at.is_some() && why.is_none()).collect();
    if free.iter().filter(|free| **free).count() > 1 {
        let mut all = targets.iter().zip(&free).all(|((_, _, on), free)| !free || *on);
        if tick(ui, &mut all, RichText::new("All servers").strong()).changed() {
            for ((_, _, on), free) in targets.iter_mut().zip(&free) {
                *on = all && *free;
            }
        }
    }
    for ((_, server, chosen), (at, why)) in targets.iter_mut().zip(current.iter().zip(kept)) {
        *chosen &= at.is_some() && why.is_none();
        match (at, why) {
            (None, _) => {
                ui.colored_label(WARN, format!("{server} is no longer available and will be skipped."));
            }
            (_, None) => drop(tick(ui, chosen, server.as_str())),
            (_, Some(why)) => {
                ui.horizontal_wrapped(|ui| {
                    tick_if(ui, false, chosen, server.as_str()).on_disabled_hover_text(*why);
                    ui.colored_label(MUTED, *why);
                });
            }
        }
    }
}

/// What a copied restart schedule does to each server, and how many it sets a wipe running on.
fn schedule_lines(ui: &mut egui::Ui, copies: &[super::schedule::ScheduleCopy]) -> usize {
    for copy in copies {
        let colour = if copy.arms.is_some() {
            BAD
        } else if copy.copies() {
            MUTED
        } else {
            WARN
        };
        ui.label(RichText::new(copy.line()).color(colour));
    }
    let armed: Vec<&str> = copies
        .iter()
        .filter(|copy| copy.arms.is_some())
        .map(|copy| copy.name.as_str())
        .collect();
    if !armed.is_empty() {
        ui.label(
            RichText::new(format!(
                "This also sets a wipe running on {}. A wipe deletes the world and all player data. A backup is made first.",
                armed.join(" and ")
            ))
            .color(BAD),
        );
    }
    armed.len()
}

fn copy_schedule_button(ui: &mut egui::Ui, copies: &[super::schedule::ScheduleCopy], armed: usize) -> bool {
    let count = copies.iter().filter(|copy| copy.copies()).count();
    let again = if armed > 0 {
        format!("Replace schedules, and wipe {}", plural(armed, "server"))
    } else {
        format!("Replace {}", plural(count, "schedule"))
    };
    let lines: Vec<_> = copies.iter().map(|copy| (&copy.endpoint, copy.line())).collect();
    danger_twice(
        ui,
        ("copy-schedule", lines),
        count > 0,
        "Copy",
        &again,
        if copies.is_empty() {
            "Choose at least one server"
        } else {
            "None of these can take it"
        },
    )
}

/// A countdown's minutes, shown as they will run: above 5 they go down to a multiple of 5. Returns true when changed.
pub(super) fn countdown_minutes(ui: &mut egui::Ui, minutes: &mut u32) -> bool {
    let was = *minutes;
    // A step is to the next one that counts, or it would go straight back.
    let up = if was >= 5 { schedule::round_countdown(was) + 5 - was } else { 1 };
    let down = if was > 5 { was - schedule::round_countdown(was - 1) } else { 1 };
    let response =
        number(ui, amount(minutes).range(1..=120).suffix(" min").steps(up, down)).on_hover_text("Above 5 it counts in steps of 5 minutes");
    // What was typed or dragged is rounded once it is let go, as 60 passes through 6 and a drag through 11. A saved
    // value that nobody changed stays as it is.
    let edited = response.id.with("edited");
    if *minutes != was {
        ui.data_mut(|d| d.insert_temp(edited, true));
    }
    if !response.has_focus() && !response.dragged() && ui.data_mut(|d| d.remove_temp::<bool>(edited)).is_some() {
        *minutes = schedule::round_countdown(*minutes);
    }
    if *minutes == 0 {
        ui.label(RichText::new("At 0 minutes players get no warning.").color(WARN));
    }
    *minutes != was
}

impl StopPlan {
    /// The reason the app comes with names an update, so players are told it only when there is one. Stop options
    /// edits the saved reason itself, which stays as it is.
    fn fit_reason(&mut self) {
        let stock = crate::engine::DEFAULT_REASON;
        if self.edit_only {
            return;
        }
        if !self.update && self.reason.trim() == stock {
            self.reason.clear();
        } else if self.loaded && self.update && self.reason.trim().is_empty() {
            self.reason = stock.into();
        }
    }
}

fn stop_body(ui: &mut egui::Ui, plan: &mut StopPlan, keep_running_minutes: Option<u32>) {
    tick(ui, &mut plan.countdown, "Warn players with a countdown first");
    // Scheduled restarts count down even with this off, so Stop options still offers what they use.
    if plan.countdown || plan.edit_only {
        form(ui, "stop-countdown", |ui| {
            if plan.countdown {
                field(ui, "Countdown", "", |ui| {
                    countdown_minutes(ui, &mut plan.minutes);
                });
            }
            field(ui, "Reason", "Shown to players in the countdown.", |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut plan.reason)
                        .hint_text("Optional")
                        .desired_width(220.0),
                );
            });
            field(
                ui,
                "Send it as",
                "Broadcasts stop in the last minute, so keep chat on for the final seconds. One of the two is always on.",
                |ui| {
                    ui.horizontal(|ui| {
                        tick(ui, &mut plan.chat, "Server chat");
                        tick(ui, &mut plan.broadcast, "Broadcast");
                        // With neither, players see nothing while the countdown runs.
                        plan.chat |= !plan.broadcast;
                    });
                },
            );
        });
        tick(ui, &mut plan.skip_if_empty, "Skip the countdown if nobody is online");
        tick(ui, &mut plan.quiet_if_empty, "Don't send messages if nobody is online");
        egui::CollapsingHeader::new("Change the countdown wording")
            .id_salt("stop-wording")
            .show(ui, |ui| {
                form(ui, "stop-wording-form", |ui| {
                    let texts = &mut plan.texts;
                    for (label, text) in [
                        ("Starts with", &mut texts.start),
                        ("Minutes", &mut texts.minutes),
                        ("Seconds", &mut texts.seconds),
                        ("Ends with", &mut texts.end),
                    ] {
                        field(ui, label, "", |ui| {
                            ui.add(egui::TextEdit::singleline(text).desired_width(220.0));
                        });
                    }
                });
            });
        let texts = &plan.texts;
        letters_note(ui, &[&plan.reason, &texts.start, &texts.minutes, &texts.seconds, &texts.end]);
        let minutes = if plan.countdown { plan.minutes } else { plan.automatic_minutes };
        let preview = countdown_text(schedule::round_countdown(minutes) * 60, &plan.reason, &plan.texts);
        ui.label(RichText::new(format!("Players will see: {preview}")).color(MUTED));
    }
    if plan.edit_only {
        ui.horizontal(|ui| {
            ui.label("Countdown for automatic restarts and updates");
            countdown_minutes(ui, &mut plan.automatic_minutes);
        });
    }
    if !plan.edit_only {
        ui.separator();
        tick(ui, &mut plan.restart, "Start again afterwards");
    }
    let update = tick(ui, &mut plan.update, "Update the server").on_hover_text("Updates even if auto update is off");
    if update.changed() {
        plan.fit_reason();
    }
    if let Some(minutes) = keep_running_minutes.filter(|_| !plan.restart && !plan.edit_only) {
        let text = if minutes == 0 {
            "Keep running is on, but it waits until you next start this server or reopen this app.".to_string()
        } else {
            format!(
                "Keep running is on, so this server starts again by itself after {}.",
                plural(minutes as usize, "minute")
            )
        };
        ui.label(RichText::new(text).color(WARN));
    }
}

impl App {
    fn load_stop_choices(&self, plan: &mut StopPlan) {
        let c = self.engine.config();
        plan.countdown = c.stop_countdown;
        plan.minutes = c.stop_minutes;
        plan.reason.clone_from(&c.shutdown_reason);
        plan.update = plan.force_update || c.stop_update;
        plan.fit_reason();
        plan.texts = c.stop_texts.clone();
        plan.chat = c.countdown_chat;
        plan.broadcast = c.countdown_broadcast;
        plan.skip_if_empty = c.skip_countdown_if_empty;
        plan.quiet_if_empty = c.skip_messages_if_empty;
        plan.automatic_minutes = c.restart_countdown;
        drop(c);
        if !plan.edit_only && plan.restart {
            if let Some(server) = plan.target.and_then(|index| self.engine.server(index)) {
                plan.mod_findings = self.engine.mod_launch_warnings(&server);
                plan.mod_hold = self.engine.mod_start_hold(&server);
                plan.mod_revision = self.engine.mod_review_revision(&server);
                plan.mod_notice = None;
            }
        }
        plan.loaded = true;
    }

    fn save_stop_choices(&mut self, plan: &StopPlan) {
        let mut c = self.engine.config();
        // Its box may still have the keyboard, and rounds only once it is let go.
        c.stop_minutes = schedule::round_countdown(plan.minutes);
        // A one-off reason or update shouldn't come back next time, and no countdown this once mustn't take the
        // warning off every later update, so only Stop options saves those.
        if plan.edit_only {
            c.stop_countdown = plan.countdown;
            c.shutdown_reason.clone_from(&plan.reason);
            c.stop_update = plan.update;
        }
        c.stop_texts = plan.texts.clone();
        c.countdown_chat = plan.chat;
        c.countdown_broadcast = plan.broadcast;
        c.skip_countdown_if_empty = plan.skip_if_empty;
        c.skip_messages_if_empty = plan.quiet_if_empty;
        c.restart_countdown = schedule::round_countdown(plan.automatic_minutes);
        drop(c);
        self.touched();
    }

    /// How many players a stop disconnects, and the running servers it stops.
    fn stop_reach(&self, plan: &StopPlan) -> (usize, Vec<String>) {
        let reached = plan
            .target
            .map_or_else(|| self.engine.group(plan.cluster.as_deref()), |index| vec![index]);
        let config = self.engine.config();
        let live = self.engine.live();
        let up = reached
            .into_iter()
            .filter_map(|i| config.servers.get(i).zip(live.get(i)))
            .filter(|(_, entry)| matches!(entry.state, State::Running | State::Starting));
        up.fold((0, Vec::new()), |(players, mut names), (server, entry)| {
            names.push(server.name.clone());
            (players + entry.players.len(), names)
        })
    }

    fn run_stop(&mut self, plan: &StopPlan) {
        let minutes = if plan.countdown { plan.minutes } else { 0 };
        // Players see what the dialog showed. An empty reason would stand for the saved one.
        let reason = if plan.reason.trim().is_empty() { " " } else { &plan.reason };
        let after = match (plan.restart, plan.update) {
            (false, false) => After::Nothing,
            (false, true) => After::Update,
            (true, false) => After::Restart,
            (true, true) => After::UpdateRestart,
        };
        match plan.target {
            Some(index) => {
                if let Some(fix) = &plan.check {
                    let confirmation = crate::engine::CheckConfirmation::Restart { minutes, reason, after };
                    if let Err(error) = self.engine.apply_check_fix(fix, |_| true, confirmation) {
                        self.engine.toast(error);
                        return;
                    }
                } else {
                    self.engine.stop_by_user(index, minutes, reason, after);
                }
                if self.view == View::Server(index) {
                    self.page = Page::Console;
                    self.tab = 0;
                }
            }
            None => self.engine.stop_all(plan.cluster.as_deref(), minutes, reason, after),
        }
    }

    /// Removes a server from the app. Returns whether the question is settled.
    #[cfg(test)]
    pub(super) fn remove_profile(&mut self, index: usize) -> bool {
        self.remove_profile_confirmed(index, false)
    }

    pub(super) fn has_removal_drafts(&self, index: usize) -> bool {
        (self.settings.loaded_for == Some(index) && self.settings.drafts_unsaved())
            || self
                .engine
                .config()
                .servers
                .get(index)
                .is_some_and(|s| self.settings.has_offers(&s.endpoint))
    }

    pub(super) fn remove_profile_confirmed(&mut self, index: usize, discard_drafts: bool) -> bool {
        if !discard_drafts && self.has_removal_drafts(index) {
            return false;
        }
        // Settings on screen are saved by index, so they're written before the indexes shift. Edits the drive won't
        // take would be lost, so it waits, and the question stays to try again.
        if !self.flush_settings() && self.settings.unsaved() {
            self.engine
                .toast("Your settings changes couldn't be saved yet, so nothing was removed");
            return false;
        }
        // By id rather than by count, as an import running meanwhile can add a server.
        if !discard_drafts && self.has_removal_drafts(index) {
            return false;
        }
        let Some(endpoint) = self.engine.config().servers.get(index).map(|s| s.endpoint.clone()) else {
            return true;
        };
        let removed = if endpoint.is_empty() {
            self.engine.delete_server(index);
            if self.engine.config().servers.get(index).is_some_and(|s| s.endpoint.is_empty()) {
                return false;
            }
            index
        } else {
            match self.engine.remove_profile_by_endpoint(&endpoint) {
                Ok(removed) => removed,
                Err(why) => {
                    self.engine.toast_error(why);
                    return false;
                }
            }
        };
        self.profile_removed(removed, &endpoint);
        true
    }

    fn profile_removed(&mut self, index: usize, endpoint: &str) {
        self.settings.server_removed(index, endpoint);
        // These go by index, and the servers after this one have just moved up.
        self.text_drafts.retain(|key, _| !key.starts_with("map-mod-"));
        self.view = View::Home;
        self.current_server = None;
    }

    pub(super) fn removal_preparing(&self) -> bool {
        matches!(self.dialog, Some(Dialog::Remove { pending: Some(_), .. }))
    }

    fn install_removal_checkpoint(&self, server: &Server, discard_drafts: bool) -> Result<(), &'static str> {
        if self.close_confirmed {
            return Err("The app is closing; nothing was removed.");
        }
        if self.backups.restore_running() {
            return Err("Wait for the current restore to finish first.");
        }
        let config = self.engine.config();
        let index = index_of(&config.servers, &server.endpoint).ok_or("That server is gone. Nothing was removed.")?;
        if removal_locations(&config.servers[index]) != removal_locations(server) {
            return Err("The file locations changed. Cancel and reopen this question to check them.");
        }
        if self.engine.ini_write_in_progress() {
            return Err("Wait for the current settings write to finish, then try again.");
        }
        if self.settings.loaded_for == Some(index) {
            if !discard_drafts && (self.settings.drafts_unsaved() || self.settings.unsaved()) {
                return Err("There are unsaved changes for this server. Save them or confirm that you want to discard them.");
            }
        } else if self.settings.unsaved() {
            return Err("Save the other server's changes before removing this server.");
        }
        if !discard_drafts && self.settings.has_offers(&server.endpoint) {
            return Err("Review the unsaved changes for this server or confirm that you want to discard them.");
        }
        Ok(())
    }

    pub(super) fn finish_install_removal(
        &mut self,
        server: &Server,
        discard_drafts: bool,
        complete: impl FnOnce(&std::sync::Arc<crate::engine::Engine>) -> Result<usize, String>,
    ) -> Result<(), String> {
        self.install_removal_checkpoint(server, discard_drafts)?;
        let removed = complete(&self.engine)?;
        self.profile_removed(removed, &server.endpoint);
        Ok(())
    }

    /// Whether the settings files of `server` hold all that was typed for it, so they can be copied or replaced. Says
    /// so when edits stand in the way.
    fn ready_for_settings(&mut self, server: &CopyTarget) -> bool {
        if self.settings.loaded_endpoint.as_deref() != Some(server.endpoint.as_str()) {
            return true;
        }
        // Edits typed on its page would be saved over the copy a moment later.
        if !self.flush_settings() {
            self.engine.toast_only_with(
                crate::notices::Tone::Bad,
                format!(
                    "What you typed for {} couldn't be saved, so its settings weren't copied or replaced",
                    server.name
                ),
            );
            return false;
        }
        // Raw files or Game data text typed here and not saved would be left over the copy, and its Save refused.
        if self.settings.drafts_unsaved() {
            self.engine.toast(format!(
                "Save or discard your edits on the Raw files and Game data tabs of {} first",
                server.name
            ));
            return false;
        }
        true
    }

    fn copy_settings(&mut self, source: &Server, target: &Server) {
        let confirmed = CopyTarget::from(target);
        if !self.engine.has_folder(target) || !self.ready_for_settings(&source.into()) || !self.ready_for_settings(&confirmed) {
            return;
        }
        if let Err(why) = self.engine.copy_settings_between(&source.endpoint, confirmed) {
            if why == crate::engine::LIST_MOVED {
                self.engine.toast_error(why);
            }
        }
    }

    /// Searches in the background on the host, as a server can have hundreds of large backups.
    fn search_backups(&self, endpoint: &str, term: &str) -> Result<Searching, String> {
        self.engine.search_backups(endpoint, term)
    }

    fn request_dino_wipe(&self, index: usize, endpoint: &str) -> bool {
        match self.engine.clear_wild_dinos_as(index, endpoint) {
            Ok(()) => true,
            Err(why) => {
                self.engine.toast_only_with(crate::notices::Tone::Bad, why);
                false
            }
        }
    }

    /// A positional action must still refer to the same server(s) when confirmed.
    /// Cancel if a slot changed, since associated editor state may also be tied to it.
    fn dialog_servers_match(&mut self, dialog: &Dialog) -> bool {
        let slots = match dialog {
            Dialog::ConfirmClose => return true, // preserve the question underneath
            Dialog::CopySettings { from, to } => [Some(*from), Some(*to)],
            Dialog::Stop(plan) => [plan.target, None],
            Dialog::Kill(index)
            | Dialog::Wipe(index)
            | Dialog::ClearDownloads(index)
            | Dialog::ResetEvents(index)
            | Dialog::CleanMods(index)
            | Dialog::RemoveMods(index)
            | Dialog::StartWipes { index, .. }
            | Dialog::ConfirmBan { index, .. }
            | Dialog::ConfirmUnban { index, .. }
            | Dialog::ConfirmPreset { index, .. }
            | Dialog::Rollback { index, .. }
            | Dialog::Stagger { index, .. }
            | Dialog::MoveFolder { index, .. }
            | Dialog::CopyServer { index, .. }
            | Dialog::RemoveMod { index, .. }
            | Dialog::ResetPage { index, .. }
            | Dialog::MessagePlayer { index, .. }
            | Dialog::Monitor { index, .. }
            | Dialog::ImportAdmins { index, .. }
            | Dialog::ConfirmAdmin { index, .. } => [Some(*index), None],
            _ => [None, None],
        };
        let indices = slots.into_iter().flatten();
        if self.dialog_servers.iter().map(|(index, _)| *index).ne(indices.clone()) {
            self.dialog_servers.clear();
            let config = self.engine.config();
            for index in indices {
                let Some(server) = config.servers.get(index) else { return false };
                self.dialog_servers.push((index, server.endpoint.clone()));
            }
            return true;
        }
        if self.dialog_servers.is_empty() {
            return true;
        }
        let config = self.engine.config();
        self.dialog_servers
            .iter()
            .all(|(index, endpoint)| config.servers.get(*index).is_some_and(|server| server.endpoint == *endpoint))
    }

    pub(super) fn show_dialog(&mut self, ctx: &egui::Context) {
        if self.dialog.is_none() {
            self.dialog = crate::engine::lock(&self.engine.no_rcon).take().map(Dialog::NoRcon);
        }
        if self.dialog.is_none() {
            // One a frame, and the next once this one's question is answered.
            let answered = {
                let mut answers = crate::engine::lock(&self.engine.update_all_ask);
                (!answers.is_empty()).then(|| answers.remove(0))
            };
            if let Some((cluster, at)) = answered {
                ctx.request_repaint();
                if at.elapsed() < UPDATE_ALL_WAIT {
                    self.ask_update_all(cluster.as_deref());
                } else {
                    let what = cluster.map_or("Update all".to_string(), |cluster| format!("Updating cluster {cluster}"));
                    self.engine.toast_only_with(
                        crate::notices::Tone::Info,
                        format!("{what} was not started, as it waited more than a minute after Steam's answer. Press it again."),
                    );
                }
            }
        }
        self.dialog_up = self.dialog.is_some();
        let Some(mut dialog) = self.dialog.take() else {
            self.dialog_kind = None;
            self.dialog_servers.clear();
            self.copy_targets = None;
            self.copy_source = None;
            // The next one is a new one, with boxes of its own.
            self.dialog_serial += 1;
            return;
        };
        // Snapshot target and source endpoints when CopyToAll / CopyList opens so server reordering
        // or removal while the pop-up is open never copies into the wrong server.
        match &mut dialog {
            Dialog::CopyToAll { index, targets, .. }
            | Dialog::CopyList { index, targets, .. }
            | Dialog::CopyGameSettings { index, targets } => {
                let config = self.engine.config();
                if self.copy_targets.is_none() {
                    self.copy_source = config.servers.get(*index).map(|s| s.endpoint.clone());
                    self.copy_targets = Some(
                        targets
                            .iter()
                            .filter_map(|(i, _, _)| config.servers.get(*i).map(|s| (*i, s.endpoint.clone())))
                            .collect(),
                    );
                }
                let Some(at) = self.copy_source.as_deref().and_then(|ep| index_of(&config.servers, ep)) else {
                    drop(config);
                    self.copy_targets = None;
                    self.copy_source = None;
                    self.engine
                        .toast_only_with(crate::notices::Tone::Bad, "That server is gone. Nothing was changed.");
                    return;
                };
                *index = at;
            }
            Dialog::ConfirmClose if self.under_close.is_some() => {}
            _ => {
                self.copy_targets = None;
                self.copy_source = None;
            }
        }
        if !self.dialog_servers_match(&dialog) {
            self.dialog_servers.clear();
            self.engine.toast_only_with(
                crate::notices::Tone::Bad,
                "Action cancelled because the server list changed. Choose the server again.",
            );
            return;
        }
        // The questions that carry a permanent ID follow their original server if the list moves.
        let target = match &mut dialog {
            Dialog::ImportIni { index, endpoint, .. }
            | Dialog::ImportMods { index, endpoint, .. }
            | Dialog::CopyMods { index, endpoint, .. }
            | Dialog::ResetMods { index, endpoint }
            | Dialog::Restore { index, endpoint, .. }
            | Dialog::UndoRestore { index, endpoint }
            | Dialog::ConfirmDinoWipe { index, endpoint }
            | Dialog::FindPlayer { index, endpoint, .. }
            | Dialog::ModWarning { index, endpoint, .. } => Some((index, endpoint.as_str())),
            Dialog::Remove { index, server, .. } | Dialog::RemoveApi(index, server) => Some((index, server.endpoint.as_str())),
            _ => None,
        };
        if let Some((index, endpoint)) = target {
            let found = index_of(&self.engine.config().servers, endpoint);
            match found {
                Some(at) => *index = at,
                None => {
                    self.engine
                        .toast_only_with(crate::notices::Tone::Bad, "That server is gone. Nothing was changed.");
                    return;
                }
            }
        }
        // Its confirm runs here, after the page's frame, so the page's lock alone wouldn't stop it.
        if dialog.changes_settings_of().is_some_and(|index| self.settings_locked(index)) {
            self.engine
                .toast("Settings are locked while the server runs. Unlock them to change this");
            return;
        }
        // A confirmation can remove rows, so finish drafts before their positions change.
        self.finish_name_edits(None, false);
        let room = (ctx.content_rect().height() - 110.0).max(160.0);
        let mut close = false;
        // One question that took the place of another starts with its own Cancel: what had the keyboard before may
        // share its place, and so its id, with this one's main button.
        let kind = std::mem::discriminant(&dialog);
        if self.dialog_kind.replace(kind) != Some(kind) {
            // Read first, as these take the same lock.
            let (pass, focused) = (ctx.cumulative_pass_nr(), ctx.memory(|m| m.focused()));
            ctx.data_mut(|d| d.insert_temp(opened_id(egui::Id::unique("dialog")), pass));
            if let Some(focused) = focused {
                ctx.memory_mut(|m| m.surrender_focus(focused));
            }
        }
        let mut dismiss = false;
        let key = ("dialog", kind, self.dialog_serial);
        modal(ctx, "dialog", |ui| {
            ui.push_id(key, |ui| {
                let can_dismiss = !matches!(
                    dialog,
                    Dialog::Recovery { asking: None, .. } | Dialog::Recovery { cleaning: Some(_), .. }
                );
                // The restore choices sit two to a row, which needs more room than a question does.
                let width: f32 = if matches!(dialog, Dialog::Restore { .. } | Dialog::ImportIni { .. }) {
                    600.0
                } else if matches!(dialog, Dialog::ModWarning { .. }) {
                    520.0
                } else if matches!(dialog, Dialog::CopyMods { .. }) {
                    480.0
                } else {
                    430.0
                };
                // Keep the close target in a fixed top header row so the body, scrollbar and footer span the full symmetrical modal width.
                let body = width.min(ctx.content_rect().width() - 80.0).max(320.0);
                ui.set_width(body);
                let room = if can_dismiss {
                    let dismissed = ui
                        .allocate_ui_with_layout(
                            egui::vec2(body, BUTTON_HEIGHT),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| ui.push_id("dialog-close", |ui| close_button(ui).clicked()).inner,
                        )
                        .inner;
                    // Cancel before polling any ready plan or handling a simultaneous confirmation.
                    if dismissed || self.escape(ctx) {
                        if let Dialog::Recovery { asking, .. } = &mut dialog {
                            // Only back out of the question. Startup still requires readable settings.
                            *asking = None;
                            ctx.request_repaint();
                        } else {
                            dismiss = true;
                        }
                        return;
                    }
                    (room - BUTTON_HEIGHT - ui.spacing().item_spacing.y).max(140.0)
                } else {
                    room
                };
                // A centred pop-up only gets half the window unless told otherwise, which hid its buttons.
                egui::ScrollArea::vertical()
                    .max_width(body)
                    .max_height(room)
                    .min_scrolled_height(room)
                    .show(ui, |ui| match &mut dialog {
                        Dialog::Stop(plan) => close = self.stop_dialog(ui, room, plan),
                        Dialog::UpdateAll {
                            cluster,
                            running,
                            one_first,
                        } => close = self.update_all_dialog(ui, cluster, running, one_first),
                        Dialog::Bulk { kind, cluster } => close |= self.bulk_dialog(ui, kind, cluster.as_deref()),
                        Dialog::Notice(..) => close = self.notice_dialog(ui, &mut dialog),
                        Dialog::ImportIni {
                            index,
                            file,
                            text,
                            review,
                            approvals,
                            ..
                        } => close = self.import_ini_dialog(ui, *index, file, text, review, approvals),
                        Dialog::StartWipes { index, first } => close = self.start_wipes_dialog(ui, index, first),
                        Dialog::ConfirmBan { index, id, name } => close = self.confirm_ban_dialog(ui, index, id, name),
                        Dialog::ConfirmPreset { index, which, review } => close = self.confirm_preset_dialog(ui, index, which, review),
                        Dialog::SwitchAll { switch, cluster } => close |= self.switch_all_dialog(ui, *switch, cluster.as_deref()),
                        Dialog::ResetEvents(index) => close = self.reset_events_dialog(ui, index),
                        Dialog::ClearDownloads(index) => close = self.clear_downloads_dialog(ui, index),
                        Dialog::Rollback {
                            index,
                            manifest,
                            stop_auto,
                        } => close = self.rollback_dialog(ui, index, manifest, stop_auto),
                        Dialog::ConfirmUnban { index, id, name } => close = self.confirm_unban_dialog(ui, index, id, name),
                        Dialog::RemoveProfile { server, id } => close = self.remove_profile_dialog(ui, server, id),
                        Dialog::RemoveShared { id } => close = self.remove_shared_dialog(ui, id),
                        Dialog::ConfirmClose => close = self.confirm_close_dialog(ui, ctx),
                        Dialog::UnsavedRaw { endpoint, destination } => close = self.unsaved_raw_dialog(ui, endpoint, *destination),
                        Dialog::DeleteCache => close = self.delete_cache_dialog(ui),
                        Dialog::RemoveHook(at) => close = self.remove_hook_dialog(ui, at),
                        Dialog::CleanMods(index) => close = self.clean_mods_dialog(ui, index),
                        Dialog::UndoRestore { .. } => close = self.undo_restore_dialog(ui, &mut dialog),
                        Dialog::KeepWorld { endpoint, check, lost } => close = self.keep_world_dialog(ui, endpoint, check, lost),
                        Dialog::Stagger { index, cluster_only } => close = self.stagger_dialog(ui, index, cluster_only),
                        Dialog::ConfirmDinoWipe { index, endpoint } => close = self.confirm_dino_wipe_dialog(ui, index, endpoint),
                        Dialog::NoRcon(run) => close = self.no_rcon_dialog(ui, run),
                        Dialog::Kill(index) => close = self.kill_dialog(ui, index),
                        Dialog::KillCluster(cluster) => close = self.kill_cluster_dialog(ui, cluster),
                        Dialog::ResetPage { index, group } => close = self.reset_page_dialog(ui, index, group),
                        Dialog::KillAll => close = self.kill_all_dialog(ui),
                        Dialog::MoveFolder { index, target, asked } => close = self.move_folder_dialog(ui, ctx, index, target, asked),
                        Dialog::CopyServer { .. } => close = self.copy_server_dialog(ui, ctx, &mut dialog),
                        Dialog::RemoveApi(..) => close = self.remove_api_dialog(ui, &mut dialog),
                        Dialog::Wipe(index) => close = self.wipe_dialog(ui, index),
                        Dialog::Remove { .. } => close = self.remove_dialog(ui, ctx, &mut dialog),
                        Dialog::ResetMods { index, endpoint } => close = self.reset_mods_dialog(ui, index, endpoint),
                        Dialog::MessagePlayer { index, id, name, text } => close = self.message_player_dialog(ui, index, id, name, text),
                        Dialog::ImportMods { .. } => close = self.import_mods_dialog(ui, &mut dialog),
                        Dialog::CopyList {
                            index,
                            what,
                            path,
                            targets,
                        } => close = self.copy_list_dialog(ui, index, what, path, targets),
                        Dialog::RemoveMod { index, id, name } => close = self.remove_mod_dialog(ui, index, id, name),
                        Dialog::RemoveMods(index) => close = self.remove_mods_dialog(ui, index),
                        Dialog::ImportFiles { .. } => close = self.import_files_dialog(ui, &mut dialog),
                        Dialog::ImportAdmins { index, import } => close = self.import_admins_dialog(ui, index, import),
                        Dialog::ConfirmAdmin { index, id, name, admin } => close = self.confirm_admin_dialog(ui, index, id, name, admin),
                        Dialog::Monitor { index, players } => close = self.monitor_dialog(ui, index, players),
                        Dialog::CopyToAll {
                            index,
                            what,
                            copy,
                            targets,
                            link,
                        } => close = self.copy_to_all_dialog(ui, index, what, copy, targets, link),
                        Dialog::CopySettings { from, to } => close = self.copy_settings_dialog(ui, from, to),
                        Dialog::CopyGameSettings { index, targets } => close = self.copy_game_settings_dialog(ui, index, targets),
                        Dialog::CopyMods { .. } => close = self.copy_mods_dialog(ui, &mut dialog),
                        Dialog::Restore { .. } => close = self.restore_dialog(ui, ctx, room, &mut dialog),
                        Dialog::FindPlayer { .. } => close = self.find_player_dialog(ui, ctx, room, &mut dialog),
                        Dialog::SettingsHistory { items, picked, pending } => {
                            close = self.settings_history_dialog(ui, ctx, room, items, picked, pending)
                        }
                        Dialog::ModWarning { .. } => close = self.mod_warning_dialog(ui, ctx, &mut dialog),
                        Dialog::Recovery { .. } => self.recovery_dialog(ui, ctx, room, &mut dialog),
                    });
            })
        });
        if dismiss {
            close = true;
            // The close was called off, so the restart as administrator or the settings restore that waited on it is too.
            if matches!(dialog, Dialog::ConfirmClose) {
                self.stop_waiting_to_close(ctx);
                self.cancel_restart();
            }
        }
        if close {
            self.dialog_serial += 1;
            if matches!(dialog, Dialog::ConfirmClose) && self.dialog.is_none() && self.under_close.is_some() {
                self.dialog = self.under_close.take().map(|open| *open);
            } else {
                self.dialog_servers.clear();
                self.copy_targets = None;
                self.copy_source = None;
            }
        } else {
            self.dialog = Some(dialog);
        }
    }

    fn stop_dialog(&mut self, ui: &mut egui::Ui, room: f32, plan: &mut StopPlan) -> bool {
        if let Some(endpoint) = plan.check.as_ref().and_then(crate::checks::Fix::endpoint) {
            match self.engine.check_target(endpoint) {
                Ok(index) => plan.target = Some(index),
                Err(error) => {
                    self.engine.toast(error);
                    return true;
                }
            }
        }
        let mut close = false;
        if !plan.loaded {
            self.load_stop_choices(plan);
        }
        let verb = match (plan.restart, plan.update) {
            (true, true) => "Update and restart",
            (true, false) => "Restart",
            (false, _) => "Stop",
        };
        let everyone = plan
            .cluster
            .as_ref()
            .map_or(format!("{verb} all servers"), |c| format!("{verb} cluster {c}"));
        let title = plan.target.map_or(everyone, |i| format!("{verb} {}", name(&self.engine, i)));
        // Looked at in place, as copying a whole server on every frame is needless.
        let keep_running = plan.target.and_then(|i| {
            let config = self.engine.config();
            config
                .servers
                .get(i)
                .filter(|s| s.auto_start)
                .map(|_| config.auto_start_pause_minutes)
        });
        dialog_title(ui, if plan.edit_only { "Stop options".to_string() } else { title });
        if !plan.edit_only {
            let (players, names) = self.stop_reach(plan);
            let text = format!(
                "{} online on {}: {}",
                plural(players, "player"),
                plural(names.len(), "running server"),
                if names.is_empty() { "none".to_string() } else { names.join(", ") }
            );
            ui.label(RichText::new(text).color(if players > 0 && !plan.countdown { WARN } else { MUTED }));
        }
        let before_plugins = plan.restart
            && plan.update
            && plan.target.is_some_and(|i| {
                let config = self.engine.config();
                let live = self.engine.live();
                let wait = live.get(i).and_then(|entry| entry.api_wait.as_ref());
                config
                    .servers
                    .get(i)
                    .zip(wait)
                    .is_some_and(|(s, wait)| wait.holds(s, std::time::Instant::now()))
            });
        if before_plugins || matches!(plan.check, Some(crate::checks::Fix::UpdateAnyway(_))) {
            ui.label(RichText::new(crate::checks::PLUGINS_MAY_NOT_LOAD).color(WARN));
        }
        if !plan.edit_only && plan.restart {
            if let Some(index) = plan.target {
                if let Some(hold) = &plan.mod_hold {
                    banner(ui, BAD, hold, None);
                    ui.label(
                        RichText::new(
                            "This server will stay running until active mods are restored, or until you stop it first and review a single start.",
                        )
                        .color(MUTED),
                    );
                } else if !plan.mod_findings.is_empty() {
                    banner(ui, WARN, "Mod warnings for the next launch:", None);
                    for finding in plan.mod_findings.iter().take(4) {
                        let (tag, colour) = if finding.severity == "problem" {
                            ("Hold", BAD)
                        } else {
                            ("Warning", WARN)
                        };
                        ui.horizontal_wrapped(|ui| {
                            pill(ui, tag, colour);
                            ui.label(&finding.message);
                        });
                    }
                    if plan.mod_findings.len() > 4 {
                        ui.label(
                            RichText::new(format!("and {} more mod warnings", plan.mod_findings.len() - 4))
                                .small()
                                .color(MUTED),
                        );
                    }
                }
                if let Some(notice) = &plan.mod_notice {
                    banner(ui, BAD, notice, None);
                }
                if plan.mod_hold.is_some() || !plan.mod_findings.is_empty() {
                    if ui.button("Review mods").clicked() {
                        self.open_server_at(index, Some((Page::Mods, 0)));
                        return true;
                    }
                    ui.add_space(4.0);
                }
            }
        }
        // The choices scroll on their own, so the buttons stay in view in a small window, however much is said above.
        let above = ui.cursor().top() - ui.min_rect().top();
        let below = 6.0 + BUTTON_HEIGHT + 2.0 * ui.spacing().item_spacing.y;
        egui::ScrollArea::vertical()
            .id_salt("stop-body")
            .max_height((room - above - below).max(64.0))
            .auto_shrink([false, true])
            .show(ui, |ui| stop_body(ui, plan, keep_running));
        ui.add_space(6.0);
        let held = !plan.edit_only && plan.restart && plan.mod_hold.is_some();
        actions(ui, |ui| {
            let action = if plan.edit_only { "Save" } else { verb };
            let go = ui
                .add_enabled(!held, styled(action, Look::Primary))
                .on_disabled_hover_text("Restore active mods or stop the server first to review a single start");
            if go.clicked() {
                let mut blocked = false;
                if !plan.edit_only && plan.restart {
                    if let Some(index) = plan.target {
                        if let Some(server) = self.engine.server(index) {
                            let current_hold = self.engine.mod_start_hold(&server);
                            let current_findings = self.engine.mod_launch_warnings(&server);
                            let current_revision = self.engine.mod_review_revision(&server);
                            if current_hold.is_some() {
                                plan.mod_hold = current_hold;
                                plan.mod_findings = current_findings;
                                plan.mod_revision = current_revision;
                                plan.mod_notice =
                                    Some("Restart held: restore active mods or stop the server first to review a single start.".into());
                                blocked = true;
                            } else if !current_findings.is_empty()
                                && (current_findings != plan.mod_findings || current_revision != plan.mod_revision)
                            {
                                plan.mod_findings = current_findings;
                                plan.mod_revision = current_revision;
                                plan.mod_notice =
                                    Some("Mod warnings changed while this window was open. Review them before restarting.".into());
                                blocked = true;
                            }
                        }
                    }
                }
                if !blocked {
                    close = true;
                    self.save_stop_choices(plan);
                    if !plan.edit_only {
                        self.run_stop(plan);
                    }
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn update_all_dialog(&mut self, ui: &mut egui::Ui, cluster: &Option<String>, running: &usize, one_first: &mut Option<bool>) -> bool {
        let mut close = false;
        dialog_title(ui, "Update all servers?");
        let minutes = self.engine.restart_countdown();
        let warning = match minutes {
            0 => "They stop without a countdown".to_owned(),
            1 => "They warn players for 1 minute, then stop".to_owned(),
            _ => format!("They warn players for {minutes} minutes, then stop"),
        };
        ui.label(format!("Servers to restart: {running}. {warning}, update and start again."));
        if let Some(estimate) = self.engine.config().rolling_warning(*running, minutes) {
            ui.label(estimate);
        }
        let limit = self.engine.config().update_parallelism();
        if limit > 1 {
            ui.label(format!(
                "Up to {limit} installations can count down at the same time when this PC has room. The next ones can follow while those load."
            ));
            if self.engine.config().skip_countdown_if_empty {
                ui.label("If nobody is online on any map, all of them can be offline together for a while.");
            }
        } else {
            ui.label("Update all waits for each installation to restart before moving on.");
        }
        if let Some(on) = one_first {
            one_first_tick(ui, on);
        }
        ui.label("Installations with nobody online go first. Servers that share an installation restart together. Stopped servers stay stopped. Servers that are up to date are skipped.");
        actions(ui, |ui| {
            if danger(ui, "Update all").clicked() {
                self.engine.update_all_as(cluster.as_deref(), one_first.unwrap_or(true));
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn notice_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::Notice(text) = dialog else { return false };
        dialog_title(ui, "Please read this");
        ui.label(text.as_str());
        primary(ui, "OK").clicked()
    }

    fn import_ini_dialog(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        file: &'static str,
        text: &mut String,
        review: &super::game_settings::IniReview,
        approvals: &mut [bool; 2],
    ) -> bool {
        dialog_title(ui, format!("Replace {file} on {}?", name(&self.engine, index)));
        let unit = if review.lines == 1 { "setting line" } else { "setting lines" };
        ui.label(format!(
            "{} {unit} found. This replaces the file and its queued edits. Settings missing from the file may return to their defaults.",
            review.lines
        ));
        if !review.fields.is_empty() {
            ui.label("This server keeps its own profile. To use different passwords or ports, change the profile before importing.");
            egui::Grid::new("ini-review")
                .num_columns(3)
                .striped(true)
                .max_col_width((ui.available_width() / 3.0 - 12.0).max(85.0))
                .show(ui, |ui| {
                    ui.strong("Setting");
                    ui.strong("Selected file");
                    ui.strong("At startup");
                    ui.end_row();
                    for (label, source, effective) in &review.fields {
                        ui.label(*label);
                        ui.label(source.as_str());
                        ui.label(effective.as_str());
                        ui.end_row();
                    }
                });
        }
        if review.opens {
            tick(
                ui,
                &mut approvals[0],
                RichText::new("Allow players to join without the file’s password").color(WARN),
            );
        }
        if review.enables_rcon {
            tick(
                ui,
                &mut approvals[1],
                RichText::new("Keep remote console access (RCON) enabled").color(WARN),
            );
        }
        if self.settings.raw_unsaved() {
            ui.label(RichText::new("Your unsaved edits on the Raw files tab will be lost.").color(WARN));
        }
        confirm(
            ui,
            |ui| ui.add_enabled_ui(review.approved(*approvals), |ui| danger(ui, "Replace it")).inner,
            || {
                self.replace_reviewed(index, file, std::mem::take(text), review, *approvals);
            },
        )
    }

    fn start_wipes_dialog(&mut self, ui: &mut egui::Ui, index: &usize, first: &mut Option<(u32, u32)>) -> bool {
        let mut close = false;
        let view = self.view_of(*index);
        let now = chrono::Local::now();
        let usual = view
            .as_ref()
            .map(|s| schedule::next_wipe(now.date_naive(), s.wipe_day, s.wipe_frequency, s.wipe_weeks));
        let server = name(&self.engine, *index);
        dialog_title(ui, format!("Start wiping {server}?"));
        if let Some(usual) = usual {
            ui.horizontal(|ui| {
                ui.label("First wipe on");
                let usual = (chrono::Datelike::month(&usual), chrono::Datelike::day(&usual));
                let mut picked = first.unwrap_or(usual);
                if super::schedule::date_picker(ui, ("first-wipe", *index), &mut picked) {
                    *first = (picked != usual).then_some(picked);
                }
            });
        }
        let date = first.map_or(usual, |picked| super::schedule::coming_date(now.date_naive(), picked));
        let problem = match (&view, date, self.update_countdown_settings()) {
            (Some(view), Some(date), Some((countdown, _))) => super::schedule::wipe_date_problem(view, date, now, countdown),
            (_, _, None) => Some("The host countdown is unavailable to check this wipe date".into()),
            _ => Some("That date doesn't exist".into()),
        };
        if let Some(problem) = &problem {
            ui.label(RichText::new(format!("{problem}.")).color(BAD));
        } else if let Some(date) = date {
            ui.label(format!(
                "The world of {server} is first wiped on {}, then it repeats. A backup is made before each wipe.",
                date_text(date)
            ));
        }
        let days = view.as_ref().map_or(0, |s| schedule::wipe_day_bit(s.wipe_day)) | date.map_or(0, super::schedule::day_bit);
        let added = view.as_ref().map_or(0, |s| days & !s.restart_days);
        if problem.is_none() && added != 0 {
            ui.colored_label(
                WARN,
                format!("This also enables restarts on {}.", super::schedule::days_text(added)),
            );
        }
        let endpoint = view.as_ref().map(|s| s.endpoint.clone());
        if view.is_some_and(|s| !s.restart_enabled) {
            ui.label(RichText::new("Automatic restarts are off, and it wipes only once they are on.").color(WARN));
        }
        actions(ui, |ui| {
            if danger_twice(
                ui,
                ("start-wipes", &endpoint, date, days, added),
                problem.is_none(),
                "Start wiping",
                &format!("Wipe {}", button_name(&server)),
                problem.as_deref().unwrap_or_default(),
            ) {
                if let Some(date) = date {
                    self.edit(*index, |s| {
                        if Some(&s.endpoint) != endpoint.as_ref() {
                            return false;
                        }
                        s.next_wipe = Some(date.format("%Y-%m-%d").to_string());
                        // A wipe needs a restart that day, and those after it on the wipe day.
                        s.restart_days |= days;
                        true
                    });
                }
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn ban_list_ready(&self, ui: &mut egui::Ui, index: usize) -> bool {
        if self.on_client() || self.engine.config().servers.get(index).is_some_and(|s| !s.folder.trim().is_empty()) {
            return true;
        }
        ui.colored_label(
            WARN,
            format!(
                "Choose an install folder on Overview before changing the ban list for {}.",
                name(&self.engine, index)
            ),
        );
        false
    }

    fn confirm_ban_dialog(&mut self, ui: &mut egui::Ui, index: &usize, id: &str, name: &str) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Ban {name}?"));
        let ready = self.ban_list_ready(ui, *index);
        if ready {
            ui.label(format!(
                "They can't join {} again until you unban them on the Banned tab.",
                self::name(&self.engine, *index)
            ));
        }
        actions(ui, |ui| {
            if danger_if(ui, ready, "Ban").clicked() {
                self.ban_player(*index, id);
                close = true;
            }
            close |= self.ban_everywhere(ui, *index, id, name, true);
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn confirm_preset_dialog(
        &mut self,
        ui: &mut egui::Ui,
        index: &usize,
        which: &usize,
        review: &mut super::game_settings::PresetReview,
    ) -> bool {
        dialog_title(
            ui,
            format!(
                "Use {} rates on {}?",
                super::game_settings::preset_name(*which),
                name(&self.engine, *index)
            ),
        );
        ui.label(RichText::new(super::game_settings::preset_help(*which)).color(MUTED));
        review.show(ui);
        confirm(
            ui,
            |ui| ui.add_enabled(!review.empty(), styled("Use these rates", Look::Primary)),
            || {
                self.apply_reviewed_preset(*index, *which, review);
            },
        )
    }

    fn reset_events_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Reset the yearly events on {}?", name(&self.engine, *index)));
        ui.label(format!(
            "Every event goes back to its {} dates, and any live settings profile linked to one is unlinked.",
            crate::events::DATES_YEAR
        ));
        confirm(
            ui,
            |ui| danger(ui, "Reset them"),
            || {
                self.edit(*index, |s| {
                    s.events = crate::events::defaults();
                    true
                });
            },
        )
    }

    fn clear_downloads_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Clear stuck downloads of {}?", name(&self.engine, *index)));
        ui.label("This deletes Steam's own data for this server, including any unfinished download. The game and your saves stay. The next update checks every file, which takes a while.");
        confirm(
            ui,
            |ui| danger(ui, "Clear them"),
            || {
                let folder = self.engine.server(*index).map(|s| s.folder).unwrap_or_default();
                self.engine.run_busy(*index, "Clearing downloads", move |_| {
                    crate::steam::delete_temp_files(folder.as_ref())
                        .map(|()| "Steam download files cleared".to_string())
                        .map_err(|e| e.to_string())
                });
            },
        )
    }

    fn rollback_dialog(&mut self, ui: &mut egui::Ui, index: &usize, manifest: &mut String, stop_auto: &mut bool) -> bool {
        dialog_title(ui, format!("Roll back {} to an older version?", name(&self.engine, *index)));
        ui.label("This downloads an older build of the game from Steam and puts it over this server's files. Worlds and settings stay, and a backup is made first.");
        let current = self
            .engine
            .config()
            .servers
            .get(*index)
            .map(|s| s.rollback_manifest.clone())
            .unwrap_or_default();
        if !current.is_empty() {
            ui.label(format!("It is now on manifest {current}."));
        }
        ui.hyperlink_to("Find manifest ids on SteamDB", crate::steam::MANIFEST_LIST_URL);
        ui.add(
            egui::TextEdit::singleline(manifest)
                .hint_text("Manifest id, digits only")
                .desired_width(f32::INFINITY),
        );
        let id = manifest.trim().to_string();
        let valid = crate::steam::valid_manifest(&id);
        if !id.is_empty() && !valid {
            ui.label(RichText::new("A manifest id is a number with no spaces or letters.").color(WARN));
        }
        ui.add_space(4.0);
        banner(
            ui,
            WARN,
            "Automatic game updates would undo a rollback, as would Check files.",
            None,
        );
        // The rollback replaces the install's files, so every server that runs from it keeps the older build.
        tick(
            ui,
            stop_auto,
            "Turn off automatic game updates for this server and any others on the same install",
        );
        ui.add_space(4.0);
        confirm(
            ui,
            |ui| danger_if(ui, valid, "Roll back").on_disabled_hover_text("Enter a valid manifest id first"),
            || {
                self.engine.rollback(*index, id, *stop_auto);
            },
        )
    }

    fn confirm_unban_dialog(&mut self, ui: &mut egui::Ui, index: &usize, id: &str, name: &str) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Unban {name}?"));
        let ready = self.ban_list_ready(ui, *index);
        if ready {
            ui.label(format!("They can join {} again.", self::name(&self.engine, *index)));
        }
        actions(ui, |ui| {
            if ui.add_enabled(ready, styled("Unban", Look::Primary)).clicked() {
                self.unban_player(*index, id);
                close = true;
            }
            close |= self.ban_everywhere(ui, *index, id, name, false);
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn remove_profile_dialog(&mut self, ui: &mut egui::Ui, server: &str, id: &str) -> bool {
        let mut close = false;
        let shown = self
            .engine
            .config()
            .servers
            .iter()
            .find(|s| s.endpoint == *server)
            .and_then(|s| s.dynamic_profiles.iter().find(|p| p.id == *id))
            .map(|p| p.name.clone());
        let available = shown.is_some();
        let shown = shown.unwrap_or_else(|| "this profile".into());
        dialog_title(ui, format!("Remove {shown}?"));
        ui.label("Its settings are deleted, and any event or override using it stops using it.");
        actions(ui, |ui| {
            if available && danger(ui, "Remove").clicked() {
                let removed = self
                    .engine
                    .config()
                    .servers
                    .iter_mut()
                    .find(|s| s.endpoint == *server)
                    .is_some_and(|s| {
                        let Some(position) = s.dynamic_profiles.iter().position(|p| p.id == *id) else {
                            return false;
                        };
                        s.dynamic_profiles.remove(position);
                        s.forget_profile(id);
                        true
                    });
                if removed {
                    self.live_status = None;
                    self.live_preview = None;
                    self.live_usual = None;
                    self.live_overlaps.clear();
                    self.touched();
                }
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn remove_shared_dialog(&mut self, ui: &mut egui::Ui, id: &str) -> bool {
        let (name, used) = {
            let config = self.engine.config();
            (
                config
                    .shared_profiles
                    .iter()
                    .find(|p| p.id == *id)
                    .map(|p| p.name.clone())
                    .unwrap_or_default(),
                config.shared_uses(id),
            )
        };
        dialog_title(ui, format!("Remove {name}?"));
        if used.is_empty() {
            ui.label("No server uses it.");
        } else {
            ui.label("These keep their rates as their own, and stop following it:");
            for line in &used {
                ui.label(RichText::new(line).color(MUTED));
            }
        }
        confirm(
            ui,
            |ui| danger(ui, "Remove"),
            || {
                self.engine.config().remove_shared(id);
                self.live_status = None;
                self.live_preview = None;
                self.live_usual = None;
                self.live_overlaps.clear();
                self.touched();
            },
        )
    }

    pub(crate) fn background_command(&self) -> egui::ViewportCommand {
        // Automation requests an invisible window and deliberately never registers a tray icon.
        crate::desktop::background_command(crate::roots::test_run() || self.tray.as_ref().is_some_and(crate::desktop::Tray::can_hide))
    }

    fn confirm_close_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> bool {
        let mut close = false;
        dialog_title(ui, "Close Ark Server Hub?");
        let transfers = self.engine.offsite.status();
        if !transfers.checking && (transfers.active.is_some() || transfers.pending > 0) {
            ui.label("Queued remote copies stay on this machine. An unfinished upload restarts from the beginning when the Hub reopens.");
        }
        if self.plugins.unsaved() {
            ui.colored_label(
                WARN,
                "Closing can discard unsaved plugin settings or interrupt a plugin change. Check Server plugins before closing.",
            );
        }
        if let Some(warning) = self.update_lost_on_close() {
            ui.label(RichText::new(warning).color(WARN));
        }
        ui.label("Something is still running, or settings edits haven't been saved and are lost if you close. Schedules, crash recovery, alerts and the Discord bot stop while the app is closed, and any install or countdown in progress is lost.");
        let unsaved: Vec<String> = self
            .engine
            .config()
            .servers
            .iter()
            .filter(|s| self.settings.has_offers(&s.endpoint))
            .map(|s| s.name.clone())
            .collect();
        if !unsaved.is_empty() {
            ui.label(RichText::new(format!("Open Game settings to review unsaved changes for {}.", unsaved.join(", "))).color(WARN));
        }
        let names: Vec<String> = self.engine.active_servers().into_iter().map(|(_, name)| name).collect();
        let stops = if names.is_empty() {
            "each running server".to_string()
        } else {
            names.join(", ")
        };
        ui.label(RichText::new(format!("Stop servers and close stops {stops} the usual way, with the countdown from Stop options, including servers left out of multi-server commands. Close anyway leaves running servers running. Run in the background keeps everything going. Use the notification icon to reopen the window. If the icon is unavailable, the window minimizes to the taskbar.")).color(MUTED));
        let file_work = self.file_work_running();
        if file_work {
            ui.label(RichText::new("A backup, restore or other file task is still in progress. Stop servers and close waits for it, and so does the first button below. Close anyway does not.").color(WARN));
        }
        ui.add_space(4.0);
        // It stops nothing, so with servers up the label says they are left running.
        let wait_label = if names.is_empty() {
            "Wait for file tasks, then close"
        } else {
            "Wait for file tasks, then close (servers keep running)"
        };
        if file_work && button_row(ui, &[(wait_label, Look::Primary)])[0].clicked() {
            self.close_when_backed_up(ctx);
            close = true;
        }
        let choices = button_row(ui, &[("Keep it open", Look::Plain), ("Stop servers and close", Look::Primary)]);
        let leave = button_row(ui, &[("Close anyway", Look::Danger), ("Run in the background", Look::Plain)]);
        if leave[1].clicked() {
            ctx.send_viewport_cmd(self.background_command());
            self.cancel_restart();
            close = true;
        }
        if choices[1].clicked() {
            self.stop_servers_and_close(ctx);
            close = true;
        }
        if leave[0].clicked() {
            self.close_confirmed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            close = true;
        }
        if choices[0].clicked() {
            // Servers that were told to stop keep stopping, but the app stays.
            self.stop_waiting_to_close(ctx);
            self.cancel_restart();
            close = true;
        }
        close
    }

    fn unsaved_raw_dialog(&mut self, ui: &mut egui::Ui, endpoint: &str, destination: Option<(Page, usize)>) -> bool {
        let mut close = false;
        dialog_title(ui, "Discard your unsaved edits?");
        ui.label("The Raw files or Game data tab has changes that haven't been saved.");
        actions(ui, |ui| {
            if danger(ui, "Discard them").clicked() {
                self.discard_and_switch(endpoint, destination);
                close = true;
            }
            close |= ui.button("Keep editing").clicked();
        });
        close
    }

    fn delete_cache_dialog(&mut self, ui: &mut egui::Ui) -> bool {
        dialog_title(ui, "Delete the shared download?");
        let cache = self.engine.config().update_cache();
        ui.label("This frees space, and the next update downloads the whole server again. Your servers and worlds aren't touched.");
        ui.label(cache.display().to_string());
        confirm(
            ui,
            |ui| danger(ui, "Delete it"),
            || {
                self.engine.delete_cache_at(cache);
            },
        )
    }

    fn remove_hook_dialog(&mut self, ui: &mut egui::Ui, at: &usize) -> bool {
        let (name, shared) = {
            let config = self.engine.config();
            let name = config.hooks.get(*at).map(|hook| hook.name.clone()).unwrap_or_default();
            // As removing it does: alerts go to the first link of a name, so only a later one leaves them going.
            let shared = !name.trim().is_empty() && !super::app_settings::rules_follow(&config, *at, &name);
            (name, shared)
        };
        dialog_title(ui, "Remove this link?");
        if shared {
            ui.label(format!("Alerts will keep going to the other link called {name}."));
        } else {
            ui.label(format!(
                "Alerts sent to {} will stop on every server, until you choose another link for them.",
                if name.is_empty() { "this link" } else { &name }
            ));
        }
        confirm(
            ui,
            |ui| danger(ui, "Remove link"),
            || {
                self.remove_hook(*at);
            },
        )
    }

    fn clean_mods_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Clean up the mods folder of {}?", name(&self.engine, *index)));
        ui.label("This deletes files for mods this server no longer uses. Mods another server on the same install uses stay.");
        confirm(
            ui,
            |ui| danger(ui, "Clean up"),
            || {
                self.engine.clean_mods(*index);
            },
        )
    }

    fn keep_world_dialog(&mut self, ui: &mut egui::Ui, endpoint: &str, check: &str, lost: &backup::Shrank) -> bool {
        let Some(index) = index_of(&self.engine.config().servers, endpoint) else {
            self.engine.toast_error(crate::engine::LIST_MOVED);
            return true;
        };
        let name = name(&self.engine, index);
        dialog_title(ui, format!("Keep the new world of {name}?"));
        for line in crate::checks::keep_world_question(&name, lost) {
            ui.label(line);
        }
        confirm(
            ui,
            |ui| danger(ui, "Keep the new world"),
            || {
                self.engine.check_later(check);
                self.engine.keep_new_world(endpoint.to_owned(), lost.clone());
            },
        )
    }

    fn undo_restore_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::UndoRestore { index, endpoint } = dialog else {
            return false;
        };
        let mut close = false;
        let view = self.view_of(*index);
        // Asked off this thread, as the saves can be on a slow drive.
        let age = asked_later(ui, ("undo-age", endpoint.as_str()), std::time::Duration::from_secs(20), || {
            move || view.and_then(|server| backup::undo_age(&Targets::of(&server)))
        });
        dialog_title(ui, format!("Undo the last restore on {}?", name(&self.engine, *index)));
        let when = age.map_or_else(|| "being looked up".to_string(), undo_age_text);
        ui.label(format!(
            "That restore was {when}. Anything played since then is replaced by the older files."
        ));
        actions(ui, |ui| {
            let restore_running = self.backups.restore_running() || self.engine.restore_running(Some(endpoint));
            if danger_if(ui, !restore_running, "Undo restore")
                .on_disabled_hover_text("Wait for the current restore to finish")
                .clicked()
            {
                if let Some(server) = self.engine.server(*index).filter(|server| server.endpoint == *endpoint) {
                    close = self.undo_restore(server);
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn stagger_dialog(&mut self, ui: &mut egui::Ui, index: &usize, cluster_only: &bool) -> bool {
        let mut close = false;
        let scope = if *cluster_only {
            "this cluster's servers"
        } else {
            "all your other servers"
        };
        let copies = self.staggered_copies(*index, *cluster_only);
        dialog_title(ui, format!("Copy the restart schedule of {}?", name(&self.engine, *index)));
        ui.label(format!(
            "This replaces the restart schedule on {scope}, each one starting a little later. {}",
            COPIED_SCHEDULE
        ));
        let widest = self
            .view_of(*index)
            .and_then(|source| super::schedule::widest_gap(&source, copies.len()));
        if let Some(widest) = widest.filter(|widest| *widest < self.schedule_gap) {
            let most = if widest == 0 {
                "No gap keeps them all apart.".to_string()
            } else {
                format!("{widest} minutes apart is the most that keeps them all apart.")
            };
            ui.label(
                RichText::new(format!(
                    "With {} minutes between {}, some of them restart at the same time. {most}",
                    self.schedule_gap,
                    plural(copies.len(), "server")
                ))
                .color(WARN),
            );
        }
        let armed = schedule_lines(ui, &copies);
        actions(ui, |ui| {
            if copy_schedule_button(ui, &copies, armed) {
                self.copy_schedules(copies);
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn confirm_dino_wipe_dialog(&mut self, ui: &mut egui::Ui, index: &usize, endpoint: &str) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Destroy all wild dinos on {}?", name(&self.engine, *index)));
        ui.label("Every wild dino on the map is removed and new ones spawn. The app sends the command only if a backup of the active world succeeds.");
        actions(ui, |ui| {
            if danger(ui, "Destroy them").clicked() {
                close = self.request_dino_wipe(*index, endpoint);
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn no_rcon_dialog(&mut self, ui: &mut egui::Ui, run: &crate::engine::RunKey) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Can't reach {}", name(&self.engine, run.index)));
        ui.label("The server's console isn't answering, so it can't save first. A force stop closes it now and loses progress since the last save.");
        actions(ui, |ui| {
            if danger(ui, "Force stop").clicked() {
                self.engine.kill_unreachable(run);
                close = true;
            }
            close |= ui.button("Leave it running").clicked();
        });
        close
    }

    fn kill_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Force stop {}?", name(&self.engine, *index)));
        ui.label("The server is closed instantly without saving, so progress since the last save is lost.");
        confirm(
            ui,
            |ui| danger(ui, "Force stop"),
            || {
                self.engine.kill_by_user(*index);
            },
        )
    }

    fn kill_cluster_dialog(&mut self, ui: &mut egui::Ui, cluster: &str) -> bool {
        dialog_title(ui, format!("Force stop cluster {cluster}?"));
        ui.label("Every server in it closes instantly without saving, so progress since the last save is lost.");
        confirm(
            ui,
            |ui| danger(ui, "Force stop cluster"),
            || {
                self.engine.kill_cluster(cluster);
            },
        )
    }

    fn reset_page_dialog(&mut self, ui: &mut egui::Ui, index: &usize, group: &usize) -> bool {
        dialog_title(ui, format!("Reset this page on {}?", name(&self.engine, *index)));
        let text = self.reset_page_text(*index, *group);
        ui.label(text);
        confirm(
            ui,
            |ui| danger(ui, "Reset"),
            || {
                self.reset_page(*index, *group);
            },
        )
    }

    fn kill_all_dialog(&mut self, ui: &mut egui::Ui) -> bool {
        dialog_title(ui, "Force stop every server?");
        ui.label("Every server closes instantly without saving, so progress since the last save is lost.");
        confirm(
            ui,
            |ui| danger(ui, "Force stop all"),
            || {
                self.engine.kill_all();
            },
        )
    }

    fn move_folder_dialog(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        index: &usize,
        target: &mut String,
        asked: &mut Asking,
    ) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Move or rename the folder of {}", name(&self.engine, *index)));
        ui.label("Pick the new full path. On the same drive the folder is renamed at once. On another drive the files are copied first, and the old folder is removed only once the copy worked.");
        let input = wide_text(ui, target);
        let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui.memory(|m| m.focused().is_none()) {
            input.request_focus();
        }
        let stopped = self.engine.state_of(*index) == Some(State::Stopped);
        if !stopped && !asked.waiting() {
            ui.label(RichText::new("Stop the server first. Its folder can't move while it runs.").color(WARN));
        }
        close |= asked.show(ui);
        actions(ui, |ui| {
            let ready = stopped && !target.trim().is_empty() && !asked.waiting();
            let why = if asked.waiting() {
                "The folders are being checked"
            } else if stopped {
                "Type the new folder first"
            } else {
                "Stop the server first"
            };
            if (ui
                .add_enabled(ready, styled("Move", Look::Primary))
                .on_disabled_hover_text(why)
                .clicked()
                || enter)
                && ready
            {
                let endpoint = self
                    .engine
                    .config()
                    .servers
                    .get(*index)
                    .map(|s| s.endpoint.clone())
                    .unwrap_or_default();
                let target = target.trim().to_string();
                // Its checks look at the old and new folders, which can be on a slow drive, and a rename
                // waits for the settings file to be saved.
                asked.start(ctx, &self.engine, move |engine, off| {
                    engine.move_install_by_endpoint(&endpoint, &target, off, None)
                });
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn copy_server_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, dialog: &mut Dialog) -> bool {
        let Dialog::CopyServer {
            index,
            name: new_name,
            folder,
            with_files,
            asked,
        } = dialog
        else {
            return false;
        };
        let mut close = false;
        dialog_title(ui, format!("Copy {}", name(&self.engine, *index)));
        ui.label("Makes a new server with the same settings. It gets its own game, console and data ports, so the two never clash.");
        ui.label("Name for the copy");
        let input = wide_text(ui, new_name);
        let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        tick(ui, with_files, "Copy the install folder too, with its world, mods and settings");
        ui.label("Install folder for the copy");
        wide_text(ui, folder);
        if !*with_files {
            ui.label(RichText::new("The copy starts empty. Press Install on it to download the game.").color(MUTED));
        }
        close |= asked.show(ui);
        actions(ui, |ui| {
            let ready = !new_name.trim().is_empty() && !folder.trim().is_empty() && !asked.waiting();
            let why = if asked.waiting() {
                "The folders are being checked"
            } else {
                "Fill in both fields first"
            };
            if (ui
                .add_enabled(ready, styled("Copy", Look::Primary))
                .on_disabled_hover_text(why)
                .clicked()
                || enter)
                && ready
            {
                // Its checks look at the folders and it saves the settings, so it runs off this thread.
                let endpoint = self
                    .engine
                    .config()
                    .servers
                    .get(*index)
                    .map(|s| s.endpoint.clone())
                    .unwrap_or_default();
                let with_files = *with_files;
                let (new_name, folder) = (new_name.clone(), folder.clone());
                asked.start(ctx, &self.engine, move |engine, off| {
                    engine.copy_server_by_endpoint(&endpoint, &new_name, &folder, with_files, off, None)
                });
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn remove_api_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::RemoveApi(index, server) = dialog else { return false };
        dialog_title(ui, "Remove ArkAPI?");
        let others = install_sharers(&self.engine.config(), *index);
        let others = if others.is_empty() {
            String::new()
        } else {
            format!(": {}, too", others.join(", "))
        };
        ui.label(format!("This deletes all plugins and their settings from {}'s install. It disables ArkAPI for every server that uses this install{others}. Plugin settings and data are backed up first.", server.name));
        ui.colored_label(WARN, crate::backup::PLUGIN_RECOVERY_WARNING);
        confirm(
            ui,
            |ui| danger(ui, "Remove"),
            || {
                self.engine.remove_api(*index, (**server).clone());
            },
        )
    }

    fn wipe_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Wipe {}?", name(&self.engine, *index)));
        ui.label("A full backup is made first, then the world and all player data are deleted. You can bring it back from the Backups page. If the backup fails, nothing is deleted.");
        let known = self
            .engine
            .server(*index)
            .is_some_and(|server| saves_led_elsewhere(ui, &server, "deleted from"));
        confirm(
            ui,
            |ui| danger_if(ui, known, "Wipe world").on_disabled_hover_text(LOOKING_AT_SAVES),
            || {
                self.engine.wipe(*index);
            },
        )
    }

    fn remove_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, dialog: &mut Dialog) -> bool {
        let Dialog::Remove {
            index,
            server,
            with_files,
            preview,
            pending,
            problem,
        } = dialog
        else {
            return false;
        };
        let mut close = false;
        dialog_title(ui, format!("Remove {}?", name(&self.engine, *index)));
        ui.label("The server leaves this app.");
        let preparing = pending.is_some();
        if tick_if(
            ui,
            !preparing,
            with_files,
            "Also delete its install folder (only if safe and not shared)",
        )
        .changed()
        {
            *problem = None;
        }
        let same_install = !*with_files
            || self
                .engine
                .config()
                .servers
                .get(*index)
                .is_some_and(|now| now.endpoint == server.endpoint && removal_locations(now) == removal_locations(server));
        if *with_files {
            if same_install {
                ui.label(RichText::new(format!("Delete only: {}", server.folder)).color(BAD));
                preview.read(ctx, server);
                match preview {
                    RemovalPreview::Ready(locations) => {
                        for (path, inside) in locations {
                            let action = if *inside {
                                "Inside the install"
                            } else {
                                "Retained outside the install"
                            };
                            ui.label(RichText::new(format!("{action}: {}", path.display())).color(MUTED));
                        }
                    }
                    RemovalPreview::Failed => {
                        drop(ui.label(RichText::new("File locations couldn't be checked. Cancel and try again.").color(WARN)))
                    }
                    _ => drop(ui.label("Checking file locations…")),
                }
            } else {
                ui.label(RichText::new("The file locations changed. Cancel and reopen this question to check them.").color(WARN));
            }
            ui.label(RichText::new("Shared installs or files used by another server are kept. External backups are not deleted. Deletion cannot be undone.").color(BAD));
        } else {
            ui.label(RichText::new("Its files stay on your drive, and you can import it again later.").color(MUTED));
        }
        let manual_drafts = self.has_removal_drafts(*index);
        let drafts = manual_drafts || (*with_files && self.settings.loaded_for == Some(*index) && self.settings.unsaved());
        if drafts {
            ui.label(
                RichText::new("This server has unsaved changes. Go back to save them, or discard them to remove this server.").color(WARN),
            );
        }
        if preparing {
            super::theme::busy_line(ui, "Checking the install. Nothing has been removed yet.");
            ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(200)));
        }
        actions(ui, |ui| {
            let label = match (*with_files, drafts) {
                (true, true) => "Discard drafts, remove and delete install",
                (false, true) => "Discard drafts and remove",
                (true, false) => "Remove and delete install",
                (false, false) => "Remove",
            };
            let ready = !preparing && (!*with_files || (same_install && matches!(preview, RemovalPreview::Ready(_))));
            if danger_if(ui, ready, label)
                .on_disabled_hover_text(if preparing {
                    "The install is being checked"
                } else {
                    "Check the file locations first"
                })
                .clicked()
            {
                if *with_files {
                    let start = self
                        .install_removal_checkpoint(server, drafts)
                        .map_err(str::to_owned)
                        .and_then(|()| RemovalPreparation::start(ctx, &self.engine, server, drafts));
                    match start {
                        Ok(worker) => {
                            *pending = Some(worker);
                            *problem = None;
                        }
                        Err(why) => *problem = Some(why),
                    }
                } else {
                    close = self.remove_profile_confirmed(*index, drafts);
                }
            }
            if drafts && !preparing && ui.button("Go back to save").clicked() {
                self.switch_server(*index);
                self.page = Page::GameSettings;
                self.tab = if self.settings.raw_unsaved() {
                    1
                } else if manual_drafts {
                    2
                } else {
                    0
                };
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        // A click lands on release. Let a press on Cancel or X finish before applying a ready deletion.
        if preparing && !close && !ui.input(|i| i.pointer.primary_down()) {
            if let Some(worker) = pending.as_ref() {
                let discard_drafts = worker.discard_drafts;
                let result = match worker.reply.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        Some(Err("The install check stopped unexpectedly. Nothing was removed.".into()))
                    }
                    Err(mpsc::TryRecvError::Empty) => None,
                };
                if let Some(result) = result {
                    *pending = None;
                    match result.and_then(|plan| {
                        self.finish_install_removal(server, discard_drafts, |engine| engine.complete_install_deletion(plan, None))
                    }) {
                        Ok(()) => close = true,
                        Err(why) => *problem = Some(why),
                    }
                }
            }
        }
        if let Some(why) = problem.as_deref() {
            banner(ui, BAD, why, None);
        }
        close
    }

    fn reset_mods_dialog(&mut self, ui: &mut egui::Ui, index: &usize, endpoint: &str) -> bool {
        dialog_title(ui, format!("Download all mods of {} again?", name(&self.engine, *index)));
        ui.label("Only mod files this launch can fetch are deleted. Mods used by other servers on this install and mods not set to load are kept.");
        let fetches = self.view_of(*index).is_some_and(|server| self.mods.fetches(&server));
        confirm(
            ui,
            |ui| danger_if(ui, fetches, "Reset mods").on_disabled_hover_text("This server's launch options don't let it fetch mods"),
            || {
                self.engine.reset_mods(*index, endpoint);
            },
        )
    }

    fn message_player_dialog(&mut self, ui: &mut egui::Ui, index: &usize, id: &str, name: &str, text: &mut String) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Message {name}"));
        let input = ui.add(
            egui::TextEdit::singleline(text)
                .hint_text("Your message")
                .desired_width(f32::INFINITY),
        );
        let enter = input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if ui.memory(|m| m.focused().is_none()) {
            input.request_focus();
        }
        letters_note(ui, &[text.as_str()]);
        let problem = self.local_player_problem(*index, id);
        if let Some(reason) = problem {
            banner(ui, WARN, reason, None);
        }
        actions(ui, |ui| {
            let message = text.trim();
            let ready = problem.is_none() && !message.is_empty();
            if (ui
                .add_enabled(ready, styled("Send", Look::Primary))
                .on_disabled_hover_text(problem.unwrap_or("Type a message first"))
                .clicked()
                || enter)
                && ready
            {
                self.engine.send_command(*index, format!("ServerChatTo {id} {message}"));
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn import_mods_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::ImportMods {
            index,
            endpoint,
            list,
            marks,
            source,
            with_files,
        } = dialog
        else {
            return false;
        };
        let mut close = false;
        let server = name(&self.engine, *index);
        dialog_title(ui, format!("Import {} into {server}?", plural(list.len(), "mod")));
        ui.label(format!(
            "Add these mod IDs and names to {server}, or replace its whole list with them."
        ));
        let (lost, mut marked) = {
            let given: std::collections::HashSet<u64> = list.iter().map(|(id, _)| *id).collect();
            let lost = self
                .view_of(*index)
                .map_or(0, |s| s.mods.iter().filter(|id| !given.contains(id)).count());
            let count = |marks: &std::collections::HashSet<u64>| marks.iter().filter(|id| given.contains(id)).count();
            (
                lost,
                [
                    (count(&marks.off), "off"),
                    (count(&marks.passive), "passive"),
                    (count(&marks.dev), "in dev mode"),
                ]
                .to_vec(),
            )
        };
        marked.retain(|(count, _)| *count > 0);
        if !marked.is_empty() {
            let text: Vec<String> = marked.iter().map(|(count, what)| format!("{count} {what}")).collect();
            ui.label(
                RichText::new(format!(
                    "They keep their marks: {}. Mods already on the list keep their own.",
                    text.join(", ")
                ))
                .color(MUTED),
            );
        }
        if lost > 0 {
            ui.label(
                RichText::new(format!(
                    "Replacing removes {} that {} not in this import, with any marks.",
                    plural(lost, "mod"),
                    if lost == 1 { "is" } else { "are" }
                ))
                .color(WARN),
            );
        }
        if source.is_some() {
            tick(ui, with_files, "Copy the mod files too, so they don't need downloading");
        }
        let refusal = if *with_files && source.is_some() {
            if self.engine.state_of(*index) != Some(State::Stopped) {
                Some("Stop the server and any others using its install before copying files.")
            } else if self
                .engine
                .server(*index)
                .is_none_or(|server| !Path::new(&server.folder).is_absolute())
            {
                Some("Choose an absolute install folder before copying files.")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(why) = refusal {
            ui.label(RichText::new(why).color(WARN));
        }
        actions(ui, |ui| {
            let mut chosen = None;
            if ui
                .add_enabled(refusal.is_none(), styled("Add to the list", Look::Primary))
                .on_disabled_hover_text(refusal.unwrap_or_default())
                .clicked()
            {
                chosen = Some(false);
            }
            let again = if lost > 0 {
                format!("Replace, and remove {}", plural(lost, "mod"))
            } else {
                "Replace the whole list".to_string()
            };
            if danger_twice(
                ui,
                ("replace-mods", list.len(), lost),
                refusal.is_none(),
                "Replace the list",
                &again,
                refusal.unwrap_or_default(),
            ) {
                chosen = Some(true);
            }
            if let Some(replace) = chosen {
                let list = std::mem::take(list);
                let started = if let Some(source) = source.take().filter(|_| *with_files) {
                    self.engine.import_mod_files(endpoint, source, list, replace)
                } else {
                    self.engine
                        .import_mod_list(endpoint, self.unlocked.as_deref(), list, std::mem::take(marks), replace, None)
                };
                if let Err(error) = started {
                    self.engine.toast_only_with(crate::notices::Tone::Bad, error);
                }
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    /// Resolve rows through the permanent endpoints captured when the pop-up opened.
    /// `kept` says why the server at a position can't be chosen.
    fn choose_copy_targets(
        &self,
        ui: &mut egui::Ui,
        targets: &mut [(usize, String, bool)],
        kept: impl Fn(usize) -> Option<&'static str>,
    ) -> Vec<usize> {
        let config = self.engine.config();
        let current: Vec<_> = targets
            .iter()
            .map(|(idx, _, _)| {
                self.copy_targets
                    .as_deref()
                    .and_then(|snap| snap.iter().find(|(i, _)| i == idx).map(|(_, ep)| ep.as_str()))
                    .and_then(|ep| index_of(&config.servers, ep))
            })
            .collect();
        drop(config);
        let kept: Vec<_> = current.iter().map(|at| at.and_then(&kept)).collect();
        choose_servers(ui, targets, &current, &kept);
        targets
            .iter()
            .zip(current)
            .filter_map(|((_, _, on), at)| at.filter(|_| *on))
            .collect()
    }

    fn copy_list_dialog(
        &mut self,
        ui: &mut egui::Ui,
        index: &usize,
        what: &&'static str,
        path: &fn(&Server) -> PathBuf,
        targets: &mut [(usize, String, bool)],
    ) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Copy the {what} to which servers?"));
        let chosen = self.choose_copy_targets(ui, targets, |_| None);
        ui.label("Merge adds the players to those servers' lists. Replace also takes off everyone who is only on theirs. Running servers read it at their next restart.");
        actions(ui, |ui| {
            let none = "Turn on at least one server";
            if ui
                .add_enabled(!chosen.is_empty(), styled("Merge", Look::Primary))
                .on_disabled_hover_text(none)
                .clicked()
            {
                self.run_copy_list(*index, what, *path, &chosen, false);
                close = true;
            }
            if danger_twice(
                ui,
                ("replace-list", &chosen),
                !chosen.is_empty(),
                "Replace",
                &format!("Replace the {what} on {}", plural(chosen.len(), "server")),
                none,
            ) {
                self.run_copy_list(*index, what, *path, &chosen, true);
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn remove_mod_dialog(&mut self, ui: &mut egui::Ui, index: &usize, id: &u64, name: &str) -> bool {
        dialog_title(ui, format!("Remove {name}?"));
        ui.label(format!(
            "It comes off the list of {}. Its files stay until you use Clean up folder under More.",
            self::name(&self.engine, *index)
        ));
        confirm(
            ui,
            |ui| danger(ui, "Remove"),
            || {
                let id = *id;
                self.edit(*index, |s| {
                    s.remove_mod(id);
                    true
                });
                self.mods.measure_again();
            },
        )
    }

    fn remove_mods_dialog(&mut self, ui: &mut egui::Ui, index: &usize) -> bool {
        dialog_title(ui, format!("Remove every mod from {}?", name(&self.engine, *index)));
        ui.label("The list is cleared and this server's mod files are deleted.");
        let stopped = self.engine.state_of(*index) == Some(State::Stopped);
        confirm(
            ui,
            |ui| danger_if(ui, stopped, "Remove all").on_disabled_hover_text("Stop the server first"),
            || {
                // The list is cleared by the same held work that deletes the files, so a refusal changes neither.
                self.engine.remove_all_mods(*index);
            },
        )
    }

    fn import_files_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::ImportFiles {
            endpoint,
            source,
            details,
            fingerprint,
            without_saves,
            problem,
        } = dialog
        else {
            return false;
        };
        let target = self
            .engine
            .config()
            .servers
            .iter()
            .find(|server| server.endpoint == *endpoint)
            .map(|server| server.name.clone());
        let Some(target) = target else {
            self.engine.toast_error("The server to copy into is no longer here");
            return true;
        };
        dialog_title(ui, format!("Copy files into {target}?"));
        ui.label(RichText::new(source.display().to_string()).color(MUTED));
        ui.label("Files with the same name are replaced, including settings, the ban list, plugins and installed mods. Every file of yours it replaces is backed up first (game files and mods come back with Check files and the mod list), and this server keeps its own ports.");
        ui.colored_label(WARN, crate::backup::PLUGIN_RECOVERY_WARNING);
        ui.label(format!("Source settings: {details}"));
        ui.radio_value(without_saves, true, "Keep this server’s worlds, map and cluster");
        ui.radio_value(without_saves, false, "Copy worlds and use the source manager’s map and cluster");
        if let Some(problem) = problem {
            ui.label(RichText::new(format!("{problem} You can still copy the files, but its Keep running, Auto update, cluster and webhook settings won't come with them.")).color(WARN));
        }
        confirm(
            ui,
            |ui| primary(ui, if problem.is_some() { "Copy anyway" } else { "Copy" }),
            || {
                if let Err(error) = self
                    .engine
                    .import_files_reported(endpoint, source.clone(), *without_saves, Some(*fingerprint), None)
                {
                    self.engine.toast(error);
                }
            },
        )
    }

    fn import_admins_dialog(&mut self, ui: &mut egui::Ui, index: &usize, import: &super::players::AdminImport) -> bool {
        let mut close = false;
        let current = self
            .engine
            .config()
            .servers
            .get(*index)
            .map(|s| s.admins.clone())
            .unwrap_or_default();
        dialog_title(ui, "Import this admin list?");
        ui.label(format!(
            "It has {} valid IDs, and {} has {} admins now.",
            import.ids.len(),
            name(&self.engine, *index),
            current.len()
        ));
        ui.label(format!(
            "Replacing leaves {}. Merging leaves {}.",
            import.ids.len(),
            import.merged_with(&current)
        ));
        if !import.ignored().is_empty() {
            ui.label(RichText::new(import.ignored()).color(MUTED));
        }
        actions(ui, |ui| {
            if primary(ui, "Merge").clicked() {
                self.finish_admin_import(*index, import, false);
                close = true;
            }
            if danger(ui, "Replace").clicked() {
                self.finish_admin_import(*index, import, true);
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn confirm_admin_dialog(&mut self, ui: &mut egui::Ui, index: &usize, id: &str, name: &str, admin: &bool) -> bool {
        let verb = if *admin { "Make" } else { "Remove" };
        let title = if *admin {
            format!("Make {name} an admin?")
        } else {
            format!("Remove {name} as an admin?")
        };
        dialog_title(ui, title);
        let online = self
            .engine
            .live()
            .get(*index)
            .is_some_and(|live| live.players.iter().any(|p| p.id.eq_ignore_ascii_case(id)));
        if *admin {
            ui.label("They get full control of the server in the game.");
        } else if online {
            ui.label(RichText::new("They're online, and will be disconnected when the game next reads the list.").color(WARN));
        }
        confirm(
            ui,
            |ui| if *admin { primary(ui, verb) } else { danger(ui, verb) },
            || {
                self.set_admin(*index, id, *admin);
            },
        )
    }

    fn monitor_dialog(&mut self, ui: &mut egui::Ui, index: &usize, players: &bool) -> bool {
        let (counts, online) = self
            .engine
            .live()
            .get(*index)
            .map_or_else(Default::default, |l| (l.event_counts, l.players.clone()));
        let title = if *players { "Connected players" } else { "Log events" };
        dialog_title(ui, format!("{title}: {}", name(&self.engine, *index)));
        if *players {
            ui.label(RichText::new("Updates every few seconds while the server runs.").color(MUTED));
            if online.is_empty() {
                ui.label("Nobody is online.");
            }
            egui::Grid::new("monitor-players")
                .num_columns(3)
                .striped(true)
                .spacing([24.0, 8.0])
                .show(ui, |ui| {
                    if !online.is_empty() {
                        for heading in ["Account", "In-game name", "ID"] {
                            ui.label(RichText::new(heading).color(MUTED));
                        }
                        ui.end_row();
                    }
                    for player in &online {
                        ui.label(&player.name);
                        ui.label(if player.profile.is_empty() {
                            "Not seen in chat yet"
                        } else {
                            &player.profile
                        });
                        ui.label(&player.id);
                        ui.end_row();
                    }
                });
        } else {
            ui.label(RichText::new("Counted since the server last started.").color(MUTED));
            egui::Grid::new("monitor-events")
                .num_columns(2)
                .striped(true)
                .spacing([24.0, 8.0])
                .show(ui, |ui| {
                    for (label, count) in crate::logwatch::EVENT_NAMES.iter().zip(counts) {
                        ui.label(*label);
                        ui.label(count.to_string());
                        ui.end_row();
                    }
                });
        }
        ui.button("Close").clicked()
    }

    fn copy_to_all_dialog(
        &mut self,
        ui: &mut egui::Ui,
        index: &usize,
        what: &&'static str,
        copy: &fn(&Server, &mut Server),
        targets: &mut [(usize, String, bool)],
        link: &mut bool,
    ) -> bool {
        let mut close = false;
        dialog_title(ui, format!("Copy {} to which servers?", what.to_lowercase()));
        let chosen = self.choose_copy_targets(ui, targets, |_| None);
        let views: Vec<_> = chosen.iter().filter_map(|i| self.view_of(*i)).collect();
        let source = self.view_of(*index);
        let mut copies = Vec::new();
        let (mut armed, mut wipes) = (0, false);
        let mut wipe_preview = None;
        let mut copy = *copy;
        match (*what, source) {
            (super::schedule::WIPE_SCHEDULE, Some(source)) => {
                ui.label("This replaces the selected servers' wipe schedules. It adds the required restart day without dropping any existing days. A wipe only runs if automatic restarts are on.");
                let (lines, set) = super::schedule::wipe_copy_lines(&source, views.iter().map(|view| &**view));
                wipes = set;
                for line in &lines {
                    ui.label(RichText::new(line).color(WARN));
                }
                wipe_preview = Some((source.wipe_day, source.wipe_frequency, source.wipe_weeks, lines));
                if set {
                    ui.label(RichText::new("A wipe deletes the world and all player data. A backup is made before each one.").color(BAD));
                }
            }
            (super::schedule::RESTART_SCHEDULE, _) => {
                ui.label(format!("This replaces those servers' restart schedules. {}", COPIED_SCHEDULE));
                copies = self.exact_copies(*index, &chosen);
                armed = schedule_lines(ui, &copies);
            }
            (super::alerts::ALERTS_COPY, Some(source)) => {
                ui.label("This replaces what those servers have now.");
                let linkless = views.iter().any(|view| view.webhook_url.trim().is_empty());
                if linkless && !source.webhook_url.trim().is_empty() {
                    tick(ui, link, "Also copy the webhook link to servers that have none");
                    if *link {
                        copy = super::alerts::copy_alerts_and_link;
                    }
                }
                let after: Vec<Server> = views
                    .iter()
                    .map(|view| {
                        let mut after = (**view).clone();
                        copy(&source, &mut after);
                        after
                    })
                    .collect();
                let note = super::alerts::nowhere_note(&self.engine.config().hooks, &after);
                if !note.is_empty() {
                    ui.label(RichText::new(note.trim_start_matches(". ")).color(WARN));
                }
            }
            _ => drop(ui.label("This replaces what those servers have now.")),
        }
        actions(ui, |ui| {
            if *what == super::schedule::RESTART_SCHEDULE {
                if copy_schedule_button(ui, &copies, armed) {
                    self.copy_schedules(copies);
                    close = true;
                }
            } else {
                let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
                let again = match (wipes, names.as_slice()) {
                    (true, [one]) => format!("Copy, and wipe {}", button_name(one)),
                    (true, names) => format!("Copy, and wipe {} servers", names.len()),
                    (false, names) => format!("Replace {} on {}", what.to_lowercase(), plural(names.len(), "server")),
                };
                if danger_twice(
                    ui,
                    ("copy-to", *what, &chosen, *link, &wipe_preview),
                    !chosen.is_empty(),
                    "Copy",
                    &again,
                    "Choose at least one server",
                ) {
                    self.run_copy_to(*index, what, copy, &chosen);
                    close = true;
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn copy_settings_dialog(&mut self, ui: &mut egui::Ui, from: &usize, to: &usize) -> bool {
        let (Some(source), Some(receiver)) = (self.engine.server(*from), self.engine.server(*to)) else {
            return true;
        };
        let target = &receiver.name;
        dialog_title(ui, format!("Replace the settings on {target}?"));
        ui.label(format!("Game settings from {} replace everything on {target}.", source.name));
        let stopped = self.engine.state_of(*to) == Some(State::Stopped);
        if !stopped {
            ui.label(
                RichText::new(format!(
                    "Stop {target} first. A running server writes over these files when it shuts down."
                ))
                .color(WARN),
            );
        }
        copy_settings_notes(ui, &source, also_changed(&self.engine.config().servers, &[(&receiver).into()]));
        confirm(
            ui,
            |ui| danger_if(ui, stopped, "Copy settings").on_disabled_hover_text("Stop the server first"),
            || {
                self.copy_settings(&source, &receiver);
            },
        )
    }

    pub(super) fn ask_copy_game_settings(&mut self, index: usize) {
        // None ticked yet, as a copy replaces what the chosen ones have.
        let targets = self.other_servers(index).into_iter().map(|(i, name)| (i, name, false)).collect();
        self.dialog = Some(Dialog::CopyGameSettings { index, targets });
    }

    fn copy_game_settings_dialog(&mut self, ui: &mut egui::Ui, index: &usize, targets: &mut [(usize, String, bool)]) -> bool {
        let Some(source) = self.view_of(*index) else { return true };
        let mut close = false;
        dialog_title(ui, "Copy game settings to which servers?");
        let from = source.ini_dir();
        self.choose_copy_targets(ui, targets, |at| {
            let target = self.view_of(at)?;
            if target.folder.trim().is_empty() {
                return Some("Choose its install folder first");
            }
            if target.ini_dir() == from {
                return Some("Uses the same settings files");
            }
            cannot_take_a_copy(self.engine.state_of(at)?)
        });
        // Each by its id, never by a place in the list, which can move. The name and folder are the ones confirmed.
        let chosen: Vec<CopyTarget> = {
            let config = self.engine.config();
            let snapshot = self.copy_targets.iter().flatten();
            snapshot
                .filter(|(at, _)| targets.iter().any(|(target, _, on)| target == at && *on))
                .filter_map(|(_, endpoint)| config.servers.iter().find(|s| s.endpoint == *endpoint))
                .map(CopyTarget::from)
                .collect()
        };
        ui.label(format!(
            "This replaces every game setting on the chosen servers with those from {}. Each keeps its own name, ports and passwords.",
            source.name
        ));
        let also = also_changed(&self.engine.config().servers, &chosen);
        copy_settings_notes(ui, &source, also.clone());
        actions(ui, |ui| {
            if danger_twice(
                ui,
                ("copy-game-settings", &chosen, also),
                !chosen.is_empty(),
                "Copy",
                &format!("Replace settings on {}", plural(chosen.len(), "server")),
                "Choose at least one stopped server",
            ) {
                if self.ready_for_settings(&(&*source).into()) {
                    let ready: Vec<_> = chosen.into_iter().filter(|to| self.ready_for_settings(to)).collect();
                    if !ready.is_empty() {
                        self.engine.copy_settings_to(&source.endpoint, ready);
                    }
                }
                close = true;
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn copy_mods_dialog(&mut self, ui: &mut egui::Ui, dialog: &mut Dialog) -> bool {
        let Dialog::CopyMods {
            index,
            endpoint,
            from,
            options,
            confirm_replace,
            worker,
            notice,
        } = dialog
        else {
            return false;
        };
        if let Some(job) = worker.take() {
            if !job.is_finished() {
                *worker = Some(job);
                ui.ctx().request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
                super::theme::busy_line(ui, "Copying mods and saving the new list…");
                return ui.button("Run in background").clicked();
            }
            *confirm_replace = None;
            self.mods.measure_again();
            match job.join() {
                Ok(Ok(_)) => return true,
                Ok(Err(why)) => *notice = Some(why),
                Err(_) => *notice = Some("Copying mods stopped unexpectedly. Review the current list.".to_owned()),
            };
        }
        let Some(target) = self.view_of(*index) else { return true };
        let candidates: Vec<(String, String, usize)> = {
            let config = self.engine.config();
            config
                .tab_order()
                .into_iter()
                .filter_map(|i| config.servers.get(i))
                .filter(|s| s.endpoint != target.endpoint && !s.endpoint.is_empty())
                .map(|s| (s.endpoint.clone(), s.name.clone(), s.mods.len()))
                .collect()
        };
        // Keep the chosen source if it still exists and differs from target; otherwise default to the first with mods.
        if from
            .as_deref()
            .is_none_or(|id| !candidates.iter().any(|(candidate, ..)| candidate == id))
        {
            *from = candidates.iter().find(|(_, _, count)| *count > 0).map(|(id, ..)| id.clone());
            *confirm_replace = None;
        }
        let source = from.as_deref().and_then(|id| {
            let config = self.engine.config();
            config.servers.iter().find(|s| s.endpoint == id).cloned()
        });

        let mut close = false;
        dialog_title(ui, format!("Copy mods into {}", target.name));
        if candidates.is_empty() {
            ui.label(RichText::new("Add another server first.").color(MUTED));
        } else {
            let selected_text = source.as_ref().map_or_else(
                || "Choose a server".to_string(),
                |s| format!("{} ({})", s.name, plural(s.mods.len(), "mod")),
            );
            ui.horizontal(|ui| {
                ui.label("Copy from");
                egui::ComboBox::from_id_salt("copy-mods-source")
                    .width(260.0)
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        for (candidate_id, candidate_name, count) in &candidates {
                            let label = format!("{candidate_name} ({})", plural(*count, "mod"));
                            let chosen = from.as_deref() == Some(candidate_id.as_str());
                            if ui.selectable_label(chosen, label).clicked() && !chosen {
                                *from = Some(candidate_id.clone());
                                *confirm_replace = None;
                                *notice = None;
                            }
                        }
                    });
            });
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if chip(ui, !options.replace, "Merge") && options.replace {
                options.replace = false;
                *confirm_replace = None;
                *notice = None;
            }
            if chip(ui, options.replace, "Replace") && !options.replace {
                options.replace = true;
                *confirm_replace = None;
                *notice = None;
            }
        });
        let mode_hint = if options.replace {
            "Makes this server's mod list, load order and marks match the selected mods from the source."
        } else {
            "Adds missing mods from the source and keeps this server's current mods, load order and marks."
        };
        ui.label(RichText::new(mode_hint).color(MUTED));

        if let Some(src) = &source {
            let passive_count = src.passive_mods.iter().filter(|id| src.mods.contains(id)).count();
            let disabled_count = src.disabled_mods.iter().filter(|id| src.mods.contains(id)).count();
            let dev_count = src.dev_mods.iter().filter(|id| src.mods.contains(id)).count();
            let passive_label = if passive_count > 0 {
                format!("Include passive mods ({passive_count})")
            } else {
                "Include passive mods".to_string()
            };
            if tick(ui, &mut options.include_passive, passive_label).changed() {
                *confirm_replace = None;
                *notice = None;
            }
            if disabled_count > 0 || !options.include_disabled {
                let disabled_label = if disabled_count > 0 {
                    format!("Include disabled mods ({disabled_count})")
                } else {
                    "Include disabled mods".to_string()
                };
                if tick(ui, &mut options.include_disabled, disabled_label).changed() {
                    *confirm_replace = None;
                    *notice = None;
                }
            }
            if dev_count > 0 || !options.include_dev {
                let dev_label = if dev_count > 0 {
                    format!("Include dev mode mods ({dev_count})")
                } else {
                    "Include dev mode mods".to_string()
                };
                if tick(ui, &mut options.include_dev, dev_label).changed() {
                    *confirm_replace = None;
                    *notice = None;
                }
            }
        }

        ui.label(
            RichText::new("Copies the mod list and marks only. Mod INI settings stay in Game settings.")
                .small()
                .color(MUTED),
        );

        let state = self.engine.state_of(*index);
        let target_running = matches!(state, Some(State::Starting | State::Running | State::Stopping));
        let target_busy = state.is_some_and(|s| !matches!(s, State::Stopped | State::Starting | State::Running | State::Stopping));
        if target_busy {
            banner(
                ui,
                WARN,
                "Wait for this server's current task to finish before changing its mods.",
                None,
            );
        } else if target_running {
            banner(
                ui,
                WARN,
                &format!("{} is running. Copied mods apply after a restart.", target.name),
                None,
            );
        }

        let revision = source.as_ref().map(|src| crate::mods::mod_copy_revision(src, &target, *options));
        if confirm_replace.is_some() && *confirm_replace != revision {
            *confirm_replace = None;
            *notice = Some("The mod lists changed. Review the updated preview before replacing.".to_owned());
        }
        if let Some(msg) = notice.as_deref() {
            banner(ui, WARN, msg, None);
        }
        let pending = self.engine.mod_import_progress(endpoint);
        if let Some(label) = pending {
            super::theme::busy_line(ui, label);
        }
        let preview = source.as_ref().map(|src| crate::mods::preview_mod_copy(src, &target, *options));
        if let (Some(src), Some(preview)) = (&source, &preview) {
            ui.add_space(4.0);
            if src.mods.is_empty() {
                banner(ui, WARN, &format!("{} has no mods to copy.", src.name), None);
            } else if preview.selected_count == 0 {
                banner(ui, WARN, "No mods match the selected options.", None);
            } else {
                let mut counts = Vec::new();
                if !preview.added.is_empty() {
                    counts.push(format!("{} to add", plural(preview.added.len(), "mod")));
                }
                if !preview.removed.is_empty() {
                    counts.push(format!("{} to remove", plural(preview.removed.len(), "mod")));
                }
                if !preview.kept.is_empty() {
                    counts.push(format!("{} kept", preview.kept.len()));
                }
                if !preview.skipped.is_empty() {
                    counts.push(format!("{} skipped", preview.skipped.len()));
                }
                if !counts.is_empty() {
                    ui.label(RichText::new(counts.join(", ")).strong());
                }
                if !preview.would_change {
                    ui.label(RichText::new(format!("{} already matches the selected mods from {}.", target.name, src.name)).color(MUTED));
                } else if preview.added.is_empty() && preview.removed.is_empty() {
                    ui.label(RichText::new("Mod load order, marks or names will be updated.").color(MUTED));
                }
                let show_group = |ui: &mut egui::Ui, tag: &str, colour: egui::Color32, items: &[crate::mods::ModCopyItem]| {
                    const LIMIT: usize = 40;
                    for item in items.iter().take(LIMIT) {
                        let label = item
                            .name
                            .as_deref()
                            .or_else(|| self.mods.cached_mod_name(item.id))
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Mod {}", item.id));
                        let mut flags = Vec::new();
                        if item.passive {
                            flags.push("passive");
                        }
                        if item.disabled {
                            flags.push("off");
                        }
                        if item.dev {
                            flags.push("dev");
                        }
                        let detail = if flags.is_empty() {
                            format!("({})", item.id)
                        } else {
                            format!("({}, {})", item.id, flags.join(", "))
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(tag).color(colour).strong());
                            ui.label(label);
                            ui.label(RichText::new(detail).small().color(MUTED));
                        });
                    }
                    if items.len() > LIMIT {
                        ui.label(RichText::new(format!("and {} more", items.len() - LIMIT)).small().color(MUTED));
                    }
                };
                if !preview.added.is_empty() || !preview.removed.is_empty() || !preview.kept.is_empty() || !preview.skipped.is_empty() {
                    egui::ScrollArea::vertical()
                        .id_salt("copy-mods-preview")
                        .max_height(170.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            show_group(ui, "Add", GOOD, &preview.added);
                            show_group(ui, "Remove", BAD, &preview.removed);
                            show_group(ui, "Keep", MUTED, &preview.kept);
                            show_group(ui, "Skip", MUTED, &preview.skipped);
                        });
                }
                if options.replace && !preview.removed.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Replacing removes {} currently on {}.",
                            plural(preview.removed.len(), "mod"),
                            target.name
                        ))
                        .color(WARN),
                    );
                }
                if confirm_replace.is_some() && options.replace {
                    ui.label(RichText::new(format!("Click again to replace the mod list on {}.", target.name)).color(WARN));
                }
            }
        }

        let why = if pending.is_some() {
            Some("Wait for the current mod operation to finish")
        } else if source.is_none() {
            Some("Choose a server with mods first")
        } else if target_busy {
            Some("Wait for this server's current task to finish")
        } else if source.as_ref().is_some_and(|src| src.mods.is_empty()) {
            Some("The chosen server has no mods to copy")
        } else if preview.as_ref().is_some_and(|p| p.selected_count == 0) {
            Some("No mods match the selected options")
        } else if preview.as_ref().is_some_and(|p| !p.would_change) {
            Some("This server already matches the selected mods")
        } else {
            None
        };
        let can_copy = why.is_none();

        ui.add_space(4.0);
        actions(ui, |ui| {
            let mut apply = false;
            if !options.replace {
                apply = ui
                    .add_enabled(can_copy, styled("Copy mods", Look::Primary))
                    .on_disabled_hover_text(why.unwrap_or_default())
                    .clicked();
            } else if confirm_replace.is_some() {
                apply = danger_if(ui, can_copy, "Yes, replace mods")
                    .on_disabled_hover_text(why.unwrap_or_default())
                    .clicked();
            } else if danger_if(ui, can_copy, "Replace mods")
                .on_disabled_hover_text(why.unwrap_or_default())
                .clicked()
            {
                *confirm_replace = revision.clone();
            }
            if apply {
                if let (Some(from_endpoint), Some(revision)) = (from.as_deref(), revision) {
                    match self
                        .engine
                        .start_mod_copy(from_endpoint, endpoint, self.unlocked.as_deref(), *options, revision)
                    {
                        Ok(job) => {
                            *notice = None;
                            *worker = Some(job);
                            ui.ctx().request_repaint();
                        }
                        Err(error) => {
                            self.engine.toast_only_with(crate::notices::Tone::Bad, error);
                            *confirm_replace = None;
                        }
                    }
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn restore_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, room: f32, dialog: &mut Dialog) -> bool {
        let Dialog::Restore {
            index,
            endpoint,
            path,
            preview,
            pick,
            one,
            search,
            allow_other,
            loading,
        } = dialog
        else {
            return false;
        };
        let mut close = false;
        dialog_title(ui, format!("Restore a backup on {}", name(&self.engine, *index)));
        match loading.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(read)) => {
                *preview = read;
                *loading = None;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *preview = Err("Reading the backup stopped unexpectedly".into());
                *loading = None;
            }
            _ => {}
        }
        if loading.is_some() {
            super::theme::busy_line(ui, RichText::new("Reading the backup...").color(MUTED));
            ui.add_space(6.0);
            let cancelled = ui.button("Cancel").clicked();
            ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
            return cancelled;
        }
        let RestorePreview {
            files,
            inventory,
            owner,
            held: filled,
            singles: named,
        } = match preview {
            Ok(preview) => preview,
            Err(why) => {
                banner(ui, BAD, why, None);
                return ui.button("Close").clicked();
            }
        };
        let Some(view) = self.view_of(*index).filter(|view| view.endpoint == *endpoint) else {
            return false;
        };
        let server = match self.backup_view(*index, &view) {
            Ok(server) => server,
            Err(why) => {
                banner(ui, WARN, &why, None);
                return ui.button("Cancel").clicked();
            }
        };
        let file = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Dated from its name, with a way to look inside it in Explorer.
        let mut made = backup::stamp_of(path).map_or_else(|| file.clone(), |at| format!("Made {}", when_text(Some(at))));
        if backup::is_incomplete(path, &server.map) {
            made.push_str(". Incomplete: some files couldn't be backed up.");
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(made).color(MUTED)).on_hover_text(&file);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Open the backup")
                    .on_hover_text("Look inside it in File Explorer")
                    .clicked()
                {
                    crate::desktop::open_path(path);
                }
            });
        });
        ui.add_space(6.0);
        let state = self.engine.state_of(*index);
        let running = state == Some(State::Running);
        // A server part way up or down still holds the world, and saves over what comes back.
        let in_between = !running && state != Some(State::Stopped);
        let mut held = *filled.get_or_insert_with(|| held_choices(files));
        let world = format!("{}.ark", server.map);
        held[1] = files.iter().any(|file| file.eq_ignore_ascii_case(&world));
        if running {
            *pick = RESTORE_ONE;
        } else if !held[*pick] {
            // Start on the first choice this backup can actually give.
            let first = RESTORE_GROUPS
                .iter()
                .flat_map(|(_, c)| c.iter().copied())
                .find(|&c| c != RESTORE_ONE && held[c]);
            *pick = first.unwrap_or(*pick);
        }
        if files.is_empty() {
            banner(ui, WARN, "This backup contains no restorable files.", None);
        } else if running {
            banner(
                ui,
                WARN,
                "The server is running, so only one player's profile or tribute data can be restored. Stop it to restore anything else.",
                None,
            );
        } else if in_between {
            banner(
                ui,
                WARN,
                "The server is starting or stopping. Wait for it to finish, then restore.",
                None,
            );
        }
        let online: Vec<String> = self
            .engine
            .live()
            .get(*index)
            .map(|live| live.players.iter().map(|p| p.id.to_lowercase()).collect())
            .unwrap_or_default();
        let opened_key = ui.make_persistent_id("restore-one-opened");
        let mut jump = false;
        if *pick == RESTORE_ONE && one.is_empty() {
            if !ui.data(|d| d.get_temp::<bool>(opened_key)).unwrap_or(false) {
                ui.data_mut(|d| d.insert_temp(opened_key, true));
                jump = true;
            }
        } else {
            ui.data_mut(|d| d.remove::<bool>(opened_key));
        }
        let history = (*pick == RESTORE_ONE && named.as_ref().is_none_or(|(when, _)| *when != running))
            .then(|| self.view_of(*index).map(|s| s.history.clone()).unwrap_or_default());
        let used_above = (ui.cursor().top() - ui.min_rect().top()).max(0.0);
        let below = 148.0
            + if running || in_between { 48.0 } else { 0.0 }
            + if !running && *pick == RESTORE_ONE && one.is_empty() && !files.is_empty() {
                28.0
            } else {
                0.0
            }
            + if owner.as_deref().is_some_and(|o| !o.is_empty() && o != endpoint) {
                52.0
            } else {
                0.0
            };
        let body_height = (room - used_above - below).max(88.0);
        let list_height = (body_height - 64.0).clamp(56.0, 170.0);
        egui::ScrollArea::vertical()
            .id_salt("restore-body")
            .max_height(body_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if backup::is_incomplete(path, &server.map) {
                    banner(
                        ui,
                        WARN,
                        "This backup is incomplete. Some files were unavailable when it was made.",
                        None,
                    );
                }
                let inventory = inventory.get_or_insert_with(|| {
                    let mut parts = backup::components(files.iter().map(String::as_str));
                    if files.iter().any(|file| file == backup::SETTINGS_FILE) {
                        parts.insert("server setup");
                    }
                    if parts.is_empty() {
                        "No settings, mod or cluster files in this backup.".into()
                    } else {
                        format!("Also includes {}", parts.into_iter().collect::<Vec<_>>().join(", "))
                    }
                });
                ui.label(RichText::new(inventory.as_str()).small().color(MUTED));
                type NamedSingles = Option<(bool, std::sync::Arc<Vec<(String, String, String)>>)>;
                let draw_single_picker =
                    |ui: &mut egui::Ui, named: &mut NamedSingles, search: &mut String, one: &mut String, jump: bool| {
                        ui.add_space(10.0);
                        ui.label(RichText::new("Who to bring back").family(semibold()).color(MUTED));
                        // Player files are named after the player's ID, so history gives them a readable name.
                        // A backup can hold thousands of them, so they are named once.
                        if named.as_ref().is_none_or(|(when, _)| *when != running) {
                            let history = history.as_deref().map_or(&[][..], Vec::as_slice);
                            let mut by_id = std::collections::HashMap::new();
                            for h in history.iter() {
                                by_id.entry(h.id.to_ascii_lowercase()).or_insert(h.name.as_str());
                            }
                            let singles = files
                                .iter()
                                .filter(|f| safe_while_running(f) || (!running && f.ends_with(".arktribe")));
                            let singles: Vec<_> = singles
                                .map(|file| {
                                    let id = file.split('.').next().unwrap_or(file);
                                    let name = by_id
                                        .get(&id.to_ascii_lowercase())
                                        .map_or_else(|| id.to_string(), |n| format!("{n} ({id})"));
                                    (file.clone(), name.to_lowercase(), name)
                                })
                                .collect();
                            *named = Some((running, singles.into()));
                        }
                        let named = named.as_ref().map(|(_, names)| names.clone()).unwrap_or_default();
                        let search_box = ui.add(
                            egui::TextEdit::singleline(search)
                                .hint_text("Search by name or ID")
                                .desired_width(f32::INFINITY),
                        );
                        // Choosing it brings the list into view, as it opens below the fold in a small window.
                        if jump {
                            search_box.scroll_to_me(Some(egui::Align::Min));
                            search_box.request_focus();
                        }
                        let term = search.to_lowercase();
                        let shown: Vec<&(String, String, String)> = named.iter().filter(|(_, lower, _)| lower.contains(&term)).collect();
                        let listed = shown.len();
                        egui::ScrollArea::vertical()
                            .id_salt("restore-one")
                            .max_height(list_height)
                            .auto_shrink([false, true])
                            .show_rows(ui, 28.0, listed, |ui, rows| {
                                for (file, _, name) in &shown[rows] {
                                    let is_on = online
                                        .iter()
                                        .any(|p| file.split('.').next().is_some_and(|id| p.eq_ignore_ascii_case(id)));
                                    let kind = if is_on {
                                        format!("{}, online", save_kind(file))
                                    } else {
                                        save_kind(file).to_string()
                                    };
                                    let row =
                                        egui::Button::selectable(one == file, name.as_str()).right_text(RichText::new(kind).color(MUTED));
                                    if ui.add_sized([ui.available_width(), 28.0], row).clicked() {
                                        one.clone_from(file);
                                    }
                                }
                            });
                        if listed == 0 {
                            ui.label(
                                RichText::new(if term.is_empty() {
                                    "This backup has no single players or tribes to restore."
                                } else {
                                    "Nobody in this backup matches that search."
                                })
                                .color(MUTED),
                            );
                        }
                    };
                // While running, only a single player profile is allowed: surface the picker at the top instead of burying it under disabled tiles.
                if running && *pick == RESTORE_ONE {
                    draw_single_picker(ui, named, search, one, jump);
                }
                for (heading, choices) in RESTORE_GROUPS {
                    ui.add_space(8.0);
                    ui.label(RichText::new(heading).family(semibold()).color(MUTED));
                    for pair in choices.chunks(2) {
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                            let width = ((ui.available_width() - ui.spacing().item_spacing.x) / 2.0).floor();
                            for &choice in pair {
                                let (title, detail) = RESTORE_CHOICES[choice];
                                // Only what the backup holds is offered.
                                let held = held[choice];
                                let allowed = held && (!running || choice == RESTORE_ONE);
                                let tile = choice_tile(ui, *pick == choice, allowed, title, detail, width);
                                if tile.clicked() {
                                    jump = choice == RESTORE_ONE && *pick != choice;
                                    *pick = choice;
                                }
                                if !held {
                                    tile.on_hover_text("This backup doesn't have any");
                                } else if !allowed {
                                    tile.on_hover_text("Stop the server to restore this");
                                }
                            }
                        });
                    }
                }
                if !running && *pick == RESTORE_ONE {
                    draw_single_picker(ui, named, search, one, jump);
                }
            });
        let choice = if *pick == RESTORE_ONE {
            Pick::One(one.clone())
        } else {
            pick_of(*pick)
        };
        let has_any = if *pick == RESTORE_ONE {
            files.iter().any(|file| backup::would_restore(file, &choice))
        } else {
            held[*pick]
        };
        let id = one.split('.').next().unwrap_or("").to_lowercase();
        let crash = *pick == RESTORE_ONE && running && !id.is_empty() && online.contains(&id);
        let needs_stop = running && !one.is_empty() && !safe_while_running(one);
        ui.add_space(8.0);
        if crash {
            banner(
                ui,
                BAD,
                "This player is online. Restoring their profile now will crash the server.",
                None,
            );
        } else if needs_stop {
            banner(ui, WARN, "Stop the server first, as it keeps tribes in memory.", None);
        } else if running && *pick == RESTORE_ONE {
            let text = if one.is_empty() && !files.is_empty() {
                "Select a player above first, and make sure they're logged out. Restoring a profile while they're online crashes the server."
            } else {
                "Make sure the player is logged out. Restoring a profile while they're online crashes the server."
            };
            ui.label(RichText::new(text).color(WARN));
        } else if *pick == RESTORE_ONE && one.is_empty() && !files.is_empty() {
            ui.label(RichText::new("Select a player or tribe above to enable restore.").color(WARN));
        } else if !files.is_empty() && !has_any && *pick != RESTORE_ONE {
            ui.label(RichText::new("This backup doesn't have any of that.").color(WARN));
        }
        ui.label(RichText::new(undo_note(&choice)).color(MUTED));
        let (consented, consent_widget) = restore_consent(ui, endpoint, owner.as_deref(), allow_other);
        let restore_running = self.backups.restore_running() || self.engine.restore_running(Some(endpoint));
        ui.add_space(6.0);
        let place_known = saves_led_elsewhere(ui, &server, "written to");
        let why = if restore_running {
            "Wait for the current restore to finish"
        } else if !consented {
            "Confirm that you want to use this backup on this server"
        } else if in_between {
            "Wait for the server to start or stop"
        } else if crash {
            "Wait for this player to log out"
        } else if needs_stop {
            "Stop the server first"
        } else if *pick == RESTORE_ONE && one.is_empty() {
            "Choose who to bring back first"
        } else if has_any && !place_known {
            LOOKING_AT_SAVES
        } else {
            "This backup doesn't have any of that"
        };
        let ready = has_any && consented && !crash && !needs_stop && !in_between && !restore_running && place_known;
        let (title, _) = RESTORE_CHOICES[*pick];
        let action = format!("Restore {}{}", title[..1].to_lowercase(), &title[1..]);
        // Cancel on the left and the restore on the right, each half the row, as in the other pop-ups' button rows.
        ui.horizontal(|ui| {
            let width = ((ui.available_width() - ui.spacing().item_spacing.x) / 2.0).floor();
            let cancel = ui.add_sized([width, BUTTON_HEIGHT], styled("Cancel", Look::Plain));
            focus_on_open(ui, Some(cancel.id));
            close |= cancel.clicked();
            let restore = ui
                .add_enabled(ready, styled(&action, Look::Danger).min_size(egui::vec2(width, BUTTON_HEIGHT)))
                .on_disabled_hover_text(why);
            if restore.clicked() {
                close = self.restore_now((*server).clone(), path, choice, consent_widget.is_some() && *allow_other);
            }
        });
        close
    }

    fn find_player_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, room: f32, dialog: &mut Dialog) -> bool {
        let Dialog::FindPlayer {
            index,
            endpoint,
            term,
            search_now,
            found,
            problem,
            pending,
        } = dialog
        else {
            return false;
        };
        let mut close = false;
        dialog_title(ui, "Find a player in backups");
        ui.label(RichText::new("Search by name, player ID or tribe ID, then choose which backup to bring them back from.").color(MUTED));
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(MUTED, "This doesn't check other maps or transfers.");
            if crate::banlist::valid_id(term.trim()) && ui.link("Check everything").clicked() {
                self.start_survivor_investigation(term, Vec::new(), Some(endpoint.clone()), None);
                close = true;
            }
        });
        match pending.as_ref().map(Searching::try_recv) {
            Some(Ok(search)) => {
                *found = Some(search);
                *pending = None;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *pending = None;
                *problem = Some("The backup search stopped unexpectedly".into());
            }
            _ => {}
        }
        let mut go = std::mem::take(search_now);
        ui.horizontal(|ui| {
            let edit = ui.add(egui::TextEdit::singleline(term).hint_text("Name or ID").desired_width(300.0));
            go |= edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let typed = !term.trim().is_empty();
            go |= ui
                .add_enabled(pending.is_none() && typed, egui::Button::new("Search"))
                .on_disabled_hover_text(if typed { "Searching now" } else { "Type a name or ID first" })
                .clicked();
            if pending.is_some() {
                super::theme::busy(ui);
                ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
            }
        });
        if go && pending.is_none() && !term.trim().is_empty() {
            *found = None;
            *problem = None;
            match self.search_backups(endpoint, term) {
                Ok(search) => *pending = Some(search),
                Err(why) => *problem = Some(why),
            }
        }
        if let Some(why) = problem {
            banner(ui, WARN, why, None);
        }
        let state = self.engine.state_of(*index);
        let restoring = self.backups.restore_running() || self.engine.restore_running(Some(endpoint));
        let can_restore = !restoring && matches!(state, Some(State::Stopped | State::Running));
        let (mut chosen, mut choose_folder) = (None, false);
        if let Some(search) = found {
            match search.looked {
                Looked::Whole => {}
                Looked::NoFolder => {
                    ui.colored_label(MUTED, "This server has no backups yet.");
                }
                Looked::Partly | Looked::Closed => {
                    let text = if search.looked == Looked::Closed {
                        "The backup folder can't be opened, so no backup was searched. Connect its drive or network share, or choose another folder, then search again."
                    } else {
                        "Part of the backup folder couldn't be read, so some backups weren't searched. Check its drive or network share, then search again."
                    };
                    banner(ui, WARN, &format!("{text} {}", search.why), None);
                    choose_folder = icon_button(ui, icon::FOLDER, "Choose backup folder", Look::Plain).clicked();
                }
            }
            if search.found.is_empty() && matches!(search.looked, Looked::Whole | Looked::Partly) {
                let text = if search.unreadable > 0 || search.looked == Looked::Partly {
                    "No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."
                } else {
                    "No backup has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID."
                };
                ui.label(RichText::new(text).color(WARN));
            }
            if search.cut_short {
                ui.label(
                    RichText::new(format!(
                        "Showing the newest {}. Search for more of the name or ID to narrow it down.",
                        search.found.len()
                    ))
                    .color(MUTED),
                );
            }
            if search.unreadable > 0 {
                ui.label(RichText::new(format!("{} couldn't be read.", plural(search.unreadable, "backup"))).color(WARN));
            }
            // Exactly what a row of buttons takes, as the list's height and what is in view are worked out from it.
            let height = ui
                .spacing()
                .interact_size
                .y
                .max(ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y);
            egui::ScrollArea::vertical()
                .id_salt("found-players")
                .max_height((room - 190.0).max(100.0))
                .auto_shrink([false, true])
                .show_rows(ui, height, search.found.len(), |ui, rows| {
                    for item in &search.found[rows] {
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add_enabled(can_restore, egui::Button::new("Restore..."))
                                    .on_disabled_hover_text(if restoring {
                                        "Wait for the current restore to finish"
                                    } else {
                                        "Wait for the server to start or stop"
                                    })
                                    .clicked()
                                {
                                    chosen = Some((item.backup.clone(), item.file.clone()));
                                }
                                ui.label(RichText::new(crate::process::format_bytes(item.size)).color(MUTED));
                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    let found = RichText::new(format!("{}  {}", when_text(Some(item.when)), item.who));
                                    ui.add(egui::Label::new(both_ways(ui, found)).truncate());
                                });
                            });
                        });
                    }
                });
        }
        if let Some((path, file)) = chosen {
            self.dialog = Some(Dialog::restore_one(*index, endpoint, &path, &file));
            close = true;
        }
        if choose_folder && self.open_server_at(*index, Some((Page::Backups, 3))) {
            self.show_backup_folder();
            close = true;
        }
        ui.button("Close").clicked() || close
    }

    fn settings_history_dialog(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        room: f32,
        items: &mut Vec<SavedSettings>,
        picked: &mut Option<usize>,
        pending: &mut Option<mpsc::Receiver<Vec<SavedSettings>>>,
    ) -> bool {
        let mut close = false;
        dialog_title(ui, "Go back to earlier settings");
        ui.label("This restores Hub and server settings. Game files, worlds and backups stay unchanged.");
        ui.label("The Hub keeps current permissions for web access, the Discord bot, tools and managed server administrators.");
        ui.label("If the Hub can't read the current settings, it resets these permissions.");
        settings_copies(ui, items, picked, pending, (room - 245.0).max(100.0));
        let stopped = self.engine.live().iter().all(|live| live.state == State::Stopped);
        if !stopped {
            ui.label(RichText::new("Stop every server first.").color(WARN));
        }
        ui.label(
            RichText::new("What you have now is added to this list first. The app then closes and opens again with the copy you chose.")
                .color(MUTED),
        );
        actions(ui, |ui| {
            let why = if stopped {
                "Choose a copy first"
            } else {
                "Stop every server first"
            };
            let chosen = picked.and_then(|i| items.get(i));
            if danger_if(ui, stopped && chosen.is_some(), "Restore and reopen")
                .on_disabled_hover_text(why)
                .clicked()
            {
                if let Some(item) = chosen {
                    match Config::restore_settings(&item.path) {
                        Ok(()) => {
                            (self.reopen, self.restore_staged) = (true, true);
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            close = true;
                        }
                        Err(error) => self.engine.toast(format!("Couldn't bring those settings back: {error}")),
                    }
                }
            }
            close |= ui.button("Cancel").clicked();
        });
        close
    }

    fn recovery_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, room: f32, dialog: &mut Dialog) {
        let Dialog::Recovery {
            problem,
            note,
            items,
            picked,
            pending,
            asking,
            cleaning,
        } = dialog
        else {
            return;
        };
        let mut reopen = false;
        let mut staged = false;
        match cleaning.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(done)) => {
                *cleaning = None;
                match done {
                    Ok(()) => reopen = true,
                    Err(error) => *note = Some(format!("Couldn't clean your settings file: {error}")),
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *cleaning = None;
                *note = Some("Cleaning stopped before it finished.".to_string());
            }
            _ => {}
        }
        dialog_title(ui, "Your settings need attention");
        ui.label(problem.as_str());
        ui.label(RichText::new("Nothing has been changed. Choose what to do next.").color(MUTED));
        ui.label(RichText::new(Config::folder().display().to_string()).color(MUTED));
        ui.add_space(6.0);
        settings_copies(ui, items, picked, pending, (room - 295.0).max(100.0));
        if let Some(text) = note {
            ui.label(RichText::new(text.as_str()).color(WARN));
        }
        ui.add_space(6.0);
        if cleaning.is_some() {
            super::theme::busy_line(ui, "Cleaning your settings file. This can take a while.");
            ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(200)));
        } else if let Some(choice) = *asking {
            let (question, yes) = match choice {
                RecoveryChoice::Copy => ("This replaces your settings with the chosen copy and keeps your current file if available. If the Hub can't read the current settings, it resets permissions for web access, the Discord bot, tools and managed server administrators.", "Yes, use this copy"),
                RecoveryChoice::Defaults => ("Your server files stay, but every setting here goes back to the start, including your list of servers. Your settings file is kept to one side. Only do this if you can't use a copy.", "Yes, start with defaults"),
                RecoveryChoice::Clean => ("This loads the file anyway and removes repeated entries, without resetting your settings. It can take a while. The large file is kept to one side.", "Yes, try cleaning"),
            };
            ui.label(RichText::new(question).color(WARN));
            actions(ui, |ui| {
                if danger(ui, yes).clicked() {
                    *asking = None;
                    let result = match choice {
                        RecoveryChoice::Copy => {
                            staged = true;
                            picked.and_then(|i| items.get(i)).map(|item| {
                                Config::restore_settings(&item.path).map_err(|error| format!("Couldn't use that copy: {error}"))
                            })
                        }
                        RecoveryChoice::Defaults => {
                            Some(Config::start_fresh().map_err(|error| format!("Couldn't move your settings file aside: {error}")))
                        }
                        RecoveryChoice::Clean => {
                            let (sender, receiver) = mpsc::channel();
                            std::thread::spawn(move || sender.send(Config::clean_settings()));
                            *cleaning = Some(receiver);
                            None
                        }
                    };
                    match result {
                        Some(Ok(())) => reopen = true,
                        Some(Err(problem)) => *note = Some(problem),
                        None => {}
                    }
                }
                if ui.button("Go back").clicked() {
                    *asking = None;
                }
            });
        } else {
            ui.horizontal(|ui| {
                if primary(ui, "Try again").clicked()
                    || (ui.memory(|m| m.focused().is_none()) && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    reopen = Config::readable();
                    *note = (!reopen).then(|| "It still can't be loaded.".to_string());
                }
                let chosen = picked.and_then(|i| items.get(i)).is_some();
                if danger_if(ui, chosen, "Use this copy")
                    .on_disabled_hover_text("Choose a copy first")
                    .clicked()
                {
                    *asking = Some(RecoveryChoice::Copy);
                }
                if super::theme::asked_later(ui, "config-oversized", std::time::Duration::from_secs(2), || Config::oversized)
                    .unwrap_or(false)
                    && danger(ui, "Try cleaning")
                        .on_hover_text("Removes repeated entries without resetting your settings")
                        .clicked()
                {
                    *asking = Some(RecoveryChoice::Clean);
                }
            });
            ui.horizontal(|ui| {
                if danger(ui, "Start with defaults")
                    .on_hover_text("Moves your settings file aside, keeping it, and begins again with no servers")
                    .clicked()
                {
                    *asking = Some(RecoveryChoice::Defaults);
                }
                if ui.button("Open settings folder").clicked() {
                    self.open_folder(&Config::folder().to_string_lossy());
                }
                if ui.button("Exit").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        }
        if reopen {
            self.reopen = true;
            self.restore_staged |= staged;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn mod_warning_dialog(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, dialog: &mut Dialog) -> bool {
        let Dialog::ModWarning {
            index,
            endpoint,
            findings,
            revision,
            hold_empty_mods,
            backup_age,
            backup_age_rx,
            backing_up,
            problem,
        } = dialog
        else {
            return false;
        };
        let index = *index;
        let server_name = name(&self.engine, index);

        match backup_age_rx.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(text)) => {
                *backup_age = Some(text);
                *backup_age_rx = None;
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *backup_age_rx = None;
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {
                ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(150)));
            }
            None => {}
        }

        match backing_up.as_ref().map(mpsc::Receiver::try_recv) {
            Some(Ok(true)) => {
                *backing_up = None;
                let Some(current) = self.engine.server(index).filter(|server| server.endpoint == *endpoint) else {
                    self.engine
                        .toast_only_with(crate::notices::Tone::Bad, "That server is gone. Nothing was started.");
                    return true;
                };
                *backup_age_rx = Some(read_backup_age(&current));
                if let Some(rev) = revision.clone() {
                    match self.engine.validate_mod_review_start(index, endpoint, &rev) {
                        Ok(()) => {
                            self.engine.start_mod_reviewed_in_background(index, endpoint.clone(), rev);
                            if self.engine.config().show_console_on_start {
                                self.open_server_at(index, Some((Page::Console, 0)));
                            }
                            return true;
                        }
                        Err(why) => {
                            *findings = self.engine.mod_launch_warnings(&current);
                            *revision = self.engine.mod_review_revision(&current);
                            *hold_empty_mods = current.hold_empty_mods;
                            *problem = Some(format!("Backup finished, but the server was not started: {why}"));
                        }
                    }
                } else {
                    *findings = self.engine.mod_launch_warnings(&current);
                    *revision = self.engine.mod_review_revision(&current);
                    *hold_empty_mods = current.hold_empty_mods;
                    *problem = Some("Backup finished, but single-start approval is unavailable for this server.".into());
                }
            }
            Some(Ok(false) | Err(mpsc::TryRecvError::Disconnected)) => {
                *backing_up = None;
                if let Some(current) = self.engine.server(index).filter(|server| server.endpoint == *endpoint) {
                    *backup_age_rx = Some(read_backup_age(&current));
                }
                *problem =
                    Some("Backup failed or was incomplete, so the server was not started. Check the console and Backups first.".into());
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {
                ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(100)));
            }
            None => {}
        }

        dialog_title(ui, format!("Review mods before starting {server_name}"));
        let has_problem = findings.iter().any(|finding| finding.severity == "problem");
        let mode_note = if *hold_empty_mods && has_problem {
            "The opt-in empty-list hold is on for this server. Automatic and unreviewed starts stay blocked; approval covers only this one unchanged launch."
        } else if *hold_empty_mods {
            "Review these mod changes before launching. One approval covers only this one unchanged launch."
        } else {
            "Warning mode is active (default). Automatic starts warn and continue; turn on the empty-list hold in Mods to block empty-list starts. One approval covers only this one unchanged launch."
        };
        ui.label(RichText::new(mode_note).color(MUTED));
        ui.add_space(4.0);

        egui::ScrollArea::vertical()
            .id_salt("mod-warning-findings")
            .max_height(180.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if findings.is_empty() {
                    ui.label(RichText::new("No mod warnings remain for the current settings.").color(MUTED));
                } else {
                    for finding in findings.iter().take(40) {
                        let (tag, colour) = match finding.severity {
                            "problem" => ("Hold", BAD),
                            "warning" => ("Warning", WARN),
                            _ => ("Note", MUTED),
                        };
                        ui.horizontal_wrapped(|ui| {
                            pill(ui, tag, colour);
                            ui.label(&finding.message);
                        });
                    }
                    if findings.len() > 40 {
                        ui.label(
                            RichText::new(format!("and {} more findings", findings.len() - 40))
                                .small()
                                .color(MUTED),
                        );
                    }
                }
            });

        ui.add_space(4.0);
        match backup_age.as_deref() {
            Some(text) => {
                ui.label(RichText::new(text).color(MUTED));
            }
            None if backup_age_rx.is_some() => {
                busy_line(ui, RichText::new("Checking latest world backup...").color(MUTED));
            }
            None => {}
        }

        if backing_up.is_some() {
            busy_line(ui, "Backing up before starting... Closing this window cancels the pending launch.");
        }
        if let Some(why) = problem.as_deref() {
            banner(ui, BAD, why, None);
        }

        let server_stopped = self.engine.state_of(index) == Some(State::Stopped);
        let busy_backup = backing_up.is_some();
        let disabled_reason = if busy_backup {
            Some("Waiting for the backup to finish")
        } else if !server_stopped {
            Some("Stop this server first before approving a single start")
        } else if revision.is_none() {
            Some("Single-start approval is unavailable until active mods or the server folder are restored")
        } else {
            None
        };
        let can_proceed = disabled_reason.is_none();

        ui.add_space(6.0);
        let mut close = false;
        actions(ui, |ui| {
            if danger_if(ui, can_proceed, "Continue once")
                .on_disabled_hover_text(disabled_reason.unwrap_or_default())
                .clicked()
            {
                if let Some(current) = self.engine.server(index).filter(|server| server.endpoint == *endpoint) {
                    if let Some(rev) = revision.clone() {
                        match self.engine.validate_mod_review_start(index, endpoint, &rev) {
                            Ok(()) => {
                                self.engine.start_mod_reviewed_in_background(index, endpoint.clone(), rev);
                                if self.engine.config().show_console_on_start {
                                    self.open_server_at(index, Some((Page::Console, 0)));
                                }
                                close = true;
                            }
                            Err(why) => {
                                *findings = self.engine.mod_launch_warnings(&current);
                                *revision = self.engine.mod_review_revision(&current);
                                *hold_empty_mods = current.hold_empty_mods;
                                *problem = Some(why);
                            }
                        }
                    }
                }
            }

            if ui
                .add_enabled(can_proceed, styled("Back up first", Look::Primary))
                .on_hover_text("Creates a full backup first, then revalidates and starts once if unchanged")
                .on_disabled_hover_text(disabled_reason.unwrap_or_default())
                .clicked()
            {
                if let Some(current) = self.engine.server(index).filter(|server| server.endpoint == *endpoint) {
                    if let Some(rev) = revision.clone() {
                        match self.engine.validate_mod_review_start(index, endpoint, &rev) {
                            Ok(()) => {
                                let (tx, rx) = mpsc::channel();
                                match self.engine.backup_as_at(
                                    index,
                                    Some(endpoint),
                                    crate::engine::BackupKind::Full,
                                    chrono::Local::now(),
                                    Some(tx),
                                ) {
                                    Ok(_) => {
                                        *problem = None;
                                        *backing_up = Some(rx);
                                        ctx.request_repaint();
                                    }
                                    Err(why) => {
                                        *problem = Some(format!("Backup could not start, so the server was not started: {why}"));
                                    }
                                }
                            }
                            Err(why) => {
                                *findings = self.engine.mod_launch_warnings(&current);
                                *revision = self.engine.mod_review_revision(&current);
                                *hold_empty_mods = current.hold_empty_mods;
                                *problem = Some(why);
                            }
                        }
                    }
                }
            }

            if ui.button("Review mods").clicked() {
                self.open_server_at(index, Some((Page::Mods, 0)));
                close = true;
            }

            close |= ui.button("Cancel").clicked();
        });
        close
    }
}

/// Why game settings can't be copied to a server in this state.
pub(super) fn cannot_take_a_copy(state: State) -> Option<&'static str> {
    match state {
        State::Stopped => None,
        State::Running | State::Starting | State::Stopping => Some("Stop it first"),
        _ => Some("Busy, try again when it's done"),
    }
}

/// Names the servers that run from the same install as one of `chosen`, whose settings a copy changes too. By the
/// folders as written, as pop-ups are drawn on every frame.
pub(super) fn also_changed(servers: &[Server], chosen: &[CopyTarget]) -> Option<String> {
    use crate::engine::contains_folder;
    let same = |a: &str, b: &str| {
        let (a, b) = (Path::new(a.trim()), Path::new(b.trim()));
        a == b || (contains_folder(a, b) && contains_folder(b, a))
    };
    let also: Vec<String> = servers
        .iter()
        .filter(|server| !server.folder.trim().is_empty() && !chosen.iter().any(|to| to.endpoint == server.endpoint))
        .filter(|server| chosen.iter().any(|to| same(&to.folder, &server.folder)))
        .map(|server| server.name.clone())
        .collect();
    let (run, they, their) = match also.len() {
        0 => return None,
        1 => ("runs", "it changes too and loses", "its"),
        _ => ("run", "they change too and lose", "their"),
    };
    let one = match chosen {
        [one] => one.name.as_str(),
        _ => "a chosen server",
    };
    Some(format!(
        "{} {run} from the same install as {one}, so {they} any changes waiting for {their} next start.",
        all_names(&also)
    ))
}

/// What a copy of `source`'s game settings leaves out, and which others it changes too.
fn copy_settings_notes(ui: &mut egui::Ui, source: &Server, also: Option<String>) {
    if !source.clone().take_queued(&crate::ini::LOCKED_FILES).is_empty() {
        ui.label(format!("Changes waiting for the next start of {} aren't copied.", source.name));
    }
    if let Some(also) = also {
        ui.label(RichText::new(also).color(WARN));
    }
}

/// Only the name is copied out, as pop-ups are drawn on every frame.
fn name(engine: &crate::engine::Engine, i: usize) -> String {
    engine.config().servers.get(i).map(|s| s.name.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{own_dir, OwnDir};
    use crate::ui::tests::{click_named, click_pos, confirm_named, dialog_frames, draw_headless, test_app, TALL};
    use std::fs;

    #[test]
    fn every_destructive_question_names_its_server() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        let endpoint = app.engine.server(1).unwrap().endpoint;
        let player = || ("a".repeat(32), "Rex".to_string());
        let questions = vec![
            Dialog::ConfirmBan {
                index: 1,
                id: player().0,
                name: player().1,
            },
            Dialog::ConfirmUnban {
                index: 1,
                id: player().0,
                name: player().1,
            },
            Dialog::ResetEvents(1),
            Dialog::ClearDownloads(1),
            Dialog::CleanMods(1),
            Dialog::UndoRestore {
                index: 1,
                endpoint: endpoint.clone(),
            },
            Dialog::ConfirmDinoWipe {
                index: 1,
                endpoint: endpoint.clone(),
            },
            Dialog::ResetPage { index: 1, group: 0 },
            Dialog::RemoveMods(1),
            Dialog::ResetMods {
                index: 1,
                endpoint: endpoint.clone(),
            },
            Dialog::RemoveMod {
                index: 1,
                id: 1,
                name: "Mod".into(),
            },
            Dialog::ConfirmPreset {
                index: 1,
                which: 0,
                review: Default::default(),
            },
            Dialog::restore(1, &endpoint, Path::new("none.zip")),
            Dialog::Wipe(1),
        ];
        for (n, question) in questions.into_iter().enumerate() {
            app.dialog = Some(question);
            let said = dialog_frames(&ctx, &mut app).text;
            assert!(said.contains("Ragnarok Cluster"), "question {n} doesn't name the server: {said}");
        }
    }

    #[test]
    fn a_refused_move_or_copy_keeps_what_was_typed_and_says_why() {
        for copy in [false, true] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let taken = app.engine.server(1).map(|s| s.folder).unwrap();
            let typed = if copy {
                "not a full path".to_string()
            } else {
                format!("{taken}also not a full path")
            };
            app.dialog = Some(if copy {
                Dialog::CopyServer {
                    index: 0,
                    name: "Copy".into(),
                    folder: typed.clone(),
                    with_files: true,
                    asked: Default::default(),
                }
            } else {
                Dialog::MoveFolder {
                    index: 0,
                    target: typed.clone(),
                    asked: Default::default(),
                }
            });
            dialog_frames(&ctx, &mut app);
            click_named(&ctx, TALL, if copy { "Copy" } else { "Move" }, &mut |ui| app.show_dialog(ui.ctx()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let problem = loop {
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()));
                match &app.dialog {
                    Some(Dialog::MoveFolder { target, asked, .. }) | Some(Dialog::CopyServer { folder: target, asked, .. })
                        if asked.problem.is_some() =>
                    {
                        assert_eq!(*target, typed, "kept to be corrected");
                        break asked.problem.clone();
                    }
                    None => break None,
                    _ => assert!(std::time::Instant::now() < deadline, "no answer"),
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert!(
                problem.is_some_and(|why| !why.is_empty()),
                "the pop-up stays with the reason (copy: {copy})"
            );
        }
        // A running server can't move, so it isn't offered.
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.live()[0].state = State::Running;
        app.dialog = Some(Dialog::MoveFolder {
            index: 0,
            target: "D:\\New".into(),
            asked: Default::default(),
        });
        assert!(dialog_frames(&ctx, &mut app).named("Move").is_some_and(|node| node.2));
    }

    #[test]
    fn a_search_ends_with_its_pop_up() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (_tx, found) = mpsc::channel();
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.dialog = Some(Dialog::find_player(0, &endpoint, ""));
        if let Some(Dialog::FindPlayer { pending, .. }) = &mut app.dialog {
            *pending = Some(Searching::from_parts(found, stop.clone()));
        }
        dialog_frames(&ctx, &mut app);
        assert!(!stop.load(std::sync::atomic::Ordering::Relaxed));
        click_named(&ctx, TALL, "Close", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_none() && stop.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn the_undo_question_says_how_long_ago_in_words() {
        let minutes = |minutes: u64| undo_age_text(Some(std::time::Duration::from_secs(minutes * 60)));
        assert_eq!(
            [minutes(0), minutes(1), minutes(12), minutes(60), minutes(150)],
            [
                "less than a minute ago",
                "1 minute ago",
                "12 minutes ago",
                "1 hour ago",
                "2 hours ago"
            ]
        );
        assert_eq!(undo_age_text(None), "at an unknown time");
    }

    #[test]
    fn the_api_question_names_the_other_servers_on_the_install() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine
            .config()
            .servers
            .iter_mut()
            .for_each(|s| s.folder = "C:\\Ark\\Shared".into());
        app.engine.config().servers[1].folder = "c:/ark/shared/".into();
        let server = app.engine.server(0).unwrap();
        app.dialog = Some(Dialog::RemoveApi(0, Box::new(server)));
        let said = dialog_frames(&ctx, &mut app).text;
        assert!(said.contains("Ragnarok Cluster") && !said.contains("profile"), "{said}");
    }

    #[test]
    fn backing_out_of_remove_with_drafts_goes_nowhere() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.settings.loaded_for = Some(0);
        app.settings.draft_for_test();
        assert!(app.has_removal_drafts(0));
        let server = app.engine.server(0).unwrap();
        app.dialog = Some(Dialog::remove(0, &server));
        assert!(dialog_frames(&ctx, &mut app).named("Go back to save").is_some());
        click_named(&ctx, TALL, "Cancel", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_none() && app.view == View::Home, "still where it was");
    }

    #[test]
    fn removing_the_first_of_two_links_with_one_name_says_alerts_stop() {
        for (at, stops) in [(0, true), (1, false)] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let hook = |name: &str| crate::config::NamedHook {
                name: name.into(),
                url: "https://example.org/x".into(),
                ..Default::default()
            };
            app.engine.config().hooks = vec![hook("Ops"), hook(" ops")];
            app.engine.config().servers[0].alerts[3].hook = "Ops".into();
            app.dialog = Some(Dialog::RemoveHook(at));
            let said = dialog_frames(&ctx, &mut app).text;
            assert_eq!(said.contains("will stop on every server"), stops, "{said}");
            click_named(&ctx, TALL, "Remove link", &mut |ui| app.show_dialog(ui.ctx()));
            assert_eq!(!app.engine.config().servers[0].alerts[3].enabled, stops, "and that is what happens");
        }
    }

    #[test]
    fn no_countdown_in_one_stop_leaves_the_saved_choice() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.dialog = Some(Dialog::stop(Some(0), false));
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Warn players with a countdown first", &mut |ui| {
            app.show_dialog(ui.ctx())
        });
        assert!(matches!(&app.dialog, Some(Dialog::Stop(plan)) if !plan.countdown));
        click_named(&ctx, TALL, "Stop", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_none(), "pressed");
        assert!(app.engine.config().stop_countdown, "later updates still warn players");
        // Stop options is where it is set.
        app.dialog = Some(Dialog::stop_options());
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Warn players with a countdown first", &mut |ui| {
            app.show_dialog(ui.ctx())
        });
        click_named(&ctx, TALL, "Save", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(!app.engine.config().stop_countdown);
    }

    #[test]
    fn a_countdown_is_never_silent() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.dialog = Some(Dialog::stop_options());
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Server chat", &mut |ui| app.show_dialog(ui.ctx()));
        click_named(&ctx, TALL, "Save", &mut |ui| app.show_dialog(ui.ctx()));
        let config = app.engine.config();
        assert!(config.countdown_chat || config.countdown_broadcast);
    }

    #[test]
    fn a_countdown_is_shown_as_it_will_run() {
        let ctx = egui::Context::default();
        let mut minutes = 5;
        let mut draw = |ui: &mut egui::Ui| _ = countdown_minutes(ui, &mut minutes);
        let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
        let at = drawn
            .nodes
            .iter()
            .find(|node| node.0 == egui::accesskit::Role::SpinButton)
            .and_then(|node| node.3)
            .unwrap()
            .center();
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        click_pos(&ctx, TALL, at, &mut draw);
        for events in [vec![egui::Event::Text("14".into())], vec![key(egui::Key::Enter)], vec![]] {
            draw_headless(&ctx, TALL, events, &mut draw);
        }
        assert_eq!(minutes, 10, "14 minutes run as 10");
    }

    #[test]
    fn the_arrow_keys_step_a_countdown_by_what_counts() {
        for (start, key, wanted) in [
            (5, egui::Key::ArrowUp, 10),
            (10, egui::Key::ArrowUp, 15),
            (10, egui::Key::ArrowDown, 5),
            (5, egui::Key::ArrowDown, 4),
            (4, egui::Key::ArrowUp, 5),
            (120, egui::Key::ArrowUp, 120),
        ] {
            let ctx = egui::Context::default();
            let mut minutes = start;
            let mut draw = |ui: &mut egui::Ui| _ = countdown_minutes(ui, &mut minutes);
            let drawn = draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            let at = drawn
                .nodes
                .iter()
                .find(|node| node.0 == egui::accesskit::Role::SpinButton)
                .and_then(|node| node.3)
                .unwrap()
                .center();
            click_pos(&ctx, TALL, at, &mut draw);
            draw_headless(
                &ctx,
                TALL,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                &mut draw,
            );
            draw_headless(&ctx, TALL, Vec::new(), &mut draw);
            assert_eq!(minutes, wanted, "{start} {key:?}");
        }
    }

    /// The countdown box with the pointer at its middle: draws a frame with `events` and gives the minutes after it.
    fn countdown_frames(start: u32) -> impl FnMut(Vec<egui::Event>) -> u32 {
        let ctx = egui::Context::default();
        let mut minutes = start;
        move |events| {
            draw_headless(&ctx, TALL, events, &mut |ui| _ = countdown_minutes(ui, &mut minutes));
            minutes
        }
    }

    fn countdown_box() -> egui::Pos2 {
        let mut minutes = 5;
        let drawn = draw_headless(&egui::Context::default(), TALL, Vec::new(), &mut |ui| {
            _ = countdown_minutes(ui, &mut minutes)
        });
        drawn
            .nodes
            .iter()
            .find(|node| node.0 == egui::accesskit::Role::SpinButton)
            .and_then(|node| node.3)
            .unwrap()
            .center()
    }

    #[test]
    fn a_countdown_typed_a_key_at_a_time_is_the_one_typed() {
        let at = countdown_box();
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let enter = || egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for (start, keys, wanted) in [
            (5, "60", 60),
            (15, "60", 60),
            (15, "120", 120),
            (5, "14", 10),
            (10, "3", 3),
            (14, "", 14),
        ] {
            let mut frame = countdown_frames(start);
            for events in [
                vec![],
                vec![egui::Event::PointerMoved(at)],
                vec![press(true)],
                vec![press(false)],
                vec![],
            ] {
                frame(events);
            }
            for key in keys.chars() {
                frame(vec![egui::Event::Text(key.to_string())]);
                frame(Vec::new());
            }
            frame(vec![enter()]);
            assert_eq!(
                (frame(Vec::new()), frame(Vec::new())),
                (wanted, wanted),
                "{keys} typed over {start}"
            );
        }
    }

    #[test]
    fn a_countdown_dragged_past_10_goes_on_and_rounds_when_let_go() {
        let at = countdown_box();
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let mut frame = countdown_frames(5);
        for events in [vec![], vec![egui::Event::PointerMoved(at)], vec![press(at, true)]] {
            frame(events);
        }
        let mut seen = vec![5];
        for step in 1..=20 {
            seen.push(frame(vec![egui::Event::PointerMoved(at + egui::vec2(4.0 * step as f32, 0.0))]));
        }
        assert!(
            seen.windows(2).all(|pair| pair[0] <= pair[1]),
            "it went back while dragged: {seen:?}"
        );
        assert!(*seen.last().unwrap() > 15, "{seen:?}");
        frame(vec![press(at + egui::vec2(80.0, 0.0), false)]);
        let (last, after) = (*seen.last().unwrap(), frame(Vec::new()));
        assert_eq!(after, schedule::round_countdown(last), "{seen:?}");
    }

    #[test]
    fn a_countdown_of_0_is_warned_about_and_kept() {
        let ctx = egui::Context::default();
        let mut minutes = 0;
        let said = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| _ = countdown_minutes(ui, &mut minutes)).text;
        assert!(said.contains("players get no warning"), "{said}");
        assert_eq!(minutes, 0);
    }

    #[test]
    fn letters_the_games_console_garbles_are_told_where_a_message_is_typed() {
        const SAID: &str = "ARK can't show letters like \u{e9} or \u{fc} in messages from the console.";
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for (reason, start, told) in [("for a wipe", "", 0), ("caf\u{e9}", "", 1), ("", "\u{5cf6} {time}", 1)] {
            let mut plan = StopPlan::new(None, None, false);
            (plan.loaded, plan.reason) = (true, reason.into());
            if !start.is_empty() {
                plan.texts.start = start.into();
            }
            app.dialog = Some(Dialog::Stop(plan));
            let text = dialog_frames(&ctx, &mut app).text;
            assert_eq!(text.matches(SAID).count(), told, "{reason:?} {start:?}: {text}");
        }
        app.dialog = None;
        let page = |app: &mut App, page: Page, tab: usize| {
            (app.view, app.page, app.tab) = (View::Server(0), page, tab);
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| match page {
                Page::Console => app.console_page(ui, 0),
                _ => app.messages_page(ui, 0),
            })
            .text
        };
        for (text, told) in [("Vote now", 0), ("Vote \u{5cf6}", 1)] {
            app.console.say = text.into();
            app.console.command = format!("ServerChat {text}");
            app.engine.config().servers[0].messages = vec![crate::config::Message {
                text: text.into(),
                ..Default::default()
            }];
            for (at, tab) in [(Page::Console, 0), (Page::Console, 1), (Page::Messages, 1)] {
                // The console's box makes room for the note on the frame after it is needed.
                page(&mut app, at, tab);
                let said = page(&mut app, at, tab);
                assert_eq!(said.matches(SAID).count(), told, "{text} on tab {tab}: {said}");
            }
        }
    }

    #[test]
    fn players_are_told_of_an_update_only_when_there_is_one() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let stock = crate::engine::DEFAULT_REASON;
        let reason = |app: &App| match &app.dialog {
            Some(Dialog::Stop(plan)) => plan.reason.clone(),
            _ => unreachable!(),
        };
        app.dialog = Some(Dialog::stop(None, true));
        assert!(!dialog_frames(&ctx, &mut app).text.contains(stock));
        assert_eq!(reason(&app), "");
        for expected in [stock, ""] {
            click_named(&ctx, TALL, "Update the server", &mut |ui| app.show_dialog(ui.ctx()));
            assert_eq!(reason(&app), expected);
        }
        // What the owner wrote stays, and Stop options shows the saved reason as it is.
        app.dialog = Some(Dialog::stop_options());
        dialog_frames(&ctx, &mut app);
        assert_eq!(reason(&app), stock);
        app.engine.config().shutdown_reason = "for a wipe".into();
        app.dialog = Some(Dialog::stop(None, true));
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Update the server", &mut |ui| app.show_dialog(ui.ctx()));
        assert_eq!(reason(&app), "for a wipe");
    }

    #[test]
    fn unticking_the_last_channel_ticks_chat_again() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.dialog = Some(Dialog::stop_options());
        dialog_frames(&ctx, &mut app);
        let ticked = |app: &App| match &app.dialog {
            Some(Dialog::Stop(plan)) => (plan.chat, plan.broadcast),
            _ => panic!("the pop-up closed"),
        };
        for (press, wanted) in [
            ("Server chat", (true, false)),
            ("Broadcast", (true, true)),
            ("Server chat", (false, true)),
            ("Broadcast", (true, false)),
        ] {
            click_named(&ctx, TALL, press, &mut |ui| app.show_dialog(ui.ctx()));
            assert_eq!(ticked(&app), wanted, "after {press}");
        }
    }

    #[test]
    fn a_first_click_to_wipe_does_not_pass_to_another_server() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine
            .config()
            .servers
            .iter_mut()
            .for_each(|s| (s.restart_enabled, s.auto_times) = (true, true));
        app.dialog = Some(Dialog::StartWipes { index: 0, first: None });
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Start wiping", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(dialog_frames(&ctx, &mut app).named("Wipe The Island PvE").is_some(), "armed");
        app.dialog = Some(Dialog::StartWipes { index: 1, first: None });
        let drawn = dialog_frames(&ctx, &mut app);
        assert!(drawn.named("Wipe Ragnarok Cluster").is_none() && drawn.named("Start wiping").is_some());
    }

    #[test]
    fn a_pop_up_in_the_place_of_another_and_the_restore_one_start_on_cancel() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let focused = |app: &mut App| {
            let drawn = dialog_frames(&ctx, app);
            let at = ctx
                .memory(|m| m.focused())
                .and_then(|id| ctx.read_response(id))
                .map(|response| response.rect.center())?;
            drawn
                .nodes
                .iter()
                .find(|node| node.0 == egui::accesskit::Role::Button && node.3.is_some_and(|rect| rect.contains(at)))
                .map(|node| node.1.clone())
        };
        app.dialog = Some(Dialog::KillAll);
        assert_eq!(focused(&mut app).as_deref(), Some("Cancel"));
        let tab = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw_headless(&ctx, TALL, vec![tab.clone()], &mut |ui| app.show_dialog(ui.ctx()));
        assert_eq!(focused(&mut app).as_deref(), Some("Close"));
        draw_headless(&ctx, TALL, vec![tab], &mut |ui| app.show_dialog(ui.ctx()));
        assert_eq!(focused(&mut app).as_deref(), Some("Force stop all"), "tabbed on");
        // Another question with the same shape, with no frame in between.
        app.dialog = Some(Dialog::DeleteCache);
        assert_eq!(focused(&mut app).as_deref(), Some("Cancel"));
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.dialog = Some(Dialog::Restore {
            index: 0,
            endpoint,
            path: "none.zip".into(),
            preview: Ok(RestorePreview {
                files: vec!["Game.ini".into()],
                ..Default::default()
            }),
            pick: 4,
            one: String::new(),
            search: String::new(),
            allow_other: true,
            loading: None,
        });
        assert_eq!(focused(&mut app).as_deref(), Some("Cancel"));
    }

    #[test]
    fn what_the_restore_pop_up_worked_out_goes_with_it() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.dialog = Some(Dialog::Restore {
            index: 0,
            endpoint,
            path: "none.zip".into(),
            preview: Ok(RestorePreview {
                files: vec!["abc.arkprofile".into()],
                ..Default::default()
            }),
            pick: RESTORE_ONE,
            one: String::new(),
            search: String::new(),
            allow_other: false,
            loading: None,
        });
        assert!(dialog_frames(&ctx, &mut app).text.contains("abc"), "the player is listed");
        assert!(
            matches!(&app.dialog, Some(Dialog::Restore { preview: Ok(preview), .. }) if preview.held.is_some() && preview.singles.is_some())
        );
        let kept = ctx.data(|d| (d.count::<(f64, Singles)>(), d.count::<(f64, [bool; RESTORE_CHOICES.len()])>()));
        assert_eq!(kept, (0, 0), "nothing is left in the window's own memory");
    }

    #[test]
    fn the_mod_reset_question_says_servers() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.dialog = Some(Dialog::ResetMods { index: 0, endpoint });
        let said = dialog_frames(&ctx, &mut app).text;
        assert!(
            said.contains("other servers on this install") && !said.contains("profile"),
            "{said}"
        );
    }

    #[test]
    fn the_stop_pop_up_says_who_is_online_and_what_stops() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        {
            let mut live = app.engine.live();
            live[1].state = State::Running;
            live[1].players = (0..3)
                .map(|n| crate::logwatch::Player {
                    name: format!("P{n}"),
                    id: n.to_string(),
                    profile: String::new(),
                })
                .collect();
        }
        app.dialog = Some(Dialog::stop(None, false));
        let said = dialog_frames(&ctx, &mut app).text;
        assert!(said.contains("3 players online on 1 running server: Ragnarok Cluster"), "{said}");
    }

    #[test]
    fn cancel_has_the_keyboard_when_a_pop_up_opens() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let focused = |ctx: &egui::Context, app: &mut App| {
            let drawn = draw_headless(ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()));
            let rect = ctx
                .memory(|m| m.focused())
                .and_then(|id| ctx.read_response(id))
                .map(|response| response.rect)?;
            drawn
                .nodes
                .iter()
                .find(|node| node.3.is_some_and(|node| node.contains(rect.center()) && node.width() < 200.0))
                .map(|node| node.1.clone())
        };
        for (dialog, safe) in [
            (Dialog::KillAll, "Cancel"),
            (Dialog::DeleteCache, "Cancel"),
            (
                Dialog::UnsavedRaw {
                    endpoint: app.endpoint_of(0).unwrap(),
                    destination: None,
                },
                "Keep editing",
            ),
        ] {
            app.dialog = None;
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()));
            app.dialog = Some(dialog);
            dialog_frames(&ctx, &mut app);
            assert_eq!(focused(&ctx, &mut app).as_deref(), Some(safe));
        }
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        app.settings = Default::default();
        app.dialog = Some(Dialog::KillAll);
        dialog_frames(&ctx, &mut app);
        app.engine.live()[0].state = State::Running;
        draw_headless(&ctx, TALL, vec![enter], &mut |ui| app.show_dialog(ui.ctx()));
        assert!(
            app.dialog.is_none() && app.engine.state_of(0) == Some(State::Running),
            "Enter backs out"
        );
        // A pop-up with a box to type in keeps the cursor there.
        app.dialog = Some(Dialog::MessagePlayer {
            index: 0,
            id: "a".into(),
            name: "Rex".into(),
            text: String::new(),
        });
        dialog_frames(&ctx, &mut app);
        draw_headless(&ctx, TALL, vec![egui::Event::Text("hello".into())], &mut |ui| {
            app.show_dialog(ui.ctx())
        });
        assert!(matches!(&app.dialog, Some(Dialog::MessagePlayer { text, .. }) if text == "hello"));
    }

    fn tick_all(app: &mut App) {
        if let Some(Dialog::CopyToAll { targets, .. }) = &mut app.dialog {
            targets.iter_mut().for_each(|target| target.2 = true);
        }
    }

    #[test]
    fn copied_alerts_bring_their_link_or_say_they_go_nowhere() {
        use crate::webhooks::ALERTS;
        for link in [true, false] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            app.engine.config().servers[0].webhook_url = if link { "https://example.org/hook".into() } else { String::new() };
            draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.alerts_page(ui, 0));
            click_named(&ctx, TALL, "Copy these alerts to all servers", &mut |ui| app.alerts_page(ui, 0));
            tick_all(&mut app);
            let (said, _) = confirm_named(&ctx, &mut app, "Copy");
            assert!(app.dialog.is_none(), "copied");
            let target = app.engine.server(1).unwrap();
            let toasts: Vec<_> = crate::engine::lock(&app.engine.toasts).iter().cloned().collect();
            let crashes = ALERTS.iter().find(|(kind, _)| *kind == crate::webhooks::Alert::Failed).unwrap().1;
            if link {
                assert_eq!(
                    target.webhook_url, "https://example.org/hook",
                    "a server with no link of its own gets the one the alerts use"
                );
                assert!(!toasts.iter().any(|toast| toast.tone == crate::notices::Tone::Bad), "{toasts:?}");
            } else {
                let told = toasts.iter().any(|toast| {
                    toast.tone == crate::notices::Tone::Bad && toast.text.contains("Ragnarok Cluster") && toast.text.contains(crashes)
                });
                assert!(told, "alerts left on with nowhere to go are named: {toasts:?}");
                assert!(
                    said.contains("Ragnarok Cluster") && said.contains(crashes),
                    "said before, too: {said}"
                );
            }
        }
    }

    #[test]
    fn a_list_copy_starts_with_no_server_and_only_replaces_when_asked_twice() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.copy_list(0, "ban list", Server::ban_list);
        let drawn = dialog_frames(&ctx, &mut app);
        assert!(
            drawn.named("Replace").is_some_and(|node| node.2) && drawn.named("Merge").is_some_and(|node| node.2),
            "nothing is ticked, so neither can be pressed"
        );
        click_named(&ctx, TALL, "Ragnarok Cluster", &mut |ui| app.show_dialog(ui.ctx()));
        click_named(&ctx, TALL, "Replace", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_some(), "one click replaces nothing");
        assert!(dialog_frames(&ctx, &mut app).named("Replace the ban list on 1 server").is_some());
        click_named(&ctx, TALL, "Merge", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_none());
    }

    fn pending_removal(app: &mut App) -> mpsc::Sender<Result<PreparedDeletion, String>> {
        let server = app.engine.server(0).unwrap();
        let (tx, reply) = mpsc::channel();
        let mut dialog = Dialog::remove(0, &server);
        if let Dialog::Remove {
            with_files,
            preview,
            pending,
            ..
        } = &mut dialog
        {
            *with_files = true;
            *preview = RemovalPreview::Ready(Vec::new());
            *pending = Some(RemovalPreparation {
                reply,
                discard_drafts: false,
            });
        }
        app.dialog = Some(dialog);
        tx
    }

    #[test]
    fn reg_f4_a_close_held_by_a_removal_calls_off_the_update_restart() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        let _tx = pending_removal(&mut app);
        app.update_restart = true;
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(app.removal_preparing());
        // A later click on X asks as any close does, rather than restarting; the bell still offers the restart.
        assert!(!app.update_restart);
    }

    #[test]
    fn install_check_blocks_close_and_restore_but_escape_cancels_it() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        let tx = pending_removal(&mut app);
        let server = app.engine.server(0).unwrap();
        assert!(app.file_work_running());
        assert!(!app.start_restore_work(server.clone(), |_, _| panic!("restore must not start")));
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let mut closed = ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx()));
        closed.textures_delta.clear();
        assert!(closed.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|cmd| matches!(cmd, egui::ViewportCommand::CancelClose)));
        assert!(app.removal_preparing(), "closing must not replace the removal dialog");
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        ctx.run_ui(raw, |ui| app.show_dialog(ui.ctx())).textures_delta.clear();
        assert!(app.dialog.is_none() && !app.file_work_running());
        assert!(tx.send(Err("late reply".into())).is_err());
        assert_eq!(app.engine.server(0).unwrap().endpoint, server.endpoint);
    }

    #[test]
    fn a_disconnected_install_check_leaves_the_profile_and_reports_the_problem() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        drop(pending_removal(&mut app));
        ctx.run_ui(egui::RawInput::default(), |ui| app.show_dialog(ui.ctx()))
            .textures_delta
            .clear();
        assert!(
            matches!(app.dialog, Some(Dialog::Remove { pending: None, problem: Some(ref why), .. }) if why.contains("stopped unexpectedly"))
        );
        assert_eq!(app.engine.server(0).unwrap().endpoint, endpoint);
    }

    #[cfg(windows)]
    #[test]
    fn dismissing_wins_over_a_prepared_install_removal_ready_in_the_same_frame() {
        for by_close in [false, true] {
            let ctx = egui::Context::default();
            let mut app = super::super::tests::test_app(&ctx);
            let root = own_dir("cancel-removal");
            let install = root.join("server");
            std::fs::create_dir_all(install.join("ShooterGame")).unwrap();
            app.engine.use_test_settings_target(&root.join("app").join("config.json"));
            {
                let mut config = app.engine.config();
                config.no_save = false;
                config.servers[0].folder = install.to_string_lossy().into_owned();
            }
            let server = app.engine.server(0).unwrap();
            let plan = app.engine.prepare_install_deletion(&server).unwrap();
            let tx = pending_removal(&mut app);
            let dismiss = if by_close {
                let at = dialog_frames(&ctx, &mut app).centre("Close");
                let press = |pressed| egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                draw_headless(&ctx, TALL, vec![egui::Event::PointerMoved(at), press(true)], &mut |ui| {
                    app.show_dialog(ui.ctx())
                });
                press(false)
            } else {
                egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }
            };
            assert!(tx.send(Ok(plan)).is_ok());
            if by_close {
                draw_headless(&ctx, TALL, vec![], &mut |ui| app.show_dialog(ui.ctx()));
                assert!(app.dialog.is_some(), "the pending click must finish first");
            }
            draw_headless(&ctx, TALL, vec![dismiss], &mut |ui| app.show_dialog(ui.ctx()));
            assert!(app.dialog.is_none());
            assert_eq!(app.engine.server(0).unwrap().endpoint, server.endpoint);
            assert!(install.is_dir(), "the ready plan was dropped without deleting anything");
            assert!(
                app.engine.prepare_install_deletion(&server).is_ok(),
                "cancellation releases the install claim"
            );
        }
    }

    #[test]
    fn a_foreign_or_legacy_restore_requires_keyboard_accessible_consent() {
        for owner in [None, Some("other")] {
            let ctx = egui::Context::default();
            let mut allow_other = false;
            let mut ready = false;
            let mut consent_id = None;
            let events = |events| egui::RawInput {
                events,
                ..Default::default()
            };
            ctx.run_ui(events(vec![]), |ui| {
                let (consented, response) = restore_consent(ui, "mine", owner, &mut allow_other);
                ready = consented;
                consent_id = response.map(|response| response.id);
            })
            .textures_delta
            .clear();
            assert!(!ready, "there is no opt-in by default");
            ctx.memory_mut(|m| m.request_focus(consent_id.expect("the consent control is present")));
            ctx.run_ui(
                events(vec![egui::Event::Key {
                    key: egui::Key::Space,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }]),
                |ui| {
                    ready = restore_consent(ui, "mine", owner, &mut allow_other).0;
                },
            )
            .textures_delta
            .clear();
            assert!(allow_other && ready, "the focused consent control accepts Space");
        }
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut allow_other = false;
            let (ready, consent) = restore_consent(ui, "mine", Some("mine"), &mut allow_other);
            assert!(ready && consent.is_none(), "no override is needed for a matching owner");
        })
        .textures_delta
        .clear();
    }

    #[test]
    fn a_backup_search_shows_why_an_unverified_run_has_no_results() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        app.engine.live()[0].state = State::Running;
        app.dialog = Some(Dialog::find_player(0, &endpoint, "player"));
        ctx.run_ui(egui::RawInput::default(), |ui| app.show_dialog(ui.ctx()))
            .textures_delta
            .clear();
        assert!(
            matches!(app.dialog, Some(Dialog::FindPlayer { pending: None, problem: Some(ref why), .. })
            if why.contains("no verified file locations"))
        );
    }

    /// Draws the open question and returns every text in it with its place.
    fn texts(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Vec<(String, egui::Rect)> {
        fn add(shape: &egui::Shape, found: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| add(shape, found)),
                egui::Shape::Text(text) => found.push((
                    text.galley.text().to_string(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                _ => {}
            }
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 900.0));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| app.show_dialog(ui.ctx()),
        );
        output.textures_delta.clear();
        let mut found = Vec::new();
        output.shapes.iter().for_each(|shape| add(&shape.shape, &mut found));
        found
    }

    fn press(ctx: &egui::Context, app: &mut App, label: &str) {
        (0..3).for_each(|_| drop(texts(ctx, app, Vec::new())));
        let pos = texts(ctx, app, Vec::new())
            .into_iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("no {label}"))
            .1
            .center();
        texts(ctx, app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            texts(
                ctx,
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                }],
            );
        }
    }

    #[test]
    fn the_ban_question_offers_every_server() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = own_dir("ux17-ui");
        let lists: Vec<PathBuf> = app
            .engine
            .config()
            .servers
            .iter_mut()
            .enumerate()
            .map(|(i, s)| {
                s.folder = root.join(i.to_string()).display().to_string();
                s.ban_list()
            })
            .collect();
        let id = "0123456789abcdef0123456789abcdef".to_string();
        let banned = |at: usize| crate::banlist::read(&lists[at]).is_ok_and(|ids| ids.contains(&id));
        let wait = |done: &dyn Fn() -> bool| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            done()
        };
        app.dialog = Some(Dialog::ConfirmBan {
            index: 0,
            id: id.clone(),
            name: "Griefer".into(),
        });
        press(&ctx, &mut app, "Ban on every server");
        assert!(wait(&|| banned(0) && banned(1)), "one press bans them everywhere");
        assert!(app.dialog.is_none());
        app.dialog = Some(Dialog::ConfirmUnban {
            index: 0,
            id: id.clone(),
            name: "Griefer".into(),
        });
        press(&ctx, &mut app, "Unban on every server");
        assert!(wait(&|| !banned(0) && !banned(1)));
    }

    #[test]
    fn a_wipe_question_names_the_place_a_junction_leads_to() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let root = own_dir("pri414");
        let (install, outside) = (root.join("install"), root.join("someone-elses"));
        let saves = {
            let mut config = app.engine.config();
            config.servers[0].folder = install.display().to_string();
            config.servers[0].saves_dir()
        };
        std::fs::create_dir_all(saves.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        if !crate::paths::junction(&saves, &outside) {
            eprintln!("skipped: couldn't make a junction");
            return;
        }
        app.dialog = Some(Dialog::Wipe(0));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let named = loop {
            let named = texts(&ctx, &mut app, Vec::new())
                .iter()
                .any(|(text, _)| text.contains("someone-elses"));
            if named || std::time::Instant::now() > until {
                break named;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(named, "the operator confirms the real location");
        // Saves where they seem to be need no word about it.
        assert_eq!(crate::paths::led_elsewhere(&outside.join("SavedArks"), &outside), None);
    }

    #[test]
    fn a_restore_question_follows_the_original_server_after_an_index_shift() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        let endpoint = app.engine.server(1).unwrap().endpoint;
        app.dialog = Some(Dialog::Restore {
            index: 1,
            endpoint: endpoint.clone(),
            path: "offline.zip".into(),
            preview: Ok(RestorePreview {
                files: vec!["Game.ini".into()],
                ..Default::default()
            }),
            pick: 4,
            one: String::new(),
            search: String::new(),
            allow_other: true,
            loading: None,
        });
        let draw = |app: &mut App| {
            ctx.run_ui(egui::RawInput::default(), |ui| app.show_dialog(ui.ctx()))
                .textures_delta
                .clear()
        };
        app.engine.remove_server(0).unwrap();
        draw(&mut app);
        assert!(matches!(app.dialog, Some(Dialog::Restore { index: 0, endpoint: ref kept, allow_other: true, .. }) if kept == &endpoint));
        app.engine.remove_server(0).unwrap();
        draw(&mut app);
        assert!(app.dialog.is_none(), "consent never transfers to another server");
    }

    #[test]
    fn removal_preview_does_not_wait_for_the_worker_and_distinguishes_failure() {
        let ctx = egui::Context::default();
        let server = Server::default();
        let (tx, rx) = mpsc::channel();
        let mut preview = RemovalPreview::Reading(rx);
        preview.read(&ctx, &server);
        assert!(matches!(preview, RemovalPreview::Reading(_)));
        assert!(tx.send(vec![(PathBuf::from("backup"), false)]).is_ok());
        preview.read(&ctx, &server);
        assert!(matches!(preview, RemovalPreview::Ready(ref paths) if paths.as_slice() == [(PathBuf::from("backup"), false)]));
        let (tx, rx) = mpsc::channel();
        drop(tx);
        preview = RemovalPreview::Reading(rx);
        preview.read(&ctx, &server);
        assert!(matches!(preview, RemovalPreview::Failed));
    }

    #[test]
    fn a_refused_dino_wipe_does_not_confirm_or_report_success() {
        let ctx = egui::Context::default();
        let app = super::super::tests::test_app(&ctx);
        let endpoint = app.engine.server(0).unwrap().endpoint;
        assert!(!app.request_dino_wipe(0, &endpoint));
        let toasts = crate::engine::lock(&app.engine.toasts);
        assert!(toasts
            .iter()
            .any(|toast| toast.tone == crate::notices::Tone::Bad && toast.text == "The server isn't running"));
    }

    #[test]
    fn full_settings_copy_rejects_an_empty_or_unreadable_source() {
        let dir = own_dir("copy-ini-inputs");
        assert!(crate::engine::settings_copy_sources(&dir)
            .unwrap_err()
            .contains("0 copied, 2 missing"));
        std::fs::write(dir.join("Game.ini"), b"[S]\nA=1").unwrap();
        assert_eq!(
            crate::engine::settings_copy_sources(&dir).unwrap(),
            [("Game.ini", b"[S]\nA=1".to_vec())]
        );
        std::fs::create_dir(dir.join("GameUserSettings.ini")).unwrap();
        assert!(crate::engine::settings_copy_sources(&dir).unwrap_err().contains("1 unreadable"));
    }

    #[test]
    fn a_name_searches_for_the_ids_of_anyone_called_that() {
        let entry = |name: &str, profile: &str, id: &str| HistoryEntry {
            name: name.into(),
            profile: profile.into(),
            id: id.into(),
            ..HistoryEntry::default()
        };
        let history = [
            entry("Rex", "", "AAA"),
            entry("Other", "Rexy", "BBB"),
            entry("Rex two", "", ""),
            entry("Nobody", "", "CCC"),
        ];
        assert_eq!(
            search_words(" REX ", &history),
            ["aaa", "bbb", "rex"],
            "a missing ID must never become a blank search"
        );
        assert!(search_words("  ", &[]).is_empty());
    }

    #[test]
    fn a_restore_offers_undo_only_for_what_undo_puts_back() {
        assert!(restored_message(2, false).contains("You can undo this"));
        let mods_only = restored_message(0, true);
        assert!(mods_only.contains("mod list") && !mods_only.contains("You can undo"), "{mods_only}");
        let both = restored_message(3, true);
        assert!(both.contains("not the mod list"), "{both}");
        assert!(!restored_message(0, false).contains("undo"));
    }

    #[test]
    fn the_restore_question_says_the_mod_list_cant_be_undone() {
        assert!(undo_note(&Pick::ModData).contains("mod list"), "{}", undo_note(&Pick::ModData));
        assert!(!undo_note(&Pick::World).contains("mod list"));
    }

    fn world_backup(name: &str, contents: &[u8]) -> (OwnDir, Server, Targets, PathBuf) {
        let root = own_dir(name);
        let server = Server {
            endpoint: "one".into(),
            map: "Map".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            ..Server::default()
        };
        let targets = Targets::of(&server);
        fs::create_dir_all(&targets.saves).unwrap();
        fs::write(targets.saves.join("Map.ark"), "played").unwrap();
        let backup = root.join("Map_01.01.2026_00.00.00.zip");
        crate::backup::zip_of(&backup, [("Map.ark", contents)], None, zip::write::SimpleFileOptions::default());
        (root, server, targets, backup)
    }

    #[test]
    fn undo_leaves_a_server_setup_it_didnt_stage_alone() {
        let (_root, server, targets, backup) = world_backup("undo-stale", b"backup");
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Config::default()
            },
            false,
        );
        assert_eq!(backup::restore(&backup, &targets, &Pick::World).unwrap(), 1);
        // Left from an earlier setup restore that couldn't be read.
        fs::write(targets.staged_settings(), "not settings").unwrap();
        assert!(undo_last_restore(&engine, 0).is_ok());
        assert_eq!(fs::read_to_string(targets.saves.join("Map.ark")).unwrap(), "played");
        assert_eq!(
            fs::read_to_string(targets.staged_settings()).unwrap(),
            "not settings",
            "not this undo's to use"
        );
    }

    #[test]
    fn a_chosen_import_follows_its_server_by_id_not_by_place() {
        let server = |id: &str| Server {
            endpoint: id.into(),
            ..Server::default()
        };
        let mut servers = vec![server("a"), server("b"), server("c")];
        assert_eq!(index_of(&servers, "c"), Some(2));
        // A is removed: C is now where B was, and nothing is where C was.
        servers.remove(0);
        assert_eq!(index_of(&servers, "c"), Some(1));
        servers.remove(0);
        servers.push(server("d"));
        assert_eq!(
            index_of(&servers, "b"),
            None,
            "a removed server's choice finds no one, not the server that took its place"
        );
        assert_eq!(index_of(&servers, ""), None);
    }

    #[test]
    fn a_full_settings_copy_clears_the_waiting_edits_of_every_profile_on_the_install() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        let root = own_dir("copy-queue");
        // Servers 0 and 1 share one install. Server 2, somewhere else, is copied from.
        app.engine.add_server(Server::default());
        let waiting = [[
            "GameUserSettings.ini".to_string(),
            "ServerSettings".to_string(),
            "B".to_string(),
            "9".to_string(),
        ]];
        for (index, folder) in [(0, "shared"), (1, "shared"), (2, "other")] {
            let mut config = app.engine.config();
            config.servers[index].folder = root.join(folder).to_string_lossy().into_owned();
            config.servers[index].pending_ini = waiting.to_vec();
        }
        for (index, value) in [(0, 1), (2, 2)] {
            let server = app.engine.server(index).unwrap();
            std::fs::create_dir_all(server.ini_dir()).unwrap();
            std::fs::write(
                server.ini_dir().join("GameUserSettings.ini"),
                format!("[ServerSettings]\nB={value}\n"),
            )
            .unwrap();
        }
        let copy = |app: &mut App, expected: &str| {
            app.copy_settings(&app.engine.server(2).unwrap(), &app.engine.server(1).unwrap());
            let waited = std::time::Instant::now();
            while [0, 1, 2].iter().any(|i| app.engine.state_of(*i) != Some(State::Stopped))
                || !crate::engine::lock(&app.engine.toasts)
                    .iter()
                    .any(|toast| toast.text.contains(expected))
            {
                assert!(
                    waited.elapsed() < std::time::Duration::from_secs(20),
                    "copy did not report: {expected}"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let target_ini = app.engine.server(1).unwrap().ini_dir().join("GameUserSettings.ini");
        let saved_path = root.join("app").join("config.json");
        app.engine.use_test_settings_target(&saved_path);
        assert!(app.engine.config().no_save);
        copy(&mut app, "Saving settings is switched off");
        {
            let config = app.engine.config();
            assert!(
                config.servers.iter().all(|s| s.pending_ini == waiting),
                "saving disabled: all three queues must remain unchanged"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&target_ini).unwrap(),
            "[ServerSettings]\nB=1\n",
            "saving disabled: the INI must not change"
        );
        assert!(!saved_path.exists());

        app.engine.config().no_save = false;
        copy(&mut app, "has no Game.ini, so that file stayed as it was");
        let config = app.engine.config();
        assert!(config.servers[1].pending_ini.is_empty(), "the target's own");
        assert!(
            config.servers[0].pending_ini.is_empty(),
            "a sibling would replay the old value over the copy at its next start"
        );
        assert_eq!(config.servers[2].pending_ini, waiting, "the source wasn't written");
        drop(config);
        let saved: Config = serde_json::from_slice(&std::fs::read(&saved_path).unwrap()).unwrap();
        assert!(saved.servers[0].pending_ini.is_empty() && saved.servers[1].pending_ini.is_empty());
        assert_eq!(saved.servers[2].pending_ini, waiting);
        assert_eq!(
            crate::ini::get(&std::fs::read_to_string(&target_ini).unwrap(), "ServerSettings", "B").as_deref(),
            Some("2")
        );
    }

    #[test]
    fn a_later_restore_leaves_no_stale_queue_note_for_its_undo() {
        let (_root, server, targets, backup) = world_backup("undo-stale-note", b"backup");
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![Server {
                    pending_ini: Vec::new(),
                    ..server.clone()
                }],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        // An earlier settings restore set these aside.
        crate::config::QueuedEdits {
            ini: waiting.to_vec(),
            ..Default::default()
        }
        .store(&targets.queue_note())
        .unwrap();
        // A restore that brings nothing back keeps the undo it left, and so its note.
        assert_eq!(backup::restore(&backup, &targets, &Pick::One("Nothing.ini".into())).unwrap(), 0);
        assert!(targets.queue_note().exists());
        // A world restore makes a new undo, which those edits don't belong to.
        assert_eq!(backup::restore(&backup, &targets, &Pick::World).unwrap(), 1);
        assert!(!targets.queue_note().exists(), "the old note must not follow the new undo");
        undo_last_restore(&engine, 0).unwrap();
        assert!(
            engine.config().servers[0].pending_ini.is_empty(),
            "undoing the world restore must not queue the old edits"
        );
    }

    #[test]
    fn two_undo_archives_of_the_same_size_have_different_identities() {
        let (_root, _, targets, backup) = world_backup("undo-identity", b"played");
        assert_eq!(targets.undo_identity().unwrap(), "", "no undo, no identity");
        assert_eq!(backup::restore(&backup, &targets, &Pick::World).unwrap(), 1);
        let first = targets.undo_identity().unwrap();
        // The same file restored over itself makes an undo of the same size, as fast as the clock allows.
        assert_eq!(backup::restore(&backup, &targets, &Pick::World).unwrap(), 1);
        let second = targets.undo_identity().unwrap();
        assert!(!first.is_empty() && !second.is_empty() && first != second, "{first} {second}");
        // An undo archive that is there but can't be read has no identity, rather than a size-and-time one that
        // could pass the note over and lose its edits: the undo waits, touching nothing.
        let undo = targets.found_undo().expect("the restore made an undo");
        fs::write(&undo, "not a zip").unwrap();
        assert!(targets.undo_identity().is_err(), "an unreadable undo has no identity");
    }

    #[test]
    fn a_note_made_for_another_undo_is_ignored_by_this_one() {
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let (_root, server, targets, backup) = world_backup("note-other-undo", b"backup");
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save: true,
                ..Config::default()
            },
            false,
        );
        assert_eq!(backup::restore(&backup, &targets, &Pick::World).unwrap(), 1);
        // A note left by some other undo, say one whose removal failed when this undo was made.
        let stale = crate::config::QueuedEdits {
            ini: waiting.to_vec(),
            archive: "1:2".into(),
            ..Default::default()
        };
        stale.store(&targets.queue_note()).unwrap();
        undo_last_restore(&engine, 0).unwrap();
        assert!(engine.config().servers[0].pending_ini.is_empty(), "it isn't this undo's");
    }

    #[test]
    fn a_note_that_cant_be_written_leaves_the_edits_waiting() {
        let root = own_dir("note-fail");
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let server = Server {
            endpoint: "one".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("config.json"));
        let targets = Targets::of(&server);
        // A folder where the note should go, so writing it fails.
        std::fs::create_dir_all(targets.queue_note()).unwrap();
        assert!(!set_aside_waiting(&engine, 0, &targets, &["Game.ini"], 1));
        assert_eq!(
            engine.config().servers[0].pending_ini,
            waiting,
            "nothing is dropped before it is safe"
        );
    }

    #[test]
    fn a_settings_restore_sets_aside_the_edits_of_every_server_on_the_install() {
        use std::fs;
        let root = own_dir("restore-shared");
        let edit = |value: &str| vec![["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), value.to_string()]];
        let folder = root.join("server").to_string_lossy().into_owned();
        let server = |id: &str, folder: &str, value: &str| Server {
            name: id.into(),
            endpoint: id.into(),
            folder: folder.into(),
            pending_ini: edit(value),
            ..Server::default()
        };
        let other = root.join("other").to_string_lossy().into_owned();
        let servers = vec![
            server("one", &folder, "5"),
            server("two", &folder, "6"),
            server("three", &other, "7"),
        ];
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.use_test_settings_target(&root.join("app").join("config.json"));
        {
            let mut config = app.engine.config();
            (config.no_save, config.servers) = (false, servers.clone());
        }
        while app.engine.live().len() < 3 {
            app.engine.add_server(Server::default());
        }
        app.engine.config().servers = servers.clone();
        let targets = Targets::of(&servers[0]);
        fs::create_dir_all(&targets.ini).unwrap();
        fs::write(targets.ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();
        let folder = servers[0].backups_dir();
        fs::create_dir_all(&folder).unwrap();
        let backup = folder.join(format!("{}_01.01.2026_00.00.00.zip", servers[0].map));
        crate::backup::zip_of(
            &backup,
            [("Game.ini", b"[S]\nRate=2\n")],
            None,
            zip::write::SimpleFileOptions::default(),
        );
        let pending = |app: &App| {
            app.engine
                .config()
                .servers
                .iter()
                .take(3)
                .map(|s| s.pending_ini.clone())
                .collect::<Vec<_>>()
        };
        let idle = |app: &App| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while app.backups.restore_running() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        assert!(app.restore_now(servers[0].clone(), &backup, Pick::Settings, true));
        idle(&app);
        assert_eq!(
            fs::read_to_string(targets.ini.join("Game.ini")).unwrap(),
            "[S]\nRate=2\n",
            "restored: {:?}",
            crate::engine::lock(&app.engine.toasts)
        );
        assert_eq!(
            pending(&app),
            [vec![], vec![], edit("7")],
            "nothing is left to write over the restored file, and another install's edits stay"
        );
        // Undo brings each server's own edits back.
        assert!(app.start_restore_work(servers[0].clone(), |engine, server| {
            let held = engine.reserve_restore(&server.endpoint, None, false)?;
            undo_last_restore(engine, held.index)
        }));
        idle(&app);
        assert_eq!(fs::read_to_string(targets.ini.join("Game.ini")).unwrap(), "[S]\nRate=1\n");
        assert_eq!(pending(&app), [edit("5"), edit("6"), edit("7")]);
    }

    /// A server with an edit waiting for its next start, whose Game.ini was just restored, with the edit set aside.
    fn restored_with_a_waiting_edit(
        name: &str,
        no_save: bool,
    ) -> (OwnDir, std::sync::Arc<crate::engine::Engine>, Targets, [[String; 4]; 1]) {
        use std::fs;
        let root = own_dir(name);
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let server = Server {
            endpoint: "one".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![server.clone()],
                no_save,
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        let targets = Targets::of(&server);
        fs::create_dir_all(&targets.ini).unwrap();
        fs::write(targets.ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();
        let backup = root.join("Map_01.01.2026_00.00.00.zip");
        crate::backup::zip_of(
            &backup,
            [("Game.ini", b"[S]\nRate=2\n")],
            None,
            zip::write::SimpleFileOptions::default(),
        );
        assert_eq!(backup::restore(&backup, &targets, &Pick::One("Game.ini".into())).unwrap(), 1);
        assert!(set_aside_waiting(&engine, 0, &targets, &["Game.ini"], 1));
        (root, engine, targets, waiting)
    }

    #[test]
    fn the_queue_is_saved_without_the_edits_only_after_their_note_is_written() {
        let failed_saves = |engine: &crate::engine::Engine| {
            crate::engine::lock(&engine.toasts)
                .iter()
                .filter(|t| t.contains("Could not save settings"))
                .count()
        };
        let (_root, engine, targets, waiting) = restored_with_a_waiting_edit("note-before-save", false);
        // The helper has already been through the order once; put the edit back and do it by hand, every save failing.
        engine
            .restore_waiting(
                0,
                crate::config::QueuedEdits {
                    ini: waiting.to_vec(),
                    ..Default::default()
                },
            )
            .unwrap();
        engine.fail_saves.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::engine::lock(&engine.toasts).clear();
        let taken = engine.take_waiting_for(0, &["Game.ini"]);
        assert_eq!(taken.ini, waiting, "everything that was waiting");
        assert_eq!(failed_saves(&engine), 0, "taking must not save: the edits aren't in a note yet");
        keep_set_aside(&targets, taken, 1).unwrap();
        engine.save();
        assert_eq!(failed_saves(&engine), 1, "saved once the note is there");
    }

    #[test]
    fn undo_keeps_its_note_while_the_settings_cant_be_saved_with_the_edits() {
        // Settings held from saving, as after a recovery, count as not saved.
        let (_root, engine, targets, waiting) = restored_with_a_waiting_edit("undo-nosave", false);
        engine.config().no_save = true;
        let said = undo_last_restore(&engine, 0).unwrap();
        assert!(said.contains("couldn't be saved"), "{said}");
        assert!(targets.queue_note().exists(), "the edits are only in memory, so the note stays");
        assert_eq!(engine.config().servers[0].pending_ini, waiting);
        // A save that fails does the same.
        let (_root, engine, targets, _) = restored_with_a_waiting_edit("undo-failsave", false);
        engine.fail_saves.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(undo_last_restore(&engine, 0).unwrap().contains("couldn't be saved"));
        assert!(targets.queue_note().exists());
    }

    #[test]
    fn undoing_a_settings_restore_brings_back_the_edits_it_dropped() {
        use std::fs;
        let root = own_dir("undo-queue");
        let waiting = [["Game.ini".to_string(), "S".to_string(), "Rate".to_string(), "5".to_string()]];
        let server = Server {
            endpoint: "one".into(),
            folder: root.join("server").to_string_lossy().into_owned(),
            pending_ini: waiting.to_vec(),
            ..Server::default()
        };
        let engine = crate::engine::Engine::new(
            Config {
                servers: vec![server.clone()],
                ..Config::default()
            },
            false,
        );
        let targets = Targets::of(&server);
        // The edit was queued while the server ran, and the disk file never held it.
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        fs::create_dir_all(&targets.ini).unwrap();
        fs::write(targets.ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();
        let backup = root.join("Map_01.01.2026_00.00.00.zip");
        crate::backup::zip_of(
            &backup,
            [("Game.ini", b"[S]\nRate=2\n")],
            None,
            zip::write::SimpleFileOptions::default(),
        );
        // What a restore of that file does with the queue.
        assert_eq!(backup::restore(&backup, &targets, &Pick::One("Game.ini".into())).unwrap(), 1);
        assert!(set_aside_waiting(&engine, 0, &targets, &["Game.ini"], 1));
        assert!(
            engine.config().servers[0].pending_ini.is_empty(),
            "the old edit mustn't be written over the restored file"
        );
        // A note that can't be trusted stops the undo before it is used up, and stays.
        let good = fs::read(targets.queue_note()).unwrap();
        fs::write(targets.queue_note(), "damaged").unwrap();
        assert!(undo_last_restore(&engine, 0).is_err());
        assert!(backup::can_undo(&targets), "the undo wasn't consumed");
        assert_eq!(fs::read_to_string(targets.ini.join("Game.ini")).unwrap(), "[S]\nRate=2\n");
        assert_eq!(fs::read_to_string(targets.queue_note()).unwrap(), "damaged", "kept, not deleted");
        fs::write(targets.queue_note(), good).unwrap();
        undo_last_restore(&engine, 0).unwrap();
        assert_eq!(fs::read_to_string(targets.ini.join("Game.ini")).unwrap(), "[S]\nRate=1\n");
        assert_eq!(
            engine.config().servers[0].pending_ini,
            waiting,
            "the edit that only the queue held is back"
        );
        assert!(!targets.queue_note().exists(), "used up");
    }

    #[test]
    fn found_files_are_named_in_words() {
        let history = [HistoryEntry {
            name: "Rex".into(),
            id: "abc".into(),
            ..HistoryEntry::default()
        }];
        assert_eq!(found_label("ABC.arkprofile", &history), "Player: Rex");
        assert_eq!(found_label("555.arktribe", &history), "Tribe: 555");
        assert_eq!(found_label("abc.arktributetribe", &history), "Uploads: Rex");
    }

    #[test]
    fn restore_choices_are_each_shown_once_and_offered_by_what_the_backup_holds() {
        let mut shown: Vec<usize> = RESTORE_GROUPS.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        shown.sort_unstable();
        assert_eq!(shown, (0..RESTORE_CHOICES.len()).collect::<Vec<_>>());
        let files: Vec<String> = ["1.arkprofile", "9.arktribe", "Game.ini"].map(String::from).into();
        let held = held_choices(&files);
        let names: Vec<&str> = (0..held.len()).filter(|&c| held[c]).map(|c| RESTORE_CHOICES[c].0).collect();
        assert_eq!(
            names,
            [
                "Everything",
                "All player and tribe data",
                "One player or tribe",
                "Settings files",
                "All player profiles",
                "All tribes"
            ]
        );
        assert!(
            held_choices(&[]).iter().filter(|h| **h).count() == 1,
            "only the list choice stays without files"
        );
    }

    #[test]
    fn a_mod_list_alone_can_be_restored() {
        let files: Vec<String> = ["Map.ark", "Map.mods"].map(String::from).into();
        assert!(held_choices(&files)[6], "the mod list alone offers mod data and mod list");
        assert!(pick_of(6) == Pick::ModData);
        let nested: Vec<String> = ["Map.ark", "clusters/c/x.mods"].map(String::from).into();
        assert!(!held_choices(&nested)[6], "only the list at the top of the backup counts");
    }

    #[test]
    fn only_player_data_can_be_restored_into_a_running_server() {
        assert!(safe_while_running("0002.arkprofile"));
        assert!(safe_while_running("123.arktributetribe"));
        assert!(!safe_while_running("123.arktribe"));
        assert!(!safe_while_running("TheIsland_WP.ark"));
    }

    /// Copies every setting from one server to another and waits for it to finish.
    fn copy_all(app: &mut App, from: usize, to: usize) {
        app.copy_settings(&app.engine.server(from).unwrap(), &app.engine.server(to).unwrap());
        let waited = std::time::Instant::now();
        while app.engine.state_of(to) != Some(State::Stopped) && waited.elapsed() < std::time::Duration::from_secs(20) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Two servers in their own folders under a new `root`, with `admin0`/`join0` and `admin1`/`join1` as passwords.
    fn two_servers(ctx: &egui::Context, name: &str) -> (App, OwnDir) {
        let app = crate::ui::tests::test_app(ctx);
        let root = own_dir(name);
        for (n, server) in app.engine.config().servers.iter_mut().take(2).enumerate() {
            server.folder = root.join(n.to_string()).to_string_lossy().into_owned();
            (server.rcon_password, server.server_password) = (format!("admin{n}"), format!("join{n}"));
        }
        (app, root)
    }

    #[test]
    fn an_empty_settings_file_is_copied_empty_so_the_target_still_gets_new_server_settings() {
        let ctx = egui::Context::default();
        let (mut app, _root) = two_servers(&ctx, "copy-empty");
        let (source, target) = (app.engine.server(0).unwrap(), app.engine.server(1).unwrap());
        std::fs::create_dir_all(source.ini_dir()).unwrap();
        std::fs::write(source.ini_dir().join("GameUserSettings.ini"), "").unwrap();
        copy_all(&mut app, 0, 1);
        assert_eq!(std::fs::read_to_string(target.ini_dir().join("GameUserSettings.ini")).unwrap(), "");
    }

    #[test]
    fn a_full_copy_between_servers_on_one_install_leaves_their_shared_file_alone() {
        let ctx = egui::Context::default();
        let (mut app, _root) = two_servers(&ctx, "copy-shared");
        let shared = app.engine.config().servers[0].folder.clone();
        app.engine.config().servers[1].folder = shared;
        let file = app.engine.server(0).unwrap().ini_dir().join("GameUserSettings.ini");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = "[ServerSettings]\nServerAdminPassword=admin0\nServerPassword=join0\n";
        std::fs::write(&file, text).unwrap();
        copy_all(&mut app, 0, 1);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            text,
            "the source's own file must not get the target's passwords"
        );
    }

    #[test]
    fn a_full_settings_copy_keeps_the_target_servers_own_passwords() {
        let ctx = egui::Context::default();
        let (mut app, _root) = two_servers(&ctx, "copy-all");
        let (source, target) = (app.engine.server(0).unwrap(), app.engine.server(1).unwrap());
        std::fs::create_dir_all(source.ini_dir()).unwrap();
        std::fs::write(
            source.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nServerAdminPassword=admin0\nServerPassword=join0\nXPMultiplier=3\n",
        )
        .unwrap();
        copy_all(&mut app, 0, 1);
        let copied = std::fs::read_to_string(target.ini_dir().join("GameUserSettings.ini")).unwrap();
        let value = |key: &str| crate::ini::get(&copied, "ServerSettings", key);
        assert_eq!(
            (value("ServerAdminPassword").as_deref(), value("ServerPassword").as_deref()),
            (Some("admin1"), Some("join1")),
            "{copied}"
        );
        assert_eq!(value("XPMultiplier").as_deref(), Some("3"), "the settings themselves are copied");
    }
}

#[cfg(test)]
mod pick_tests {
    use super::*;
    use crate::paths::own_dir;
    use crate::ui::tests::{click_named, dialog_frames, test_app, TALL};
    use std::fs;

    #[test]
    fn a_typed_path_is_read_as_people_write_it() {
        let home = Path::new("/home/ark");
        assert_eq!(typed_path("  ", Some(home)), None);
        assert_eq!(typed_path("/srv/a.ini", Some(home)), Some(PathBuf::from("/srv/a.ini")));
        assert_eq!(
            typed_path(" '/srv/my maps/a.ini' ", Some(home)),
            Some(PathBuf::from("/srv/my maps/a.ini"))
        );
        assert_eq!(typed_path("\"/srv/a.ini\"", None), Some(PathBuf::from("/srv/a.ini")));
        assert_eq!(typed_path("~/maps/a.ini", Some(home)), Some(home.join("maps/a.ini")));
        assert_eq!(typed_path("~", Some(home)), Some(home.to_path_buf()));
        assert_eq!(typed_path("~/a", None), Some(PathBuf::from("~/a")), "no home to put there");
        assert_eq!(
            typed_path("file:///srv/my%20maps/%C3%A9.ini", None),
            Some(PathBuf::from("/srv/my maps/é.ini")),
            "pasted from a file manager"
        );
        assert_eq!(typed_path("file:///a%2", None), Some(PathBuf::from("/a%2")));
    }

    fn finish_copy_dialog(ctx: &egui::Context, app: &mut crate::ui::App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.dialog.is_some() {
            let drawn = crate::ui::tests::dialog_frames(ctx, app);
            assert!(std::time::Instant::now() < deadline, "copy did not finish: {}", drawn.text);
            std::thread::yield_now();
        }
    }

    #[test]
    fn copy_mods_dialog_previews_filters_and_confirms_replace() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        let (from, to) = {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![101, 102, 103];
            config.servers[0].passive_mods = vec![102];
            config.servers[0].disabled_mods = vec![103];
            config.servers[0].mod_names.insert(101, "Structures".into());
            config.servers[0].mod_names.insert(102, "Cosmetics".into());
            config.servers[0].mod_names.insert(103, "Paused".into());
            config.servers[1].mods = vec![101, 999];
            config.servers[1].mod_names.insert(999, "Old Only".into());
            (config.servers[0].endpoint.clone(), config.servers[1].endpoint.clone())
        };
        app.dialog = Some(Dialog::copy_mods(1, to.clone(), Some(from.clone())));

        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("Copy mods into Ragnarok Cluster"), "{}", drawn.text);
        assert!(drawn.text.contains("2 mods to add, 2 kept"), "{}", drawn.text);
        assert!(drawn.text.contains("Cosmetics") && drawn.text.contains("Paused"), "{}", drawn.text);

        // Exclude passive mods: preview updates live.
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Include passive mods (1)", &mut |ui| {
            app.show_dialog(ui.ctx())
        });
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("1 mod to add, 2 kept, 1 skipped"), "{}", drawn.text);

        // Switch to Replace: preview shows removal and requires two clicks.
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Replace", &mut |ui| app.show_dialog(ui.ctx()));
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("1 mod to remove"), "{}", drawn.text);
        assert!(drawn.text.contains("Old Only"), "{}", drawn.text);

        // First click asks for confirmation without modifying target yet.
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Replace mods", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_some(), "first click arms confirmation");
        assert_eq!(app.engine.config().servers[1].mods, [101, 999]);
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.named("Yes, replace mods").is_some(), "{}", drawn.text);

        // Changing only the target invalidates the old confirmation and updates the diff.
        app.engine.config().servers[1].mods.push(777);
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("2 mods to remove"), "{}", drawn.text);
        assert!(drawn.named("Yes, replace mods").is_none());
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Replace mods", &mut |ui| app.show_dialog(ui.ctx()));

        // Second click applies the replacement with passive excluded.
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Yes, replace mods", &mut |ui| {
            app.show_dialog(ui.ctx())
        });
        finish_copy_dialog(&ctx, &mut app);
        let config = app.engine.config();
        assert_eq!(config.servers[1].mods, [101, 103]);
        assert!(config.servers[1].passive_mods.is_empty());
        assert_eq!(config.servers[1].disabled_mods, [103]);
    }

    #[test]
    fn copy_mods_dialog_shows_running_restart_notice_and_handles_empty_or_matching_source() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        let (from, to) = {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![500];
            config.servers[0].mod_names.insert(500, "Dragontopia Helper".into());
            (config.servers[0].endpoint.clone(), config.servers[1].endpoint.clone())
        };
        app.engine.live()[1].state = State::Running;
        app.unlocked = Some(to.clone());
        app.dialog = Some(Dialog::copy_mods(1, to.clone(), Some(from.clone())));

        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(
            drawn
                .text
                .contains("Ragnarok Cluster is running. Copied mods apply after a restart."),
            "{}",
            drawn.text
        );
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Copy mods", &mut |ui| app.show_dialog(ui.ctx()));
        finish_copy_dialog(&ctx, &mut app);
        assert_eq!(app.engine.config().servers[1].mods, [500]);
        assert!(
            crate::engine::lock(&app.engine.toasts)
                .iter()
                .any(|t| t.text.contains("Changes apply after a restart.")),
            "restart notice toasted"
        );

        // Opening again when already identical disables the main button.
        app.dialog = Some(Dialog::copy_mods(1, to.clone(), Some(from.clone())));
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("already matches"), "{}", drawn.text);
        assert!(drawn.named("Copy mods").is_some_and(|node| node.2), "no-op is disabled");

        // Opening with an empty source server disables the main button.
        app.engine.config().servers[0].mods.clear();
        app.dialog = Some(Dialog::copy_mods(1, to, Some(from)));
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("has no mods to copy"), "{}", drawn.text);
        assert!(drawn.named("Copy mods").is_some_and(|node| node.2), "empty source disabled");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_picker_takes_a_typed_path_without_opening_a_dialog() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let size = egui::vec2(1000.0, 700.0);
        let opened = std::sync::Arc::new(AtomicBool::new(false));
        let seen = opened.clone();
        let mut got = None;
        let frame = |events: Vec<egui::Event>, got: &mut Option<PathBuf>| {
            crate::ui::tests::draw_headless(&ctx, size, events, &mut |ui| {
                if let Some(path) = finished_pick(ui.ctx(), "typed-test") {
                    *got = Some(path);
                }
            })
        };
        assert!(start_pick(
            &ctx,
            "typed-test",
            Box::new(move || {
                seen.store(true, Ordering::SeqCst);
                None
            })
        ));
        assert!(!start_pick(&ctx, "typed-test", Box::new(|| None)), "one question at a time");
        // A pop-up measures itself unseen on its first frame.
        frame(Vec::new(), &mut got);
        let shown = frame(Vec::new(), &mut got);
        assert!(shown.text.contains("Type its full path") && got.is_none());
        assert!(
            shown.nodes.iter().any(|(_, name, disabled, _)| name == "OK" && *disabled),
            "nothing typed yet"
        );
        frame(vec![egui::Event::Text("/srv/ark/Game.ini".into())], &mut got);
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![enter], &mut got);
        assert_eq!(got.take(), Some(PathBuf::from("/srv/ark/Game.ini")));
        assert!(!opened.load(Ordering::SeqCst), "no dialog was opened for it");
        frame(Vec::new(), &mut got);
        assert!(got.is_none(), "the answer is given once");
        assert!(
            start_pick(&ctx, "typed-test", Box::new(|| None)),
            "and the question can be asked again"
        );
    }

    #[test]
    fn confirm_dino_wipe_follows_its_server_across_reorder_and_closes_when_removed() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        let ep0 = app.engine.config().servers[0].endpoint.clone();
        app.dialog = Some(Dialog::ConfirmDinoWipe {
            index: 0,
            endpoint: ep0.clone(),
        });
        // Reorder servers so the original index 0 moves to index 1.
        app.engine.config().servers.swap(0, 1);
        let drawn = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(drawn.text.contains("The Island PvE"), "{}", drawn.text);
        assert!(matches!(app.dialog, Some(Dialog::ConfirmDinoWipe { index: 1, .. })));
        // Removing that server closes the dialog without acting on another server.
        app.engine.config().servers.remove(1);
        crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(app.dialog.is_none());
        let toasts: Vec<String> = crate::engine::lock(&app.engine.toasts).iter().map(|t| t.text.clone()).collect();
        assert!(toasts.iter().any(|t| t.contains("That server is gone")), "{toasts:?}");
    }

    #[test]
    fn positional_actions_close_if_a_different_server_takes_the_slot() {
        for dialog in [
            Dialog::Wipe(1),
            Dialog::Kill(1),
            Dialog::stop(Some(1), true),
            Dialog::CopySettings { from: 0, to: 1 },
        ] {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            app.dialog = Some(dialog);
            dialog_frames(&ctx, &mut app);
            assert!(app.dialog.is_some());
            app.engine.config().servers.swap(0, 1);
            dialog_frames(&ctx, &mut app);
            assert!(app.dialog.is_none());
            assert!(crate::engine::lock(&app.engine.toasts)
                .iter()
                .any(|t| t.text.contains("server list changed")));
        }
    }

    #[test]
    fn a_missing_copy_target_is_identified_before_confirming() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.copy_list(0, "ban list", Server::ban_list);
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Ragnarok Cluster", &mut |ui| app.show_dialog(ui.ctx()));
        app.engine.config().servers[1].endpoint = crate::config::new_id();
        let shown = dialog_frames(&ctx, &mut app);
        assert!(shown.text.contains("Ragnarok Cluster is no longer available"), "{}", shown.text);
        assert!(shown.named("Merge").is_some_and(|node| node.2));
        assert!(shown.named("Replace").is_some_and(|node| node.2));
    }

    #[test]
    fn copy_to_all_resolves_targets_by_endpoint_across_reorder() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        let target_ep = app.engine.config().servers[1].endpoint.clone();
        app.engine.config().servers[0].max_players = 55;
        app.engine.config().servers[1].max_players = 10;
        app.dialog = Some(Dialog::CopyToAll {
            index: 0,
            what: "Scheduled messages",
            copy: |from, to| to.max_players = from.max_players,
            targets: vec![(1, "Ragnarok Cluster".into(), true)],
            link: false,
        });
        // First frame captures source and target endpoints.
        crate::ui::tests::dialog_frames(&ctx, &mut app);
        // A window close question can cover the copy while the list changes.
        app.ask_to_close();
        dialog_frames(&ctx, &mut app);
        app.engine.config().servers.swap(0, 1);
        click_named(&ctx, TALL, "Keep it open", &mut |ui| app.show_dialog(ui.ctx()));
        crate::ui::tests::confirm_named(&ctx, &mut app, "Copy");
        let config = app.engine.config();
        let target = config.servers.iter().find(|s| s.endpoint == target_ep).unwrap();
        assert_eq!(target.max_players, 55, "original target endpoint should receive the copy");
    }

    #[test]
    fn game_settings_go_to_every_chosen_server_after_one_confirmation() {
        use crate::engine::{lock, State};
        let ctx = egui::Context::default();
        let dir = own_dir("copy-game-settings");
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        app.engine.use_test_settings_target(&dir.join("app").join("config.json"));
        for name in ["Runs", "Shares", "No folder", "Aberration"] {
            app.engine.add_server(Server {
                name: name.into(),
                endpoint: name.into(),
                ..Server::default()
            });
        }
        for (n, folder) in ["0", "1", "2", "0", "", "5"].into_iter().enumerate() {
            let mut config = app.engine.config();
            let server = &mut config.servers[n];
            server.folder = if folder.is_empty() {
                String::new()
            } else {
                dir.join(folder).display().to_string()
            };
            if !folder.is_empty() {
                std::fs::create_dir_all(server.ini_dir()).unwrap();
                let rate = if folder == "0" { 4 } else { 1 };
                let text = format!("[ServerSettings]\nXPMultiplier={rate}\n");
                std::fs::write(server.ini_dir().join("GameUserSettings.ini"), text).unwrap();
            }
        }
        app.engine.live()[2].state = State::Running;
        let files: Vec<_> = app
            .engine
            .config()
            .servers
            .iter()
            .map(|s| s.ini_dir().join("GameUserSettings.ini"))
            .collect();
        let rate = |n: usize| crate::ini::get(&std::fs::read_to_string(&files[n]).unwrap(), "ServerSettings", "XPMultiplier");

        let source = app.engine.server(0).unwrap();
        for name in ["Copy", crate::ui::menus::COPY_GAME_SETTINGS] {
            click_named(&ctx, TALL, name, &mut |ui| app.copy_items(ui, 0, &source));
        }
        let ticked = |app: &App| -> Vec<String> {
            let Some(Dialog::CopyGameSettings { targets, .. }) = &app.dialog else {
                panic!("the tick list isn't open");
            };
            targets.iter().filter(|target| target.2).map(|target| target.1.clone()).collect()
        };
        assert!(ticked(&app).is_empty(), "nothing is chosen for the owner");
        let shown = dialog_frames(&ctx, &mut app);
        assert!(shown.named("Copy").unwrap().2, "nothing to copy to yet");
        for (name, why) in [
            ("Runs", "Stop it first"),
            ("Shares", "Uses the same settings files"),
            ("No folder", "Choose its install folder first"),
        ] {
            assert!(shown.named(name).unwrap().2, "{name} can't be ticked");
            assert!(shown.text.contains(why), "{name}: {}", shown.text);
        }
        click_named(&ctx, TALL, "All servers", &mut |ui| app.show_dialog(ui.ctx()));
        assert_eq!(ticked(&app), ["Ragnarok Cluster", "Aberration"]);

        // One that starts meanwhile drops out by itself.
        app.engine.live()[5].state = State::Running;
        dialog_frames(&ctx, &mut app);
        assert_eq!(ticked(&app), ["Ragnarok Cluster"]);
        app.engine.live()[5].state = State::Stopped;
        click_named(&ctx, TALL, "Aberration", &mut |ui| app.show_dialog(ui.ctx()));

        let (_, again) = crate::ui::tests::confirm_named(&ctx, &mut app, "Copy");
        assert_eq!(again.as_deref(), Some("Replace settings on 2 servers"));
        assert!(app.dialog.is_none(), "asked once for all of them");
        let said =
            "Game settings copied to Ragnarok Cluster and Aberration. The Island PvE has no Game.ini, so that file stayed as it was.";
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !lock(&app.engine.toasts).iter().any(|toast| toast.text == said) {
            assert!(std::time::Instant::now() < end, "{:?}", lock(&app.engine.toasts));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!([1, 2, 5].map(rate), ["4", "1", "4"].map(|rate| Some(rate.to_owned())));
    }

    #[test]
    fn a_copy_names_what_else_it_changes_what_it_leaves_out_and_who_has_unsaved_text() {
        use crate::engine::lock;
        let ctx = egui::Context::default();
        let dir = own_dir("copy-game-settings-notes");
        let mut app = crate::ui::tests::test_app(&ctx);
        app.engine.use_test_settings_target(&dir.join("app").join("config.json"));
        for name in ["Sibling", "Drafts"] {
            app.engine.add_server(Server {
                name: name.into(),
                endpoint: name.into(),
                ..Server::default()
            });
        }
        for (n, folder) in ["0", "1", "1/", "3"].into_iter().enumerate() {
            let mut config = app.engine.config();
            let server = &mut config.servers[n];
            server.folder = dir.join("").display().to_string() + folder;
            std::fs::create_dir_all(server.ini_dir()).unwrap();
            std::fs::write(server.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=1\n").unwrap();
        }
        let waits = "Changes waiting for the next start of The Island PvE aren't copied.";
        let also = |other: &str| {
            format!("Sibling runs from the same install as {other}, so it changes too and loses any changes waiting for its next start.")
        };
        let (one, any) = (also("Ragnarok Cluster"), also("a chosen server"));
        let said = |app: &mut App, dialog: Dialog| {
            app.dialog = Some(dialog);
            let text = dialog_frames(&ctx, app).text;
            (text.contains(waits), [&one, &any].map(|also| text.contains(also)))
        };
        let single = || Dialog::CopySettings { from: 0, to: 1 };
        let several = |on: bool| Dialog::CopyGameSettings {
            index: 0,
            targets: vec![
                (1, "Ragnarok Cluster".into(), on),
                (2, "Sibling".into(), false),
                (3, "Drafts".into(), on),
            ],
        };
        assert_eq!(said(&mut app, single()), (false, [true, false]));
        app.dialog = None;
        app.show_dialog(&ctx);
        let edit = ["GameUserSettings.ini", "ServerSettings", "XPMultiplier", "9"].map(String::from);
        app.engine.config().servers[0].pending_ini = vec![edit];
        assert_eq!(said(&mut app, single()), (true, [true, false]));
        app.dialog = None;
        app.show_dialog(&ctx);
        assert_eq!(
            said(&mut app, several(false)),
            (true, [false; 2]),
            "nothing chosen, so nobody else changes"
        );
        app.dialog = None;
        app.show_dialog(&ctx);
        assert_eq!(said(&mut app, several(true)), (true, [false, true]));

        app.settings.loaded_for = Some(3);
        app.settings.loaded_endpoint = Some(app.engine.server(3).unwrap().endpoint);
        app.settings.draft_for_test();
        let (_, again) = crate::ui::tests::confirm_named(&ctx, &mut app, "Copy");
        assert_eq!(again.as_deref(), Some("Replace settings on 2 servers"));
        let told = |text: &str| lock(&app.engine.toasts).iter().any(|toast| toast.text.starts_with(text));
        let unsaved = "Save or discard your edits on the Raw files and Game data tabs of Drafts first";
        assert!(told(unsaved), "{:?}", lock(&app.engine.toasts));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !told("Game settings copied to Ragnarok Cluster.") {
            assert!(std::time::Instant::now() < end, "{:?}", lock(&app.engine.toasts));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn copy_mods_keeps_revision_warning_visible_across_frames() {
        let ctx = egui::Context::default();
        let mut app = crate::ui::tests::test_app(&ctx);
        app.screenshot = None;
        let (from, to) = {
            let mut config = app.engine.config();
            config.servers[0].mods = vec![101];
            config.servers[1].mods = vec![202];
            (config.servers[0].endpoint.clone(), config.servers[1].endpoint.clone())
        };
        app.dialog = Some(Dialog::copy_mods(1, to, Some(from)));
        crate::ui::tests::dialog_frames(&ctx, &mut app);
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Replace", &mut |ui| app.show_dialog(ui.ctx()));
        crate::ui::tests::click_named(&ctx, crate::ui::tests::TALL, "Replace mods", &mut |ui| app.show_dialog(ui.ctx()));
        app.engine.config().servers[1].mods.push(303);
        let frame1 = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(frame1.text.contains("The mod lists changed."), "{}", frame1.text);
        let frame2 = crate::ui::tests::dialog_frames(&ctx, &mut app);
        assert!(
            frame2.text.contains("The mod lists changed."),
            "notice must persist on next frame: {}",
            frame2.text
        );
    }

    #[test]
    fn mod_warning_review_mods_opens_mods_page_and_cancel_does_nothing() {
        let ctx = egui::Context::default();
        let dir = own_dir("mod-warning-review-mods");
        let folder = dir.0.join("srv");
        fs::create_dir_all(&folder).unwrap();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.engine.config().servers[0].folder = folder.display().to_string();
        let server = app.engine.server(0).unwrap();
        app.engine.seed_modded_ready_run(&server);
        let findings = app.engine.mod_launch_warnings(&server);
        let revision = app.engine.mod_review_revision(&server);
        app.dialog = Some(Dialog::mod_warning(0, &server, findings, revision));

        let shown = dialog_frames(&ctx, &mut app);
        assert!(shown.text.contains("Review mods before starting The Island PvE"), "{}", shown.text);
        for action in ["Review mods", "Back up first", "Continue once", "Cancel"] {
            assert!(shown.named(action).is_some_and(|node| !node.2), "missing action {action}");
        }

        click_named(&ctx, TALL, "Review mods", &mut |ui| app.show_dialog(ui.ctx()));
        assert!(app.dialog.is_none());
        assert!(app.view == View::Server(0));
        assert!(app.page == Page::Mods);
        assert_eq!(app.engine.state_of(0), Some(State::Stopped));
        assert!(crate::engine::lock(&app.engine.toasts).is_empty());
    }

    #[test]
    fn mod_warning_back_up_first_requires_success_and_revalidates_before_launch() {
        let ctx = egui::Context::default();
        let dir = own_dir("mod-warning-backup-gate");
        let folder = dir.0.join("srv");
        fs::create_dir_all(&folder).unwrap();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.engine.config().servers[0].folder = folder.display().to_string();
        let server = app.engine.server(0).unwrap();
        app.engine.seed_modded_ready_run(&server);

        // 1. Backup failure (no saves on disk): must stay open and never launch.
        let findings = app.engine.mod_launch_warnings(&server);
        let revision = app.engine.mod_review_revision(&server);
        app.dialog = Some(Dialog::mod_warning(0, &server, findings.clone(), revision.clone()));
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Back up first", &mut |ui| app.show_dialog(ui.ctx()));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut text = String::new();
        while std::time::Instant::now() < end {
            text = dialog_frames(&ctx, &mut app).text;
            if text.contains("Backup failed or was incomplete") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(text.contains("Backup failed or was incomplete"), "{text}");
        assert!(app.dialog.is_some());
        assert!(crate::engine::lock(&app.engine.toasts).is_empty());

        // 2. Backup succeeds, but mods changed mid-backup: revalidation refuses launch and refreshes warnings.
        let (tx, rx) = mpsc::channel();
        app.dialog = Some(Dialog::ModWarning {
            index: 0,
            endpoint: server.endpoint.clone(),
            findings: findings.clone(),
            revision: revision.clone(),
            hold_empty_mods: false,
            backup_age: Some("No world backup found yet.".into()),
            backup_age_rx: None,
            backing_up: Some(rx),
            problem: None,
        });
        app.engine.config().servers[0].mods = vec![99];
        tx.send(true).unwrap();
        let after_drift = dialog_frames(&ctx, &mut app);
        assert!(
            after_drift.text.contains("Backup finished, but the server was not started"),
            "{}",
            after_drift.text
        );
        assert!(after_drift.text.contains("changed"), "{}", after_drift.text);
        assert!(app.dialog.is_some());
        assert!(crate::engine::lock(&app.engine.toasts).is_empty());

        // 3. Real full backup succeeds on unchanged server: creates archive, revalidates and starts once.
        app.engine.config().servers[0].mods.clear();
        let server = app.engine.server(0).unwrap();
        let saves = server.saves_dir();
        fs::create_dir_all(&saves).unwrap();
        fs::write(saves.join(format!("{}.ark", server.map)), b"world-save").unwrap();
        let fresh_findings = app.engine.mod_launch_warnings(&server);
        let fresh_revision = app.engine.mod_review_revision(&server);
        app.dialog = Some(Dialog::mod_warning(0, &server, fresh_findings, fresh_revision));
        dialog_frames(&ctx, &mut app);
        click_named(&ctx, TALL, "Back up first", &mut |ui| app.show_dialog(ui.ctx()));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < end {
            dialog_frames(&ctx, &mut app);
            let launched = app.dialog.is_none()
                && crate::engine::lock(&app.engine.toasts)
                    .iter()
                    .any(|t| t.text.contains("isn't installed yet"));
            if launched {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            app.dialog.is_none(),
            "dialog should close after successful backup and launch handoff"
        );
        assert!(!backup::list(&server.backups_dir()).is_empty(), "backup archive should be created");
        assert!(
            crate::engine::lock(&app.engine.toasts)
                .iter()
                .any(|t| t.text.contains("isn't installed yet")),
            "start should be attempted after backup success and revalidation"
        );
    }

    #[test]
    fn mod_warning_continue_once_rejects_stale_revision_and_disables_unavailable_hold() {
        let ctx = egui::Context::default();
        let dir = own_dir("mod-warning-stale-and-hold");
        let folder = dir.0.join("srv");
        fs::create_dir_all(&folder).unwrap();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.engine.config().servers[0].folder = folder.display().to_string();
        let server = app.engine.server(0).unwrap();
        app.engine.seed_modded_ready_run(&server);
        let findings = app.engine.mod_launch_warnings(&server);
        let revision = app.engine.mod_review_revision(&server);
        app.dialog = Some(Dialog::mod_warning(0, &server, findings, revision));
        dialog_frames(&ctx, &mut app);

        // Mutate mods before pressing Continue once: rejected inline without closing or starting.
        app.engine.config().servers[0].mods = vec![42];
        click_named(&ctx, TALL, "Continue once", &mut |ui| app.show_dialog(ui.ctx()));
        let stale = dialog_frames(&ctx, &mut app);
        assert!(stale.text.contains("changed"), "{}", stale.text);
        assert!(app.dialog.is_some());
        assert!(crate::engine::lock(&app.engine.toasts).is_empty());

        // Under opt-in hold with a replaced install folder, single-start approval is unavailable.
        app.engine.config().servers[0].mods.clear();
        app.engine.config().servers[0].hold_empty_mods = true;
        fs::rename(&folder, dir.0.join("old")).unwrap();
        fs::create_dir(&folder).unwrap();
        let held_server = app.engine.server(0).unwrap();
        let held_findings = app.engine.mod_launch_warnings(&held_server);
        let held_revision = app.engine.mod_review_revision(&held_server);
        assert!(held_revision.is_none());
        app.dialog = Some(Dialog::mod_warning(0, &held_server, held_findings, held_revision));
        let drawn = dialog_frames(&ctx, &mut app);
        assert!(
            drawn.named("Continue once").is_some_and(|node| node.2),
            "Continue once must be disabled"
        );
        assert!(
            drawn.named("Back up first").is_some_and(|node| node.2),
            "Back up first must be disabled"
        );
        assert!(
            drawn.named("Review mods").is_some_and(|node| !node.2),
            "Review mods must stay enabled"
        );
        assert!(drawn.named("Cancel").is_some_and(|node| !node.2), "Cancel must stay enabled");
    }

    #[test]
    fn stop_dialog_rechecks_mod_warnings_and_blocks_held_restart() {
        let ctx = egui::Context::default();
        let dir = own_dir("stop-dialog-mod-recheck");
        let folder = dir.0.join("srv");
        fs::create_dir_all(&folder).unwrap();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.engine.config().servers[0].folder = folder.display().to_string();
        app.engine.config().servers[0].mods = vec![18];
        app.engine.live()[0].state = State::Running;
        let server = app.engine.server(0).unwrap();
        app.engine.seed_modded_ready_run(&server);

        // Open Restart dialog while mods still match (safe); then clear mods before clicking Restart.
        app.dialog = Some(Dialog::stop(Some(0), true));
        let clean = dialog_frames(&ctx, &mut app);
        assert!(!clean.text.contains("Mod warnings for the next launch"), "{}", clean.text);
        app.engine.config().servers[0].mods.clear();
        click_named(&ctx, TALL, "Restart", &mut |ui| app.show_dialog(ui.ctx()));
        let rechecked = dialog_frames(&ctx, &mut app);
        assert!(
            rechecked.text.contains("Mod warnings changed while this window was open"),
            "{}",
            rechecked.text
        );
        assert!(app.dialog.is_some());
        assert_eq!(app.engine.state_of(0), Some(State::Running));

        // With opt-in empty-list hold enabled, Restart is disabled and server stays running.
        app.engine.config().servers[0].hold_empty_mods = true;
        app.dialog = Some(Dialog::stop(Some(0), true));
        let held = dialog_frames(&ctx, &mut app);
        assert!(
            held.named("Restart").is_some_and(|node| node.2),
            "Restart must be disabled while held"
        );
        assert!(held.named("Review mods").is_some_and(|node| !node.2), "Review mods must be offered");
        assert_eq!(app.engine.state_of(0), Some(State::Running));
    }
}
