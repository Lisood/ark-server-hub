//! Local, per-installation plugin management. Filesystem work never runs inside an egui frame.
mod compare;
use crate::plugin_document as document;
mod detail;
mod editor;
mod list;
mod rebind;
mod retained;
mod review;
use review::Review;
#[cfg(test)]
mod tests;
mod updates;

use super::{theme::*, App};
use crate::{
    engine::{ApiMode, Engine, State},
    plugin_feed,
    plugins::{self, Action, Inventory, Package, Plugin},
};
use eframe::egui::{self, Ui};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

type Advisories = BTreeMap<String, Result<String, String>>;
type Job<T> = mpsc::Receiver<Result<T, String>>;
const WAIT: &str = "Wait for the current task to finish.";

fn worker<T: Send + 'static>(ctx: &egui::Context, run: impl FnOnce() -> Result<T, String> + Send + 'static) -> Job<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .unwrap_or_else(|_| Err("The plugin task stopped unexpectedly. Choose Scan again before continuing.".into()));
        let _ = tx.send(result);
        ctx.request_repaint();
    });
    rx
}

fn poll<T>(job: &Job<T>) -> Option<Result<T, String>> {
    match job.try_recv() {
        Ok(result) => Some(result),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err("The plugin task was interrupted.".into())),
    }
}

struct Scan {
    maintenance: Option<crate::engine::maintenance::Plan>,
    inventory: Inventory,
    profiles: Vec<String>,
    recovery: Option<String>,
}

const STOPPING: &str = "Warning players, then stopping the servers";
/// A server in this folder only starts again once the Hub is done with its files.
const RESTARTING: &str = "Starting the servers and checking plugins";

impl Scan {
    fn same_draft(&self, next: &Self, name: &str) -> bool {
        if self.same_installation(next) {
            return true;
        }
        if next.recovery.is_some() || self.profiles != next.profiles || !next.inventory.warnings.is_empty() {
            return false;
        }
        self.inventory
            .plugins
            .iter()
            .find(|p| p.name == name)
            .zip(next.inventory.plugins.iter().find(|p| p.name == name))
            .is_some_and(|(old, new)| {
                !old.edit_identity.is_empty() && old.edit_identity == new.edit_identity && !new.removed && new.warnings.is_empty()
            })
    }
    fn needs_refresh(&self) -> bool {
        self.inventory
            .revision
            .split_once(':')
            .and_then(|(stamp, _)| stamp.parse::<i64>().ok())
            .is_some_and(|stamp| !(0..600).contains(&chrono::Utc::now().timestamp().saturating_sub(stamp)))
    }

    /// The same plugins with the same files. A server start changes the Hub's own record of them, which is no reason to begin again.
    fn same_plugins(&self, next: &Self) -> bool {
        let (old, new) = (&self.inventory.plugins, &next.inventory.plugins);
        self.same_installation(next)
            || next.recovery.is_none()
                && self.profiles == next.profiles
                && self.inventory.warnings == next.inventory.warnings
                && old.len() == new.len()
                && old.iter().zip(new).all(|(a, b)| {
                    !a.edit_identity.is_empty()
                        && (&a.name, &a.edit_identity, a.enabled, a.removed, &a.warnings)
                            == (&b.name, &b.edit_identity, b.enabled, b.removed, &b.warnings)
                })
    }
    fn same_installation(&self, next: &Self) -> bool {
        next.recovery.is_none()
            && self.profiles == next.profiles
            && self
                .inventory
                .revision
                .split_once(':')
                .zip(next.inventory.revision.split_once(':'))
                .is_some_and(|((_, before), (_, after))| !before.is_empty() && before == after)
    }
}
fn now() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

struct Download(PathBuf);
impl Download {
    fn remove_now(mut self) {
        let path = std::mem::take(&mut self.0);
        if !path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(path);
        }
    }
}
impl Drop for Download {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        if path.as_os_str().is_empty() {
            return;
        }
        // Cancelling a review also drops this guard, sometimes from the drawing thread.
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = std::fs::remove_file(path);
        });
    }
}

struct Archive {
    package: Package,
    path: PathBuf,
    source: Option<String>,
    release: Option<plugin_feed::Release>,
    download: Option<Arc<Download>>,
}

impl Archive {
    fn inspect(path: PathBuf, expected: Option<(&str, &plugin_feed::Release)>) -> Result<Self, String> {
        let download = expected.map(|_| Arc::new(Download(path.clone())));
        let package = plugins::inspect_zip(&path)?;
        plugin_feed::allow_digest(&package.sha256)?;
        if let Some((name, release)) = expected {
            if package.name != name
                || package.version != release.version.trim_start_matches('v')
                || !package.sha256.eq_ignore_ascii_case(&release.sha256)
            {
                return Err(
                    "The downloaded plugin identity, version or fingerprint differs from the approved release. Installation blocked."
                        .into(),
                );
            }
        }
        Ok(Self {
            package,
            path,
            source: expected.map(|(_, release)| release.url.clone()),
            release: expected.map(|(_, release)| release.clone()),
            download,
        })
    }

    fn discard_now(mut self) {
        if let Some(download) = self.download.take().and_then(|download| Arc::try_unwrap(download).ok()) {
            download.remove_now();
        }
    }
}

struct DownloadReview {
    name: String,
    installed: String,
    release: plugin_feed::Release,
    checked: String,
    expires: Instant,
}

#[cfg(test)]
type FakeReleaseCheck = Arc<dyn Fn(&str) -> Result<plugin_feed::Release, String> + Send + Sync>;
#[cfg(test)]
type FakeDownload =
    Arc<dyn Fn(&plugin_feed::Release, &std::sync::atomic::AtomicBool) -> Result<PathBuf, plugin_feed::DownloadError> + Send + Sync>;

enum Outcome {
    Review(Action),
    Retry(Box<Review>, String),
    Scan(Arc<Scan>),
    Archive(Option<Box<Archive>>),
    DownloadCancelled,
    Batch(Vec<Archive>),
    Open(Box<editor::Editor>),
    Checked(Vec<(String, Result<plugin_feed::Release, String>)>),
    Applied(String),
    CheckRestart(String),
    Refused(String),
}

