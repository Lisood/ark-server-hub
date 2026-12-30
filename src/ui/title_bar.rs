//! The title bar the app draws itself: its name, the notification bell and the window buttons, and
//! the notification centre the bell opens.
use super::theme::*;
use super::{App, APP_TITLE};
use crate::checks::{Fix, Later, Level};
#[cfg(test)]
use crate::engine::{Engine, State};
#[cfg(test)]
use crate::host_runtime;
use crate::host_runtime::{ExitPoll, ExitStatus, StopAllOptions};
use crate::notices::{self, Tone};
use crate::process;
use crate::selfupdate::Stage;
use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, FontId, Frame, Layout, Margin, ResizeDirection, RichText, Sense, Stroke, Ui, Vec2,
};

pub(super) const TITLE_BAR: f32 = 36.0;
const WINDOW_BUTTON: f32 = 46.0;
const BELL_BUTTON: f32 = 40.0;

/// The bell and the adjacent shortcut share one snapshot, even if a worker finishes mid-frame.
#[derive(Clone, Copy)]
enum BarUpdate {
    Available { installable: bool },
    Preparing,
    Ready,
    Failed,
}
const CENTRE_WIDTH: f32 = 400.0;
const CENTRE_HEIGHT: f32 = 460.0;
/// How near the window's edge the pointer has to be to resize it, now Windows draws no frame.
const GRIP: f32 = 5.0;
/// Room on a notice's right for its unread dot and dismiss button.
const NOTICE_END: f32 = 30.0;

