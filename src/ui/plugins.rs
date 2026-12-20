//! Local, per-installation plugin management. Filesystem work never runs inside an egui frame.
mod compare;
use crate::plugin_document as document;
mod editor;
mod rebind;
mod retained;
mod review;
#[cfg(test)]
mod tests;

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

fn worker<T: Send + 'static>(ctx: &egui::Context, run: impl FnOnce() -> Result<T, String> + Send + 'static) -> Job<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
            .unwrap_or_else(|_| Err("The plugin task stopped unexpectedly. Refresh before continuing.".into()));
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
    time: String,
}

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
}

struct Review {
    additional: Vec<Review>,
    merges: BTreeMap<String, plugins::MergeChoice>,
    comparison: compare::Compare,
    accepted: std::collections::BTreeSet<String>,
    action: Action,
    archive: Option<Box<Archive>>,
    expires: Instant,
    maintenance: bool,
    restart_maps: bool,
    trusted: bool,
    downgrade: bool,
}

impl Review {
    fn new(action: Action) -> Self {
        Self {
            additional: Vec::new(),
            merges: Default::default(),
            action,
            comparison: Default::default(),
            accepted: Default::default(),
            archive: None,
            expires: Instant::now() + Duration::from_secs(300),
            maintenance: false,
            restart_maps: false,
            trusted: false,
            downgrade: false,
        }
    }
    fn archive(archive: Box<Archive>) -> Self {
        let action = Action::Install {
            path: archive.path.clone(),
            sha256: archive.package.sha256.clone(),
        };
        Self {
            archive: Some(archive),
            ..Self::new(action)
        }
    }

    fn batch(archives: Vec<Archive>) -> Self {
        let additional = archives.into_iter().map(|a| Self::archive(Box::new(a))).collect();
        Self {
            additional,
            ..Self::new(Action::UpdateSelected { packages: vec![] })
        }
    }

    fn update(&self) -> Option<plugins::Update> {
        let a = self.archive.as_ref()?;
        Some(plugins::Update {
            name: a.package.name.clone(),
            path: a.path.clone(),
            sha256: a.package.sha256.clone(),
            merges: self.merges.clone(),
        })
    }

    fn clear_private(&mut self) {
        self.comparison = Default::default();
        // A focus change hides the diff. Keep approved file hashes, which contain no values.
        for child in &mut self.additional {
            child.clear_private();
        }
    }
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

#[derive(Default, Copy, Clone, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    On,
    Off,
    Staged,
    Local,
    Updates,
    Attention,
}