#[derive(Default)]
struct Feed {
    release: Option<plugin_feed::Release>,
    checked: String,
    error: String,
}

type Reports = BTreeMap<String, &'static str>;

#[derive(Clone, Copy, PartialEq)]
struct Launch {
    index: usize,
    generation: u64,
    pid: u32,
    since: std::time::SystemTime,
    state: State,
}

#[derive(Default)]
pub(super) struct Manager {
    rebind: rebind::Recovery,
    pub(super) preview_installed: bool,
    pub(super) sample_settings: bool,
    root: PathBuf,
    /// ArkAPI's version at the last scan. Installing it brings Permissions with it, and removing it takes plugins away.
    api_version: String,
    profile: String,
    tab: usize,
    scan: Option<Arc<Scan>>,
    stale: bool,
    job: Option<Job<Outcome>>,
    progress: &'static str,
    writing: bool,
    maintenance_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    download_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    data_ready: bool,
    query: String,
    filter: list::Filter,
    cursor_visible: bool,
    counts: [usize; list::Filter::OPTIONS.len()],
    show_removed: bool,
    filtered: Option<Arc<[usize]>>,
    /// Something was learned in the background. Pills and counts follow at once, but no row moves under the pointer.
    recount: bool,
    /// The plugin whose switch had the keyboard when it was used. It gets it back once the change is done.
    refocus: Option<String>,
    /// The last frame this page was drawn in.
    drawn: u64,
    selected: Option<String>,
    drill: bool,
    feeds: BTreeMap<String, Feed>,
    advisory: Advisories,
    checking: Option<Job<Advisories>>,
    checked_at: String,
    next_check: Option<Instant>,
    checks: crate::config::PluginChecks,
    check_key: String,
    save_checks: bool,
    launch: Option<Launch>,
    run_state: State,
    /// The server's state at the last scan, which says whether the Hub can stop it for a change.
    scanned_state: State,
    /// A change was refused, perhaps because the page was out of date, so look again before the next try.
    recheck: bool,
    run_mode: ApiMode,
    reading: Option<Job<Reports>>,
    reports: Reports,
    verified: BTreeMap<String, (String, String)>,
    verified_revision: String,
    sizes: BTreeMap<String, Result<plugins::DataSize, String>>,
    size_job: Option<(String, Job<plugins::DataSize>)>,
    changelogs: BTreeMap<String, Result<Option<plugins::Changelog>, String>>,
    changelog_job: Option<(String, Job<Option<plugins::Changelog>>)>,
    error: String,
    notice: String,
    editor: Option<Box<editor::Editor>>,
    /// A change the owner asked for, held until the page has a current scan to check it against.
    wanted: Option<Action>,
    review: Option<Review>,
    download_review: Option<DownloadReview>,
    #[cfg(test)]
    test_release_check: Option<FakeReleaseCheck>,
    #[cfg(test)]
    test_download: Option<FakeDownload>,
}