/// Something that needs doing now, as opposed to a notice about something that happened.
struct Attention {
    colour: egui::Color32,
    text: String,
    action: Option<(&'static str, Act)>,
    /// A quieter second choice, shown as a link under the text.
    later: Option<(&'static str, Act)>,
    /// A second button beside the first, such as reading what is new before downloading.
    also: Option<(&'static str, Act)>,
    /// Why the first button is greyed out, when it is.
    off: Option<&'static str>,
    /// What a screen reader says for the button, the link and the second button, when their words don't name the server.
    spoken: [Option<String>; 3],
}

#[derive(Clone)]
enum Act {
    Fix(Fix),
    /// The quiet choice of the check with this id.
    CheckLater(String),
    ChooseFolder(String),
    Certificates,
    /// Closes and opens the app again, asking first as any close does.
    Reopen,
    StopCertificateChecks,
    OpenUpdate(String),
    UpdateLater,
    ReleaseNotes,
    /// Opens the install window: the question first, then how it is going.
    AskInstall,
    RetryInstall,
    RestartForUpdate,
    DismissInstall,
    CancelInstall,
    /// The page of the release being installed, which a new check may have replaced on offer meanwhile.
    OpenInstallPage,
    /// Shows a connected host whose line this is.
    ShowHost(crate::remote_host::Target),
}

/// Remembered in the window's own memory: the notes window is open.
const NOTES_OPEN: &str = "release-notes-open";
/// The version matters even if GitHub supplied only the repository's shared releases page.
#[derive(Clone)]
enum InstallChoice {
    Automatic(Option<(String, String)>),
    Manual(std::sync::Arc<crate::appupdate::Release>),
}
const INSTALL_OPEN: &str = "app-install-open";
/// Remembered in the window's own memory: why the restart can't happen now, as of the last time it was asked.
const INSTALL_BLOCKED: &str = "app-install-blocked";
/// Why an update's restart waits while the app restarts as administrator.
pub(super) const ELEVATION_FIRST: &str =
    "The app is restarting as administrator, as you asked, so the update waits. Install it again from the bell afterwards.";
/// Remembered in the window's own memory: servers were told to stop, and the app closes when they have.
const CLOSE_WHEN_STOPPED: &str = "close-when-stopped";
/// Likewise: the app closes once the backups being written are complete.
const CLOSE_WHEN_BACKED_UP: &str = "close-when-backed-up";
/// When the close began waiting on backups, for the limit below.
const BACKUP_WAIT_SINCE: &str = "close-backup-wait-since";
/// How long a close waits on backups, in seconds, before asking again. Big worlds take minutes.
#[cfg(test)]
const BACKUP_WAIT_LIMIT: f64 = host_runtime::BACKUP_WAIT_LIMIT_SECS;

/// Whether a wait that began at `since` has gone on too long at `now`.
#[cfg(test)]
fn backup_wait_expired(since: f64, now: f64) -> bool {
    host_runtime::file_work_wait_expired_after(since, now, BACKUP_WAIT_LIMIT)
}

/// Whether any of these servers is still running, starting or on its way down.
#[cfg(test)]
fn any_up(states: impl IntoIterator<Item = State>) -> bool {
    host_runtime::any_up(states)
}

/// The servers "Stop servers and close" stops and then waits for, with their names for the question
/// before it: every one that's up, including those left out of multi-server commands.
#[cfg(test)]
pub(super) fn up_servers(engine: &Engine) -> Vec<(usize, String)> {
    engine.active_servers()
}

/// Whether the stop has failed: servers are still up, but none of them is on its way down, as when
/// one was left running because its console couldn't be reached. Waiting longer would never end.
#[cfg(test)]
fn stop_failed(states: &[State], waited: f64) -> bool {
    host_runtime::stop_failed_after(states, waited, host_runtime::STOP_GRACE_SECS)
}

/// Whether this app runs as administrator. It can't change while the app is open, so it is asked once.
fn elevated() -> bool {
    static ELEVATED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ELEVATED.get_or_init(process::is_elevated)
}

// Only on the install worker and at final handoff. Never probe remote folders
// or do filesystem work while painting the update dialog.
pub(super) fn check_revert_data(engine: &crate::engine::Engine, reverting: bool) -> Result<(), String> {
    check_install_state(engine, reverting)?;
    if !reverting || engine.refuse_on_client_copy().is_err() {
        return Ok(());
    }
    let roots: std::collections::BTreeSet<_> = engine
        .config()
        .servers
        .iter()
        .filter(|s| !s.folder.trim().is_empty())
        .map(|s| s.win64())
        .collect();
    for root in roots {
        crate::plugins::lifecycle_guard(&root)
            .map_err(|why| format!("Check Server plugins in {} before reverting. {why}", root.display()))?;
    }
    check_install_state(engine, reverting)
}

fn check_install_state(engine: &crate::engine::Engine, reverting: bool) -> Result<(), String> {
    if engine.refuse_on_client_copy().is_err() {
        return Ok(());
    }
    let states: Vec<_> = engine.live().iter().map(|l| l.state).collect();
    crate::selfupdate::settled(states, engine.queued(), reverting)?;
    check_revert_queue(engine, reverting)
}

// An earlier Hub can quarantine an unfamiliar protected file and silently drop
// its queued replacement. Check again after staging and after any close dialog.
fn check_revert_queue(engine: &crate::engine::Engine, reverting: bool) -> Result<(), String> {
    if reverting
        && engine
            .config()
            .servers
            .iter()
            .any(|s| !s.pending_files.is_empty() || !s.ini_guards.is_empty() || !s.foreign_pending.is_empty() || !s.pending_ini.is_empty())
    {
        return Err("resolve queued INI edits in Game settings before reverting. An earlier Hub may discard them".into());
    }
    Ok(())
}

impl App {
    /// The window edge under the pointer, if any. Worked out before anything is drawn, so the title
    /// bar doesn't also start moving the window when an edge is grabbed.
    pub(super) fn find_grip(&mut self, ctx: &egui::Context) {
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let window = ctx.content_rect();
        self.grip = ctx
            .input(|i| i.pointer.hover_pos())
            .filter(|_| !maximized && self.screenshot.is_none())
            .and_then(|pos| {
                let (left, right) = (pos.x - window.left() < GRIP, window.right() - pos.x < GRIP);
                let (top, bottom) = (pos.y - window.top() < GRIP, window.bottom() - pos.y < GRIP);
                Some(match (left, right, top, bottom) {
                    (true, _, true, _) => ResizeDirection::NorthWest,
                    (_, true, true, _) => ResizeDirection::NorthEast,
                    (true, _, _, true) => ResizeDirection::SouthWest,
                    (_, true, _, true) => ResizeDirection::SouthEast,
                    (true, ..) => ResizeDirection::West,
                    (_, true, ..) => ResizeDirection::East,
                    (_, _, true, _) => ResizeDirection::North,
                    (_, _, _, true) => ResizeDirection::South,
                    _ => return None,
                })
            });
    }

    /// Shows the resize arrow at the window's edge and lets Windows take over the resize. Runs last,
    /// so no widget underneath changes the arrow back.
    pub(super) fn resize_from_edges(&self, ctx: &egui::Context) {
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if !maximized && self.screenshot.is_none() {
            let window = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("window-edge")));
            painter.rect_stroke(window, CornerRadius::ZERO, Stroke::new(1.0, LINE), egui::StrokeKind::Inside);
        }
        let Some(direction) = self.grip else { return };
        ctx.set_cursor_icon(match direction {
            ResizeDirection::North => CursorIcon::ResizeNorth,
            ResizeDirection::South => CursorIcon::ResizeSouth,
            ResizeDirection::East => CursorIcon::ResizeEast,
            ResizeDirection::West => CursorIcon::ResizeWest,
            ResizeDirection::NorthEast => CursorIcon::ResizeNorthEast,
            ResizeDirection::SouthEast => CursorIcon::ResizeSouthEast,
            ResizeDirection::NorthWest => CursorIcon::ResizeNorthWest,
            ResizeDirection::SouthWest => CursorIcon::ResizeSouthWest,
        });
        if ctx.input(|i| i.pointer.primary_pressed()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }

    /// A pop-up's backdrop covers the whole window, so while one is up nothing under it hears the pointer, the
    /// title bar too. The bar then goes by the pointer itself, as the window's edges do: it moves the window, and
    /// its three window buttons work. Runs after everything is drawn.
    pub(super) fn title_bar_behind_pop_up(&mut self, ctx: &egui::Context) {
        let covered = ctx.memory(|m| m.top_modal_layer()).is_some() && self.screenshot.is_none();
        let (down, clicked, twice, moving, origin, at) = ctx.input(|i| {
            let p = &i.pointer;
            (
                p.primary_down(),
                p.primary_clicked(),
                p.button_double_clicked(egui::PointerButton::Primary),
                p.is_decidedly_dragging(),
                p.press_origin(),
                p.interact_pos(),
            )
        });
        self.bar_drag &= down && covered;
        if !covered || self.grip.is_some() {
            return;
        }
        let window = ctx.content_rect();
        let bar = egui::Rect::from_min_size(window.min, Vec2::new(window.width(), TITLE_BAR));
        // Close, then Maximize, then Minimize, from the right.
        let button = |at: egui::Pos2| ((bar.right() - at.x) / WINDOW_BUTTON) as usize;
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if let Some(at) = at.filter(|at| clicked && bar.contains(*at)) {
            match button(at) {
                0 => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                1 => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized)),
                2 => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                _ if twice => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized)),
                _ => {}
            }
        }
        if down && moving && !self.bar_drag && origin.is_some_and(|at| bar.contains(at) && button(at) > 2) {
            self.bar_drag = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
    }

    pub(super) fn title_bar(&mut self, ui: &mut Ui) {
        egui::Panel::top("title-bar")
            .exact_size(TITLE_BAR)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(RAIL))
            .show(ui, |ui| self.title_bar_contents(ui));
        let ctx = ui.ctx().clone();
        self.release_notes_window(&ctx);
        self.install_update_window(&ctx);
        self.app_updates_window(&ctx);
        if let Some(release) = self.version_picker.show(&ctx) {
            self.app_install.dismiss();
            self.review_version(&ctx, InstallChoice::Manual(std::sync::Arc::new(release)));
        }
    }

    /// Stops every running server the usual way, with the countdown set in Stop options, and has the app
    /// close itself once none is left running. Unlike Stop all, this includes servers left out of
    /// multi-server commands, as the close waits for every one of them.
    pub(super) fn stop_servers_and_close(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        self.exit.start_stop_all_and_exit_at(now, StopAllOptions::default());
        ctx.data_mut(|data| {
            data.remove::<bool>(egui::Id::unique(CLOSE_WHEN_BACKED_UP));
            data.remove::<f64>(egui::Id::unique(BACKUP_WAIT_SINCE));
            data.insert_temp(egui::Id::unique(CLOSE_WHEN_STOPPED), now);
        });
    }

    /// Whether a backup is being written: a server's, which runs on its own thread even for a stopped
    /// server, or a settings zip. Closing would cut the archive short.
    pub(super) fn backups_running(&self) -> bool {
        self.engine.live().iter().any(|live| live.backing_up)
            || self.backups.settings_zip_running()
            || self.engine.settings_zip_running()
            || self.engine.offsite.busy()
    }

    /// Used both for a graceful close and for restarting the renderer.
    pub(super) fn file_work_running(&self) -> bool {
        self.removal_preparing() || self.backups.restore_running() || self.backups_running() || self.engine.file_work_running()
    }

    /// Has the app close itself once the backups being written are complete, leaving servers as they are.
    pub(super) fn close_when_backed_up(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        self.exit.wait_for_file_work_at(now);
        ctx.data_mut(|data| {
            data.remove::<f64>(egui::Id::unique(CLOSE_WHEN_STOPPED));
            data.insert_temp(egui::Id::unique(CLOSE_WHEN_BACKED_UP), true);
            data.insert_temp(egui::Id::unique(BACKUP_WAIT_SINCE), now);
        });
    }

    /// Goes back to waiting for the person, as when they decide to keep the app open after all.
    pub(super) fn stop_waiting_to_close(&self, ctx: &egui::Context) {
        self.exit.cancel();
        ctx.data_mut(|data| {
            data.remove::<f64>(egui::Id::unique(CLOSE_WHEN_STOPPED));
            data.remove::<bool>(egui::Id::unique(CLOSE_WHEN_BACKED_UP));
            data.remove::<f64>(egui::Id::unique(BACKUP_WAIT_SINCE));
        });
    }

    /// Checked on every frame while servers are stopping, and closes the window once none is running
    /// and no backup is still being written.
    pub(super) fn close_when_stopped(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        if self.exit.status() == ExitStatus::Idle {
            if ctx
                .data(|data| data.get_temp::<bool>(egui::Id::unique(CLOSE_WHEN_BACKED_UP)))
                .unwrap_or(false)
            {
                let since = ctx.data_mut(|data| *data.get_temp_mut_or_insert_with(egui::Id::unique(BACKUP_WAIT_SINCE), || now));
                self.exit.arm_file_work_wait_at(since);
            } else if let Some(since) = ctx.data(|data| data.get_temp::<f64>(egui::Id::unique(CLOSE_WHEN_STOPPED))) {
                self.exit.arm_stop_wait_at(since);
            }
        }
        let ui_file_work = self.removal_preparing() || self.backups.restore_running() || self.backups.settings_zip_running();
        match self.exit.poll_at(now, ui_file_work) {
            ExitPoll::Idle => {}
            ExitPoll::Waiting(_) => {
                ctx.request_repaint_after(no_faster(std::time::Duration::from_millis(250)));
            }
            ExitPoll::ReadyToExit => {
                self.stop_waiting_to_close(ctx);
                self.close_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ExitPoll::StopFailed => {
                self.stop_waiting_to_close(ctx);
                // The close is off, so a restart or settings restore that hung on it is too.
                self.cancel_restart();
            }
            ExitPoll::FileWorkTimedOut => {
                self.stop_waiting_to_close(ctx);
                self.cancel_restart();
                self.ask_to_close();
            }
        }
    }

    /// What the offered release says is new, as plain text, with a way on to its page.
    fn release_notes_window(&mut self, ctx: &egui::Context) {
        let id = egui::Id::unique(NOTES_OPEN);
        if !ctx.data(|data| data.get_temp::<bool>(id)).unwrap_or(false) {
            return;
        }
        // The offer can go while this is open, such as when a new check finds nothing.
        let Some(release) = crate::engine::lock(&self.engine.app_update).clone() else {
            ctx.data_mut(|data| data.remove::<bool>(id));
            return;
        };
        let notes = release.notes.as_ref();
        let room = (ctx.content_rect().height() - 110.0).max(240.0);
        let (mut open_page, mut close) = (false, false);
        let modal = modal(ctx, "release-notes", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(240.0, 520.0));
            if closable_title(ui, format!("What's new in version {}", release.version)) {
                close = true;
                return;
            }
            let title = notes
                .map(|n| n.name.as_str())
                .filter(|name| !name.is_empty() && name.trim_start_matches(['v', 'V']) != release.version);
            ui.add_space(4.0);
            egui::ScrollArea::vertical()
                .max_height((room - 140.0).max(120.0))
                .auto_shrink([false, true])
                .show(ui, |ui| match notes {
                    Some(notes) => {
                        if let Some(title) = title {
                            ui.add(egui::Label::new(RichText::new(title).strong()).wrap());
                        }
                        ui.add(egui::Label::new(notes.body.as_str()).wrap());
                    }
                    None => {
                        ui.label(RichText::new("No notes were published for this version.").color(MUTED));
                    }
                });
            ui.add_space(6.0);
            let buttons = update_buttons(ui, &[("Close", Look::Plain), ("Open release page", Look::Primary)]);
            close = buttons[0].clicked();
            open_page = buttons[1].clicked();
        });
        if open_page {
            open_release(ctx, &release.page);
        }
        if close || modal.should_close() {
            ctx.data_mut(|data| data.remove::<bool>(id));
        }
    }

    /// Whether the app can install releases itself and this one has what that takes.
    pub(super) fn installable(&self, release: &crate::appupdate::Release) -> bool {
        self.app_install.available() && release.package.is_some()
    }

    pub(super) fn manual_update_reason(&self) -> &'static str {
        if self.app_install.available() {
            "This release has no complete signed Windows package. Wait for a signed release to update in the Hub."
        } else {
            "This build needs a manual update. Review the release on GitHub."
        }
    }

    /// Staging belongs to this process. Only a close handed to the updater uses the prepared files.
    pub(super) fn update_lost_on_close(&self) -> Option<&'static str> {
        if self.update_restart {
            return None;
        }
        match self.app_install.progress().stage {
            Stage::Idle | Stage::Failed(_) => None,
            Stage::Installed => {
                Some("Closing now discards the prepared app update. Keep the Hub open and choose Restart now from the bell to install it.")
            }
            _ => Some("Closing now cancels the app update. Keep the Hub open to finish preparing it."),
        }
    }

    /// Why the app can't close for an update right now, if it can't: anything a close would cut off but running
    /// servers, which keep running and are picked up again. Asks nothing of the drive: a settings write still under
    /// way counts as unsaved, and "Check again" asks once it has landed.
    fn install_blocked(&self, reverting: bool) -> Option<String> {
        let settings = &self.settings;
        let unsaved = settings.drafts_unsaved()
            || settings.unsaved()
            || self.engine.config().servers.iter().any(|s| settings.has_offers(&s.endpoint));
        if unsaved && !self.on_client() {
            return Some("game settings have edits that aren't saved yet".into());
        }
        if self.engine.offsite.queue_save_failed() {
            return Some("the remote backup queue could not be saved. Check free space and folder permissions".into());
        }
        if self.file_work_running() {
            return Some("a backup, restore or other file task is still in progress".into());
        }
        check_install_state(&self.engine, reverting)
            .err()
            .or_else(|| self.app_install.file_in_use())
    }

    /// Opens the install window, with what holds the restart back as of now, asked again on each click.
    pub(super) fn ask_install(&mut self, ctx: &egui::Context) {
        let choice = crate::engine::lock(&self.engine.app_update)
            .as_ref()
            .map(|release| (release.page.clone(), release.version.clone()));
        self.review_version(ctx, InstallChoice::Automatic(choice));
    }

    fn review_version(&self, ctx: &egui::Context, choice: InstallChoice) {
        let reverting = matches!(&choice, InstallChoice::Manual(r) if crate::appupdate::newer(env!("CARGO_PKG_VERSION"), &r.version));
        let blocked = self.install_blocked(reverting);
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::unique(INSTALL_OPEN), choice);
            data.insert_temp(egui::Id::unique(INSTALL_BLOCKED), blocked);
        });
    }

    /// Starts the install of the release the window showed, on its worker.
    fn start_install(&mut self, ctx: &egui::Context, release: crate::appupdate::Release, revert_to: Option<String>) {
        let (engine, told, ctx) = (self.engine.clone(), self.engine.clone(), ctx.clone());
        let reverting = revert_to.is_some();
        let settled = move || check_revert_data(&engine, reverting);
        let started = self.app_install.start(
            release,
            revert_to,
            settled,
            move |text| told.toast_error(text),
            move || ctx.request_repaint(),
        );
        if let Err(error) = started {
            self.engine.toast_error(error);
        }
    }

    /// Starts the close only after "Restart now". From `logic`, which runs while hidden too.
    /// Not while a restart as administrator the person asked for is pending: that goes first, and the bell still
    /// offers this one.
    pub(super) fn close_for_update(&mut self, ctx: &egui::Context) {
        if !self.app_install.take_restart() {
            return;
        }
        if self.elevate_after_close {
            self.engine.toast_only(ELEVATION_FIRST);
            return;
        }
        // A file the updater couldn't replace would only close the app to fail and open it again.
        let reverting = crate::appupdate::newer(env!("CARGO_PKG_VERSION"), &self.app_install.progress().version);
        if let Some(why) = self.install_blocked(reverting) {
            self.engine.toast_only_with(
                crate::notices::Tone::Bad,
                format!("It can't restart right now: {why}. Choose Restart now from the bell when you're ready."),
            );
            return;
        }
        self.update_restart = true;
        // Noted now: a question about the close may show the window before the updater starts.
        self.update_hidden = hidden_now(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Settles what an earlier update left, once this copy is really up: its window on screen, or a hidden start that
    /// has kept running for a while.
    pub(super) fn tidy_after_update(&mut self) {
        const HIDDEN_UP: std::time::Duration = std::time::Duration::from_secs(30);
        let Some(since) = self.update_tidy else { return };
        // Asked of Windows, which knows a window hidden by a --background start; winit doesn't say.
        let hidden = crate::desktop::window_hidden();
        if crate::crash::window_shown() || (hidden && since.elapsed() >= HIDDEN_UP) {
            self.update_tidy = None;
            let (installer, engine) = (self.app_install.clone(), self.engine.clone());
            std::thread::spawn(move || installer.finish_previous(&engine));
        }
    }

    /// Asks before installing the offered release, then shows how the install is going, and why it failed if it did.
    fn install_update_window(&mut self, ctx: &egui::Context) {
        let id = egui::Id::unique(INSTALL_OPEN);
        let Some(selected) = ctx.data(|data| data.get_temp::<InstallChoice>(id)) else {
            return;
        };
        let progress = self.app_install.progress();
        let offer = if matches!(progress.stage, Stage::Idle | Stage::Failed(_)) {
            match &selected {
                InstallChoice::Manual(r) => Some((**r).clone()),
                InstallChoice::Automatic(expected) => crate::engine::lock(&self.engine.app_update).clone().filter(|r| {
                    !matches!(progress.stage, Stage::Idle) || expected.as_ref().is_some_and(|(page, v)| *page == r.page && *v == r.version)
                }),
            }
            .filter(|release| self.installable(release))
        } else {
            None
        };
        // The page is always that of the release this window is about, whatever is offered by now.
        let (version, size, release_page) = match (&progress.stage, &offer) {
            (Stage::Idle, Some(release)) => (
                release.version.clone(),
                release.package.as_ref().map(|p| p.archive.size),
                release.page.clone(),
            ),
            (Stage::Idle, _) => {
                ctx.data_mut(|data| data.remove::<InstallChoice>(id));
                self.engine
                    .toast_only_with(Tone::Info, "The available update changed. Check the bell for the latest offer.");
                return;
            }
            _ => (progress.version.clone(), None, progress.page.clone()),
        };
        let blocked_id = egui::Id::unique(INSTALL_BLOCKED);
        let reverting = crate::appupdate::newer(env!("CARGO_PKG_VERSION"), &version);
        let blocked = ctx.data(|data| data.get_temp::<Option<String>>(blocked_id)).flatten();
        let (mut close, mut install, mut page, mut restart, mut dismiss) = (false, false, false, false, false);
        let (mut check, mut cancel, mut retry) = (false, false, false);
        let modal = modal(ctx, "app-install", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(240.0, 480.0));
            let say = |ui: &mut Ui, text: String, colour: Option<egui::Color32>| {
                let text = colour.map_or_else(|| RichText::new(&text), |colour| RichText::new(&text).color(colour));
                ui.add(egui::Label::new(text).wrap());
            };
            let title = match &progress.stage {
                Stage::Idle if reverting => format!("Revert to version {version}?"),
                Stage::Idle => format!("Prepare version {version}?"),
                Stage::Installed => format!("Version {version} is ready"),
                Stage::Failed(_) => format!("Couldn't install version {version}"),
                _ => format!("Preparing version {version}"),
            };
            if closable_title(ui, title) {
                close = true;
                return;
            }
            match &progress.stage {
                Stage::Idle => {
                    // Keep the decision buttons visible at high zoom, even with long release notes.
                    let reserved = if ui.available_width() < 3.0 * UPDATE_BUTTON_WIDTH {
                        248.0
                    } else {
                        164.0
                    };
                    egui::ScrollArea::vertical()
                        .id_salt(("review", &release_page, &version))
                        .auto_shrink([false, true])
                        .max_height((ctx.content_rect().height() - reserved).clamp(90.0, 340.0))
                        .show(ui, |ui| {
                            let installed = env!("CARGO_PKG_VERSION");
                            ui.label(RichText::new(format!("Installed version {installed}")).color(MUTED));
                            if version.split('+').next().is_some_and(|core| core.contains('-')) {
                                ui.label(RichText::new("This is a test release. It may contain bugs.").color(WARN));
                            }
                            let size = size.map_or_else(String::new, |size| format!(" ({})", process::format_bytes(size)));
                            say(ui, format!("The Hub downloads version {version}{size} from GitHub, checks its signature and prepares the files. You choose when to restart and install it."), None);
                            if reverting {
                                say(ui, "Back up settings and data first. Older versions may discard newer settings or lack security fixes. Only the app files change. Keep local servers stopped until the restart finishes.".into(), Some(WARN));
                            } else {
                                say(ui, "Running servers keep running while the app restarts. The Hub reconnects when it opens. Schedules, crash recovery, alerts and the Discord bot pause during the restart.".into(), Some(MUTED));
                            }
                            if let Some(why) = &blocked {
                                say(ui, format!("It can't restart right now: {why}. Try again once that is done."), Some(WARN));
                            }
                            if let Some(notes) = offer.as_ref().and_then(|r| r.notes.as_ref()) {
                                ui.collapsing("What's new", |ui| {
                                    ui.add(egui::Label::new(notes.body.as_str()).wrap());
                                });
                            }
                        });
                    ui.add_space(6.0);
                    if blocked.is_some() {
                        let buttons = update_buttons(
                            ui,
                            &[
                                ("Cancel", Look::Plain),
                                ("Open release page", Look::Plain),
                                ("Check again", Look::Primary),
                            ],
                        );
                        (close, page, check) = (buttons[0].clicked(), buttons[1].clicked(), buttons[2].clicked());
                    } else {
                        let buttons = update_buttons(
                            ui,
                            &[
                                ("Cancel", Look::Plain),
                                ("Open release page", Look::Plain),
                                (if reverting { "Download version" } else { "Download update" }, Look::Primary),
                            ],
                        );
                        (close, page, install) = (buttons[0].clicked(), buttons[1].clicked(), buttons[2].clicked());
                    }
                }
                Stage::Installed => {
                    say(
                        ui,
                        if reverting {
                            "Keep servers stopped. Restart now to switch to the earlier Hub version, or choose Later to keep working."
                                .into()
                        } else {
                            "Restart now to install the update. Running servers keep running. Choose Later to keep working, then select Ready to install at the top before closing the Hub.".into()
                        },
                        None,
                    );
                    if self.elevate_after_close {
                        say(ui, ELEVATION_FIRST.into(), Some(WARN));
                    }
                    ui.add_space(6.0);
                    let width = ((ui.available_width() - 6.0) / 2.0).floor();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        close = ui.add_sized([width, BUTTON_HEIGHT], styled("Later", Look::Plain)).clicked();
                        let restart_now = ui.add_enabled_ui(!self.elevate_after_close, |ui| {
                            ui.add_sized([width, BUTTON_HEIGHT], styled("Restart now", Look::Primary))
                        });
                        restart = restart_now.inner.on_disabled_hover_text(ELEVATION_FIRST).clicked();
                    });
                }
                Stage::Failed(error) => {
                    egui::ScrollArea::vertical()
                        .max_height(140.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            say(ui, format!("{}.", error.trim_end_matches('.')), Some(BAD));
                        });
                    say(
                        ui,
                        "Your current version is unchanged. If verification failed, wait for a verified release.".into(),
                        Some(MUTED),
                    );
                    ui.add_space(6.0);
                    if offer
                        .as_ref()
                        .is_some_and(|release| release.page == release_page && release.version == version)
                    {
                        let buttons = update_buttons(
                            ui,
                            &[
                                ("Close", Look::Plain),
                                ("Open release page", Look::Plain),
                                ("Try again", Look::Primary),
                            ],
                        );
                        (dismiss, page, retry) = (buttons[0].clicked(), buttons[1].clicked(), buttons[2].clicked());
                    } else {
                        let buttons = update_buttons(ui, &[("Close", Look::Plain), ("Open release page", Look::Primary)]);
                        (dismiss, page) = (buttons[0].clicked(), buttons[1].clicked());
                    }
                }
                _ => {
                    ui.horizontal(|ui| {
                        busy(ui);
                        ui.label(install_step(&progress));
                    });
                    if let Stage::Downloading { done, total: total @ 1.. } = &progress.stage {
                        ui.add(egui::ProgressBar::new((*done as f32 / *total as f32).min(1.0)).show_percentage());
                    }
                    say(
                        ui,
                        "You can hide this window and reopen it from the top bar. The Hub waits for you to choose Restart now.".into(),
                        Some(MUTED),
                    );
                    ui.add_space(6.0);
                    // Only a download can be called off: from the check on, the files are close to being replaced.
                    if cancellable(&progress) {
                        let buttons = update_buttons(ui, &[("Hide", Look::Plain), ("Cancel download", Look::Plain)]);
                        (close, cancel) = (buttons[0].clicked(), buttons[1].clicked());
                    } else {
                        close = button_row(ui, &[("Hide", Look::Plain)])[0].clicked();
                    }
                }
            }
        });
        if install || check {
            // Asked again, as something may have started or finished since the window opened.
            let why = self.install_blocked(reverting);
            let go = why.is_none();
            ctx.data_mut(|data| data.insert_temp(blocked_id, why));
            if let Some(release) = offer.filter(|_| install && go) {
                let revert_to = match &selected {
                    InstallChoice::Manual(r) if reverting => Some(r.version.clone()),
                    _ => None,
                };
                self.start_install(ctx, release, revert_to);
            }
        }
        if cancel {
            self.app_install.cancel();
        }
        if retry {
            self.app_install.dismiss();
            match selected {
                InstallChoice::Manual(_) => self.review_version(ctx, selected),
                InstallChoice::Automatic(_) => self.ask_install(ctx),
            }
        }
        if restart {
            self.app_install.ask_restart();
        }
        if page {
            open_release(ctx, &release_page);
        }
        if dismiss {
            self.app_install.dismiss();
        }
        // Starting keeps it open, to show the progress.
        if close || dismiss || page || restart || (modal.should_close() && !install && !retry) {
            ctx.data_mut(|data| data.remove::<InstallChoice>(id));
        }
    }

    /// Keeps the window above or level with others to match the setting, at start and whenever it
    /// changes. A screenshot run leaves the window level alone so the capture isn't disturbed.
    fn sync_on_top(&self, ctx: &egui::Context) {
        // Wayland leaves stacking to the compositor, so the setting is kept and nothing is sent.
        if self.screenshot.is_some() || !crate::desktop::window_system().keeps_on_top() {
            return;
        }
        let wanted = self.engine.config().always_on_top;
        let id = egui::Id::NULL.with("window-on-top");
        if ctx.data(|d| d.get_temp::<bool>(id)) != Some(wanted) {
            ctx.data_mut(|d| d.insert_temp(id, wanted));
            // A window that was never raised needs no command at start.
            if wanted || ctx.data(|d| d.get_temp::<bool>(id.with("sent"))).is_some() {
                let level = if wanted {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
                ctx.data_mut(|d| d.insert_temp(id.with("sent"), true));
            }
        }
    }

    /// The pin beside the bell: one click keeps the window on top of others, another lets go.
    fn pin_button(&mut self, ui: &mut Ui) {
        let on = self.engine.config().always_on_top;
        let label = if on {
            "Keep on top is on. Click to turn it off"
        } else {
            "Keep this window on top of others"
        };
        let mark = if on { icon::PINNED } else { icon::PIN };
        let (_, response) = bar_icon(ui, label, mark, false, on.then_some(ACCENT));
        if response.on_hover_text(label).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.engine.config().always_on_top = !on;
            self.touched();
            ui.ctx().request_repaint();
        }
    }

    fn title_bar_contents(&mut self, ui: &mut Ui) {
        let bar = ui.max_rect();
        let ctx = ui.ctx().clone();
        self.sync_on_top(&ctx);
        if self.screenshot.is_none() {
            crate::desktop::each_frame(&ctx);
        }
        // The whole bar moves the window. The buttons are added after it, so they take their own clicks.
        // Not focusable: the keyboard has nothing to do there.
        let drag = ui.interact(bar, ui.make_persistent_id("title-drag"), Sense::CLICK | Sense::DRAG);
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if drag.double_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        } else if drag.drag_started_by(egui::PointerButton::Primary) && self.grip.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        let mut buttons_left = bar.right();
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(bar).layout(Layout::right_to_left(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if window_button(ui, icon::WINDOW_CLOSE, "Close", true).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                let (mark, label) = if maximized {
                    (icon::RESTORE, "Restore")
                } else {
                    (icon::MAXIMIZE, "Maximize")
                };
                if window_button(ui, mark, label, false).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if window_button(ui, icon::MINIMIZE, "Minimize", false).clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                ui.add_space(8.0);
                let marks = self.hosts.marks();
                let update = self.bar_update();
                self.bell(ui, &marks, update);
                if let Some(update) = update {
                    self.update_shortcut(ui, update);
                }
                self.connected_tools_button(ui);
                if crate::desktop::window_system().keeps_on_top() {
                    self.pin_button(ui);
                }
                self.hosts_button(ui, &marks);
                if !self.hosts.on_remote() || self.hosts.client_app().is_some() {
                    let shortcut = ctx.memory(|m| m.top_modal_layer().is_none())
                        && !self.popup_open
                        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K));
                    let (_, go) = bar_control(ui, "Go to", &format!("{}  Go to   Ctrl+K", icon::SEARCH), false, None, true);
                    if shortcut || go.on_hover_text("Find a server, page or setting").clicked() {
                        self.set_notices_open(false);
                        if let Some(host) = self.hosts.client_app() {
                            host.quick_nav = Some(Default::default());
                        } else {
                            self.quick_nav = Some(Default::default());
                        }
                    }
                }
                buttons_left = ui.min_rect().left();
            },
        );
        // The name, and the open server's, end in dots before they reach the bell.
        let painter = ui.painter();
        let left = bar.left() + 16.0;
        let room = (buttons_left - left - 16.0).max(0.0);
        let mut job = egui::text::LayoutJob::default();
        job.append(
            APP_TITLE,
            0.0,
            egui::TextFormat::simple(FontId::new(scale::SMALL, semibold()), TEXT),
        );
        if !self.title_label.is_empty() {
            job.append(
                &self.title_label,
                12.0,
                egui::TextFormat::simple(FontId::proportional(scale::SMALL), MUTED),
            );
        }
        job.wrap = egui::text::TextWrapping::truncate_at_width(room);
        let galley = painter.layout_job(job);
        painter.galley(egui::pos2(left, bar.center().y - galley.size().y / 2.0), galley, TEXT);
    }

    /// Opens the list of hosts this window can show. Lit while a remote host is on screen, and coloured while
    /// a host that isn't shown has a problem (red) or a countdown (amber), this PC's own included.
    fn hosts_button(&mut self, ui: &mut Ui, marks: &[super::hosts::HostMark]) {
        let mut label = self.hosts.button_label();
        let mut problem = false;
        let mut any_away = false;
        for mark in marks.iter().filter(|mark| !mark.on_screen) {
            any_away = true;
            problem |= mark.problem;
            label.push_str(". ");
            label.push_str(&mark.text);
        }
        if self.hosts.client_app().is_some() || self.hosts.on_remote() {
            for text in this_pc_countdowns(&self.engine) {
                any_away = true;
                label.push_str(". ");
                label.push_str(&text);
            }
        }
        let colour = if problem {
            Some(BAD)
        } else if !any_away {
            None
        } else {
            Some(WARN)
        };
        let (_, response) = bar_icon(ui, &label, icon::HOSTS, self.hosts.on_remote(), colour);
        if response.on_hover_text(label).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.hosts.open_window();
        }
    }

    fn connected_tools_button(&mut self, ui: &mut Ui) {
        let count = crate::engine::lock(&self.engine.tools).clients.len();
        if count == 0 {
            return;
        }
        let label = format!("{} connected, open CLI and MCP settings", plural(count, "tool"));
        let (_, response) = bar_icon(ui, &label, icon::TOOLS, false, None);
        if response.on_hover_text(label).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            if self.hosts.on_remote() {
                self.hosts.show_from_mark(crate::remote_host::Target::ThisPc);
            }
            self.open_cli_tab();
        }
    }

    /// What needs doing now: the smart checks' findings and missing certificates.
    fn attention(&self) -> Vec<Attention> {
        let mut list = Vec::new();
        if self.broke > 0 {
            let text =
                "Something went wrong in the background, so part of the app may have stopped working. Servers keep running.".to_string();
            list.push(Attention {
                colour: BAD,
                text,
                action: Some(("Restart the app", Act::Reopen)),
                later: None,
                also: None,
                off: None,
                spoken: Default::default(),
            });
        }
        let missing = crate::engine::lock(&self.engine.missing_certs).clone();
        if !missing.is_empty() {
            let label = if elevated() { "Install" } else { "Restart as administrator" };
            let text = format!(
                "Windows is missing certificates the game needs: {}. Mods and players connecting can fail without them.",
                missing.join(", ")
            );
            list.push(Attention {
                colour: WARN,
                text,
                action: Some((label, Act::Certificates)),
                later: Some(("Don't check again", Act::StopCertificateChecks)),
                also: None,
                off: None,
                spoken: Default::default(),
            });
        }
        let issues = self.engine.check_issues();
        let mut needs_folder = std::collections::HashSet::new();
        if !self.on_client() && issues.iter().any(|i| matches!(i.fix, Some(Fix::Install(_)))) {
            needs_folder.extend(
                self.engine
                    .config()
                    .servers
                    .iter()
                    .filter(|s| s.folder.trim().is_empty())
                    .map(|s| s.endpoint.clone()),
            );
        }
        let spoken = self.spoken_names(&issues);
        let config = self.engine.config();
        list.extend(issues.iter().zip(spoken).map(|(issue, spoken)| Attention {
            colour: if issue.level == Level::Problem { BAD } else { WARN },
            text: issue.text.clone(),
            action: issue.fix.as_ref().map(|fix| match fix {
                Fix::Install(id) if needs_folder.contains(id) => ("Set up", Act::ChooseFolder(id.clone())),
                _ => (fix.label(), Act::Fix(fix.clone())),
            }),
            later: issue.later_label().map(|label| (label, Act::CheckLater(issue.id.clone()))),
            also: crate::checks::also(&config, issue).map(|fix| (fix.label(), Act::Fix(fix))),
            off: None,
            spoken,
        }));
        drop(config);
        // Each connected host's problems and countdowns, naming the host, with a way to show it.
        for mark in self.hosts.marks() {
            list.push(Attention {
                colour: if mark.problem { BAD } else { WARN },
                text: mark.text,
                action: (!mark.on_screen).then_some(("Show", Act::ShowHost(mark.target))),
                later: None,
                also: None,
                off: None,
                spoken: Default::default(),
            });
        }
        let install = self.app_install.progress();
        if let Some(mut item) = install_attention(&install, self.elevate_after_close) {
            if matches!(install.stage, Stage::Failed(_))
                && crate::engine::lock(&self.engine.app_update)
                    .as_ref()
                    .is_some_and(|release| self.installable(release) && release.version == install.version && release.page == install.page)
            {
                item.also = Some(("Try again", Act::RetryInstall));
            }
            list.push(item);
        } else if let Some(release) = crate::engine::lock(&self.engine.app_update).as_ref() {
            let mut text = format!(
                "Version {} of this app is available. You have {}.",
                release.version,
                env!("CARGO_PKG_VERSION")
            );
            let also = release.notes.is_some().then_some(("What's new", Act::ReleaseNotes));
            let action = if self.installable(release) {
                ("Prepare update", Act::AskInstall)
            } else {
                text.push(' ');
                text.push_str(self.manual_update_reason());
                ("Open release page", Act::OpenUpdate(release.page.clone()))
            };
            list.push(Attention {
                colour: ACCENT,
                text,
                action: Some(action),
                later: Some(("Later", Act::UpdateLater)),
                also,
                off: None,
                spoken: Default::default(),
            });
        }
        // It only offers something new, so the app's own update comes before it.
        let offer = |item: &Attention| matches!(&item.later, Some((_, Act::CheckLater(id))) if id == crate::checks::ALERT_LINKS);
        if let Some(at) = list.iter().position(offer) {
            let notice = list.remove(at);
            list.push(notice);
        }
        list
    }

    /// For each check, what a screen reader says for its button and its link, so rows alike but for the server differ.
    fn spoken_names(&self, issues: &[crate::checks::Issue]) -> Vec<[Option<String>; 3]> {
        let config = self.engine.config();
        let name = |issue: &crate::checks::Issue| {
            let endpoint = issue.fix.as_ref()?.endpoint()?;
            config
                .servers
                .iter()
                .find(|server| server.endpoint == endpoint)
                .map(|server| server.name.clone())
        };
        issues
            .iter()
            .map(|issue| {
                let Some((phrase, server)) = issue.phrase().map(|(_, phrase)| phrase).zip(name(issue)) else {
                    return Default::default();
                };
                let button = issue.fix.as_ref().map(|fix| spoken_action(fix.label(), &server));
                let link = issue.later().map(|later| match later {
                    Later::Dismiss => format!("Dismiss {server} {}", phrase.to_lowercase()),
                    Later::LeaveStopped => format!("Leave {server} stopped"),
                    Later::KeepWorld => format!("Keep the new world for {server}"),
                    Later::StopShowing => later.label().to_owned(),
                });
                let second = crate::checks::also(&config, issue).map(|fix| spoken_action(fix.label(), &server));
                [button, link, second]
            })
            .collect()
    }

    fn bar_update(&self) -> Option<BarUpdate> {
        match self.app_install.progress().stage {
            Stage::Idle => crate::engine::lock(&self.engine.app_update)
                .as_ref()
                .map(|release| BarUpdate::Available {
                    installable: self.installable(release),
                }),
            Stage::Installed => Some(BarUpdate::Ready),
            Stage::Failed(_) => Some(BarUpdate::Failed),
            _ => Some(BarUpdate::Preparing),
        }
    }

    fn update_shortcut(&mut self, ui: &mut Ui, update: BarUpdate) {
        let (label, mark, colour, tip) = match update {
            BarUpdate::Available { .. } => ("App update available", icon::UPDATE, GOOD, "Review the update for this Hub"),
            BarUpdate::Preparing => ("Preparing update", icon::UPDATE, ACCENT, "Show app update progress"),
            BarUpdate::Ready => (
                "Ready to install",
                icon::REFRESH,
                GOOD,
                "Review the update and choose when to restart the Hub",
            ),
            BarUpdate::Failed => ("Update failed", icon::ERROR, BAD, "See why the app update failed"),
        };
        // Leave room for the title, host switcher, pin and connected tools at high display scaling.
        let compact = ui.available_width() < 370.0;
        let width = if compact { BELL_BUTTON } else { 172.0 };
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, TITLE_BAR), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
        let solid = matches!(update, BarUpdate::Ready) || response.hovered() || response.has_focus();
        let ink = if solid { RAIL } else { colour };
        let fill = if solid { colour } else { colour.linear_multiply(0.14) };
        let painter = ui.painter();
        let face = rect.shrink2(Vec2::new(4.0, 5.0));
        painter.rect(
            face,
            CornerRadius::same(13),
            fill,
            Stroke::new(1.0, colour),
            egui::StrokeKind::Inside,
        );
        let text = (!compact).then(|| painter.layout_no_wrap(label.into(), FontId::new(scale::SMALL, semibold()), ink));
        let mut centre = rect.center();
        if let Some(text) = text {
            centre.x -= (text.size().x + 6.0) / 2.0;
            painter.galley(centre + Vec2::new(14.0, -text.size().y / 2.0), text, ink);
        }
        painter.text(centre, Align2::CENTER_CENTER, mark, FontId::proportional(scale::LEAD), ink);
        if response.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.set_notices_open(false);
            if matches!(update, BarUpdate::Available { installable: false }) {
                self.show_app_updates(ui.ctx());
            } else {
                self.ask_install(ui.ctx());
            }
        }
    }

    /// The bell's number and colour, counted directly so closed-panel frames don't allocate `Vec<Attention>`.
    fn bell_badge(&self, marks: &[super::hosts::HostMark], update: Option<BarUpdate>) -> (usize, egui::Color32) {
        let mut count = 0usize;
        let mut bad = false;
        let mut warn = false;
        if self.broke > 0 {
            count += 1;
            bad = true;
        }
        if !crate::engine::lock(&self.engine.missing_certs).is_empty() {
            count += 1;
            warn = true;
        }
        for issue in self.engine.check_issues().iter() {
            count += 1;
            if issue.level == Level::Problem {
                bad = true;
            } else {
                warn = true;
            }
        }
        for mark in marks {
            count += 1;
            if mark.problem {
                bad = true;
            } else {
                warn = true;
            }
        }
        if let Some(update) = update {
            count += 1;
            bad |= matches!(update, BarUpdate::Failed);
        }
        let notices = crate::engine::lock(&self.engine.notices);
        // Only what needs someone, so the number says more than its colour does.
        count += notices
            .list()
            .iter()
            .filter(|n| !n.read && n.tone == crate::notices::Tone::Bad && !n.key.starts_with(crate::checks::NOTICE_PREFIX))
            .count();
        let colour = if notices.unread_bad() || bad {
            BAD
        } else if warn {
            WARN
        } else {
            ACCENT
        };
        (count, colour)
    }

    fn bell(&mut self, ui: &mut Ui, marks: &[super::hosts::HostMark], update: Option<BarUpdate>) {
        let (count, colour) = self.bell_badge(marks, update);
        let (rect, response) = bar_icon(ui, "Notifications", icon::ALERTS, self.notices_open, None);
        if count > 0 {
            let painter = ui.painter();
            let text = if count > 9 { "9+".to_string() } else { count.to_string() };
            let galley = painter.layout_no_wrap(text, FontId::new(scale::SMALL, semibold()), RAIL);
            let size = Vec2::new((galley.size().x + 8.0).max(16.0), 16.0);
            let badge = egui::Rect::from_center_size(rect.center() + Vec2::new(9.0, -7.0), size);
            painter.rect(
                badge,
                CornerRadius::same(8),
                colour,
                Stroke::new(2.0, RAIL),
                egui::StrokeKind::Outside,
            );
            painter.galley(badge.center() - galley.size() / 2.0, galley, RAIL);
        }
        let tip = if count == 0 {
            "Notifications".into()
        } else {
            plural(count, "notification")
        };
        if response.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand).clicked() {
            self.set_notices_open(!self.notices_open);
        }
        self.bell_rect = rect;
    }

    /// Closing the list counts as having read it.
    pub(super) fn set_notices_open(&mut self, open: bool) {
        if self.notices_open && !open {
            crate::engine::lock(&self.engine.notices).mark_all_read();
        }
        self.notices_open = open;
    }

    pub(super) fn notification_centre(&mut self, ctx: &egui::Context) {
        if !self.notices_open {
            return;
        }
        let attention = self.attention();
        let history: Vec<notices::Notice> = crate::engine::lock(&self.engine.notices)
            .list()
            .iter()
            .filter(|notice| !notice.key.starts_with(crate::checks::NOTICE_PREFIX))
            .cloned()
            .collect();
        let mut act = None;
        let mut open_server = None;
        let mut dismiss = None;
        let mut clear = false;
        let mut mark_read = false;
        let mut close = false;
        let shown = egui::Area::new(egui::Id::unique("notification-centre"))
            .order(egui::Order::Foreground)
            .pivot(Align2::RIGHT_TOP)
            .fixed_pos(self.bell_rect.right_bottom() + Vec2::new(WINDOW_BUTTON * 3.0 - 8.0, 6.0))
            .constrain(true)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(POPUP)
                    .stroke(Stroke::new(1.0, LINE))
                    .corner_radius(PANEL_RADIUS)
                    .shadow(lift_shadow())
                    .show(ui, |ui| {
                        ui.set_width((ctx.content_rect().width() - 32.0).clamp(260.0, CENTRE_WIDTH));
                        ui.spacing_mut().item_spacing.y = 0.0;
                        Frame::new()
                            .inner_margin(Margin {
                                left: 16,
                                right: 16,
                                top: 14,
                                bottom: 12,
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("Notifications").family(semibold()).size(scale::LEAD));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        close = close_button(ui).clicked();
                                        ui.spacing_mut().item_spacing.x = 10.0;
                                        // Nothing else holds the history, so one slip beside "Mark all read" mustn't lose it.
                                        clear = !history.is_empty() && second_click(ui, "clear-notices", "Clear all", "Clear them");
                                        mark_read = link(ui, history.iter().any(|n| !n.read), "Mark all read");
                                    });
                                });
                            });
                        ui.add(egui::Separator::default().spacing(0.0));
                        let list_height = (ctx.content_rect().height() - TITLE_BAR - 98.0).clamp(160.0, CENTRE_HEIGHT);
                        ui.scope(|ui| {
                            ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
                            egui::ScrollArea::vertical()
                                .max_height(list_height)
                                .min_scrolled_height(list_height)
                                .auto_shrink([false, true])
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                                .show(ui, |ui| {
                                    if attention.is_empty() && history.is_empty() {
                                        caught_up(ui);
                                        return;
                                    }
                                    if !attention.is_empty() {
                                        section(ui, "Needs attention");
                                        for (i, item) in attention.iter().enumerate() {
                                            if let Some(picked) = attention_row(ui, i, item) {
                                                act = Some(picked);
                                            }
                                        }
                                    }
                                    if !history.is_empty() {
                                        section(ui, "Recent");
                                        let now = chrono::Local::now();
                                        for notice in &history {
                                            let index = self.server_by_endpoint(&notice.endpoint);
                                            match notice_row(ui, notice, now, index.is_some()) {
                                                Some(NoticeClick::Open) if notice.log.is_some() => {
                                                    act = Some(Act::Fix(Fix::OpenLog(notice.endpoint.clone(), notice.log.clone())))
                                                }
                                                Some(NoticeClick::Open) => open_server = index,
                                                Some(NoticeClick::Dismiss) => dismiss = Some(notice.id),
                                                None => {}
                                            }
                                        }
                                    }
                                    ui.add_space(16.0);
                                });
                        });
                        ui.add_space(6.0);
                    });
            });
        {
            let mut notices = crate::engine::lock(&self.engine.notices);
            if clear {
                if notices
                    .list()
                    .iter()
                    .any(|notice| notice.key.starts_with(crate::checks::NOTICE_PREFIX))
                {
                    for notice in &history {
                        notices.dismiss(notice.id);
                    }
                } else {
                    notices.clear();
                }
            }
            if mark_read {
                notices.mark_all_read();
            }
            if let Some(id) = dismiss {
                notices.dismiss(id);
            }
        }
        // A click anywhere else, or Escape, puts it away.
        let outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|pos| !shown.response.rect.contains(pos) && !self.bell_rect.contains(pos))
        });
        // A pop-up is over it and takes Escape first.
        let escape = self.dialog.is_none() && self.wizard.is_none() && self.escape(ctx);
        if let Some(act) = act {
            self.act(act, ctx);
            self.set_notices_open(false);
        } else if let Some(index) = open_server {
            self.set_notices_open(false);
            if self.hosts.on_remote() {
                self.hosts.show_from_mark(crate::remote_host::Target::ThisPc);
            }
            self.open_server_at(index, Some((super::Page::Overview, 0)));
        } else if close || outside || escape {
            self.set_notices_open(false);
        }
    }

    pub(super) fn server_by_endpoint(&self, endpoint: &str) -> Option<usize> {
        (!endpoint.is_empty())
            .then(|| self.engine.config().servers.iter().position(|s| s.endpoint == endpoint))
            .flatten()
    }

    fn act(&mut self, act: Act, ctx: &egui::Context) {
        match act {
            Act::Fix(fix) => {
                if fix.opens() && self.hosts.on_remote() {
                    self.hosts.show_from_mark(crate::remote_host::Target::ThisPc);
                }
                self.apply_fix(ctx, fix);
            }
            Act::CheckLater(id) => {
                let issues = self.engine.check_issues();
                let issue = issues.iter().find(|issue| issue.id == id);
                let asked = issue
                    .filter(|issue| issue.later() == Some(Later::KeepWorld))
                    .and_then(|issue| issue.fix.as_ref()?.endpoint())
                    .and_then(|endpoint| Some((endpoint.to_owned(), self.engine.world_lost(endpoint)?)));
                // The older backups can go once it is kept, so it is asked about first and the row stays until then.
                if let Some((endpoint, lost)) = asked {
                    if self.hosts.on_remote() {
                        self.hosts.show_from_mark(crate::remote_host::Target::ThisPc);
                    }
                    self.dialog = Some(super::dialogs::Dialog::KeepWorld { endpoint, check: id, lost });
                } else if self.engine.check_later(&id) == Some(Later::StopShowing) {
                    self.engine
                        .toast_only("You won't be told about this again. Turn it back on in App settings.");
                }
            }
            Act::ChooseFolder(id) => {
                if self.hosts.on_remote() {
                    self.hosts.show_from_mark(crate::remote_host::Target::ThisPc);
                }
                if let Some(index) = self.server_by_endpoint(&id) {
                    self.open_server_at(index, Some((super::Page::Overview, 0)));
                } else {
                    self.engine.toast("This server is no longer available");
                }
            }
            Act::Certificates => self.install_certificates(ctx),
            Act::Reopen => {
                self.reopen = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Act::StopCertificateChecks => {
                self.engine.config().check_certificates = false;
                crate::engine::lock(&self.engine.missing_certs).clear();
                self.touched();
                self.engine
                    .toast_only("Certificates won't be checked again. Turn it back on in app settings.");
            }
            Act::OpenUpdate(page) => open_release(ctx, &page),
            Act::ReleaseNotes => {
                ctx.data_mut(|data| data.insert_temp(egui::Id::unique(NOTES_OPEN), true));
            }
            // The reminder returns at the next hourly check if an update is still available.
            Act::UpdateLater => *crate::engine::lock(&self.engine.app_update) = None,
            Act::AskInstall => self.ask_install(ctx),
            Act::RetryInstall => {
                self.app_install.dismiss();
                self.ask_install(ctx);
            }
            Act::RestartForUpdate => self.app_install.ask_restart(),
            Act::DismissInstall => self.app_install.dismiss(),
            Act::CancelInstall => self.app_install.cancel(),
            Act::OpenInstallPage => open_release(ctx, &self.app_install.progress().page),
            Act::ShowHost(target) => self.hosts.show_from_mark(target),
        }
    }

    fn install_certificates(&mut self, ctx: &egui::Context) {
        let missing = crate::engine::lock(&self.engine.missing_certs).clone();
        if elevated() {
            let engine = self.engine.clone();
            std::thread::spawn(move || match crate::certs::install(&missing) {
                Ok(()) => {
                    crate::engine::lock(&engine.missing_certs).clear();
                    engine.toast("Certificates installed");
                }
                Err(error) => engine.toast(format!("Could not install them: {error}")),
            });
        } else {
            // Closes first, and asks Windows for administrator rights once the close is settled.
            self.elevate_after_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// The pages a test opened, as no browser opens in a test.
    pub(super) static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether the window is hidden or minimised now, which the reopened app keeps as `--background`. Hidden is asked of
/// Windows itself: winit doesn't report a window hidden by Run in the background or a --background start.
pub(super) fn hidden_now(ctx: &egui::Context) -> bool {
    crate::desktop::window_hidden() || ctx.input(|i| i.viewport().minimized == Some(true))
}

/// Opens a release's page in the browser.
pub(super) fn open_release(ctx: &egui::Context, page: &str) {
    if !page.starts_with("https://github.com/") {
        return;
    }
    #[cfg(test)]
    OPENED.with(|opened| opened.borrow_mut().push(page.to_string()));
    ctx.open_url(egui::OpenUrl::new_tab(page));
}

/// Whether the install can still be called off: only a download, once.
fn cancellable(install: &crate::selfupdate::Progress) -> bool {
    matches!(install.stage, Stage::Downloading { .. }) && !install.cancelling
}

/// What an install under way is doing, in a few words.
pub(super) fn install_step(install: &crate::selfupdate::Progress) -> String {
    match &install.stage {
        Stage::Downloading { .. } if install.cancelling => "Cancelling the download".into(),
        Stage::Downloading { done, total } => format!("Downloading: {} of {}", process::format_bytes(*done), process::format_bytes(*total)),
        Stage::Verifying => "Checking its signature".into(),
        Stage::Installing => "Getting the new version ready".into(),
        _ => String::new(),
    }
}

const UPDATE_BUTTON_WIDTH: f32 = 140.0;

fn update_buttons(ui: &mut Ui, buttons: &[(&str, Look)]) -> Vec<egui::Response> {
    if ui.available_width() < UPDATE_BUTTON_WIDTH * buttons.len() as f32 {
        buttons
            .iter()
            .flat_map(|button| button_row(ui, std::slice::from_ref(button)))
            .collect()
    } else {
        button_row(ui, buttons)
    }
}

/// The bell's line for an install that has started, until it is dismissed or the app restarts.
fn install_attention(install: &crate::selfupdate::Progress, elevating: bool) -> Option<Attention> {
    let version = &install.version;
    let (colour, text, action, later) = match &install.stage {
        Stage::Idle => return None,
        Stage::Installed => (
            ACCENT,
            format!("Version {version} is ready. Restart the Hub to install it. Running servers keep running."),
            ("Restart now", Act::RestartForUpdate),
            None,
        ),
        Stage::Failed(error) => (
            BAD,
            format!("Couldn't install version {version}. Your current version is unchanged. {error}"),
            ("Open release page", Act::OpenInstallPage),
            Some(("Dismiss", Act::DismissInstall)),
        ),
        _ => (
            ACCENT,
            format!("Preparing version {version}. {}.", install_step(install)),
            ("Show", Act::AskInstall),
            cancellable(install).then_some(("Cancel download", Act::CancelInstall)),
        ),
    };
    let off = (elevating && install.stage == Stage::Installed).then_some(ELEVATION_FIRST);
    Some(Attention {
        colour,
        text,
        action: Some(action),
        later,
        also: None,
        off,
        spoken: Default::default(),
    })
}

/// This PC's own countdowns, named as this PC's, for the mark shown while another host is on screen.
fn this_pc_countdowns(engine: &crate::engine::Engine) -> Vec<String> {
    let names: Vec<String> = engine.config().servers.iter().map(|s| s.name.clone()).collect();
    engine
        .live()
        .iter()
        .zip(names)
        .filter_map(|(live, name)| {
            live.countdown.map(|left| {
                format!(
                    "{}: {name} stops in {}:{:02}",
                    crate::remote_host::THIS_PC_NAME,
                    left / 60,
                    left % 60
                )
            })
        })
        .collect()
}

fn bar_icon(ui: &mut Ui, label: &str, mark: &str, lit_extra: bool, colour: Option<egui::Color32>) -> (egui::Rect, egui::Response) {
    bar_control(ui, label, mark, lit_extra, colour, false)
}

fn bar_control(
    ui: &mut Ui,
    label: &str,
    mark: &str,
    lit_extra: bool,
    colour: Option<egui::Color32>,
    shortcut: bool,
) -> (egui::Rect, egui::Response) {
    let width = if shortcut { 116.0 } else { BELL_BUTTON };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, TITLE_BAR), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let lit = lit_extra || response.hovered();
    let painter = ui.painter();
    if lit || shortcut {
        painter.rect_filled(
            rect.shrink2(Vec2::new(2.0, 5.0)),
            CornerRadius::same(6),
            if lit { HOVER } else { CARD },
        );
    }
    let colour = colour.unwrap_or(if lit { TEXT } else { MUTED });
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        mark,
        FontId::proportional(if shortcut { scale::SMALL } else { scale::LEAD }),
        colour,
    );
    (rect, response)
}

/// One of the window's own buttons, drawn the way Windows draws them.
fn window_button(ui: &mut Ui, mark: &str, label: &str, close: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(WINDOW_BUTTON, TITLE_BAR), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let hovered = response.hovered();
    let fill = match (hovered, close) {
        (true, true) => CLOSE_HOVER,
        (true, false) => HOVER,
        _ => egui::Color32::TRANSPARENT,
    };
    ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        mark,
        FontId::proportional(scale::CHROME),
        if hovered { TEXT } else { MUTED },
    );
    response.on_hover_text(label)
}