impl Filter {
    const OPTIONS: [(Self, &'static str); 7] = [
        (Self::All, "All"),
        (Self::On, "On"),
        (Self::Off, "Off"),
        (Self::Staged, "Staged"),
        (Self::Local, "Local"),
        (Self::Updates, "Updates"),
        (Self::Attention, "Needs attention"),
    ];
}

#[derive(Default)]
pub(super) struct Manager {
    rebind: rebind::Recovery,
    pub(super) preview_installed: bool,
    pub(super) sample_settings: bool,
    show_path: bool,
    root: PathBuf,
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
    filter: Filter,
    descending: bool,
    cursor_visible: bool,
    counts: [usize; Filter::OPTIONS.len()],
    filtered: Option<Arc<[usize]>>,
    selected: Option<String>,
    detail: usize,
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
    run_mode: ApiMode,
    use_server_api: bool,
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
            self.review = None;
            self.download_review = None;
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
        let editing = self.editor.as_ref().map(|e| e.plugin_name().to_owned()).zip(self.scan.clone());
        self.reset_reports();
        self.reset_details();
        self.stale = true;
        self.start(ctx, "Checking plugin folders…", move || {
            let profiles = engine.plugin_profiles(&root)?;
            let inventory = plugins::inventory(&root)?;
            let next=Scan {
                maintenance:engine.maintenance_plan(&root).ok(),
                recovery:plugins::pending_recovery(&root)?,
                inventory,
                profiles,
                time: now(),
            };
            if editing.is_some_and(|(name,old)|!old.same_draft(&next, &name)) {
                return Err("The plugins, staged changes or affected profiles changed. Your draft is still open. Compare it with the new installation before reopening this file.".into());
            }
            Ok(Outcome::Scan(Arc::new(next)))
        });
    }
    fn finish(&mut self, ctx: &egui::Context, engine: Arc<Engine>) {
        let Some(outcome) = self.job.as_ref().and_then(poll) else { return };
        self.job = None;
        self.maintenance_cancel = None;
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
            Err(error) => {
                self.error = error;
            }
            Ok(Outcome::Scan(scan)) => {
                self.filtered = None;
                self.drill = false;
                self.stale = false;
                let list = &scan.inventory.plugins;
                if self.selected.as_ref().is_none_or(|name| !list.iter().any(|p| &p.name == name)) {
                    self.selected = list.first().map(|p| p.name.clone());
                    self.detail = 0;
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
            Ok(Outcome::Open(editor)) => {
                self.download_review = None;
                self.editor = Some(editor);
            }
            Ok(Outcome::Checked(results)) => {
                self.filtered = None;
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
            Ok(Outcome::CheckRestart(message)) => {
                self.notice.clear();
                self.editor = None;
                self.download_review = None;
                self.refresh(ctx, engine);
                self.error = message;
            }
            Ok(Outcome::Applied(message)) => {
                self.notice = message;
                self.editor = None;
                self.download_review = None;
                self.refresh(ctx, engine);
            }
        }
    }

    fn choose(&mut self, ctx: &egui::Context, path: Option<PathBuf>, target: Option<String>) {
        let label = if path.is_none() {
            "Choose a ZIP in the file picker to inspect it…"
        } else {
            "Inspecting the plugin package…"
        };
        self.start(ctx, label, move || {
            let path = path.or_else(|| filtered(picker(), &[("Plugin package", &["zip"])]).pick_file());
            let archive = path.map(|path| Archive::inspect(path, None).map(Box::new)).transpose()?;
            if let (Some(archive), Some(expected)) = (&archive, target) {
                if archive.package.name != expected {
                    return Err(format!(
                        "This ZIP contains {}. Choose an update for {expected}.",
                        archive.package.name
                    ));
                }
            }
            Ok(Outcome::Archive(archive))
        });
    }

    fn choose_updates(&mut self, ctx: &egui::Context, paths: Option<Vec<PathBuf>>) {
        let label = if paths.is_none() {
            "Choose ZIPs in the file picker to inspect them…"
        } else {
            "Inspecting the selected plugin packages…"
        };
        self.start(ctx, label, move || {
            let Some(paths) = paths.or_else(|| filtered(picker(), &[("Plugin packages", &["zip"])]).pick_files()) else {
                return Ok(Outcome::Archive(None));
            };
            if paths.is_empty() || paths.len() > plugins::MAX_UPDATES {
                return Err(format!("Choose up to {} update ZIPs at a time.", plugins::MAX_UPDATES));
            }
            let mut packages = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            for path in paths {
                let archive = Archive::inspect(path, None)?;
                if !seen.insert(archive.package.name.to_ascii_lowercase()) {
                    return Err(format!("Choose only one update for {}.", archive.package.name));
                }
                packages.push(archive);
            }
            Ok(Outcome::Batch(packages))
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

impl App {
    /// Return false to draw the pre-existing ArkAPI panel, including recovery and direct-start consent.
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
        manager.finish(ui.ctx(), engine.clone());
        if server.folder.trim().is_empty() {
            manager.hide();
            return false;
        }
        if manager.root != root {
            manager.hide();
            if manager.unsaved() || manager.job.is_some() {
                ui.label("Another installation has a plugin task or an unsaved settings draft.");
                ui.label(manager.root.display().to_string());
                if manager.job.is_none() && danger_twice(ui, "drop-previous-plugin", true, "Discard previous draft", "Confirm discard", "")
                {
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
        manager.use_server_api = server.use_server_api;
        if manager.profile != server.endpoint {
            manager.reset_reports();
            manager.verified.clear();
            manager.verified_revision.clear();
            manager.profile.clone_from(&server.endpoint);
            manager.hide();
            manager.review = None;
            manager.download_review = None;
            manager.data_ready = false;
        }
        if let Some(editor) = manager.editor.as_mut().filter(|_| self.screenshot.is_some()) {
            editor.show_sample();
        }
        let previous = manager.tab;
        // Use the app's destination after switching profiles or resolving an unsaved-draft dialog.
        // Existing offline previews still default to the core panel.
        manager.tab = if self.screenshot.is_some() && !manager.preview_installed {
            3
        } else {
            self.tab.min(3)
        };
        if (manager.editor.is_none() && !manager.drill) || manager.tab != 0 {
            marked_tabs(
                ui,
                &mut manager.tab,
                &["Installed", "Updates", "History", "ArkAPI"],
                &[icon::MODS, icon::UPDATE, icon::SCHEDULE, icon::API],
            );
        }
        self.tab = manager.tab;
        if manager.tab != previous {
            manager.drill = false;
            manager.data_ready = false;
            manager.hide();
            manager.review = None;
            manager.download_review = None;
            if manager.scan.is_none() {
                manager.error.clear();
            }
        }
        if manager.tab == 3 {
            return false;
        }
        if manager.scan.is_none() && manager.job.is_none() && manager.error.is_empty() {
            manager.refresh(ui.ctx(), engine.clone());
        }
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
        let ctx = ui.ctx().clone();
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
                if manager.editor.is_none()
                    && manager.review.is_none()
                    && manager.download_review.is_none()
                    && !manager.drill
                    && manager.scan.as_ref().is_some_and(|s| s.recovery.is_none())
                {
                    ui.horizontal_wrapped(|ui| {
                        if manager.tab == 0 && icon_button_if(ui, manager.ready(), icon::ADD, "Install from ZIP", Look::Primary).clicked() {
                            manager.choose(&ctx, None, None);
                        }
                        if icon_button_if(ui, manager.job.is_none(), icon::REFRESH, "Refresh", Look::Plain)
                            .on_hover_text(format!(
                                "Scan plugins and the startup log again. Last scan {}",
                                manager.scan.as_ref().unwrap().time
                            ))
                            .clicked()
                        {
                            manager.refresh(&ctx, engine.clone());
                        }
                        if icon_button(
                            ui,
                            icon::FOLDER,
                            if manager.show_path { "Hide path" } else { "Install path" },
                            Look::Plain,
                        )
                        .on_hover_text(root.display().to_string())
                        .clicked()
                        {
                            manager.show_path = !manager.show_path;
                        }
                        if manager.tab == 0 {
                            let api = if !server.use_server_api {
                                "ArkAPI off".into()
                            } else if server.api_version.is_empty() {
                                "ArkAPI requested".into()
                            } else {
                                format!("ArkAPI {}", server.api_version)
                            };
                            pill(ui, &api, MUTED);
                            ui.colored_label(
                                MUTED,
                                match (running, mode) {
                                    (false, _) if !server.use_server_api => "Turn on ArkAPI to load plugins.",
                                    (false, _) => "Applies at the next ArkAPI start.",
                                    (_, ApiMode::Bypassed) => "Started without ArkAPI for this run",
                                    (_, ApiMode::Direct) => "Direct start. Plugins are inactive.",
                                    _ if manager.reading.is_some() => "Checking this run’s loader log…",
                                    _ if manager.reports.is_empty() => "Observed load unknown. Refresh to check the loader log.",
                                    _ => "Load results from this run’s startup log",
                                },
                            );
                        }
                    });
                }
                if let Some(scan) = &manager.scan {
                    if scan.profiles.len() > 1
                        || manager.show_path
                        || manager.review.is_some()
                        || manager.download_review.is_some()
                        || scan.recovery.is_some()
                    {
                        ui.colored_label(
                            if scan.profiles.len() > 1 { WARN } else { MUTED },
                            format!("Affected profiles: {}", scan.profiles.join(", ")),
                        );
                    }
                }
                if (manager.show_path && manager.editor.is_none()) || manager.review.is_some() || manager.download_review.is_some() {
                    ui.monospace(root.display().to_string());
                }
                if let Some(scan) = &manager.scan {
                    for warning in &scan.inventory.warnings {
                        ui.colored_label(WARN, warning);
                    }
                }
                if !manager.error.is_empty() {
                    banner(ui, WARN, &manager.error, None);
                }
                if !manager.notice.is_empty() && banner(ui, GOOD, &manager.notice, Some("Dismiss")) {
                    manager.notice.clear();
                }
                manager.job_progress_ui(ui);
                let Some(scan) = manager.scan.clone() else {
                    manager.rebind_ui(ui, index, engine.clone(), self.screenshot.is_none() && !running && !self.locked);
                    if manager.job.is_none() && ui.button("Try again").clicked() {
                        manager.refresh(&ctx, engine.clone());
                    }
                    return;
                };
                if let Some(record) = scan.recovery.clone() {
                    ui.colored_label(WARN, "Stop all listed profiles to recover the interrupted plugin change.");
                    ui.label("The Hub checks the saved files before finishing or reversing the change.");
                    ui.monospace(root.display().to_string());
                    if ui.add_enabled(manager.job.is_none(), styled("Refresh", Look::Plain)).clicked() {
                        manager.refresh(&ctx, engine.clone());
                    }
                    let allowed =
                        self.screenshot.is_none() && !running && !manager.stale && manager.job.is_none() && manager.editor.is_none();
                    if danger_twice(ui, "recover-plugin-change", allowed, "Recover plugin files", "Confirm recovery", "") {
                        manager.writing = true;
                        manager.start(&ctx, "Recovering plugin files…", move || {
                            engine.repair_plugins(index, &root, &scan.profiles, &record).map(Outcome::Applied)
                        });
                    }
                    return;
                }
                if manager.review.is_some() {
                    manager.review_ui(ui, index, engine, &scan, self.screenshot.is_none());
                    return;
                }
                if manager.download_review.is_some() {
                    manager.download_review_ui(ui, &scan, self.screenshot.is_none());
                    return;
                }
                if manager.editor.is_some()
                    && manager.tab != 0
                    && banner(
                        ui,
                        ACCENT,
                        "A private settings file is open. Close it before changing plugins.",
                        Some("Return to settings"),
                    )
                {
                    manager.tab = 0;
                    self.tab = 0;
                }
                if manager.tab == 0 {
                    if manager.editor.is_some()
                        && manager.job.is_none()
                        && (manager.stale || scan.needs_refresh())
                        && banner(
                            ui,
                            WARN,
                            "Recheck the installation before saving. Your draft will stay open.",
                            Some("Recheck installation"),
                        )
                    {
                        manager.refresh(&ctx, engine.clone());
                    }
                    if let Some(editor) = &mut manager.editor {
                        let mut command = None;
                        ui.add_enabled_ui(manager.job.is_none(), |ui| {
                            command = editor.draw(ui, &root);
                        });
                        match command {
                            Some(editor::Command::Close) => manager.editor = None,
                            Some(editor::Command::Review(_)) if manager.stale || scan.needs_refresh() => {
                                if manager.job.is_none() {
                                    manager.refresh(&ctx, engine.clone());
                                }
                            }
                            Some(editor::Command::Review(action)) => manager.review = Some(Review::new(action)),
                            None => {}
                        }
                        return;
                    }
                }
                if manager.ready() && manager.tab != 2 && ui.input(|i| !i.raw.hovered_files.is_empty()) {
                    banner(ui, ACCENT, "Drop a plugin ZIP to install or several ZIPs to update together.", None);
                }
                if manager.stale && manager.job.is_none() {
                    ui.colored_label(WARN, "Showing the last successful scan. Refresh before making changes.");
                }
                if manager.ready() && manager.tab != 2 {
                    let mut paths: Vec<_> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
                    if paths.len() > 1 {
                        manager.choose_updates(&ctx, Some(paths));
                    } else if let Some(path) = paths
                        .pop()
                        .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")))
                    {
                        manager.choose(&ctx, Some(path), None);
                    }
                }
                ui.add_enabled_ui(manager.job.is_none(), |ui| match manager.tab {
                    0 => manager.installed(ui, &scan.inventory),
                    1 => manager.updates(ui, &scan.inventory),
                    _ => history(ui, &scan.inventory, None),
                });
                if manager.save_checks && self.screenshot.is_none() {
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
                self.tab = manager.tab;
            });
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
        any = true;
        ui.label(line);
    }
    if !any {
        ui.colored_label(MUTED, "No recorded changes for this selection.");
    }
}

fn version(s: &str) -> &str {
    if s.is_empty() {
        "Unknown"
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
        self.filtered = None;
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
            if self.stale {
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
            self.filtered = None;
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

    fn attention(&self, p: &Plugin) -> bool {
        p.crash_marker || !p.warnings.is_empty() || matches!(self.reports.get(&p.name), Some(&"Failed" | &"Dependency missing"))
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
            self.filtered = None;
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

    fn job_progress_ui(&mut self, ui: &mut Ui) {
        if self.job.is_none() {
            return;
        }
        ui.horizontal(|ui| {
            busy(ui);
            ui.label(self.progress);
            if let Some(cancel) = &self.maintenance_cancel {
                if ui
                    .button("Cancel maintenance")
                    .on_hover_text("Stop before commit. A committed change stays applied.")
                    .clicked()
                {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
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
        });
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
        self.filtered = None;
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
                            && p.managed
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
            self.filtered = None;
        }
    }

    fn ready(&self) -> bool {
        !self.stale && self.editor.is_none() && self.job.is_none() && self.review.is_none() && self.download_review.is_none()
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

    fn installed(&mut self, ui: &mut Ui, inventory: &Inventory) {
        if inventory.plugins.is_empty() {
            section(
                ui,
                "No plugins found",
                "Choose a plugin ZIP from its publisher or refresh after copying a plugin into ArkApi/Plugins.",
                |ui| {
                    ui.label("Plugins run native code. Only install packages you trust.");
                },
            );
            return;
        }
        let wide = ui.available_width() >= 570.;
        if self.drill {
            let rows = self.filtered.clone().unwrap_or_default();
            let current = rows
                .iter()
                .position(|&i| self.selected.as_ref() == Some(&inventory.plugins[i].name));
            let find = ui.is_enabled() && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F));
            let back = ui.is_enabled() && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if find
                || back
                || current.is_none()
                || ui
                    .button("Back to library")
                    .on_hover_text("Escape returns to the list. Ctrl+F searches it.")
                    .clicked()
            {
                self.drill = false;
            } else {
                if let Some(next) = list_move(ui, false, rows.len(), current) {
                    self.selected = Some(inventory.plugins[rows[next]].name.clone());
                    self.detail = 0;
                }
                self.selection(ui, inventory);
                return;
            }
        }
        self.library(ui, inventory, wide);
    }

    fn rebuild_library(&mut self, inventory: &Inventory) {
        let query = self.query.trim().to_lowercase();
        let mut rows = Vec::new();
        self.counts.fill(0);
        for (i, p) in inventory.plugins.iter().enumerate() {
            let update = self.available(p).is_some() || self.newer_source(p);
            let matches = |filter| match filter {
                Filter::All => true,
                Filter::On => p.enabled && !p.removed,
                Filter::Off => !p.enabled && !p.removed,
                Filter::Local => !p.managed,
                Filter::Staged => !p.staged.is_empty(),
                Filter::Updates => update,
                Filter::Attention => self.attention(p) || p.removed || !p.staged.is_empty() || !p.managed || update,
            };
            let flags = Filter::OPTIONS.map(|(filter, _)| matches(filter));
            for (count, yes) in self.counts.iter_mut().zip(flags) {
                *count += usize::from(yes);
            }
            if flags[self.filter as usize]
                && (query.is_empty() || p.name.to_lowercase().contains(&query) || p.full_name.to_lowercase().contains(&query))
            {
                rows.push(i);
            }
        }
        if self.descending {
            rows.reverse();
        }
        self.filtered = Some(rows.into());
    }
    fn library(&mut self, ui: &mut Ui, inventory: &Inventory, wide: bool) {
        let mut changed = self.filtered.is_none();
        if changed {
            self.rebuild_library(inventory);
        }
        let mut searching = false;
        let mut open_match = false;
        let compact = ui.available_width() < 875.;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.;
            let search = spoken(
                ui.add(
                    search_field(&mut self.query)
                        .desired_width(202.)
                        .id(egui::Id::unique(("plugin-search", &self.root)))
                        .hint_text("Find a plugin    Ctrl+F"),
                ),
                "Find a plugin",
            )
            .on_hover_text("Use Up and Down in search, or F3 and Shift+F3, to move through matches.");
            find_focus(ui, &search);
            searching = search.has_focus();
            open_match = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if search.changed() {
                self.filtered = None;
            }
            for ((filter, label), count) in Filter::OPTIONS.into_iter().zip(self.counts) {
                if compact && self.filter != filter && matches!(filter, Filter::Staged | Filter::Local | Filter::Updates) {
                    continue;
                }
                if filter != Filter::All && count == 0 && self.filter != filter {
                    continue;
                }
                if chip(ui, self.filter == filter, &format!("{label}  {count}")) {
                    self.filter = filter;
                    self.filtered = None;
                }
            }
            if compact {
                row_menu(ui, "filters", "filters", |ui| {
                    for ((filter, label), count) in Filter::OPTIONS.into_iter().zip(self.counts) {
                        if matches!(filter, Filter::Staged | Filter::Local | Filter::Updates)
                            && menu_item_if(ui, count != 0, &format!("{label}  {count}"), "No matching plugins")
                        {
                            self.filter = filter;
                            self.filtered = None;
                        }
                    }
                    if menu_item(ui, if self.descending { "Sort A–Z" } else { "Sort Z–A" }) {
                        self.descending = !self.descending;
                        self.filtered = None;
                    }
                });
            } else if ui
                .button(if self.descending { "Z–A" } else { "A–Z" })
                .on_hover_text("Reverse name order")
                .clicked()
            {
                self.descending = !self.descending;
                self.filtered = None;
            }
        });
        if self.filtered.is_none() {
            changed = true;
            self.rebuild_library(inventory);
        }
        let rows = self.filtered.clone().unwrap_or_default();
        if rows.is_empty() {
            ui.label(if self.filter == Filter::Updates {
                "No checked updates match. Visit Updates to see available sources."
            } else {
                "No plugins match this view."
            });
            if ui.button("Clear search and filters").clicked() {
                self.query.clear();
                self.filter = Filter::All;
                self.filtered = None;
            }
            return;
        }
        let previous = rows
            .iter()
            .position(|&i| self.selected.as_ref() == Some(&inventory.plugins[i].name));
        let next = list_move(ui, searching, rows.len(), previous);
        if next.is_some() {
            self.cursor_visible = true;
        } else if changed || ui.input(|i| i.pointer.any_pressed()) {
            self.cursor_visible = false;
        }
        if open_match {
            self.drill = true;
            ui.ctx().request_repaint();
        }
        if previous.is_none() || next.is_some() {
            self.selected = Some(inventory.plugins[rows[next.unwrap_or(0)]].name.clone());
            self.detail = 0;
        }
        let height = (ui.clip_rect().bottom() - ui.cursor().top() - 12.).max(120.);
        let target = next.or_else(|| changed.then_some(previous.unwrap_or(0)));
        let mut area = egui::ScrollArea::vertical()
            .id_salt("plugin-list")
            .max_height(height)
            .auto_shrink(false);
        if let Some(row) = target {
            let top = row as f32 * (PLUGIN_ROW + ui.spacing().item_spacing.y);
            area = area.vertical_scroll_offset((top - height * 0.45).max(0.));
        }
        area.show_rows(ui, PLUGIN_ROW, rows.len(), |ui, range| {
            for i in range {
                let p = &inventory.plugins[rows[i]];
                let highlight = (searching || self.cursor_visible) && self.selected.as_ref() == Some(&p.name);
                ui.push_id((&p.name, p.enabled), |ui| {
                    super::mods::row_frame(ui, !p.enabled || p.removed, |ui| {
                        self.library_row(ui, inventory, p, wide, highlight);
                    });
                });
            }
        });
    }

    fn observed_load(&self, p: &Plugin) -> (&'static str, egui::Color32, &'static str) {
        let running = self.launch.is_some() || matches!(self.run_state, State::Starting | State::Running);
        if !running && !self.reports.contains_key(&p.name) {
            return ("Not running", MUTED, "Not running (no live load state)");
        }
        if self.run_mode == ApiMode::Bypassed {
            return ("Bypassed", WARN, "Bypassed (started without ArkAPI for this run)");
        }
        if self.run_mode == ApiMode::Direct {
            return ("Direct start", MUTED, "Inactive (direct start without ArkAPI)");
        }
        if p.removed {
            return ("Removed", MUTED, "Removed (not installed for this run)");
        }
        if !p.enabled {
            return ("Not loaded", MUTED, "Disabled (stored outside ArkApi/Plugins for this run)");
        }
        if self.reading.is_some() {
            return ("Checking log…", MUTED, "Checking this run’s ArkAPI startup log…");
        }
        if let Some(&report) = self.reports.get(&p.name) {
            return match report {
                "Failed" => ("Failed", WARN, "Failed to load (reported in this run’s ArkAPI log)"),
                "Dependency missing" => (
                    "Dependency missing",
                    WARN,
                    "Missing required dependency (reported in this run’s ArkAPI log)",
                ),
                "Loaded" if !p.crash_marker => ("Loaded", GOOD, "Observed loaded (verified from this run’s ArkAPI log)"),
                _ => ("Check log", WARN, "Unknown — OffsetCrash.json is present; check the ArkAPI log"),
            };
        }
        if p.crash_marker {
            ("Check log", WARN, "Unknown — OffsetCrash.json is present; check the ArkAPI log")
        } else {
            ("Load unknown", MUTED, "Unknown (missing or ambiguous loader evidence)")
        }
    }

    fn status(&self, p: &Plugin) -> Option<(&'static str, egui::Color32)> {
        if p.removed {
            return Some(("Removed", MUTED));
        }
        if !p.warnings.is_empty() {
            return Some(("Review warnings", WARN));
        }
        if let Some(&report) = self.reports.get(&p.name) {
            if report != "Loaded" {
                return Some((report, WARN));
            }
            if !p.crash_marker {
                return Some((report, GOOD));
            }
        }
        if p.crash_marker {
            Some(("Check log", WARN))
        } else if p.enabled && (self.launch.is_some() || matches!(self.run_state, State::Starting | State::Running)) {
            let (label, colour, _) = self.observed_load(p);
            Some((label, colour))
        } else {
            None
        }
    }

    fn library_row(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, wide: bool, highlight: bool) {
        let source = if p.essential {
            "Essential"
        } else if p.managed {
            "Managed"
        } else {
            "Local"
        };
        let state = if p.removed {
            "Removed"
        } else if p.enabled {
            "On"
        } else {
            "Off"
        };
        let status = self.status(p);
        let staged = !p.staged.is_empty();
        let ready = self.ready() && inventory.warnings.is_empty() && p.warnings.is_empty() && !p.removed;
        let mut open = false;
        let mut detail = if p.removed { 2 } else { 0 };
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), PLUGIN_BODY),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.set_min_height(PLUGIN_BODY);
                if wide {
                    row_menu(ui, &p.name, &p.name, |ui| {
                        open |= menu_item(ui, "Details");
                        if p.managed
                            && !p.removed
                            && menu_item_if(
                                ui,
                                ready && !staged,
                                "Update from ZIP",
                                "Resolve warnings and staged settings first.",
                            )
                        {
                            self.choose(ui.ctx(), None, Some(p.name.clone()));
                        }
                        if p.managed && menu_item(ui, "Recovery and removal") {
                            open = true;
                            detail = 2;
                        }
                        if menu_item(ui, "History") {
                            open = true;
                            detail = 3;
                        }
                    });
                    if p.removed || !p.warnings.is_empty() {
                        open |= ui.button(if p.removed { "Recovery options" } else { "Review warnings" }).clicked();
                    } else if !p.managed {
                        self.adopt_button(ui, p, ready);
                    } else {
                        self.switch_button(ui, inventory, p, ready);
                        if ui
                            .add_enabled(ready && (!p.configs.is_empty() || staged), styled("Settings", Look::Plain))
                            .on_disabled_hover_text("No editable settings are available right now.")
                            .clicked()
                        {
                            self.selected = Some(p.name.clone());
                            if let [file] = p.configs.as_slice() {
                                self.open_file(ui.ctx(), p.name.clone(), file.clone(), p.staged.contains(file));
                            } else {
                                detail = 1;
                                open = true;
                            }
                        }
                    }
                }
                let identity = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), PLUGIN_BODY),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        badge(ui, p);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 4.;
                            ui.set_width(ui.available_width());
                            let colour = if highlight {
                                ACCENT
                            } else if p.enabled && !p.removed {
                                TEXT
                            } else {
                                MUTED
                            };
                            ui.add(
                                egui::Label::new(egui::RichText::new(&p.name).color(colour).strong())
                                    .selectable(false)
                                    .truncate(),
                            );
                            ui.horizontal(|ui| {
                                ui.set_height(22.);
                                if let Some((text, colour)) = status {
                                    pill(ui, text, colour);
                                }
                                if staged {
                                    pill(ui, "Staged", WARN);
                                }
                                if self.available(p).is_some() {
                                    pill(ui, "Update available", ACCENT);
                                } else if self.newer_source(p) {
                                    pill(ui, "Newer source", ACCENT);
                                }
                                let mut meta = format!("{}     {source}", version_label(&p.version));
                                if (!wide || !p.managed) && !p.removed {
                                    meta.push_str(&format!("     {state}"));
                                }
                                if staged && wide {
                                    meta.push_str("     Apply or discard settings before updating");
                                }
                                ui.add(
                                    egui::Label::new(egui::RichText::new(meta).color(MUTED).size(scale::SMALL))
                                        .selectable(false)
                                        .truncate(),
                                );
                            });
                        });
                    },
                );
                let mut label = format!("{}, version {}, {source}, {state}", p.name, version(&p.version));
                if let Some((s, _)) = status {
                    label.push_str(&format!(", {s}"));
                }
                if staged {
                    label.push_str(", Staged");
                }
                let response = spoken(
                    ui.interact(identity.response.rect, ui.scope_id().with("details"), egui::Sense::click()),
                    &label,
                )
                .on_hover_text(format!("{label}\nView details, settings and history"))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
                if response.has_focus() || highlight {
                    ui.painter().rect_stroke(
                        response.rect.expand(3.),
                        5.,
                        egui::Stroke::new(1., ACCENT),
                        egui::StrokeKind::Inside,
                    );
                }
                open |= response.clicked();
            },
        );
        if open {
            self.selected = Some(p.name.clone());
            self.detail = detail;
            self.drill = true;
            self.cursor_visible = false;
            ui.ctx().request_repaint();
        }
    }

    fn adopt_button(&mut self, ui: &mut Ui, p: &Plugin, ready: bool) {
        if ui
            .add_enabled(ready, styled("Review and adopt", Look::Plain))
            .on_hover_text("Record this local copy to manage its settings, updates and switch. Its files stay in place.")
            .clicked()
        {
            self.review = Some(Review::new(Action::Adopt { name: p.name.clone() }));
        }
    }

    fn selection(&mut self, ui: &mut Ui, inventory: &Inventory) {
        let Some(rows) = &self.filtered else { return };
        if let Some(plugin) = rows
            .iter()
            .map(|&i| &inventory.plugins[i])
            .find(|p| self.selected.as_ref() == Some(&p.name))
        {
            card(ui, |ui| self.details(ui, inventory, plugin));
        }
    }

    fn switch_button(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin, ready: bool) {
        let mut on = p.enabled;
        let action = if on { "Turn off" } else { "Turn on" };
        let allowed = ready && (!p.essential || !on) && p.staged.is_empty();
        if ui
            .add_enabled_ui(allowed, |ui| switch(ui, &mut on, action))
            .inner
            .on_hover_text(format!("{action} {} for the next ArkAPI start. Review before applying.", p.name))
            .on_disabled_hover_text(if p.essential && p.enabled {
                "Essential plugins must stay on."
            } else if !p.staged.is_empty() {
                "Apply or discard staged settings first."
            } else {
                "Resolve warnings or refresh first."
            })
            .changed()
        {
            let name = p.name.clone();
            let enabled = !p.enabled;
            match plugins::switch_group(inventory, &name, enabled) {
                Ok(names) if names.len() > 1 => {
                    self.review = Some(Review::new(Action::SwitchGroup {
                        name: name.clone(),
                        names,
                        enabled,
                    }))
                }
                Ok(_) => {
                    self.review = Some(Review::new(Action::SetEnabled {
                        name: name.clone(),
                        enabled,
                    }))
                }
                Err(error) => self.error = error,
            }
        }
    }

    fn details(&mut self, ui: &mut Ui, inventory: &Inventory, p: &Plugin) {
        ui.horizontal_wrapped(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(34.), egui::Sense::hover());
            paint_badge(ui.painter(), rect, &p.name, true);
            card_title(ui, if p.full_name.is_empty() { &p.name } else { &p.full_name });
            pill(
                ui,
                if p.removed {
                    "Removed"
                } else if p.enabled {
                    "On for API starts"
                } else {
                    "Off for API starts"
                },
                if p.removed || !p.enabled { MUTED } else { GOOD },
            );
            if p.essential {
                pill(ui, "Essential", WARN);
            }
            let (load_pill, load_colour, _) = self.observed_load(p);
            if load_pill != "Not running" && load_pill != "Removed" {
                pill(ui, load_pill, load_colour);
            }
        });
        if p.crash_marker {
            ui.colored_label(WARN,"OffsetCrash.json is present. Check the ArkAPI log to see if the loader retried or skipped this plugin. The Hub keeps the marker.");
        }
        if p.prevent_unloading {
            ui.colored_label(
                MUTED,
                "The publisher blocks live unloading. Stop the server to switch or update this plugin.",
            );
        }
        for warning in &p.warnings {
            ui.colored_label(WARN, warning);
        }
        let ready = self.ready() && inventory.warnings.is_empty() && p.warnings.is_empty() && !p.removed;
        let name = p.name.clone();
        ui.horizontal_wrapped(|ui| {
            if !p.managed {
                if ui.add_enabled(ready, styled("Review and adopt", Look::Primary)).clicked() {
                    self.review = Some(Review::new(Action::Adopt { name: name.clone() }));
                }
                ui.colored_label(MUTED, "Adopt this local copy to edit settings, update it or turn it off. Adoption records its current files without changing them.");
            } else if !p.removed {
                self.switch_button(ui,inventory,p,ready);
                if ui.add_enabled(self.ready() && p.staged.is_empty() && inventory.warnings.is_empty(),
                    styled("Review local files", Look::Plain)).on_hover_text("Verify a manual update by comparing the DLL and metadata fingerprints with the publisher.").clicked() {
                    let root = self.root.clone();
                    let selected = name.clone();
                    self.start(ui.ctx(), "Checking local plugin files…", move || plugins::review_local_files(&root, &selected).map(Outcome::Review));
                }
                ui.label("Load on ArkAPI start");
                if ui
                    .add_enabled(ready && p.staged.is_empty(), styled("Update from ZIP", Look::Plain))
                    .clicked()
                {
                    self.choose(ui.ctx(), None, Some(name.clone()));
                }
                if danger_if(ui, ready && !p.essential && p.staged.is_empty(), "Remove plugin")
                    .on_disabled_hover_text(if p.essential {"Essential plugins must remain installed."} else {"Resolve warnings and staged settings first."}).clicked() {
                    self.review = Some(Review::new(Action::Remove { name: name.clone() }));
                }
            }
        });
        marked_tabs(
            ui,
            &mut self.detail,
            &["Overview", "Settings", "Versions", "Activity"],
            &[icon::INFO, icon::SLIDERS, icon::UPDATE, icon::SCHEDULE],
        );
        match self.detail {
            0 => {
                if !p.description.is_empty() {
                    ui.label(&p.description);
                }
                let installed_state = if p.removed {
                    format!("Removed (recovery copy kept, {})", version_label(&p.version))
                } else if p.managed {
                    format!("Installed (managed, {})", version_label(&p.version))
                } else {
                    format!("Installed locally (unmanaged, {})", version_label(&p.version))
                };
                let enabled_state = if p.removed {
                    "Off (removed)"
                } else if p.enabled && !self.use_server_api {
                    "Enabled for ArkAPI starts (ArkAPI is off for this server)"
                } else if p.enabled {
                    "Enabled for ArkAPI starts"
                } else {
                    "Disabled (stored outside ArkApi/Plugins)"
                };
                let (_, load_colour, load_detail) = self.observed_load(p);
                ui.label(format!("Installed state: {installed_state}"));
                ui.label(format!("Enabled state: {enabled_state}"));
                ui.horizontal_wrapped(|ui| {
                    ui.label("Observed load (this run):");
                    ui.colored_label(load_colour, load_detail);
                });
                self.last_working_ui(ui, &p.name);
                ui.label(format!("Minimum API version: {}", version(&p.min_api_version)));
                review::dependencies(ui, inventory, &p.name, &p.dependencies);
                if !p.configs.is_empty() {
                    ui.label(format!("Settings files: {}", p.configs.join(", ")));
                }
                if !p.staged.is_empty() {
                    ui.colored_label(ACCENT, "Review staged changes in Settings before updating.");
                }
                ui.add_space(4.);
                self.data_size_ui(ui, p);
                ui.add_space(4.);
                self.changelog_ui(ui, p);
            }
            1 => {
                if p.configs.is_empty() {
                    ui.label("No settings found. Some plugins create settings after their first successful start.");
                }
                for file in &p.configs {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(file);
                        let staged = p.staged.contains(file);
                        if ui
                            .add_enabled(
                                ready && p.managed,
                                styled(if staged { "Review staged settings" } else { "Edit settings" }, Look::Plain),
                            )
                            .clicked()
                        {
                            self.open_file(ui.ctx(), name.clone(), file.clone(), staged);
                        }
                    });
                }
                let can_discard = self.ready() && inventory.warnings.is_empty() && !p.removed;
                for file in &p.staged {
                    if ui
                        .add_enabled(can_discard, egui::Button::new(format!("Discard staged {file}")))
                        .clicked()
                    {
                        self.review = Some(Review::new(Action::DiscardConfig {
                            name: name.clone(),
                            file: file.clone(),
                        }));
                    }
                }
            }
            2 => {
                ui.label(format!("Installed version: {}", version(&p.version)));
                self.last_working_ui(ui, &p.name);
                self.feed_ui(ui, p, inventory.warnings.is_empty());
                self.changelog_ui(ui, p);
                let recover = self.ready() && p.staged.is_empty() && inventory.warnings.is_empty() && p.warnings.is_empty();
                if p.rollback_binaries {
                    ui.label("Keep current settings and player data. Check publisher compatibility first.");
                    if ui.add_enabled(recover, styled("Restore package only", Look::Plain)).clicked() {
                        self.review = Some(Review::new(Action::RollbackBinaries {
                            name: name.clone(),
                            compatibility_confirmed: false,
                        }));
                    }
                }
                if p.can_rollback && ui.add_enabled(recover, styled("Restore snapshot", Look::Plain)).clicked() {
                    self.review = Some(Review::new(Action::Rollback { name }));
                }
                if !p.rollback_note.is_empty() {
                    ui.colored_label(MUTED, &p.rollback_note);
                } else if !p.can_rollback && !p.rollback_binaries {
                    ui.colored_label(MUTED, "No eligible recovery copy is available.");
                }
                self.retained_ui(ui, p);
            }
            _ => history(ui, inventory, Some(&name)),
        }
    }

    fn last_working_ui(&self, ui: &mut Ui, name: &str) {
        if let Some((ver, at)) = self.verified.get(name) {
            ui.label(format!("Last known working version: v{ver} (verified loaded {at})"));
        } else {
            ui.colored_label(MUTED, "Last known working version: Unknown (no verified loader pass recorded)");
        }
    }

    fn data_size_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        let measuring = self.size_job.as_ref().is_some_and(|(who, _)| who == &p.name);
        let measured = self.sizes.contains_key(&p.name);
        let allowed = !p.removed && !self.stale && self.size_job.is_none();
        let mut measure = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Local folder size:");
            if measuring {
                busy(ui);
                ui.label("Measuring plugin folder…");
            } else {
                let button = if measured { "Measure again" } else { "Measure data size" };
                if ui
                    .add_enabled(allowed, styled(button, Look::Plain))
                    .on_hover_text("Count local files inside this plugin folder on demand without walking external databases.")
                    .clicked()
                {
                    measure = true;
                }
            }
        });
        if measure {
            self.measure_size(ui.ctx(), p.name.clone(), p.enabled);
        }
        if let Some(result) = self.sizes.get(&p.name) {
            match result {
                Ok(sz) => {
                    let limit = if sz.truncated { ", stopped at 65,536-entry limit" } else { "" };
                    ui.label(format!(
                        "Folder total: {} ({} files){limit}",
                        crate::process::format_bytes(sz.total_bytes),
                        sz.files
                    ));
                    if let (Some(owned), Some(data)) = (sz.owned_bytes, sz.data_bytes) {
                        ui.colored_label(
                            MUTED,
                            format!(
                                "Local data and settings: {}. Package files: {}. External databases not included.",
                                crate::process::format_bytes(data),
                                crate::process::format_bytes(owned)
                            ),
                        );
                    } else {
                        ui.colored_label(
                            MUTED,
                            "Adopt this plugin to separate package files from local data. External databases not included.",
                        );
                    }
                }
                Err(why) => {
                    ui.colored_label(WARN, format!("Could not measure folder size: {why}"));
                }
            }
        } else if !measuring {
            ui.colored_label(MUTED, "Not measured yet. Measure on demand to inspect local plugin data size.");
        }
    }

    fn changelog_ui(&mut self, ui: &mut Ui, p: &Plugin) {
        let Some(file) = p.changelog_file.as_deref() else {
            ui.colored_label(MUTED, "Package changelog: None found in this plugin folder.");
            return;
        };
        let reading = self.changelog_job.as_ref().is_some_and(|(who, _)| who == &p.name);
        if reading {
            ui.horizontal_wrapped(|ui| {
                busy(ui);
                ui.label(format!("Reading {file}…"));
            });
            return;
        }
        let allowed = !p.removed && !self.stale && self.changelog_job.is_none();
        let mut load = false;
        match self.changelogs.get(&p.name) {
            Some(Ok(Some(notes))) => {
                egui::CollapsingHeader::new(format!("Package changelog ({})", notes.file))
                    .id_salt(("plugin-changelog", &p.name, self.detail))
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().max_height(180.).show(ui, |ui| {
                            ui.add(egui::Label::new(&notes.text).wrap());
                        });
                        if notes.truncated {
                            ui.colored_label(MUTED, "Showing the first 16 KiB of this changelog.");
                        }
                    });
            }
            Some(Ok(None)) => {
                ui.colored_label(MUTED, format!("Package changelog: {file} contained no readable text."));
            }
            Some(Err(why)) => {
                ui.colored_label(WARN, format!("Could not read {file}: {why}"));
            }
            None => {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Package changelog:");
                    if ui.add_enabled(allowed, styled(&format!("Read {file}"), Look::Plain)).clicked() {
                        load = true;
                    }
                });
            }
        }
        if load {
            self.load_changelog(ui.ctx(), p.name.clone(), p.enabled);
        }
    }
}

// Same dimensions as a Mods row. Keep the scroll stride in sync with its 10 px
// margins, 1 px border and 2 px gap, including when only one row is visible.
const PLUGIN_BODY: f32 = 48.;
const PLUGIN_ROW: f32 = PLUGIN_BODY + 24.;

fn badge(ui: &mut Ui, p: &Plugin) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(40.), egui::Sense::hover());
    paint_badge(ui.painter(), rect, &p.name, p.enabled && !p.removed);
}