impl Manager {
    pub(super) fn poll_write(&mut self, ctx: &egui::Context, engine: &Arc<Engine>) {
        if self.writing {
            self.finish(ctx, engine.clone());
        }
    }
    pub(super) fn unsaved(&self) -> bool {
        self.writing || self.editor.as_ref().is_some_and(|e| e.dirty())
    }
    pub(super) fn hide(&mut self) {
        if let Some(review) = &mut self.review {
            review.clear_private();
        }
        if let Some(editor) = &mut self.editor {
            editor.hide();
            if self.wanted.take().is_some() {
                self.error = "Your change wasn't made because you left the page. Your edits are still here. Choose it again.".into();
            } else if self.review.is_some() {
                // The reason a save failed may still be showing. It stays in front.
                let closed = "The confirm screen closed because you left the page. Your edits are still here. Choose it again.";
                self.error = format!("{} {closed}", self.error).trim_start().to_owned();
            }
            self.review = None;
            self.download_review = None;
        }
    }
    /// Another window has the focus, perhaps to copy a value from. Private values go until this one is back, and nothing else changes.
    pub(super) fn cover(&mut self) {
        if let Some(review) = &mut self.review {
            review.clear_private();
        }
        if let Some(editor) = &mut self.editor {
            editor.cover();
        }
    }
    /// The owner was somewhere else in the app. A window that only lost focus still draws the page, so it never gets here.
    fn returned(&mut self) {
        self.filtered = None;
        self.refocus = None;
        if self.wanted.take().is_some() {
            self.error = "Your change wasn't made because you left the page. Choose it again.".into();
        }
    }
    fn start(&mut self, ctx: &egui::Context, label: &'static str, run: impl FnOnce() -> Result<Outcome, String> + Send + 'static) {
        if self.job.is_some() {
            return;
        }
        self.error.clear();
        self.notice.clear();
        self.progress = label;
        self.job = Some(worker(ctx, run));
    }
    fn refresh(&mut self, ctx: &egui::Context, engine: Arc<Engine>) {
        let root = self.root.clone();
        let editing = self
            .editor
            .as_ref()
            .map(|e| {
                let (file, revision) = e.file_revision();
                (e.plugin_name().to_owned(), file.to_owned(), revision.to_owned())
            })
            .zip(self.scan.clone());
        self.reset_reports();
        self.reset_details();
        self.stale = true;
        self.scanned_state = self.run_state;
        self.start(ctx, "Checking plugin folders…", move || {
            let profiles = engine.plugin_profiles(&root)?;
            let inventory = plugins::inventory(&root)?;
            let next = Scan {
                maintenance: engine.maintenance_plan(&root).ok(),
                recovery: plugins::pending_recovery(&root)?,
                inventory,
                profiles,
            };
            if let Some(((name, file, revision), old)) = editing {
                if !old.same_draft(&next, &name) {
                    return Err("This plugin or the servers that use it changed. Your edits are still here. Copy them and reopen the settings, or restore the original plugin files and choose Scan again.".into());
                }
                if !revision.is_empty() && plugins::check_draft_revision(&root, &name, &file, &revision).is_err() {
                    return Err(format!("{file} changed or the Hub can't read it. Your edits are still here. Copy what you need, then reopen the settings and check the file before saving."));
                }
            }
            Ok(Outcome::Scan(Arc::new(next)))
        });
    }
    /// Looks again once the server has started or stopped, so a change can use it without the owner scanning first.
    fn follow_state(&mut self, ctx: &egui::Context, engine: Arc<Engine>) {
        let settled = matches!(self.run_state, State::Running | State::Stopped);
        let due = self.recheck || settled && self.run_state != self.scanned_state;
        if due && self.scan.is_some() && self.job.is_none() {
            self.recheck = false;
            // What the last change said still holds.
            let said = (std::mem::take(&mut self.error), std::mem::take(&mut self.notice));
            self.refresh(ctx, engine);
            (self.error, self.notice) = said;
        }
    }
    fn finish(&mut self, ctx: &egui::Context, engine: Arc<Engine>) {
        let Some(outcome) = self.job.as_ref().and_then(poll) else { return };
        self.job = None;
        let maintenance = self.maintenance_cancel.take().is_some();
        let download_cancelled = self
            .download_cancel
            .take()
            .is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Relaxed));
        self.writing = false;
        if download_cancelled || matches!(outcome, Ok(Outcome::DownloadCancelled)) {
            drop(outcome);
            self.error.clear();
            self.notice = "Download cancelled. Temporary files were discarded.".into();
            return;
        }
        match outcome {
            Err(message) if maintenance => {
                self.refresh(ctx, engine);
                if crate::engine::maintenance::cancelled(&message) {
                    self.notice = message;
                } else {
                    self.error = message;
                }
            }
            Err(error) => {
                self.wanted = None;
                if self.scan.is_none() {
                    self.drill = false;
                }
                // A scan after each start or stop can give the same answer again.
                if !self.error.contains(&error) {
                    self.error = format!("{} {error}", self.error).trim_start().to_owned();
                }
            }
            Ok(Outcome::Scan(scan)) => {
                self.filtered = None;
                self.stale = false;
                // A draft was already compared with this scan. Anything else must still describe the same files.
                let changed = self.editor.is_none() && self.scan.as_ref().is_some_and(|old| !old.same_plugins(&scan));
                if changed && (self.wanted.take().is_some() || self.review.take().is_some()) {
                    self.error = "The plugins changed since you looked. Check the list and try again.".into();
                }
                let list = &scan.inventory.plugins;
                if self.selected.as_ref().is_none_or(|name| !list.iter().any(|p| &p.name == name)) {
                    self.selected = list.first().map(|p| p.name.clone());
                    self.drill = false;
                }
                if self.sample_settings {
                    if let Some(p) = list.iter().find(|p| !p.configs.is_empty()).or(list.first()) {
                        self.editor = Some(Box::new(editor::Editor::sample(p.name.clone())));
                    }
                    self.sample_settings = false;
                }
                self.prune_obsolete_feeds(Some(&scan.inventory));
                self.scan = Some(scan);
            }
            Ok(Outcome::Review(action)) => {
                self.download_review = None;
                self.review = Some(Review::new(action));
            }
            Ok(Outcome::Retry(review, error)) => {
                self.error = error;
                self.review = Some(*review);
                self.recheck = true;
            }
            Ok(Outcome::Archive(Some(archive))) => {
                let invalid_release = archive
                    .release
                    .as_ref()
                    .is_some_and(|release| !self.release_still_qualified(&archive.package.name, release));
                if invalid_release {
                    let name = archive.package.name.clone();
                    let reason = "The approved release expired or is no longer qualified. Check for updates again.".to_owned();
                    drop(archive);
                    self.clear_obsolete_feed(&name, reason.clone());
                    self.error = reason;
                    return;
                }
                self.download_review = None;
                self.review = Some(Review::archive(archive));
            }
            Ok(Outcome::Archive(None)) => {}
            Ok(Outcome::DownloadCancelled) => {}
            Ok(Outcome::Batch(archives)) => {
                self.download_review = None;
                self.review = Some(Review::batch(archives));
            }
            Ok(Outcome::Open(mut editor)) => {
                // A dialog may have opened while the file was read, so the first frame never draws values.
                editor.hide();
                self.download_review = None;
                self.editor = Some(editor);
            }
            Ok(Outcome::Checked(results)) => {
                self.recount = true;
                let checked_names: std::collections::BTreeSet<&str> = results.iter().map(|(name, _)| name.as_str()).collect();
                self.feeds.retain(|name, _| checked_names.contains(name.as_str()));
                for (name, result) in results {
                    let entry = self.feeds.entry(name).or_default();
                    match result {
                        Ok(release) => {
                            entry.checked = now();
                            entry.release = Some(release);
                            entry.error.clear();
                        }
                        Err(error) => {
                            entry.release = None;
                            entry.checked.clear();
                            entry.error = error;
                        }
                    }
                }
                let clear_review = self.download_review.as_ref().is_some_and(|item| {
                    !self
                        .feeds
                        .get(&item.name)
                        .and_then(|feed| feed.release.as_ref())
                        .is_some_and(|release| release == &item.release)
                });
                if clear_review {
                    self.download_review = None;
                }
            }
            Ok(Outcome::Refused(message)) => {
                self.refresh(ctx, engine);
                self.error = message;
            }
            Ok(Outcome::CheckRestart(message)) => {
                self.notice.clear();
                self.editor = None;
                self.download_review = None;
                self.refresh(ctx, engine);
                self.error = message;
            }
            Ok(Outcome::Applied(message)) => {
                self.editor = None;
                self.download_review = None;
                self.refresh(ctx, engine);
                // Last, as starting the scan clears the previous message.
                self.notice = message;
            }
        }
    }

    /// Reads ZIPs the owner picked or dropped. With a target only that plugin's ZIP will do.
    fn choose(&mut self, ctx: &egui::Context, paths: Option<Vec<PathBuf>>, target: Option<String>) {
        let label = if paths.is_none() {
            "Choose a plugin ZIP in the file picker…"
        } else {
            "Checking the plugin ZIP…"
        };
        self.start(ctx, label, move || {
            let paths = paths.or_else(|| {
                let picker = filtered(picker(), &[("Plugin ZIP", &["zip"])]);
                if target.is_some() {
                    picker.pick_file().map(|path| vec![path])
                } else {
                    picker.pick_files()
                }
            });
            let Some(paths) = paths else { return Ok(Outcome::Archive(None)) };
            if paths.is_empty() || paths.len() > plugins::MAX_UPDATES {
                return Err(format!("Choose up to {} ZIPs at a time.", plugins::MAX_UPDATES));
            }
            let mut archives = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for path in paths {
                let archive = Archive::inspect(path, None)?;
                let name = &archive.package.name;
                if let Some(expected) = target.as_ref().filter(|expected| *expected != name) {
                    return Err(format!("This ZIP contains {name}. Choose an update for {expected}."));
                }
                if !seen.insert(name.to_ascii_lowercase()) {
                    return Err(format!("Choose only one ZIP for {name}."));
                }
                archives.push(archive);
            }
            if archives.len() > 1 {
                return Ok(Outcome::Batch(archives));
            }
            Ok(Outcome::Archive(archives.pop().map(Box::new)))
        });
    }

    fn open_file(&mut self, ctx: &egui::Context, name: String, file: String, staged: bool) {
        let root = self.root.clone();
        self.start(ctx, "Reading private settings…", move || {
            let original = plugins::read_config(&root, &name, &file)?;
            let proposal = staged.then(|| plugins::read_staged(&root, &name, &file)).transpose()?;
            Ok(Outcome::Open(Box::new(editor::Editor::open(name, file, original, proposal))))
        });
    }
}