/// A button's words with the server it is for, for a screen reader.
pub(super) fn spoken_action(label: &str, server: &str) -> String {
    match label {
        "Start" => format!("Start {server}"),
        _ => format!("{label} for {server}"),
    }
}

/// A button that reads as a link, for the list's own small actions.
fn link(ui: &mut Ui, enabled: bool, text: &str) -> bool {
    link_button(ui, enabled, text).clicked()
}

pub(super) fn link_button(ui: &mut Ui, enabled: bool, text: &str) -> egui::Response {
    let colour = if enabled { LINK } else { FADED };
    let button = egui::Button::new(RichText::new(text).size(scale::SMALL).color(colour)).frame(false);
    ui.add_enabled(enabled, button).on_hover_cursor(CursorIcon::PointingHand)
}

fn named(response: egui::Response, name: Option<&String>) -> egui::Response {
    match name {
        Some(name) => spoken(response, name),
        None => response,
    }
}

fn section(ui: &mut Ui, title: &str) {
    Frame::new()
        .inner_margin(Margin {
            left: 16,
            right: 16,
            top: 12,
            bottom: 4,
        })
        .show(ui, |ui| {
            ui.label(RichText::new(title).small().strong().color(MUTED));
        });
}

fn caught_up(ui: &mut Ui) {
    Frame::new().inner_margin(Margin::symmetric(32, 36)).show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(scale::GLYPH), egui::Sense::hover());
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                icon::ALERTS,
                egui::FontId::proportional(scale::GLYPH),
                FADED,
            );
            ui.label(RichText::new("You're all caught up").strong());
            ui.add(
                egui::Label::new(RichText::new("Crashes, finished updates and anything that needs a fix show up here.").color(MUTED))
                    .wrap(),
            );
        });
    });
}