/// The page's views, in the order quick navigation and Help open them.
const LIST: usize = 0;
const ARKAPI: usize = 1;
const HISTORY: usize = 2;

impl App {
    /// Return false to draw the ArkAPI tab, which also cover a server with no folder yet.
    pub(super) fn plugin_manager(&mut self, ui: &mut Ui, index: usize) -> bool {
        let Some(server) = self.view_of(index) else { return false };
        let root = server.win64();
        let engine = self.engine.clone();
        let (running, state, mode, launch) = {
            let live = engine.live();
            let Some(entry) = live.get(index) else { return false };
            let launch = match (entry.api_mode, entry.plugin_launch, entry.process.as_ref()) {
                (ApiMode::Loader, Some(since), Some(process))
                    if !entry.on_loader && entry.game_seen && matches!(entry.state, State::Starting | State::Running) =>
                {
                    Some(Launch {
                        index,
                        generation: entry.run_generation,
                        pid: process.pid(),
                        since,
                        state: entry.state,
                    })
                }
                _ => None,
            };
            (entry.state != State::Stopped, entry.state, entry.api_mode, launch)
        };
        let manager = &mut self.plugins;
        let frame = ui.ctx().cumulative_frame_nr();
        if std::mem::replace(&mut manager.drawn, frame) + 1 < frame {
            manager.returned();
        }
        manager.finish(ui.ctx(), engine.clone());
        if server.folder.trim().is_empty() {
            manager.hide();
            return false;
        }
        if manager.root != root {
            manager.hide();
            if manager.unsaved() || manager.job.is_some() {
                ui.label("You have unsaved plugin settings, or a plugin task still running, for another server folder.");
                ui.label(manager.root.display().to_string());
                if manager.job.is_none() && danger_twice(ui, "drop-previous-plugin", true, "Discard those changes", "Confirm discard", "") {
                    *manager = Manager::default();
                }
                return false;
            }
            let check_key = plugins::sha(root.as_os_str().as_encoded_bytes());
            let checks = engine.config().plugin_checks.get(&check_key).cloned().unwrap_or_default();
            *manager = Manager {
                check_key,
                checks,
                preview_installed: manager.preview_installed,
                root: root.clone(),
                sample_settings: manager.sample_settings,
                ..Default::default()
            };
        }
        manager.observe_details();
        manager.run_state = state;
        manager.run_mode = mode;
        if state == State::Starting && manager.maintenance_cancel.is_some() {
            manager.progress = RESTARTING;
        }
        if manager.profile != server.endpoint {
            manager.reset_reports();
            manager.filtered = None;
            manager.verified.clear();
            manager.verified_revision.clear();
            manager.profile.clone_from(&server.endpoint);
            manager.hide();
            manager.review = None;
            manager.download_review = None;
            manager.wanted = None;
            manager.data_ready = false;
        }
        if let Some(editor) = manager.editor.as_mut().filter(|_| self.screenshot.is_some()) {
            editor.show_sample();
        }
        let previous = manager.tab;
        // Use the app's destination after switching profiles or resolving an unsaved-draft dialog.
        // Existing offline previews still default to the core panel.
        manager.tab = if self.screenshot.is_some() && !manager.preview_installed {
            ARKAPI
        } else {
            self.tab.min(HISTORY)
        };
        // A plugin's own page, its settings and a confirm screen take the whole page and lead back to the list.
        if manager.tab != LIST || manager.on_list_page() || (manager.scan.is_none() && manager.job.is_none()) {
            let count = manager
                .scan
                .as_ref()
                .map(|scan| scan.inventory.plugins.iter().filter(|p| !p.removed).count());
            let plugins = count.map_or("Plugins".to_owned(), |count| format!("Plugins ({count})"));
            marked_tabs(
                ui,
                &mut manager.tab,
                &[&plugins, "ArkAPI", "History"],
                &[icon::LIST, icon::API, icon::LOGS],
            );
        }
        self.tab = manager.tab;
        if manager.tab != previous {
            manager.drill = false;
            manager.filtered = None;
            manager.data_ready = false;
            manager.hide();
            manager.review = None;
            manager.download_review = None;
            manager.wanted = None;
            if manager.scan.is_none() {
                manager.error.clear();
            }
        }
        if manager.tab == ARKAPI {
            return false;
        }
        let first = manager.scan.is_none() && manager.error.is_empty();
        if manager.job.is_none() && (first || manager.at_list() && manager.api_version != server.api_version) {
            manager.api_version.clone_from(&server.api_version);
            manager.refresh(ui.ctx(), engine.clone());
        }
        manager.follow_state(ui.ctx(), engine.clone());
        if let Some(scan) = &manager.scan {
            if manager.verified_revision != scan.inventory.revision {
                manager.verified = engine.last_verified_plugins(&server);
                manager.verified_revision.clone_from(&scan.inventory.revision);
            }
        }
        manager.observe(ui.ctx(), launch, server.clone(), &engine);
        if self.screenshot.is_none() {
            manager.observe_checks(ui.ctx());
        }
        let at_list = manager.tab == LIST && manager.at_list();
        // An interrupted plugin change can stop ArkAPI starts, so the way to start without it stays in reach.
        let recovering = manager.tab == LIST && manager.scan.as_ref().is_some_and(|scan| scan.recovery.is_some());
        let plugins_on = manager
            .scan
            .as_ref()
            .is_some_and(|scan| scan.inventory.plugins.iter().any(|p| p.enabled && !p.removed));
        if (at_list || recovering) && self.arkapi_strip(ui, index, plugins_on) {
            self.tab = ARKAPI;
        }
        let local = self.screenshot.is_none();
        let manager = &mut self.plugins;
        let ctx = ui.ctx().clone();
        let mut tool = None;
        egui::ScrollArea::vertical()
            .id_salt((
                "server-plugins",
                manager.tab,
                manager.drill,
                manager.editor.is_some(),
                manager.review.is_some(),
                manager.download_review.is_some(),
            ))
            .auto_shrink(false)
            .show(ui, |ui| {
                if at_list {
                    if let Some(scan) = manager.scan.clone() {
                        tool = manager.toolbar(ui, &scan);
                    }
                }
                if let Some(scan) = &manager.scan {
                    let others: Vec<_> = scan.profiles.iter().filter(|name| **name != server.name).map(String::as_str).collect();
                    if at_list && !others.is_empty() {
                        ui.colored_label(
                            MUTED,
                            format!("Also used by {}. Changes here apply to every server in this folder.", others.join(", ")),
                        );
                    }
                    for warning in &scan.inventory.warnings {
                        if banner(ui, WARN, warning, Some("Open folder")) {
                            tool = Some(list::Tool::Folder);
                        }
                    }
                }
                if !manager.error.is_empty() {
                    let again = manager.stale && manager.job.is_none() && manager.scan.is_some();
                    let editing = manager.editor.is_some() && manager.review.is_none();
                    let dismiss = (manager.browsing() || editing) && !recovering && manager.scan.is_some();
                    if again && editing && dismiss {
                        ui.horizontal(|ui| {
                            let width = (ui.available_width() - 104.).max(120.);
                            ui.vertical(|ui| {
                                ui.set_width(width);
                                if banner(ui, WARN, &manager.error, Some("Scan again")) {
                                    manager.refresh(&ctx, engine.clone());
                                }
                            });
                            if ui.button("Dismiss").clicked() {
                                manager.error.clear();
                            }
                        });
                    } else {
                        let action = if again { Some("Scan again") } else { (dismiss && !manager.stale).then_some("Dismiss") };
                        if banner(ui, WARN, &manager.error, action) {
                            if again {
                                manager.refresh(&ctx, engine.clone());
                            } else {
                                manager.error.clear();
                            }
                        }
                    }
                }
                if !manager.notice.is_empty() && (manager.browsing() || manager.editor.is_some()) && banner(ui, GOOD, &manager.notice, Some("Dismiss")) {
                    manager.notice.clear();
                }
                // The list and a plugin's page show it in their own top row, so nothing under it moves.
                let in_page =
                    manager.tab == LIST && manager.browsing() && manager.scan.as_ref().is_some_and(|scan| scan.recovery.is_none());
                if manager.job.is_some() && !in_page {
                    ui.horizontal_wrapped(|ui| manager.job_progress_ui(ui));
                }
                let Some(scan) = manager.scan.clone() else {
                    manager.rebind_ui(ui, index, engine.clone(), local && !running && !self.locked);
                    if manager.job.is_none() && ui.button("Try again").clicked() {
                        manager.refresh(&ctx, engine.clone());
                    }
                    return;
                };
                if let Some(record) = scan.recovery.clone() {
                    let allowed = local && !running && !manager.stale && manager.job.is_none() && manager.editor.is_none();
                    let why = manager.busy_reason().unwrap_or("Stop the server first.");
                    let (mut finish, mut again) = (false, false);
                    section(ui, "The last plugin change was interrupted", "", |ui| {
                        let text = format!(
                            "Stop every server that uses this folder ({}), then choose Finish the change. The Hub checks the saved files before it continues.",
                            scan.profiles.join(", ")
                        );
                        banner(ui, WARN, &text, None);
                        ui.horizontal_wrapped(|ui| {
                            finish = danger_twice(ui, "recover-plugin-change", allowed, "Finish the change", "Confirm", why);
                            again = ui
                                .add_enabled(manager.job.is_none(), styled("Scan again", Look::Plain))
                                .on_disabled_hover_text(WAIT)
                                .clicked();
                        });
                        if running {
                            ui.colored_label(MUTED, "Stop the server first.");
                        }
                    });
                    if again {
                        manager.refresh(&ctx, engine);
                    } else if finish {
                        manager.writing = true;
                        manager.start(&ctx, "Recovering plugin files…", move || {
                            engine.repair_plugins(index, &root, &scan.profiles, &record).map(Outcome::Applied)
                        });
                    }
                    return;
                }
                if manager.tab == HISTORY {
                    section(ui, "Changes made here", "", |ui| history(ui, &scan.inventory, None));
                    return;
                }
                if manager.review.is_some() {
                    manager.review_ui(ui, index, engine, &scan, local);
                    return;
                }
                if manager.download_review.is_some() {
                    manager.download_review_ui(ui, &scan, local);
                    return;
                }
                if let Some(editor) = &mut manager.editor {
                    let mut command = None;
                    ui.add_enabled_ui(manager.job.is_none(), |ui| {
                        command = editor.draw(ui, &root);
                    });
                    match command {
                        Some(editor::Command::Close) => {
                            manager.editor = None;
                            manager.recheck |= manager.stale;
                            // It was about those settings.
                            manager.error.clear();
                        }
                        Some(editor::Command::Review(action)) => manager.wanted = Some(action),
                        None => {}
                    }
                } else {
                    manager.dropped_files(ui);
                    manager.installed(ui, &scan.inventory);
                }
                manager.settle(&ctx, index, engine.clone(), local);
                if manager.save_checks && local {
                    manager.save_checks = false;
                    if manager.checks == Default::default() {
                        engine.config().plugin_checks.remove(&manager.check_key);
                    } else {
                        engine
                            .config()
                            .plugin_checks
                            .insert(manager.check_key.clone(), manager.checks.clone());
                    }
                    engine.save_soon();
                }
            });
        match tool {
            Some(list::Tool::Scan) => self.plugins.refresh(&ctx, self.engine.clone()),
            Some(list::Tool::Folder) => self.open_folder(&server.win64().join("ArkApi").join("Plugins").to_string_lossy()),
            None => {}
        }
        true
    }
}

fn history(ui: &mut Ui, inventory: &Inventory, name: Option<&str>) {
    let mut any = false;
    for line in inventory
        .history
        .iter()
        .filter(|s| name.is_none_or(|n| s.split([',', ' ']).any(|part| part == n)))
    {
        if any {
            ui.separator();
        }
        any = true;
        // Lines start with the date and time they were written, such as "2026-03-04 18:02".
        match line
            .split_at_checked(16)
            .filter(|(when, _)| when.starts_with(|c: char| c.is_ascii_digit()))
        {
            Some((when, what)) => {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(MUTED, when);
                    ui.label(what.trim_start());
                });
            }
            None => {
                ui.label(line);
            }
        }
    }
    if !any {
        ui.colored_label(MUTED, "No changes recorded yet.");
    }
}

fn version(s: &str) -> &str {
    if s.is_empty() {
        "unknown"
    } else {
        s
    }
}
fn version_label(value: &str) -> String {
    if value.is_empty() {
        "Version unknown".into()
    } else {
        format!("v{value}")
    }
}

/// The rest of a wrapping row's line, or its own full row when too little space is left.
fn rest_of_line(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let before = ui.available_size_before_wrap().x;
    let width = if before >= 220. { before } else { ui.max_rect().width() }.max(60.);
    ui.allocate_ui_with_layout(
        egui::vec2(width, BUTTON_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            add(ui);
        },
    );
}