fn attention_row(ui: &mut Ui, i: usize, item: &Attention) -> Option<Act> {
    let mut picked = None;
    Frame::new().inner_margin(Margin::symmetric(16, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            let mark = match item.colour {
                BAD => icon::ERROR,
                ACCENT => icon::UPDATE,
                _ => icon::WARNING,
            };
            ui.label(RichText::new(mark).color(item.colour));
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.add(egui::Label::new(item.text.as_str()).wrap());
                if let Some(off) = item.off {
                    ui.add(egui::Label::new(RichText::new(off).color(MUTED)).wrap());
                }
                // The actions sit under the text, so a long button never covers it.
                if item.action.is_some() || item.also.is_some() || item.later.is_some() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 16.0;
                        ui.push_id(("attention", i), |ui| {
                            if let Some((label, act)) = &item.action {
                                let button = named(
                                    ui.add_enabled(item.off.is_none(), egui::Button::new(*label)),
                                    item.spoken[0].as_ref(),
                                );
                                if button.on_disabled_hover_text(item.off.unwrap_or_default()).clicked() {
                                    picked = Some(act.clone());
                                }
                            }
                            if let Some((label, act)) = &item.also {
                                if named(ui.button(*label), item.spoken[2].as_ref()).clicked() {
                                    picked = Some(act.clone());
                                }
                            }
                            if let Some((label, act)) = &item.later {
                                let mut choice = named(link_button(ui, true, label), item.spoken[1].as_ref());
                                if *label == Later::KeepWorld.label() {
                                    choice = choice.on_hover_text("Use the normal backup limits again");
                                }
                                if choice.clicked() {
                                    picked = Some(act.clone());
                                }
                            }
                        });
                    });
                }
            });
        });
    });
    picked
}