fn shortcut(ui: &Ui, key: egui::Key) -> bool {
    ui.is_enabled() && ui.input_mut(|i| !i.modifiers.alt && !i.modifiers.shift && i.consume_key(egui::Modifiers::COMMAND, key))
}

fn find_focus(ui: &Ui, response: &egui::Response) {
    if shortcut(ui, egui::Key::F) {
        response.request_focus();
        response.scroll_to_me(None);
    }
}

// Arrow keys stay scoped to search, so a caret in an editor never changes the selection.
// F3 and Shift+F3 also work after leaving the search box.
fn list_move(ui: &Ui, searching: bool, len: usize, at: Option<usize>) -> Option<usize> {
    use egui::{Key, Modifiers};
    if !ui.is_enabled() || len == 0 {
        return None;
    }
    ui.input_mut(|i| {
        if i.modifiers.alt || i.modifiers.command {
            return None;
        }
        let previous =
            i.consume_key(Modifiers::SHIFT, Key::F3) || (searching && !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::ArrowUp));
        if previous {
            Some(at.and_then(|pos| pos.checked_sub(1)).unwrap_or(len - 1))
        } else if i.consume_key(Modifiers::NONE, Key::F3)
            || (searching && !i.modifiers.shift && i.consume_key(Modifiers::NONE, Key::ArrowDown))
        {
            Some(at.map_or(0, |pos| (pos + 1) % len))
        } else {
            None
        }
    })
}

fn scroll_list(area: egui::ScrollArea, ui: &Ui, row: Option<usize>, height: f32) -> egui::ScrollArea {
    if let Some(row) = row {
        let offset = row as f32 * (BUTTON_HEIGHT + ui.spacing().item_spacing.y);
        area.vertical_scroll_offset((offset - height * 0.45).max(0.))
    } else {
        area
    }
}

impl Manager {
    fn reset_reports(&mut self) {
        self.launch = None;
        self.reading = None;
        self.reports.clear();
        self.recount = true;
    }

    fn reset_details(&mut self) {
        self.sizes.clear();
        self.size_job = None;
        self.changelogs.clear();
        self.changelog_job = None;
    }

    fn observe_details(&mut self) {
        if let Some(result) = self.size_job.as_ref().and_then(|(_, job)| poll(job)) {
            if let Some((name, _)) = self.size_job.take() {
                self.sizes.insert(name, result);
            }
        }
        if let Some(result) = self.changelog_job.as_ref().and_then(|(_, job)| poll(job)) {
            if let Some((name, _)) = self.changelog_job.take() {
                self.changelogs.insert(name, result);
            }
        }
    }

    fn measure_size(&mut self, ctx: &egui::Context, name: String, enabled: bool) {
        if self.size_job.is_some() {
            return;
        }
        let root = self.root.clone();
        let target = name.clone();
        self.size_job = Some((name, worker(ctx, move || plugins::data_size(&root, &target, enabled))));
    }

    fn load_changelog(&mut self, ctx: &egui::Context, name: String, enabled: bool) {
        if self.changelog_job.is_some() {
            return;
        }
        let root = self.root.clone();
        let target = name.clone();
        self.changelog_job = Some((name, worker(ctx, move || plugins::read_changelog(&root, &target, enabled))));
    }

    fn observe(&mut self, ctx: &egui::Context, launch: Option<Launch>, server: Arc<crate::config::Server>, engine: &Arc<Engine>) {
        if self.launch != launch {
            self.reset_reports();
            // A server restarted by a change still under way has other plugins than this list. Reading its log with the old list
            // would record the changed plugin as not loaded.
            if self.stale || self.maintenance_cancel.is_some() {
                return;
            }
            let (Some(run), Some(scan)) = (launch, self.scan.clone()) else {
                return;
            };
            self.launch = Some(run);
            let server_for_log = server.clone();
            self.reading = Some(worker(ctx, move || {
                Ok(crate::engine::plugin_reports(
                    &server_for_log,
                    run.pid,
                    run.since,
                    &scan.inventory.plugins,
                ))
            }));
        }
        if let Some(result) = self.reading.as_ref().and_then(poll) {
            self.reading = None;
            self.reports = result.unwrap_or_default();
            self.recount = true;
            if !self.reports.is_empty() {
                if let (Some(run), Some(scan)) = (self.launch, &self.scan) {
                    let crash_markers: std::collections::HashSet<String> = scan
                        .inventory
                        .plugins
                        .iter()
                        .filter(|p| p.crash_marker)
                        .map(|p| p.name.clone())
                        .collect();
                    engine.record_plugin_load_reports(&server, run.index, run.generation, run.pid, &self.reports, &crash_markers);
                    self.verified = engine.last_verified_plugins(&server);
                }
            }
        }
    }