enum NoticeClick {
    Open,
    Dismiss,
}

fn notice_row(ui: &mut Ui, notice: &notices::Notice, now: chrono::DateTime<chrono::Local>, opens: bool) -> Option<NoticeClick> {
    let (mark, colour) = match notice.tone {
        Tone::Good => (icon::CHECK, GOOD),
        Tone::Info => (icon::INFO, ACCENT),
        Tone::Bad => (icon::ERROR, BAD),
    };
    // The hover fill goes under the text, so its place is kept before the text is drawn.
    let background = ui.painter().add(egui::Shape::Noop);
    let row = Frame::new().inner_margin(Margin::symmetric(16, 10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_top(|ui| {
            ui.label(RichText::new(mark).color(colour));
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width() - NOTICE_END);
                ui.spacing_mut().item_spacing.y = 2.0;
                if !notice.server.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(&notice.server).strong())
                            .truncate()
                            .selectable(false),
                    );
                }
                ui.add(
                    egui::Label::new(RichText::new(&notice.text).color(if notice.server.is_empty() { TEXT } else { MUTED }))
                        .wrap()
                        .selectable(false),
                );
                ui.label(RichText::new(notices::when(notice.at, now)).small().color(MUTED))
                    .on_hover_text(notices::exactly(notice.at));
            });
        });
    });
    let rect = row.response.rect;
    let hit = ui.interact(
        rect,
        ui.make_persistent_id(("notice", notice.id)),
        if opens { Sense::click() } else { Sense::hover() },
    );
    let hit = if opens {
        let name = if notice.log.is_some() {
            format!("Open the log for {}", notice.server)
        } else {
            format!("Open {}", notice.server)
        };
        spoken(hit, &name).on_hover_text(name)
    } else {
        hit
    };
    let hovered = ui.rect_contains_pointer(rect);
    if hovered {
        ui.painter()
            .set(background, egui::epaint::RectShape::filled(rect, CornerRadius::ZERO, HOVER));
    }
    let corner = egui::Rect::from_center_size(egui::pos2(rect.right() - 22.0, rect.top() + 20.0), Vec2::splat(24.0));
    let mut click = None;
    // Always there for the keyboard, and drawn only while the pointer or the keyboard is on it. Not `ui.put`: it
    // moves the list's cursor back up to the button, so the rows below overlap.
    let dismiss = ui.interact(corner, ui.make_persistent_id(("dismiss-notice", notice.id)), Sense::click());
    dismiss.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Dismiss"));
    let (lit, focused) = (dismiss.hovered(), dismiss.has_focus());
    if hovered || focused {
        ui.painter().text(
            corner.center(),
            Align2::CENTER_CENTER,
            icon::CLOSE,
            FontId::proportional(scale::SMALL),
            if lit || focused { TEXT } else { MUTED },
        );
    } else if !notice.read {
        ui.painter().circle_filled(corner.center(), 4.0, ACCENT);
    }
    if dismiss.on_hover_text("Dismiss").clicked() {
        click = Some(NoticeClick::Dismiss);
    }
    if click.is_none()
        && hit
            .on_hover_cursor(if opens { CursorIcon::PointingHand } else { CursorIcon::Default })
            .clicked()
    {
        click = Some(NoticeClick::Open);
    }
    click
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverting_rechecks_the_queue_after_staging_but_forward_updates_keep_it() {
        let ctx = egui::Context::default();
        let app = super::super::tests::test_app(&ctx);
        let engine = &app.engine;
        check_revert_queue(engine, true).unwrap();
        engine.config().servers[0].pending_files.push(["Game.ini".into(), "draft".into()]);
        check_revert_queue(engine, false).unwrap();
        assert!(check_revert_queue(engine, true).unwrap_err().contains("queued INI"));
        engine.config().servers[0].pending_files.clear();
        check_revert_queue(engine, true).unwrap();
    }

    #[test]
    fn unfinished_plugin_cleanup_blocks_revert_even_after_staging() {
        let ctx = egui::Context::default();
        let app = super::super::tests::test_app(&ctx);
        let engine = &app.engine;
        let temp = crate::paths::TestDir::new("revert-journal");
        let root = {
            let mut config = engine.config();
            config.servers.truncate(1);
            config.servers[0].folder = temp.to_string_lossy().into_owned();
            config.servers[0].win64()
        };
        check_revert_data(engine, true).unwrap();
        engine.live()[0].state = State::Running;
        check_revert_data(engine, false).unwrap();
        assert!(check_revert_data(engine, true).unwrap_err().contains("stop all local servers"));
        engine.live()[0].state = State::Stopped;
        let store = root.join(".hub-plugins");
        std::fs::create_dir_all(&store).unwrap();
        let intent = store.join("intent.json");
        std::fs::write(&intent, b"unfinished").unwrap();
        check_revert_data(engine, false).unwrap();
        assert!(check_revert_data(engine, true).unwrap_err().contains("Server plugins"));
        assert_eq!(std::fs::read(intent).unwrap(), b"unfinished");
    }

    #[test]
    fn caught_up_only_announces_the_text() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut output = ctx.run_ui(egui::RawInput::default(), caught_up);
        output.textures_delta.clear();
        let tree = output.platform_output.accesskit_update.unwrap();
        let mut names = tree.nodes.iter().flat_map(|(_, node)| [node.label(), node.value()]).flatten();
        assert!(names.clone().any(|name| name == "You're all caught up"));
        assert!(!names.any(|name| name.contains(icon::ALERTS)));
    }

    /// What two notice rows came to with the pointer at `pointer`: the top of the first row, where it
    /// ends, where the list's cursor ends up after the second, and whether the hover fill and the dismiss
    /// button's glyph were painted.
    fn two_rows(ctx: &egui::Context, pointer: Option<egui::Pos2>) -> (f32, f32, f32, bool, bool) {
        let notice = |id| notices::Notice {
            id,
            at: chrono::Local::now(),
            tone: Tone::Info,
            server: "Server".into(),
            endpoint: String::new(),
            text: "Something happened".into(),
            read: false,
            earlier: false,
            key: String::new(),
            dismissed: false,
            log: None,
        };
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 400.0))),
            ..Default::default()
        };
        input
            .events
            .push(pointer.map_or(egui::Event::PointerGone, egui::Event::PointerMoved));
        let mut seen = (0.0, 0.0, 0.0);
        let mut output = ctx.run_ui(input, |ui| {
            let now = chrono::Local::now();
            seen.0 = ui.cursor().top();
            notice_row(ui, &notice(1), now, true);
            seen.1 = ui.cursor().top();
            notice_row(ui, &notice(2), now, true);
            seen.2 = ui.cursor().top();
        });
        output.textures_delta.clear();
        let filled = output
            .shapes
            .iter()
            .any(|clipped| matches!(&clipped.shape, egui::Shape::Rect(rect) if rect.fill == HOVER));
        let dismiss = output
            .shapes
            .iter()
            .any(|clipped| matches!(&clipped.shape, egui::Shape::Text(text) if text.galley.text() == icon::CLOSE));
        (seen.0, seen.1, seen.2, filled, dismiss)
    }

    fn at_time(time: f64) -> egui::RawInput {
        egui::RawInput {
            time: Some(time),
            ..Default::default()
        }
    }

    #[test]
    fn asking_to_close_again_disarms_a_pending_wait() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        app.engine.live()[0].backing_up = true;
        ctx.run_ui(at_time(0.0), |ui| app.close_when_backed_up(ui.ctx()))
            .textures_delta
            .clear();
        assert!(ctx
            .data(|data| data.get_temp::<bool>(egui::Id::unique(CLOSE_WHEN_BACKED_UP)))
            .is_some());
        let mut raw = at_time(1.0);
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(matches!(app.dialog, Some(super::super::dialogs::Dialog::ConfirmClose)));
        assert!(
            ctx.data(|data| data.get_temp::<bool>(egui::Id::unique(CLOSE_WHEN_BACKED_UP)))
                .is_none(),
            "a later choice such as running in the background must not leave the wait armed"
        );
    }

    #[test]
    fn a_failed_stop_calls_off_the_restart_too() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        app.engine.live()[0].state = State::Running;
        (app.reopen, app.elevate_after_close) = (true, true);
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique(CLOSE_WHEN_STOPPED), 0.0f64));
        ctx.run_ui(at_time(10.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(
            !app.reopen && !app.elevate_after_close,
            "the stop failed, so the reopening and restore are off"
        );
    }

    #[test]
    fn a_backup_wait_ends_and_asks_again() {
        assert!(!backup_wait_expired(0.0, BACKUP_WAIT_LIMIT - 1.0));
        assert!(backup_wait_expired(0.0, BACKUP_WAIT_LIMIT));
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        app.engine.live()[0].backing_up = true;
        ctx.run_ui(at_time(0.0), |ui| app.close_when_backed_up(ui.ctx()))
            .textures_delta
            .clear();
        ctx.run_ui(at_time(5.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(app.dialog.is_none() && !app.close_confirmed, "still waiting");
        ctx.run_ui(at_time(BACKUP_WAIT_LIMIT + 5.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(
            matches!(app.dialog, Some(super::super::dialogs::Dialog::ConfirmClose)),
            "asked again after the limit"
        );
        assert!(!app.close_confirmed);
        app.dialog = None;
        ctx.run_ui(at_time(BACKUP_WAIT_LIMIT + 10.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(app.dialog.is_none(), "the wait was ended, not repeated");
    }

    #[test]
    fn graceful_close_waits_until_a_stopped_servers_restore_finishes() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        app.engine.live()[0].state = State::Busy;
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique(CLOSE_WHEN_STOPPED), 0.0f64));
        ctx.run_ui(at_time(1.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(!app.close_confirmed);
        app.engine.live()[0].state = State::Stopped;
        ctx.run_ui(at_time(2.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(app.close_confirmed);
    }

    #[test]
    fn graceful_close_also_waits_while_the_restore_is_getting_its_file_reservation() {
        let ctx = egui::Context::default();
        let mut app = super::super::tests::test_app(&ctx);
        app.screenshot = None;
        let restore = app.backups.begin_restore().expect("first restore starts");
        assert!(
            app.backups.begin_restore().is_none(),
            "a second confirmation must not replace its pending state"
        );
        assert!(!app.engine.file_work_running(), "the worker has not marked the server busy yet");
        ctx.run_ui(at_time(1.0), |ui| app.close_when_backed_up(ui.ctx()))
            .textures_delta
            .clear();
        ctx.run_ui(at_time(2.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(!app.close_confirmed);
        drop(restore);
        ctx.run_ui(at_time(3.0), |ui| app.close_when_stopped(ui.ctx()))
            .textures_delta
            .clear();
        assert!(app.close_confirmed);
    }

    #[test]
    fn hovering_a_notice_does_not_pull_the_rows_below_it_up() {
        let ctx = egui::Context::default();
        two_rows(&ctx, None);
        let (top, first_end, rest, filled, dismiss) = two_rows(&ctx, None);
        assert!(!filled && !dismiss, "nothing is hovered at rest");
        // Over the middle of the first row, after the frames that let hover settle.
        let over = egui::pos2(100.0, (top + first_end) / 2.0);
        let frames: Vec<_> = (0..3).map(|_| two_rows(&ctx, Some(over))).collect();
        assert!(
            frames.iter().all(|(.., filled, dismiss)| *filled && *dismiss),
            "the pointer was over the first row, which shows its dismiss button: {frames:?}"
        );
        assert!(
            frames.iter().all(|(_, _, end, ..)| (end - rest).abs() < 0.5),
            "rest {rest}, hovered {frames:?}"
        );
    }

    #[test]
    fn the_app_waits_while_any_server_is_up_or_going_down() {
        assert!(any_up([State::Stopped, State::Running]));
        assert!(any_up([State::Stopping]));
        assert!(any_up([State::Starting, State::Stopped]));
        assert!(!any_up([State::Stopped, State::Stopped]));
        assert!(!any_up(Vec::new()));
    }

    #[test]
    fn closing_stops_every_server_it_waits_for_even_ones_left_out_of_multi_server_commands() {
        let server = |name: &str, skip_multi: bool| crate::config::Server {
            name: name.into(),
            skip_multi,
            ..Default::default()
        };
        let servers = vec![server("Left out", true), server("Included", false), server("Stopped", false)];
        let engine = Engine::new(
            crate::config::Config {
                servers,
                ..Default::default()
            },
            false,
        );
        engine.live()[0].state = State::Running;
        assert_eq!(up_servers(&engine), [(0, "Left out".to_string())], "alone");
        engine.live()[1].state = State::Starting;
        assert_eq!(
            up_servers(&engine),
            [(0, "Left out".to_string()), (1, "Included".to_string())],
            "with an included one"
        );
        let states: Vec<State> = engine.live().iter().map(|l| l.state).collect();
        assert_eq!(
            any_up(states),
            !up_servers(&engine).is_empty(),
            "the close waits for exactly what it stops"
        );
    }

    #[test]
    fn a_stop_that_left_servers_running_is_called_failed_after_a_moment() {
        assert!(!stop_failed(&[State::Running], 1.0), "the stop may only just have begun");
        assert!(stop_failed(&[State::Running, State::Stopped], 6.0));
        assert!(
            !stop_failed(&[State::Stopping, State::Running], 60.0),
            "one is still on its way down"
        );
        assert!(!stop_failed(&[State::Stopped], 60.0), "nothing is up, so the app closes");
    }
}