    fn check_projects(&mut self, ctx: &egui::Context, sources: Vec<(String, &'static plugin_feed::Source)>, manual: bool) {
        if self.checking.is_some() || sources.is_empty() {
            return;
        }
        self.checking = Some(worker(ctx, move || {
            Ok(sources.into_iter().map(|(name, src)| (name, src.project(manual))).collect())
        }));
    }

    fn observe_checks(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.checking.as_ref().and_then(poll) {
            self.checking = None;
            self.recount = true;
            let failed = result.as_ref().is_err() || result.as_ref().is_ok_and(|m| m.values().any(Result::is_err));
            match result {
                Ok(results) => {
                    self.advisory = results;
                    self.checked_at = now();
                }
                Err(error) => {
                    self.advisory.clear();
                    self.error = error;
                }
            }
            let jitter = self.check_key.bytes().next().unwrap_or_default() as u64;
            self.next_check = Some(Instant::now() + Duration::from_secs(if failed { 300 + jitter } else { 3600 + jitter }));
        }
        if !self.checks.automatic || !self.ready() || self.checking.is_some() {
            return;
        }
        if let Some(delay) = self.next_check.and_then(|time| time.checked_duration_since(Instant::now())) {
            ctx.request_repaint_after(delay);
            return;
        }
        let Some(scan) = &self.scan else { return };
        let sources = scan
            .inventory
            .plugins
            .iter()
            .filter(|p| !p.removed)
            .filter_map(|p| plugin_feed::source(&p.name).map(|source| (p.name.clone(), source)))
            .collect::<Vec<_>>();
        if sources.is_empty() {
            self.next_check = Some(Instant::now() + Duration::from_secs(300));
        }
        self.check_projects(ctx, sources, false);
    }

    fn held(&self, p: &Plugin, remote: &str) -> bool {
        self.checks.pinned.get(&p.name) == Some(&p.version) || self.checks.skipped.get(&p.name).is_some_and(|v| v == remote)
    }

    fn newer_source(&self, p: &Plugin) -> bool {
        self.advisory
            .get(&p.name)
            .and_then(|r| r.as_ref().ok())
            .is_some_and(|v| !self.held(p, v) && plugin_feed::newer_advisory(&p.version, v))
    }

    /// What is running and its Cancel button, for a row that wraps.
    fn job_progress_ui(&mut self, ui: &mut Ui) {
        if self.job.is_none() {
            return;
        }
        let has_cancel = self.maintenance_cancel.is_some() || self.download_cancel.is_some();
        let needed = if has_cancel { 460. } else { 220. };
        let before = ui.available_size_before_wrap().x;
        let width = if before >= needed { before } else { ui.max_rect().width() }.max(60.);
        ui.allocate_ui_with_layout(
            egui::vec2(width, BUTTON_HEIGHT),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if let Some(cancel) = &self.download_cancel {
                    let cancelling = cancel.load(std::sync::atomic::Ordering::Relaxed);
                    if ui
                        .add_enabled(
                            !cancelling,
                            egui::Button::new(if cancelling {
                                "Cancelling download… Waiting for the current network request to return."
                            } else {
                                "Cancel download"
                            }),
                        )
                        .on_hover_text("Cancel the package download and discard the temporary file. Nothing is installed.")
                        .clicked()
                    {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                if let Some(cancel) = &self.maintenance_cancel {
                    let cancelling = cancel.load(std::sync::atomic::Ordering::Relaxed);
                    let (text, hint) = if self.progress == RESTARTING {
                        ("Stop here", "Servers that have not started yet stay stopped.")
                    } else {
                        (
                            "Cancel this change",
                            "No plugin is changed unless every server has stopped cleanly.",
                        )
                    };
                    let text = if cancelling { "Cancelling…" } else { text };
                    if ui.add_enabled(!cancelling, egui::Button::new(text)).on_hover_text(hint).clicked() {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    busy(ui);
                    let label = ui.label(self.progress);
                    if self.progress == STOPPING || self.progress == RESTARTING {
                        label.on_hover_text(if self.progress == STOPPING {
                            "Warning players, then stopping the servers. You can watch each one in Overview."
                        } else {
                            "Starting the servers and checking that their plugins load. You can watch each one in Overview."
                        });
                    }
                });
            },
        );
    }

    fn check_qualified(&self, name: &str) -> Result<plugin_feed::Release, String> {
        #[cfg(test)]
        if let Some(check) = &self.test_release_check {
            return check(name);
        }
        plugin_feed::check(name)
    }

    fn is_qualified_name(&self, name: &str) -> bool {
        #[cfg(test)]
        if let Some(check) = &self.test_release_check {
            return check(name).is_ok();
        }
        plugin_feed::qualified(name)
    }

    fn release_still_qualified(&self, name: &str, release: &plugin_feed::Release) -> bool {
        !release.is_expired() && release.review_metadata_complete() && self.check_qualified(name).is_ok_and(|current| &current == release)
    }

    fn clear_obsolete_feed(&mut self, name: &str, error: String) {
        let entry = self.feeds.entry(name.to_owned()).or_default();
        entry.release = None;
        entry.checked.clear();
        entry.error = error;
        if self.download_review.as_ref().is_some_and(|item| item.name == name) {
            self.download_review = None;
        }
        self.recount = true;
    }

    fn prune_obsolete_feeds(&mut self, inventory: Option<&Inventory>) {
        let mut changed = false;
        let checks: Vec<(String, bool)> = self
            .feeds
            .iter()
            .map(|(name, feed)| {
                let active = inventory.is_none_or(|inv| inv.plugins.iter().any(|p| !p.removed && p.name == *name));
                let valid = active
                    && feed
                        .release
                        .as_ref()
                        .is_none_or(|release| self.release_still_qualified(name, release));
                (name.clone(), valid)
            })
            .collect();
        for (name, valid) in checks {
            if valid {
                continue;
            }
            let active = inventory.is_none_or(|inv| inv.plugins.iter().any(|p| !p.removed && p.name == name));
            if !active {
                self.feeds.remove(&name);
                changed = true;
                continue;
            }
            let remove_entry = self.feeds.get_mut(&name).is_some_and(|feed| {
                if feed.release.take().is_some() {
                    feed.checked.clear();
                    changed = true;
                    feed.error.is_empty()
                } else {
                    false
                }
            });
            if remove_entry {
                self.feeds.remove(&name);
            }
        }
        let clear_download_review = self.download_review.as_ref().is_some_and(|item| {
            let invalid_plugin = inventory.is_some_and(|inv| {
                !inv.warnings.is_empty()
                    || !inv.plugins.iter().any(|p| {
                        !p.removed
                            && p.staged.is_empty()
                            && p.warnings.is_empty()
                            && p.name == item.name
                            && self.checks.pinned.get(&p.name) != Some(&p.version)
                    })
            });
            invalid_plugin || Instant::now() >= item.expires || !self.release_still_qualified(&item.name, &item.release)
        });
        if clear_download_review {
            self.download_review = None;
            changed = true;
        }
        if changed {
            self.recount = true;
        }
    }

    fn ready(&self) -> bool {
        !self.stale && self.job.is_none() && self.browsing()
    }
    /// Why nothing on this page can be changed right now. None leaves the control's own reason.
    pub(super) fn busy_reason(&self) -> Option<&'static str> {
        if self.job.is_some() {
            Some(WAIT)
        } else {
            self.stale.then_some("The plugin list is out of date.")
        }
    }
    fn available(&self, p: &Plugin) -> Option<&str> {
        if p.removed {
            return None;
        }
        let feed = self.feeds.get(&p.name)?;
        let release = feed.release.as_ref()?;
        (feed.error.is_empty()
            && self.release_still_qualified(&p.name, release)
            && !self.held(p, release.version.trim_start_matches('v'))
            && plugin_feed::newer_advisory(&p.version, &release.version))
        .then_some(release.version.as_str())
    }

    fn at_list(&self) -> bool {
        self.on_list_page() && self.scan.as_ref().is_none_or(|s| s.recovery.is_none())
    }
    fn on_list_page(&self) -> bool {
        self.browsing() && !self.drill
    }
    /// The list or a plugin's page, rather than its settings or a confirm screen.
    fn browsing(&self) -> bool {
        self.editor.is_none() && self.review.is_none() && self.download_review.is_none()
    }

    fn dropped_files(&mut self, ui: &mut Ui) {
        if !self.ready() {
            return;
        }
        if ui.input(|i| !i.raw.hovered_files.is_empty()) {
            banner(ui, ACCENT, "Drop plugin ZIPs here to add or update them.", None);
        }
        let zip = |path: &PathBuf| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
        let dropped: Vec<_> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        let paths: Vec<_> = dropped.into_iter().filter(zip).collect();
        if !paths.is_empty() {
            self.choose(ui.ctx(), Some(paths), None);
        }
    }

    /// Takes the change the owner just asked for. One checked against an old scan waits for a new one first.
    fn settle(&mut self, ctx: &egui::Context, index: usize, engine: Arc<Engine>, local: bool) {
        if self.job.is_some() {
            return;
        }
        let Some(scan) = self.scan.clone().filter(|_| self.wanted.is_some()) else {
            return;
        };
        if self.stale || scan.needs_refresh() {
            self.refresh(ctx, engine);
            return;
        }
        let Some(action) = self.wanted.take() else { return };
        let review = Review::new(action);
        if local && self.immediate(&scan, &review.action) {
            self.commit(ctx, index, engine, &scan, review);
        } else {
            self.error.clear();
            self.review = Some(review);
        }
        ctx.request_repaint();
    }

    /// A change that can be reversed in place, touches one plugin on one stopped server and has nothing more to say.
    fn immediate(&self, scan: &Scan, action: &Action) -> bool {
        matches!(action, Action::SetEnabled { .. } | Action::SaveConfig { .. })
            && self.run_state == State::Stopped
            && scan.profiles.len() == 1
            && scan.maintenance.as_ref().is_some_and(|plan| plan.running().next().is_none())
            && scan.inventory.warnings.is_empty()
            && plugins::untracked(&scan.inventory, action).is_empty()
    }
}
