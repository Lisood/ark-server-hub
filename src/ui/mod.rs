//! The window: a server rail, a page list, the page itself and a player list.
mod alerts;
mod app_settings;
mod backups;
mod breeding;
mod cli_tools;
mod client;
mod compare;
mod console;
mod dialogs;
mod game_editors;
mod game_settings;
#[cfg(test)]
mod guards;
mod help;
mod history;
mod home;
mod hosts;
mod illustrations;
mod import_review;
mod launch_options;
mod live_settings;
mod log_viewer;
mod menus;
mod mods;
mod name_edits;
mod offsite;
mod overview;
mod players;
mod plugins;
mod quick_nav;
pub(crate) mod redraw;
mod storage;
pub use redraw::frame_log;
mod schedule;
mod stats;
mod theme;
mod title_bar;
mod versions;
#[cfg(test)]
mod window_tests;
mod wizard;

use crate::checks;
use crate::config::{Config, Server};
use crate::engine::{Engine, State};
use crate::host_runtime::{self, CLOSE_WRITE};
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Sense, Stroke, Ui, Vec2};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use theme::*;

type ActiveView = (Arc<Server>, (u64, State, bool), Arc<Server>);

/// Writes back the fields an edit changed, so what something else changed meanwhile is kept.
macro_rules! put_back {
    ($before:expr, $after:expr => $stored:expr; $($field:ident),+ $(,)?) => {{
        $(if $after.$field != $before.$field {
            $stored.$field.clone_from(&$after.$field);
        })+
    }};
}
pub(crate) use put_back;

const SCREENSHOT_FRAME: u32 = 120;
/// egui's own portable size for the text atlas and pictures.
const MAX_TEXTURE_SIDE: usize = 2048;
const APP_TITLE: &str = "Ark Server Hub";
const RAIL_NARROW: f32 = 72.0;
const RAIL_WIDE: f32 = 244.0;
const RAIL_ICON: f32 = 44.0;
const RAIL_GAP: f32 = 12.0;
/// What's left beside an icon in the wide rail. Longer names end in dots.
const RAIL_TEXT: f32 = RAIL_WIDE - RAIL_NARROW - RAIL_GAP - 8.0;
const RAIL_SLIDE: f32 = 0.15;
/// The smallest window plus the wide rail's extra width, so pages never get less room than they're built for.
const WIDE_ENOUGH_FOR_NAMES: f32 = 1172.0;
const MAX_TOASTS: usize = 5;
/// Below this width the player list would crowd out the page, and the Players page has it anyway.
const WIDE_ENOUGH_FOR_PLAYERS: f32 = 1180.0;
const SMALLEST_PAGE: Vec2 = Vec2::new(860.0, 620.0);
const HEAD_HEIGHT: f32 = 42.0;
/// The bar over a page needs this much for a running server's buttons, a title and some of its help line.
const ROOMY_HEAD: f32 = 640.0;
/// Kept in the window's memory while the bar over a page draws its controls closed up: they say less.
const TIGHT_HEAD: &str = "tight-head";
/// The most a page's title asks of the bar over it; a longer one ends in dots and shows whole on hover.
const TITLE_ROOM: f32 = 110.0;
/// How long a message shows: longer ones stay longer, so there's time to read them.
fn toast_seconds(text: &str) -> u64 {
    (4 + text.len() as u64 / 20).min(12)
}

/// How long after the pointer last moved, in seconds, it still holds the message under it.
const HOLD_AFTER_MOVE: f32 = 60.0;
/// A message on screen, since when, and whether the pointer was on it in the last frame.
struct ShownToast {
    toast: crate::notices::Toast,
    since: Instant,
    held: bool,
}

impl ShownToast {
    fn new(toast: crate::notices::Toast) -> Self {
        Self {
            toast,
            since: Instant::now(),
            held: false,
        }
    }

    /// How long it still has. One under the pointer stays, so it isn't gone halfway through being read.
    fn left(&self) -> Option<Duration> {
        let whole = Duration::from_secs(toast_seconds(&self.toast.text));
        if self.held {
            Some(whole)
        } else {
            whole.checked_sub(self.since.elapsed()).filter(|left| !left.is_zero())
        }
    }
}

/// How long after a page frees a lot its memory is handed back to Windows; paging on waits it out, so it's done once.
const GIVE_BACK_AFTER: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq)]
enum View {
    Home,
    Server(usize),
    AppSettings,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Overview,
    Stats,
    Console,
    Players,
    GameSettings,
    Launch,
    Mods,
    Live,
    ServerApi,
    Schedule,
    Updates,
    Messages,
    Backups,
    Alerts,
}

impl Page {
    /// What this is usually called in other server managers, shown when hovering, so it's easy to find.
    fn also_known_as(self) -> Option<&'static str> {
        match self {
            Page::Overview => Some("Server settings: status, name, map and passwords"),
            Page::Stats => Some("Server information, performance and resource usage"),
            Page::Console => Some("Also called Output and Console"),
            Page::GameSettings => Some("The Game.ini and GameUserSettings.ini settings"),
            Page::Launch => Some("Also called Command line options"),
            Page::Live => Some("Also called Dynamic Config"),
            Page::ServerApi => Some("Plugins for your server"),
            Page::Schedule => Some("Restart schedule, world wipes, wild dinos and seasonal events"),
            Page::Updates => Some("Automatic server updates, crash recovery, keep this server running and restart a stuck start"),
            Page::Messages => Some("Player warnings, countdowns, scheduled messages and on-screen messages"),
            Page::Alerts => Some("Also called Web Hooks"),
            Page::Players | Page::Mods | Page::Backups => None,
        }
    }

    /// The line under the page's title.
    fn help(self) -> &'static str {
        match self {
            Page::Overview => "Check status, installation and connection details.",
            Page::Stats => "Track players, CPU and memory over time.",
            Page::Console => "Read logs, send commands or chat with players.",
            Page::Players => "Manage access and find or restore players.",
            Page::GameSettings => "Rates and rules for your world. Most changes need a restart.",
            Page::Launch => "Set ports, player limits and startup options for the next launch.",
            Page::Mods => "Browse CurseForge, add mods and set their load order.",
            Page::Live => "Once enabled, adjust rates while the server runs.",
            Page::ServerApi => "Add plugins, change their settings and turn them on or off.",
            Page::Schedule => "Plan restarts, wipes and seasonal events.",
            Page::Updates => "Install new versions and get the server back up after a crash.",
            Page::Messages => "Warnings before restarts and updates, and your scheduled messages.",
            Page::Backups => "Back up your server or restore a world, player or tribe.",
            Page::Alerts => "Choose which events to send to Discord, Slack or Teams.",
        }
    }
}

type NavGroup = (&'static str, &'static [(Page, &'static str, &'static str)]);

const NAV: [NavGroup; 3] = [
    (
        "Server",
        &[
            (Page::Overview, "Overview", icon::OVERVIEW),
            (Page::Stats, "Server stats", icon::STATS),
            (Page::Console, "Console", icon::CONSOLE),
            (Page::Players, "Players", icon::PEOPLE),
            (Page::Backups, "Backups", icon::BACKUPS),
        ],
    ),
    (
        "World",
        &[
            (Page::GameSettings, "Game settings", icon::SLIDERS),
            (Page::Launch, "Launch options", icon::LAUNCH),
            (Page::Mods, "Mods", icon::MODS),
            (Page::Live, "Live settings", icon::LIVE),
            (Page::ServerApi, "Server plugins", icon::API),
        ],
    ),
    (
        "Automation",
        &[
            (Page::Schedule, "Restarts & Events", icon::SCHEDULE),
            (Page::Updates, "Updates and crashes", icon::UPDATE),
            (Page::Messages, "Player messages", icon::MESSAGES),
            (Page::Alerts, "Alerts", icon::ALERTS),
        ],
    ),
];

type LiveUsual = (usize, Instant, Vec<(&'static str, Option<f64>)>);
type LiveStatus = (usize, Instant, Vec<String>, Option<chrono::DateTime<chrono::Local>>);

pub struct App {
    engine: Arc<Engine>,
    notices_ready: Option<std::sync::mpsc::Receiver<()>>,
    exit: Arc<host_runtime::ExitCoordinator>,
    view: View,
    page: Page,
    tab: usize,
    /// The tab Player messages was left on, which the rail goes back to.
    messages_tab: usize,
    quick_nav: Option<quick_nav::Picker>,
    toasts: Vec<ShownToast>,
    dialog: Option<dialogs::Dialog>,
    /// The pop-up the close question took the place of, put back once that is answered.
    under_close: Option<Box<dialogs::Dialog>>,
    /// Counts the pop-ups opened, so each has boxes of its own: egui keeps a box's text for undo by its id.
    dialog_serial: u64,
    /// A menu or drop-down was open when this frame began, and takes Escape for itself.
    popup_open: bool,
    /// A text box had the keyboard in the last frame. egui takes it away before anything sees Escape.
    typing: bool,
    /// A pop-up was up as this frame began, over the wizard if that is open, so the frame's keys are the pop-up's.
    dialog_up: bool,
    /// The title bar is being dragged from behind a pop-up.
    bar_drag: bool,
    /// Whether the host reported a background thread failure this run.
    broke: usize,
    /// How far the end of the Windows session has got: see `prepare_session_end`.
    session: Arc<std::sync::atomic::AtomicU8>,
    wizard: Option<wizard::Wizard>,
    /// Held by each folder check of the setup that is still waiting for its drive, so its count says how many are.
    folder_checks: Arc<()>,
    console: console::ConsoleState,
    /// Console history and typed text of the servers not on screen, by endpoint, as profiles can share a folder.
    kept_consoles: HashMap<String, console::ConsoleState>,
    settings: game_settings::SettingsState,
    mods: mods::ModsState,
    plugins: plugins::Manager,
    players: players::PlayersState,
    history: history::HistoryState,
    logs: log_viewer::LogView,
    /// When freed memory is handed back to Windows: a moment after a page lets go of a lot, once the GPU copies are gone too.
    /// And whether to also trim the working set then, as only leaving a page should cost the refaulting.
    give_back_at: Option<(Instant, bool)>,
    backups: backups::BackupsState,
    offsite: offsite::Panel,
    remote: app_settings::RemoteState,
    web_drafts: app_settings::WebDrafts,
    schedule_gap: u32,
    /// What `view_of` made, for the settings as `hang::config_edits` counted them.
    views: std::cell::RefCell<(u64, HashMap<usize, Arc<Server>>)>,
    /// What `rail_copy` made, for the same settings.
    rail_kept: Option<(u64, Arc<RailCopy>)>,
    /// What `backup_view` made last, for which copy and which run.
    active_view: std::cell::RefCell<Option<ActiveView>>,
    /// Which question is on screen, to tell when another takes its place.
    dialog_kind: Option<std::mem::Discriminant<dialogs::Dialog>>,
    /// Servers behind positional actions when the local confirmation was first shown.
    dialog_servers: Vec<(usize, String)>,
    /// Snapshot of `(target_index, endpoint)` captured when `CopyToAll` or `CopyList` opens, so reordering
    /// or removing servers while the pop-up is open never copies into the wrong server.
    copy_targets: Option<Vec<(usize, String)>>,
    /// The endpoint of the source server when `CopyToAll` or `CopyList` opens.
    copy_source: Option<String>,
    /// The settings the page on screen draws its boxes on, and the copy they were taken from.
    editing: Option<(Arc<Server>, Server)>,
    run_at_login: Option<bool>,
    login_saving: Option<std::sync::mpsc::Receiver<()>>,
    close_confirmed: bool,
    /// Open the app again once this copy has closed.
    reopen: bool,
    /// A settings restore is waiting for that reopening, so calling the close off has to take it back.
    restore_staged: bool,
    /// A close is held until the install folder just typed has been checked, so the last save has it.
    close_after_folder: bool,
    /// Set when the app is closing to come back with administrator rights, which is asked for once the close is sure.
    elevate_after_close: bool,
    /// Set when the app is closing to open the update it just installed, which starts once the close is sure.
    update_restart: bool,
    /// The window was hidden or minimised when that close began, so the reopened app starts with `--background`
    /// even if a question about the close has shown the window since.
    update_hidden: bool,
    app_install: crate::selfupdate::Installer,
    version_picker: versions::Picker,
    /// When this copy started, until what an earlier update left has been settled.
    update_tidy: Option<std::time::Instant>,
    current_server: Option<usize>,
    name_edits: Vec<name_edits::NameEdit>,
    folder_draft: Option<overview::FolderDraft>,
    /// What the user typed in boxes that hold parsed values, so separators survive typing.
    text_drafts: HashMap<String, String>,
    home_facts: home::HomeFacts,
    notices_open: bool,
    /// Where the bell is, so the notification centre opens under it.
    bell_rect: egui::Rect,
    /// The window edge under the pointer, now the app draws its own frame.
    grip: Option<egui::ResizeDirection>,
    /// The open server, shown in the title bar after the app's name.
    title_label: String,
    live_preview: Option<(usize, Instant, Option<String>, Option<String>)>,
    override_time: (u32, u32),
    live_usual: Option<LiveUsual>,
    live_overlaps: Vec<(String, String)>,
    live_status: Option<LiveStatus>,
    card_rects: Vec<egui::Rect>,
    preview_menu: Option<f32>,
    preview_scroll: bool,
    preview_compare: bool,
    preview_breeding: bool,
    tab_rects: Vec<(usize, egui::Rect)>,
    rail_states: Vec<home::ServerStatus>,
    /// Cached key for this PC's title bar (`(server index, config_edits, epoch minute)`).
    title_cache: Option<(Option<usize>, u64, u64)>,
    window_title: String,
    window_size: Option<[f32; 2]>,
    window_maximized: bool,
    window_pos: Option<[f32; 2]>,
    /// Addresses a server can be told to use, and whether they've been looked up yet.
    ip_choices: Vec<String>,
    ip_loading: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    ip_looked: bool,
    discord_lists: Option<crate::bot::DiscordLists>,
    /// The bot token and Discord server ID those lists came from.
    discord_lists_for: (String, String),
    discord_loading: Option<std::sync::mpsc::Receiver<Result<crate::bot::DiscordLists, String>>>,
    /// The endpoint of the server whose setting pages were unlocked while it runs.
    unlocked: Option<String>,
    /// True while a locked page draws. Only the controls that change a value or file are turned off, so the
    /// page still scrolls, and its tabs, search and views still work.
    locked: bool,
    /// 0 is the narrow rail, 1 the wide one, and anything between is the slide.
    rail_open: f32,
    rail_toggle: Option<egui::Rect>,
    dragging: Option<usize>,
    /// Whether the window was on the desktop at the last look.
    shown: bool,
    /// The notification-area icon, while the window runs.
    tray: Option<crate::desktop::Tray>,
    frames: u32,
    screenshot: Option<PathBuf>,
    /// Windows draws the window on the CPU and there is no Mesa to load, so the app fetches it
    /// and the home page says how that is going.
    mesa_tip: bool,
    /// The Mesa fetch state last told on every page, so each change is said once.
    mesa_reported: crate::mesa::Fetch,
    /// Which Hub the pages show: this PC's, or a remote host's.
    hosts: hosts::Hosts,
    /// Set when these screens show a Hub this window doesn't run, whose copy `engine` then holds.
    client: Option<client::ClientLink>,
    /// The warning minutes last chosen for a stop or restart on a host.
    client_minutes: u32,
}

/// Each server's name and label by its place in the settings, the order they're shown in, and whether that is locked.
struct RailCopy {
    names: Vec<String>,
    labels: Vec<String>,
    order: Vec<usize>,
    locked: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        screenshot: Option<PathBuf>,
        page: Option<String>,
        crashed: bool,
        host: Option<String>,
    ) -> Self {
        // What draws the window comes from the platform (desktop.rs).
        let drawn = crate::desktop::drawn(cc);
        theme::set_software(drawn.software);
        if let Some(setup) = drawn.setup {
            crate::engine::write_app_log("app", &format!("Software drawing setup: {setup}."));
            redraw::set_setup(setup);
        }
        crate::hang::watch_window();
        let screenshot_run = screenshot.is_some();
        let mut app = Self::with_context(&cc.egui_ctx, screenshot, page);
        // A screenshot run asks for its own frames.
        if !screenshot_run {
            app.engine.offsite.start();
            redraw::watch(app.engine.clone(), cc.egui_ctx.clone());
            theme::pickers_belong_to(cc);
            crate::desktop::watch_breaks(&app.engine, cc);
            app.watch_session_end(&cc.egui_ctx);
            app.hosts = hosts::Hosts::start(host.as_deref(), &cc.egui_ctx);
            if crate::remote_host::this_pc().is_some() {
                app.engine.config().hide_public_ip = app.hosts.hide_public_ip();
            }
            app.tray = crate::desktop::tray(cc);
        }
        if crashed {
            app.engine.fail(
                None,
                "Ark Server Hub's window stopped working, so it opened again by itself. The details are in the app log, hub.log.",
            );
        }
        // A picture run looks the same on every PC.
        app.mesa_tip = !screenshot_run && wants_mesa_tip(drawn.cpu_adapter, crate::desktop::mesa_present(), &crate::mesa::state());
        // Windows is drawing this window on the CPU and there is no Mesa to do it faster, so it is fetched.
        if app.mesa_tip {
            crate::mesa::fetch_in_background(redraw::wake);
        }
        if let Some(adapter) = drawn.adapter.filter(|_| app.screenshot.is_none()) {
            let remembered = std::mem::replace(&mut app.engine.config().directx, true);
            if !remembered {
                app.engine.save_soon();
            }
            if theme::software() {
                crate::engine::write_app_log(
                    "app",
                    &format!(
                        "Windows draws the window in software ({}), so it redraws only when something on it changes and doesn't animate.",
                        adapter
                    ),
                );
            }
        }
        // The app's own Mesa only draws where DirectX was about to, so the next start goes straight there too.
        if drawn.mesa_for_directx && !screenshot_run && !std::mem::replace(&mut app.engine.config().directx, true) {
            app.engine.save_soon();
        }
        app.open_last_server();
        app
    }

    /// Has what an ordinary close keeps kept when Windows shuts down, restarts or signs out, which ends the
    /// app without closing its window.
    fn watch_session_end(&self, ctx: &egui::Context) {
        let closer = self.engine.clone();
        // Windows may end the servers before this process, in an order it doesn't document. The supervisor asks
        // whether the session is ending, so none of them is taken for a crash meanwhile.
        let leave = move || {
            host_runtime::finish_shutdown(&closer);
            std::process::exit(0);
        };
        if crate::session_end::watch(self.session_steps(ctx, leave), crate::session_end::HOLD).is_none() {
            crate::engine::write_app_log(
                "app",
                "Windows' shutdown message couldn't be listened for, so a shutdown won't save first.",
            );
        }
    }

    /// `leave` ends the app.
    fn session_steps(&self, ctx: &egui::Context, leave: impl Fn() + Send + 'static) -> crate::session_end::Steps {
        use std::sync::atomic::Ordering::SeqCst;
        let (saver, wake, asked, called_off) = (self.engine.clone(), ctx.clone(), self.session.clone(), self.session.clone());
        let told = self.session.clone();
        let ending = self.engine.clone();
        crate::session_end::Steps {
            asked: Box::new(move || told.store(1, SeqCst)),
            prepare: Arc::new(move || host_runtime::prepare_session_end(&saver, &asked, || wake.request_repaint())),
            cancelled: Box::new(move || {
                called_off.store(0, SeqCst);
                crate::engine::write_app_log("app", "The shutdown or sign-out was called off, so the app carries on.");
            }),
            refused: Box::new(|| {
                crate::engine::write_app_log("app", "A setup program or an update asked Windows to close the app. It stays open, as nothing else looks after the servers. Close it by hand if that program needs it.")
            }),
            // Not the engine's own answer, which gives up after a while: a restart after that is still one.
            shutting_down: Box::new(move || ending.windows_says_ending()),
            end: Box::new(move |finished| {
                let how = if finished {
                    "everything was saved first"
                } else {
                    "not every save was seen to finish in time"
                };
                crate::engine::write_app_log("app", &format!("Ark Server Hub closed as Windows ended the session; {how}."));
                leave();
            }),
        }
    }

    /// Tells winit that the window is back on the desktop, as another copy that shows a hidden one goes past it. Until it
    /// knows, it hides the window again at the next change to it (kept on top, maximized) and "Run in the background" does nothing.
    fn note_shown(&mut self, ctx: &egui::Context, shown: bool) {
        if !std::mem::replace(&mut self.shown, shown) && shown {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
    }

    /// Keeps the restart banner visible after the host reports a broken worker.
    fn report_background_panics(&mut self) {
        self.broke = usize::from(crate::engine::lock(&self.engine.notices).background_broken);
    }

    /// Says on any page, once, what came of fetching Mesa, as the app often reopens on a server page and the dashboard banner goes unseen.
    fn report_mesa(&mut self) {
        if !self.mesa_tip || self.screenshot.is_some() {
            return;
        }
        let fetch = crate::mesa::state();
        if fetch == self.mesa_reported {
            return;
        }
        let hidden = matches!(fetch, crate::mesa::Fetch::Failed(_)) && self.engine.config().mesa_tip_hidden;
        if let Some((tone, text)) = mesa_notice(&fetch, hidden) {
            self.engine.notify_unlogged(None, tone, &text);
            self.engine.toast_only_with(tone, text);
        }
        self.mesa_reported = fetch;
    }

    /// Comes back to the server that was open when the app last closed.
    fn open_last_server(&mut self) {
        if self.screenshot.is_some() || self.wizard.is_some() {
            return;
        }
        let index = {
            let config = self.engine.config();
            let last = &config.last_server;
            // By its permanent id, as profiles can share a folder. Older settings hold the folder.
            config
                .servers
                .iter()
                .position(|s| !last.is_empty() && s.endpoint == *last)
                .or_else(|| config.servers.iter().position(|s| !s.folder.is_empty() && s.folder == *last))
        };
        if let Some(index) = index {
            self.switch_server(index);
        }
    }

    /// Remembers the window's normal size, which a maximized or minimized window doesn't show.
    fn note_window(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        // Points times this is screen pixels, on whichever screen the window is on.
        let pixels = ctx.pixels_per_point();
        ctx.input(|input| {
            let viewport = input.viewport();
            if viewport.minimized == Some(true) {
                return;
            }
            self.window_maximized = viewport.maximized == Some(true);
            if let Some(inner) = viewport.inner_rect.filter(|_| !self.window_maximized) {
                self.window_size = Some([inner.width() * zoom, inner.height() * zoom]);
            }
            if let Some(outer) = viewport
                .outer_rect
                .filter(|_| !self.window_maximized && crate::desktop::window_system().places())
            {
                self.window_pos = Some([outer.min.x * pixels, outer.min.y * pixels]);
            }
        });
    }

    fn with_context(ctx: &egui::Context, screenshot: Option<PathBuf>, page: Option<String>) -> Self {
        // The Linux desktop is only ever a client: of the Hub service on this PC, or of a saved remote host
        // (`hosts.rs`). It reads no Hub settings, takes no Hub lock and runs no host, so its own engine is empty.
        if screenshot.is_none() && crate::remote_host::this_pc().is_some() {
            theme::apply(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
            return Self::from_host(host_runtime::mirror(Config::default()), None, None, false);
        }
        // A screenshot run reads the settings without consuming a staged restore or saving anything.
        let config = if screenshot.is_some() {
            Config::load_preview()
        } else {
            Config::load()
        };
        Self::with_config(ctx, config, screenshot, page)
    }

    /// As `with_context`, with the settings already in hand. Tests pass their own, so a settings file
    /// another test saved meanwhile can't change what they see.
    fn with_config(ctx: &egui::Context, mut config: Config, screenshot: Option<PathBuf>, page: Option<String>) -> Self {
        theme::apply(ctx);
        // Windows draws the title bar, so it has to be told to match.
        ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark));
        ctx.set_zoom_factor(config.ui_scale.clamp(0.75, 2.0));
        let previewing = screenshot.is_some();
        if previewing && config.servers.is_empty() {
            config.servers.push(Server {
                name: "The Island PvE".into(),
                endpoint: crate::config::new_id(),
                ..Server::default()
            });
            config.servers.push(Server {
                name: "Ragnarok Cluster".into(),
                endpoint: crate::config::new_id(),
                map: "Ragnarok_WP".into(),
                port: 7779,
                rcon_port: 27021,
                ..Server::default()
            });
        }
        let empty = config.servers.is_empty();
        let mode = if previewing {
            host_runtime::Mode::Preview
        } else {
            host_runtime::Mode::Embedded
        };
        let mut app = Self::from_host(host_runtime::build(config, mode), screenshot, page, empty);
        // What an update left is settled once this copy is really up (`tidy_after_update`).
        app.update_tidy = (!previewing).then(std::time::Instant::now);
        app
    }

    /// The screens over a host already made: this PC's own, or a copy of another's. `empty` says the settings
    /// had no server, which offers the setup wizard.
    fn from_host(host: host_runtime::Host, screenshot: Option<PathBuf>, page: Option<String>, empty: bool) -> Self {
        let previewing = screenshot.is_some();
        let host_runtime::Host {
            engine,
            report,
            notices_ready,
            exit,
        } = host;
        let host_runtime::StartupReport {
            load_problem,
            recovery,
            lost_secrets,
        } = report;
        let first_run = empty && load_problem.is_none() && recovery.is_none();
        // The notice below is easily missed when the app opens by itself at sign-in.
        if let Some(problem) = load_problem.as_ref().filter(|_| lost_secrets && !previewing) {
            engine.fail(None, problem);
        }
        let notice = recovery
            .map(dialogs::Dialog::recovery)
            .or(load_problem.map(dialogs::Dialog::Notice));
        let mut app = Self {
            wizard: first_run.then(wizard::Wizard::default),
            folder_checks: Arc::default(),
            engine,
            notices_ready,
            exit,
            view: View::Home,
            page: Page::Overview,
            tab: 0,
            toasts: Vec::new(),
            dialog: notice,
            under_close: None,
            dialog_serial: 0,
            popup_open: false,
            messages_tab: 0,
            quick_nav: None,
            typing: false,
            dialog_up: false,
            bar_drag: false,
            broke: 0,
            session: Arc::default(),
            console: Default::default(),
            kept_consoles: HashMap::new(),
            settings: Default::default(),
            mods: Default::default(),
            plugins: Default::default(),
            players: Default::default(),
            history: Default::default(),
            logs: Default::default(),
            give_back_at: None,
            backups: Default::default(),
            offsite: Default::default(),
            remote: Default::default(),
            web_drafts: Default::default(),
            schedule_gap: 30,
            views: Default::default(),
            rail_kept: None,
            active_view: Default::default(),
            dialog_kind: None,
            dialog_servers: Vec::new(),
            copy_targets: None,
            copy_source: None,
            editing: None,
            run_at_login: None,
            login_saving: None,
            close_confirmed: false,
            reopen: false,
            restore_staged: false,
            close_after_folder: false,
            elevate_after_close: false,
            update_restart: false,
            update_hidden: false,
            app_install: Default::default(),
            version_picker: Default::default(),
            update_tidy: None,
            current_server: None,
            name_edits: Vec::new(),
            folder_draft: None,
            text_drafts: HashMap::new(),
            home_facts: home::HomeFacts::default(),
            notices_open: false,
            bell_rect: egui::Rect::NOTHING,
            grip: None,
            title_label: String::new(),
            live_preview: None,
            override_time: (1, 0),
            live_usual: None,
            live_overlaps: Vec::new(),
            live_status: None,
            card_rects: Vec::new(),
            preview_menu: None,
            preview_scroll: false,
            preview_compare: false,
            preview_breeding: false,
            tab_rects: Vec::new(),
            rail_states: Vec::new(),
            title_cache: None,
            window_title: APP_TITLE.to_string(),
            window_size: None,
            window_maximized: false,
            window_pos: None,
            ip_choices: Vec::new(),
            ip_loading: None,
            ip_looked: false,
            discord_lists: None,
            discord_lists_for: Default::default(),
            discord_loading: None,
            unlocked: None,
            locked: false,
            rail_open: 0.0,
            rail_toggle: None,
            dragging: None,
            shown: false,
            tray: None,
            frames: 0,
            screenshot,
            mesa_tip: false,
            mesa_reported: crate::mesa::Fetch::Idle,
            hosts: hosts::Hosts::this_pc(),
            client: None,
            client_minutes: 5,
        };
        // Some pages fill in sample data, which only a picture run may do. A normal run saves its settings on exit.
        if let Some(name) = page.filter(|_| previewing) {
            app.preview(&name);
        }
        app
    }

    /// Opens a named page for `--page`, used to check how each screen looks.
    fn preview(&mut self, name: &str) {
        let (target, tab) = name.split_once(':').map_or((name, 0), |(n, t)| (n, t.parse().unwrap_or(0)));
        match target {
            "remote-queue" | "remote-schedule" | "remote-nas" | "remote-browser" | "remote-detail" | "remote-download" | "remote-error"
            | "remote-verified"
                if self.screenshot.is_some() =>
            {
                self.open_server(0);
                self.open_page(Page::Backups);
                self.tab = 4;
                self.offsite.preview(target);
            }
            "go-to" | "find-task" => {
                self.open_server(0);
                self.quick_nav = Some(quick_nav::Picker::with_query(if target == "find-task" { "player" } else { "" }));
            }
            "hosts" => self.hosts.open_window(),
            "empty-home" => {
                self.view = View::Home;
                self.engine.config().servers.clear();
                self.engine.live().clear();
            }
            "home" => self.view = View::Home,
            "notifications" => {
                use crate::notices::Tone;
                self.view = View::Home;
                self.notices_open = true;
                let servers = self.engine.config().servers.clone();
                // A preview's made-up notices stay out of the app's log.
                self.engine.notify_unlogged(
                    None,
                    Tone::Bad,
                    "Could not reach Steam to check for updates. Check your internet connection.",
                );
                self.engine.notify_unlogged(servers.get(1), Tone::Info, "Stopped");
                crate::engine::lock(&self.engine.notices).mark_all_read();
                self.engine
                    .notify_unlogged(servers.get(1), Tone::Good, "Updated to the latest version");
                self.engine.notify_unlogged(servers.first(), Tone::Bad, "Isn't responding");
                *crate::engine::lock(&self.engine.missing_certs) = vec!["Amazon RSA 2048 M02".into()];
                *crate::engine::lock(&self.engine.app_update) = Some(crate::appupdate::Release {
                    version: "0.2.0".into(),
                    page: String::new(),
                    notes: None,
                    package: None,
                });
            }
            "app" => {
                self.view = View::AppSettings;
                self.tab = tab;
            }
            "cli" | "cli-end" => {
                self.preview_cli();
                self.open_cli_tab();
                self.preview_scroll = target == "cli-end";
            }
            "cli-overview" => {
                self.preview_cli();
                self.open_server(0);
            }
            "wizard" => self.wizard = Some(wizard::Wizard::default()),
            "mod-updates" => self.preview_mod_updates(),
            "mod-browse" => self.preview_mod_browse(),
            "compare" | "breeding" => {
                self.open_server(0);
                self.open_page(Page::GameSettings);
                self.preview_compare = target == "compare";
                self.preview_breeding = target == "breeding";
            }
            target @ ("dragontopia" | "lostcolony" | "extinction" | "genesis" | "tides" | "bobs" | "valguero" | "astraeos"
            | "shared_dlc") => {
                self.open_server(0);
                self.open_page(Page::GameSettings);
                self.settings.group = crate::catalog::GROUPS.iter().position(|(id, _)| *id == target).unwrap();
            }
            "ini" => {
                self.open_server(0);
                self.open_page(Page::GameSettings);
                self.tab = 1;
                self.settings.screenshot_ini();
            }
            "plugins" | "plugin-settings" | "plugin-updates" => {
                self.open_server(0);
                self.open_page(Page::ServerApi);
                self.plugins.preview_installed = true;
                self.plugins.sample_settings = target == "plugin-settings";
            }
            "stop" => self.dialog = Some(dialogs::Dialog::stop(Some(0), false)),
            "find-player" => {
                let when = chrono::Local::now();
                let item = |who: &str, file: &str| crate::backup::Found {
                    backup: "TheIsland_WP.zip".into(),
                    when,
                    file: file.into(),
                    size: 48_211,
                    who: who.into(),
                };
                let found = vec![
                    item("Player: Rex the very long named survivor of the island", "a.arkprofile"),
                    item("Tribe: 1234567890", "b.arktribe"),
                    item("Uploads: Rex", "a.arktributetribe"),
                ];
                let endpoint = self.engine.server(0).map_or_else(String::new, |server| server.endpoint);
                self.dialog = Some(dialogs::Dialog::FindPlayer {
                    index: 0,
                    endpoint,
                    term: "Rex".into(),
                    search_now: false,
                    found: Some(crate::backup::Search {
                        found,
                        unreadable: 1,
                        cut_short: true,
                        ..Default::default()
                    }),
                    problem: None,
                    pending: None,
                });
            }
            // `restore:3` opens it on one player.
            "restore" => {
                let files = [
                    "SaveGames/x",
                    "TheIsland_WP.ark",
                    "Game.ini",
                    "GameUserSettings.ini",
                    "clusters/a",
                    "1234.arkprofile",
                    "5678.arkprofile",
                    "99.arktribe",
                    "1234.arktributetribe",
                ];
                let files = files.iter().map(|f| (*f).to_string()).collect();
                let endpoint = self.engine.server(0).map_or_else(String::new, |server| server.endpoint);
                self.dialog = Some(dialogs::Dialog::Restore {
                    index: 0,
                    endpoint: endpoint.clone(),
                    path: "TheIsland_WP_11.11.2026_12.07.46.zip".into(),
                    preview: Ok(dialogs::RestorePreview {
                        files,
                        owner: Some(endpoint),
                        ..Default::default()
                    }),
                    pick: tab,
                    one: String::new(),
                    search: String::new(),
                    loading: None,
                    allow_other: false,
                });
            }
            "settings-history" => {
                let when = chrono::Local::now().naive_local();
                let items = (0..3)
                    .map(|i| crate::config::SavedSettings {
                        path: "config.json".into(),
                        when: when - chrono::TimeDelta::hours(i),
                        servers: 2,
                        size: 84_000,
                    })
                    .collect();
                self.dialog = Some(dialogs::Dialog::SettingsHistory {
                    items,
                    picked: Some(1),
                    pending: None,
                });
            }
            "recovery" => {
                let when = chrono::Local::now().naive_local();
                let items = (0..3)
                    .map(|i| crate::config::SavedSettings {
                        path: "config.json".into(),
                        when: when - chrono::TimeDelta::hours(i),
                        servers: 2,
                        size: 84_000,
                    })
                    .collect();
                let problem =
                    "Your settings file couldn't be opened. Another program may be using it, or Windows may be blocking it.".to_string();
                self.dialog = Some(dialogs::Dialog::Recovery {
                    problem,
                    note: None,
                    items,
                    picked: Some(0),
                    pending: None,
                    asking: None,
                    cleaning: None,
                });
            }
            "app-end" => {
                self.view = View::AppSettings;
                self.preview_scroll = true;
            }
            "overview-end" => {
                self.view = View::Server(0);
                self.preview_scroll = true;
            }
            "stats-running" => self.preview_stats(),
            "toast" => {
                self.engine.toast("Moved to game port 7779 and console port 27021");
                self.engine
                    .toast("Could not reach the server, so nothing was changed. Check the address and the admin password, then try again.");
            }
            "running" | "counting" => {
                self.view = View::Server(0);
                let mut live = self.engine.live();
                live[0].state = if target == "running" { State::Running } else { State::Stopping };
                live[0].countdown = (target == "counting").then_some(754);
            }
            "lobby" | "lobby-home" => {
                use crate::eos::{Listing, Presence};
                self.view = if target == "lobby" { View::Server(0) } else { View::Home };
                let mut live = self.engine.live();
                live[0].state = State::Running;
                live[0].listing_checked = Some(std::time::Instant::now());
                live[0].listing = Some(match tab {
                    1 => Listing {
                        presence: Presence::Missing,
                        others: vec![("198.51.100.7".into(), 7777)],
                        map: None,
                    },
                    2 => Listing {
                        presence: Presence::Unknown("Epic refused these details".into()),
                        others: Vec::new(),
                        map: None,
                    },
                    _ => Listing {
                        presence: Presence::Listed,
                        others: Vec::new(),
                        map: None,
                    },
                });
            }
            "menu" => {
                self.view = View::Home;
                self.preview_menu = Some(tab as f32);
            }
            "installing" => {
                self.view = View::Server(0);
                let mut job = crate::engine::Job::new("Downloading");
                (job.percent, job.done, job.total, job.bytes_per_second) = (Some(42.5), 5_196_000_000, 12_227_543_642, 31_000_000.0);
                let mut live = self.engine.live();
                live[0].state = State::Installing;
                live[0].job = Some(job);
            }
            _ => {
                // Names of pages that have moved. "recovery" stays with the settings repair dialog above.
                let moved = match (target, tab) {
                    ("schedule" | "restarts-events", _) => Some((Page::Schedule, tab)),
                    ("updates", 1) => {
                        self.mods.show_updates();
                        Some((Page::Mods, 0))
                    }
                    ("updates" | "server-recovery", _) => Some((Page::Updates, 0)),
                    ("player-warnings", _) => Some((Page::Messages, 0)),
                    ("messages", _) => Some((Page::Messages, 1)),
                    _ => None,
                };
                let named = || {
                    let mut pages = NAV.iter().flat_map(|(_, pages)| pages.iter());
                    pages
                        .find(|(_, label, _)| label.to_lowercase().replace(' ', "-") == target)
                        .map(|(page, ..)| (*page, tab))
                };
                if let Some((page, tab)) = moved.or_else(named) {
                    self.view = View::Server(0);
                    self.page = page;
                    self.tab = tab;
                }
            }
        }
    }

    /// Large text in a small window would leave no room for the page, so the size eases off.
    fn fit_text_size(&self, ctx: &egui::Context) {
        let wanted = self.engine.config().ui_scale.clamp(0.75, 2.0);
        let zoom = ctx.zoom_factor();
        let window = ctx.content_rect().size() * zoom;
        let fitted = wanted.min(window.x / SMALLEST_PAGE.x).min(window.y / SMALLEST_PAGE.y).max(0.75);
        if (fitted - zoom).abs() > 0.01 {
            ctx.set_zoom_factor(fitted);
        }
    }

    /// Closing the app ends schedules, crash recovery, the bot and any install, so it asks first.
    fn confirm_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.screenshot.is_some() {
            return;
        }
        // Unsaved edits or unanswered commands on a remote host are asked about first. A restart for an update that
        // waited on either is off; the bell offers it again.
        if !self.close_confirmed && self.hosts.hold_close(ctx) {
            self.update_restart = false;
            return;
        }
        if self.removal_preparing() && !self.close_confirmed {
            // Keep the cancelable removal question on screen instead of replacing it with Close.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            crate::desktop::bring_forward(ctx);
            self.update_restart = false;
            return;
        }
        if self.hold_close_for_folder(ctx) {
            return;
        }
        // Which restart follows is settled first, so a restart as administrator the person asked for, which goes
        // ahead of the update's, still asks the usual question. Only one copy may follow this one.
        if self.update_restart && self.elevate_after_close {
            self.update_restart = false;
            self.engine.toast_only(title_bar::ELEVATION_FIRST);
        }
        // A stopped server's backup runs on a detached worker, so it counts too. A close for the updater leaves
        // running servers as they are, as the reopened app reconnects to them.
        let active = self.settings_would_be_lost()
            || self.plugins.unsaved()
            || self.engine.queued() > 0
            || self
                .engine
                .live()
                .iter()
                .any(|l| l.state != State::Stopped && !(self.update_restart && l.state == State::Running))
            || self.file_work_running()
            || self.update_lost_on_close().is_some();
        if active && !self.close_confirmed {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // Brought back up, so the question can be seen.
            crate::desktop::bring_forward(ctx);
            // Asked again, so a wait for backups or for servers to stop that an earlier answer armed is off. Every
            // choice here arms what it wants, and "Run in the background" must not leave a close pending.
            self.stop_waiting_to_close(ctx);
            self.ask_to_close();
            return;
        }
        // The updater starts only once the closing is settled, and reopens the app itself, in place of a plain
        // reopening. If it can't start, nothing has changed and the app stays open.
        if std::mem::take(&mut self.update_restart) {
            self.reopen = false;
            let hidden = std::mem::take(&mut self.update_hidden) || title_bar::hidden_now(ctx);
            let reverting = crate::appupdate::newer(env!("CARGO_PKG_VERSION"), &self.app_install.progress().version);
            if let Err(error) = title_bar::check_revert_data(&self.engine, reverting).and_then(|_| self.app_install.restart(hidden)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_confirmed = false;
                // The app stays open, so a settings restore staged for the reopening is called off too.
                self.cancel_restart();
                self.engine.toast_only(error);
            }
        }
        // The closing is settled, so the copy with administrator rights can open now. It waits for this one to end,
        // as it would otherwise find the single copy lock taken and quit. Asked any earlier, a question about the
        // close could still leave this copy open beside it.
        if std::mem::take(&mut self.elevate_after_close) && !crate::process::relaunch_elevated(false, false) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_confirmed = false;
            self.engine.toast("Could not restart as administrator");
        }
    }

    /// Puts the close question up. A pop-up already open comes back once it is answered, with what was typed in it.
    fn ask_to_close(&mut self) {
        match self.dialog.replace(dialogs::Dialog::ConfirmClose) {
            // Asked again while it is up: what it covers is still the same.
            Some(dialogs::Dialog::ConfirmClose) => {}
            // Nothing left over from an earlier question comes back after this one.
            open => self.under_close = open.map(Box::new),
        }
    }

    /// Whether Escape was pressed and no open menu or drop-down took it.
    fn escape(&self, ctx: &egui::Context) -> bool {
        !self.popup_open && ctx.input(|i| i.key_pressed(egui::Key::Escape))
    }

    /// A typed install folder is checked on a worker. Closing now would save the old one, so the close waits for the
    /// check, and carries on once it lands, or stays open if the folder was refused and the toast says why.
    fn hold_close_for_folder(&mut self, ctx: &egui::Context) -> bool {
        if !self.close_after_folder {
            // Earlier refusals were seen when they happened; only what is refused from here on holds the close.
            self.engine.take_folder_failures();
        }
        self.finish_folder_draft(None);
        self.settle_folder_close(ctx)
    }

    /// What `hold_close_for_folder` decides once the typed folder has been handed to its worker.
    fn settle_folder_close(&mut self, ctx: &egui::Context) -> bool {
        if !self.engine.folder_changes_pending() {
            // A worker records its refusal before it stops being counted, so with none pending every refusal made
            // since the drain above is there to be seen. One that finished in between must not let the close through.
            if self.engine.take_folder_failures().is_empty() {
                return false;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            // So the toast that says why can be seen, the window hidden or not.
            crate::desktop::bring_forward(ctx);
            // The next close asks again, and a removal isn't refused as if this one still went on.
            self.close_confirmed = false;
            self.cancel_restart();
            return true;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        self.close_after_folder = true;
        ctx.request_repaint_after(no_faster(Duration::from_millis(100)));
        true
    }

    /// Carries on with a close that waited for the install folder check.
    fn close_when_folder_checked(&mut self, ctx: &egui::Context) {
        if !self.close_after_folder {
            return;
        }
        if self.engine.folder_changes_pending() {
            ctx.request_repaint_after(no_faster(Duration::from_millis(100)));
            return;
        }
        self.close_after_folder = false;
        // A refusal was toasted by the worker that found it; the app stays open so it isn't lost with the close.
        if self.engine.take_folder_failures().is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            crate::desktop::bring_forward(ctx);
            // The close is off, so a restart or settings restore that hung on it is too.
            self.close_confirmed = false;
            self.cancel_restart();
        }
    }

    /// The close that a restart hung on was called off, so the reopening and any settings restore staged for it are too.
    /// Otherwise a later ordinary exit would reopen the app and apply the restore.
    fn cancel_restart(&mut self) {
        self.elevate_after_close = false;
        self.reopen = false;
        // The update stays installed, and the bell offers the restart again.
        (self.update_restart, self.update_hidden) = (false, false);
        // Only forgotten once the restore is really off, so a failure is tried again by the next cancel.
        if self.restore_staged {
            match crate::config::Config::unstage_restore() {
                Ok(true) => {
                    self.restore_staged = false;
                    self.engine.toast_only_with(crate::notices::Tone::Info, "The restart was called off, so your earlier settings weren't brought back");
                }
                Ok(false) => {
                    self.restore_staged = false;
                    self.engine.toast_only_with(crate::notices::Tone::Info, "The restart was called off. The earlier settings file is in use, so it will be dropped without being applied when the app next starts");
                }
                Err(error) => self.engine.toast_error(format!("The restart was called off, but the earlier settings you chose are still waiting and would come back at the next start: {error}")),
            }
        }
    }

    fn open_page(&mut self, page: Page) {
        self.page = page;
        self.tab = 0;
        if page == Page::Mods {
            self.mods.measure_again();
        }
    }

    /// Returns whether that server is now showing. Unsaved edits may need an answer first.
    fn open_server(&mut self, index: usize) -> bool {
        self.open_server_at(index, None)
    }

    fn open_server_at(&mut self, index: usize, destination: Option<(Page, usize)>) -> bool {
        if self.current_server == Some(index) {
            // App settings has its own tabs, and their number means nothing on a server page, also by way of the dashboard.
            if self.view != View::Server(index) {
                self.tab = 0;
            }
            self.view = View::Server(index);
            self.select_destination(destination);
            return true;
        }
        // Edits for the server being opened stay with it, as after removing a server before it.
        let own = self.settings.loaded_for == Some(index);
        if self.settings.drafts_unsaved() && !own {
            if let Some(endpoint) = self.endpoint_of(index) {
                self.dialog = Some(dialogs::Dialog::UnsavedRaw { endpoint, destination });
            }
            return false;
        }
        // Edits the drive wouldn't take stay on this page, as leaving it would throw them away.
        if !self.flush_settings() && self.settings.unsaved() {
            self.engine
                .toast("Your settings changes couldn't be saved yet, so this page stays open");
            return false;
        }
        self.switch_server(index);
        self.select_destination(destination);
        true
    }

    fn select_destination(&mut self, destination: Option<(Page, usize)>) {
        let Some((page, tab)) = destination else { return };
        if self.page != page {
            self.open_page(page);
        }
        if page == Page::Players && self.tab != tab {
            self.players.clear_add_id();
        }
        self.tab = tab;
    }

    fn discard_and_switch(&mut self, endpoint: &str, destination: Option<(Page, usize)>) {
        // The list can change while the question is open. Only discard for the chosen server.
        let next = self
            .engine
            .config()
            .servers
            .iter()
            .enumerate()
            .position(|(i, s)| s.local_name(i) == endpoint);
        let Some(index) = next else {
            self.engine
                .toast("The selected server is no longer available. Your unsaved edits were kept.");
            return;
        };
        self.settings.discard_drafts();
        self.switch_server(index);
        self.select_destination(destination);
    }

    /// Saves pending edits and clears everything that belonged to the last server.
    fn switch_server(&mut self, index: usize) {
        self.flush_settings();
        self.view = View::Server(index);
        self.current_server = Some(index);
        self.tab = 0;
        if self.settings.loaded_for != Some(index) {
            self.settings.reload();
        }
        self.players.reload();
        if let Some(link) = self.client.as_mut() {
            link.consumed.clear();
        }
        self.backups.reload();
        // By endpoint, not folder: profiles that share an install folder each keep their own drafts.
        let endpoint = self.endpoint_of(index).unwrap_or_default();
        self.console.switch_to(endpoint, &mut self.kept_consoles);
        // Removed servers' consoles would stay for the whole session.
        let config = self.engine.config();
        self.kept_consoles
            .retain(|endpoint, _| config.servers.iter().enumerate().any(|(i, s)| s.local_name(i) == *endpoint));
        drop(config);
        self.mods.new_server();
        // Kept by index, which a removed server hands to the next one.
        (self.live_preview, self.live_usual, self.live_status) = (None, None, None);
        // The warning for another server's profiles would show here until this one's pass came back.
        self.live_overlaps.clear();
    }

    /// Hands freed memory back to Windows in a moment; more freeing first waits it out, so it's done once.
    /// `trim` (leaving a page) also empties the working set then, so Task Manager shows the drop.
    fn give_back_later(&mut self, trim: bool) {
        let trim = trim || self.give_back_at.is_some_and(|(_, t)| t);
        self.give_back_at = Some((Instant::now() + GIVE_BACK_AFTER, trim));
    }

    /// Hands freed memory back once it's due, on any page, so Task Manager shows it drop.
    fn give_back(&mut self, ctx: &egui::Context) {
        let Some((at, trim)) = self.give_back_at else { return };
        let now = Instant::now();
        if now < at {
            ctx.request_repaint_after(at - now);
            return;
        }
        self.give_back_at = None;
        crate::process::give_back_memory(trim);
    }

    /// Marks settings as changed. They save shortly after typing stops, not on every key.
    fn touched(&mut self) {
        self.engine.touched(Instant::now());
        // On a host's screens the change becomes a draft for that host; nothing here saves it.
        self.note_client_edits();
    }

    // A host's shared settings may have arrived since this frame began. A server-only
    // edit must never turn the old local copy of those settings into app-wide drafts.
    fn profile_touched(&mut self) {
        self.engine.touched(Instant::now());
        self.note_client_profile_edits();
    }

    // App-only changes must not compare or stage any of the host's server profiles.
    fn app_touched(&mut self) {
        self.engine.touched(Instant::now());
        self.note_client_app_edits();
    }

    /// A shared copy of a server's settings, made again only once the settings may have changed, so pages draw
    /// from it without copying the server on every frame and without holding the settings meanwhile.
    fn view_of(&self, index: usize) -> Option<Arc<Server>> {
        self.view_at_generation(index, crate::hang::config_edits())
    }

    fn view_at_generation(&self, index: usize, edits: u64) -> Option<Arc<Server>> {
        let mut views = self.views.borrow_mut();
        if views.0 != edits {
            *views = (edits, Default::default());
        }
        if let Some(view) = views.1.get(&index) {
            return Some(view.clone());
        }
        let view = Arc::new(self.engine.server(index)?);
        views.1.insert(index, view.clone());
        Some(view)
    }

    /// The settings whose files the server at `index` uses now, as `Engine::backup_profile`, copied once for each run.
    fn backup_view(&self, index: usize, view: &Arc<Server>) -> Result<Arc<Server>, String> {
        let Some(run) = self.engine.backup_run(index) else {
            return Ok(view.clone());
        };
        if let Some((base, at, active)) = self.active_view.borrow().as_ref() {
            if Arc::ptr_eq(base, view) && *at == run {
                return Ok(active.clone());
            }
        }
        let active = Arc::new(self.engine.backup_profile(index, &view.endpoint)?);
        *self.active_view.borrow_mut() = Some((view.clone(), run, active.clone()));
        Ok(active)
    }

    /// A server's settings for a page to draw its boxes on, with the copy they were taken from. Nothing is held
    /// while the page is laid out; `keep_edits` writes back what was changed.
    fn edit_copy(&mut self, index: usize) -> Option<(Arc<Server>, Server)> {
        let view = self.view_of(index)?;
        match self.editing.take() {
            Some((base, server)) if Arc::ptr_eq(&base, &view) => Some((base, server)),
            _ => Some((view.clone(), (*view).clone())),
        }
    }

    /// Ends a page's edits: with `changed`, `put` writes them to the stored server, as `put_back!` does.
    fn keep_edits(
        &mut self,
        index: usize,
        base: Arc<Server>,
        server: Server,
        changed: bool,
        put: impl FnOnce(&Server, &Server, &mut Server),
    ) {
        if !changed {
            self.editing = Some((base, server));
            return;
        }
        // By its permanent name, as the list can move while the page is drawn.
        if let Some(stored) = self.engine.config().servers.get_mut(index).filter(|s| s.endpoint == base.endpoint) {
            put(&base, &server, stored);
        } else {
            return;
        }
        self.profile_touched();
    }

    /// Edits one server under the config lock. The closure must not touch the engine's config.
    /// A locked page changes nothing, whatever control asked.
    fn edit(&mut self, index: usize, change: impl FnOnce(&mut Server) -> bool) {
        if self.locked {
            return;
        }
        let mut unlock = None;
        let changed = self.engine.config().servers.get_mut(index).is_some_and(|server| {
            let was_locked = server.lock_ini;
            let changed = change(server);
            if was_locked && !server.lock_ini {
                unlock = Some(server.ini_dir());
            }
            changed
        });
        // Turning the lock off frees the files at once, even while the server runs.
        if !self.on_client() {
            if let Some(dir) = unlock {
                crate::ini::set_locked(&dir, false);
            }
        }
        if changed {
            self.profile_touched();
        }
    }

    /// Opens the page a check or notice points at. False when `fix` is something to do instead.
    fn open_place(&mut self, fix: &checks::Fix) -> bool {
        use checks::Fix;
        let destination = match fix {
            // A host keeps its log files to itself, so its live output is the nearest.
            Fix::OpenLog(..) => (Page::Console, if self.on_client() { 0 } else { 2 }),
            Fix::OpenBackups(_) => (Page::Backups, 0),
            Fix::OpenBackupOptions(_) => (Page::Backups, 3),
            Fix::OpenMods(_) => (Page::Mods, 0),
            Fix::OpenWaiting(_) => (Page::GameSettings, 0),
            Fix::OpenAlerts(_) => (Page::Alerts, 0),
            Fix::OpenRemoteCopies => {
                self.view = View::AppSettings;
                self.tab = 5;
                self.offsite.open_tools();
                return true;
            }
            _ => return false,
        };
        let endpoint = fix.endpoint().unwrap_or_default().to_owned();
        let Some(index) = self.server_by_endpoint(&endpoint) else {
            self.engine.toast("This server is no longer available");
            return true;
        };
        if let Fix::OpenLog(_, run) = fix {
            if !self.on_client() {
                // Which of the logs in a shared folder is this server's, when only the newest is asked for.
                let own = || {
                    let live = self.engine.live();
                    let path = &live.get(index)?.log_path;
                    (!path.as_os_str().is_empty()).then(|| checks::RunLog::newest(path))
                };
                let run = run.clone().or_else(own);
                let console = if self.console.is_of(&endpoint) {
                    &mut self.console
                } else {
                    self.kept_consoles.entry(endpoint).or_default()
                };
                console.want_log(run);
            }
        }
        // A host shows what waits on its own Game settings page only.
        if self.open_server_at(index, Some(destination)) && matches!(fix, Fix::OpenWaiting(_)) && !self.on_client() {
            self.backups.pending_open = Some(index);
        }
        true
    }

    fn apply_fix(&mut self, ctx: &egui::Context, fix: checks::Fix) {
        use crate::engine::CheckFixResult;
        if self.open_place(&fix) {
            return;
        }
        // A host runs its own checks; their fixes are asked of it there.
        if self.on_client() {
            self.client_apply_fix(&fix);
            return;
        }
        match self.engine.apply_check_fix(&fix, |_| true, Default::default()) {
            Ok(CheckFixResult::Applied) => {}
            Ok(CheckFixResult::Link(url)) => ctx.open_url(egui::OpenUrl::new_tab(url)),
            Ok(CheckFixResult::ConfirmRestart { index, update }) => {
                self.dialog = Some(dialogs::Dialog::check_restart(index, update, fix));
            }
            Ok(CheckFixResult::ConfirmGroup(endpoints)) => {
                let kind = if matches!(fix, checks::Fix::UpdateAnyway(_)) {
                    home::Bulk::UpdateAnyway(endpoints)
                } else {
                    home::Bulk::RestartNeeded(endpoints)
                };
                self.dialog = Some(dialogs::Dialog::Bulk { kind, cluster: None });
            }
            Err(error) => self.engine.toast(error),
        }
    }

    /// What the rail says of the servers, worked out again only once the settings could have changed.
    fn rail_copy(&mut self) -> Arc<RailCopy> {
        // Asked first: a change after this is seen next time.
        let edits = crate::hang::config_edits();
        if let Some((_, copy)) = self.rail_kept.as_ref().filter(|(at, _)| *at == edits) {
            return copy.clone();
        }
        let copy = {
            let config = self.engine.config();
            let labels = config.servers.iter().map(|s| tab_label(s, config.tab_style)).collect();
            Arc::new(RailCopy {
                names: config.servers.iter().map(|s| s.name.clone()).collect(),
                labels,
                order: config.tab_order(),
                locked: config.tabs_locked,
            })
        };
        self.rail_kept = Some((edits, copy.clone()));
        copy
    }

    fn rail(&mut self, ui: &mut Ui) {
        ui.add_space(12.0);
        let home = self.round_button(ui, icon::HOME, "Dashboard", Some(self.view == View::Home));
        if self.rail_tip(home, "Dashboard: all servers").clicked() {
            self.view = View::Home;
        }
        let (rect, _) = ui.allocate_exact_size(Vec2::new(self.rail_row_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(rect.shrink2(Vec2::new(8.0, 0.0)), 0.0, LINE);
        let copy = self.rail_copy();
        let RailCopy {
            names,
            labels,
            order,
            locked,
        } = &*copy;
        let (sense, tab_help) = if *locked {
            (Sense::click(), "Right click for more")
        } else {
            (Sense::click_and_drag(), "Drag to move, right click for more")
        };
        let mut states = std::mem::take(&mut self.rail_states);
        states.clear();
        {
            // Take the host snapshot before locking the local mirror, just as on the dashboard.
            let remote = self
                .client
                .as_ref()
                .map(|link| crate::engine::lock(&link.session.view).waiting.clone());
            let config = self.engine.config();
            let live = self.engine.live();
            let local = remote.is_none().then(|| self.engine.waiting_snapshot(&live));
            states.extend(config.servers.iter().zip(live.iter()).enumerate().map(|(i, (s, l))| {
                let job = match &remote {
                    Some(jobs) => jobs.get(&s.endpoint),
                    None => local.as_ref().and_then(|jobs| jobs.get(i)).and_then(Option::as_ref),
                };
                home::server_status(l.state, job, l.not_responding, remote.is_none() && s.folder.trim().is_empty())
            }));
        }
        let room = ui.ctx().content_rect().width() >= WIDE_ENOUGH_FOR_NAMES;
        let height = (ui.available_height() - if room { 188.0 } else { 132.0 }).max(60.0);
        egui::ScrollArea::vertical()
            .max_height(height)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .show(ui, |ui| {
                self.tab_rects.clear();
                for i in order.iter().copied() {
                    let name = &names[i];
                    let Some(status) = states.get(i) else { continue };
                    let selected = self.view == View::Server(i);
                    let label = &labels[i];
                    let tab = self.draw_round(ui, "", Some((name, status)), (label, &status.0), Some(selected), sense);
                    self.tab_rects.push((i, tab.rect));
                    if tab.drag_started() {
                        self.dragging = Some(i);
                    }
                    let tab = tab.on_hover_ui(|ui| {
                        ui.label(format!("{label}\n{}\n{tab_help}", status.0));
                    });
                    if tab.clicked() {
                        self.open_server(i);
                    }
                    context_menu(&tab, |ui| self.server_menu(ui, i));
                }
                self.drag_tab(ui, names);
            });
        self.rail_states = states;
        let why = self.client_why("profileImport");
        let add = ui
            .add_enabled_ui(why.is_none(), |ui| self.round_button(ui, icon::ADD, "Add a server", None))
            .inner;
        let add = client::explained(add, why.as_deref());
        if self.rail_tip(add, "Add a server").clicked() {
            // A host's new servers are made, or its installs added, through the host.
            if self.on_client() {
                self.client_open_import(3);
            } else {
                self.wizard = Some(wizard::Wizard::default());
            }
        }
        self.rail_toggle = None;
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            ui.add_space(12.0);
            let settings = self.round_button(ui, icon::SETTINGS, "App settings", Some(self.view == View::AppSettings));
            if self.rail_tip(settings, "App settings").clicked() {
                self.view = View::AppSettings;
                self.tab = 0;
            }
            if room {
                let (mark, title) = if self.rail_open > 0.5 {
                    (icon::CHEVRON_LEFT, "Collapse")
                } else {
                    (icon::CHEVRON_RIGHT, "Expand")
                };
                let toggle = self.round_button(ui, mark, title, None);
                self.rail_toggle = Some(toggle.rect);
                if self.rail_tip(toggle, "Show server names").clicked() {
                    self.engine.config().rail_wide ^= true;
                    self.touched();
                }
            }
        });
    }

    /// Names the open server in the title bar, and only tells Windows when that changes.
    fn update_title(&mut self, ctx: &egui::Context) {
        // A remote host's name, system and state, so its pages are never taken for this PC's.
        let label = if let Some(remote) = self.hosts.title() {
            self.title_cache = None;
            Some(remote)
        } else {
            let server_index = match self.view {
                View::Server(index) => Some(index),
                _ => None,
            };
            let minute = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                / 60;
            let key = (server_index, crate::hang::config_edits(), minute);
            if self.title_cache == Some(key) {
                return;
            }
            self.title_cache = Some(key);
            server_index.and_then(|index| {
                let config = self.engine.config();
                config
                    .servers
                    .get(index)
                    .map(|server| title_label(server, config.title_style, chrono::Local::now()))
            })
        };
        // A window title joins with a dash, as Windows' own titles do.
        self.title_label = label.clone().unwrap_or_default();
        let title = label.map_or_else(|| APP_TITLE.to_string(), |label| format!("{label} - {APP_TITLE}")); // guards: window title
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    /// Draws the rail and returns its width, which slides between the two sizes.
    fn rail_panel(&mut self, ui: &mut Ui) -> f32 {
        let ctx = ui.ctx().clone();
        let wide = self.engine.config().rail_wide && ctx.content_rect().width() >= WIDE_ENOUGH_FOR_NAMES;
        let slide = if ctx.global_style().animation_time == 0.0 {
            0.0
        } else {
            RAIL_SLIDE
        };
        self.rail_open = ctx.animate_bool_with_time(egui::Id::unique("rail-open"), wide, slide);
        let width = RAIL_NARROW + (RAIL_WIDE - RAIL_NARROW) * self.rail_open;
        egui::Panel::left("rail")
            .exact_size(width)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(RAIL).inner_margin(Margin::symmetric(14, 0)))
            .show(ui, |ui| self.rail(ui));
        width
    }

    fn rail_row_width(&self) -> f32 {
        RAIL_ICON + (RAIL_WIDE - RAIL_NARROW) * self.rail_open
    }

    /// The wide rail already shows this text, so only the narrow one needs a tooltip.
    fn rail_tip(&self, response: egui::Response, tip: &str) -> egui::Response {
        if self.rail_open > 0.0 {
            response
        } else {
            response.on_hover_text(tip)
        }
    }

    /// Shows where a dragged server will land, and moves it when the mouse is let go.
    fn drag_tab(&mut self, ui: &mut Ui, names: &[String]) {
        let Some(index) = self.dragging else { return };
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.dragging = None;
            return;
        }
        let Some(pointer) = ui.ctx().pointer_latest_pos() else { return };
        let others: Vec<egui::Rect> = self.tab_rects.iter().filter(|(i, _)| *i != index).map(|(_, r)| *r).collect();
        let position = drop_position(&others.iter().map(|r| r.center().y).collect::<Vec<_>>(), pointer.y);
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        let line_y = others
            .get(position)
            .map(|r| r.top() - 5.0)
            .or(others.last().map(|r| r.bottom() + 5.0));
        if let (Some(y), Some((_, first))) = (line_y, self.tab_rects.first()) {
            ui.painter().hline(first.x_range(), y, Stroke::new(3.0, ACCENT));
        }
        let ghost = ui
            .ctx()
            .layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("dragged-tab")));
        let tile = egui::Rect::from_center_size(pointer, Vec2::splat(RAIL_ICON));
        ghost.rect_filled(tile, CornerRadius::same(8), RAIL);
        paint_badge(&ghost, tile, names.get(index).map_or("", String::as_str), true);
        if ui.input(|i| !i.pointer.any_down()) {
            self.dragging = None;
            self.engine.config().move_tab(index, position);
            self.touched();
        }
    }

    fn round_button(&self, ui: &mut Ui, mark: &str, title: &str, selected: Option<bool>) -> egui::Response {
        self.draw_round(ui, mark, None, (title, ""), selected, Sense::click())
    }

    /// One row of the rail. `server` is its name and state, drawn as a badge in place of
    /// `mark`, and `label` is the title and detail shown beside it in the wide rail.
    /// `selected` is whether its view is the one shown, or None for a row that opens no view.
    fn draw_round(
        &self,
        ui: &mut Ui,
        mark: &str,
        server: Option<(&str, &home::ServerStatus)>,
        label: (&str, &str),
        selected: Option<bool>,
        sense: Sense,
    ) -> egui::Response {
        let (row, response) = ui.allocate_exact_size(Vec2::new(self.rail_row_width(), RAIL_ICON), sense);
        let spoken = || -> std::borrow::Cow<'_, str> {
            if label.1.is_empty() {
                std::borrow::Cow::Borrowed(label.0)
            } else {
                std::borrow::Cow::Owned(format!("{}, {}", label.0, label.1))
            }
        };
        match selected {
            Some(selected) => {
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Tab, response.enabled(), spoken()));
                response.ctx.accesskit_node_builder(response.id, |node| {
                    node.clear_value();
                    node.set_label(spoken().into_owned());
                    node.set_selected(selected);
                });
            }
            None => response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, spoken())),
        }
        let selected = selected.unwrap_or(false);
        let rect = egui::Rect::from_min_size(row.min, Vec2::splat(RAIL_ICON));
        // The shared ring leaves out whatever can be dragged, as the server tabs can.
        let lit = selected || response.hovered() || response.has_focus();
        let back = if selected { CARD } else { RAIL };
        let painter = ui.painter();
        if lit {
            painter.rect_filled(row, CornerRadius::same(8), if selected { CARD } else { HOVER });
        }
        if self.rail_open > 0.0 {
            let left = rect.right() + RAIL_GAP;
            let (title, detail) = label;
            if detail.is_empty() {
                rail_label(painter, left, rect.center().y, title, 14.0, if lit { TEXT } else { MUTED });
            } else {
                rail_label(painter, left, rect.center().y - 9.0, title, scale::BODY, TEXT);
                rail_label(
                    painter,
                    left,
                    rect.center().y + 9.0,
                    detail,
                    scale::SMALL,
                    server.map_or(MUTED, |(_, s)| s.1),
                );
            }
        }
        if let Some((name, status)) = server {
            paint_badge(painter, rect.shrink(4.0), name, lit);
            let centre = rect.right_bottom() - Vec2::splat(9.0);
            home::status_mark(painter, centre, status, back);
            if response.has_focus() && sense.senses_drag() {
                painter.rect_stroke(row, CornerRadius::same(8), Stroke::new(1.5, ACCENT), egui::StrokeKind::Outside);
            }
        } else {
            let colour = if selected {
                ACCENT
            } else if lit {
                TEXT
            } else {
                MUTED
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                mark,
                egui::FontId::proportional(scale::TITLE),
                colour,
            );
        }
        if selected {
            let bar = egui::Rect::from_min_size(rect.left_center() - Vec2::new(14.0, 12.0), Vec2::new(3.0, 24.0));
            painter.rect_filled(bar, CornerRadius::same(2), ACCENT);
        }
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn sidebar(&mut self, ui: &mut Ui, index: usize) {
        let (name, map) = {
            let config = self.engine.config();
            let Some(s) = config.servers.get(index) else { return };
            (s.name.clone(), s.map.clone())
        };
        let (state, update_available) = self
            .engine
            .live()
            .get(index)
            .map_or((State::Stopped, false), |l| (l.state, l.update_available));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::hover());
            paint_badge(ui.painter(), rect, &name, true);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 0.0);
                ui.spacing_mut().interact_size.y = 0.0;
                let shown = ui.add(egui::Label::new(RichText::new(name.as_str()).family(semibold()).size(scale::LEAD)).truncate());
                cut_hover(ui, shown, &name, egui::FontId::proportional(scale::LEAD));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let (label, colour) = self
                        .rail_states
                        .get(index)
                        .map_or_else(|| (state.label(), state_colour(state)), |status| (status.0.as_ref(), status.1));
                    ui.label(RichText::new(label).small().color(colour));
                    let shown = ui.add(egui::Label::new(RichText::new(map_name(&map)).small().color(MUTED)).truncate());
                    cut_hover(ui, shown, &map_name(&map), egui::FontId::proportional(scale::SMALL));
                });
            });
        });
        if update_available {
            spoken(
                ui.add(egui::Label::new(RichText::new(format!("{}  Update available", icon::UPDATE)).color(WARN)).selectable(false)),
                "Update available",
            );
        }
        // Keep Automation in reach on short displays. Below the minimum target size retain scrolling.
        let items = NAV.iter().map(|(_, pages)| pages.len()).sum::<usize>();
        let heading = ui.text_style_height(&egui::TextStyle::Small);
        let compact = ui.available_height() < (heading + 14.0) * NAV.len() as f32 + 30.0 * items as f32;
        let (above, below, gap) = if compact { (4.0, 1.0, 1.0) } else { (10.0, 4.0, 2.0) };
        let group_height = above + heading + below;
        let height = ((ui.available_height() - group_height * NAV.len() as f32) / items as f32 - gap)
            .floor()
            .clamp(24.0, 34.0);
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (group, pages) in NAV {
                // Closer to the pages below it than the ones above, so each group reads as one.
                ui.add_space(above);
                ui.spacing_mut().item_spacing.y = below;
                ui.label(RichText::new(group).small().strong().color(MUTED));
                ui.spacing_mut().item_spacing.y = gap;
                for (page, label, mark) in pages {
                    let mut item = nav_item(ui, mark, label, self.page == *page, height);
                    if let Some(hint) = page.also_known_as() {
                        item = item.on_hover_text(hint);
                    }
                    if item.clicked() && self.page != *page {
                        self.open_page(*page);
                        if *page == Page::Messages {
                            self.tab = self.messages_tab;
                        }
                    }
                }
                ui.spacing_mut().item_spacing.y = 10.0;
            }
        });
    }

    /// The bar over every server page: where you are on the left, what you can do on the right.
    fn page_head(&mut self, ui: &mut Ui, index: usize) {
        let page = self.page;
        let title = NAV
            .iter()
            .flat_map(|(_, pages)| pages.iter())
            .find(|(p, ..)| *p == page)
            .map_or("", |(_, title, _)| *title);
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), HEAD_HEIGHT),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                // In a small window the buttons draw together, so a running server's four leave the title some room.
                let room = ui.available_width();
                if room < ROOMY_HEAD {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.spacing_mut().button_padding.x = 8.0;
                }
                // Where even that leaves the title less than it needs (a wider font than the one the widths were
                // set for), the buttons close up further. Judged by how wide they were drawn the usual way for
                // this state, so the bar doesn't switch back and forth between frames.
                let state = self.engine.state_of(index).unwrap_or_default();
                let key = ui.make_persistent_id((
                    "head-controls",
                    std::mem::discriminant(&state),
                    self.engine.live().get(index).is_some_and(|l| l.countdown.is_some()),
                ));
                let usual: Option<f32> = ui.data(|d| d.get_temp(key));
                let tight = if room < ROOMY_HEAD {
                    usual.is_some_and(|usual| {
                        let needs = ui
                            .painter()
                            .layout_no_wrap(title.to_owned(), egui::FontId::new(scale::TITLE, semibold()), TEXT)
                            .size()
                            .x
                            .min(TITLE_ROOM);
                        room - usual < needs + 2.0
                    })
                } else {
                    false
                };
                if tight {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    ui.spacing_mut().button_padding.x = 4.0;
                }
                ui.data_mut(|d| d.insert_temp(egui::Id::unique(TIGHT_HEAD), tight));
                self.server_controls(ui, index);
                // The right-click menu's way in without a mouse: rolling back and the monitors are nowhere else.
                let more = egui::containers::menu::MenuButton::new("More").config(menu_config());
                more.ui(ui, |ui| self.server_menu(ui, index));
                if !tight {
                    let used = room - ui.available_width();
                    ui.data_mut(|d| d.insert_temp(key, used));
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let shown = ui.add(egui::Label::new(RichText::new(title).family(semibold()).size(scale::TITLE)).truncate()); // guards: the page heading, not a pop-up
                        cut_hover(ui, shown, title, egui::FontId::new(scale::TITLE, semibold()));
                        let help = ui.add(egui::Label::new(RichText::new(page.help()).size(scale::SMALL).color(MUTED)).truncate());
                        cut_hover(ui, help, page.help(), egui::FontId::proportional(scale::SMALL));
                    });
                });
            },
        );
    }

    fn players_panel(&mut self, ui: &mut Ui, index: usize) {
        // Two statements on purpose: the settings lock always comes first, never inside the live one.
        let max = self.engine.config().servers.get(index).map_or(0, |s| s.max_players);
        let players = self.engine.live().get(index).map(|l| l.players.clone()).unwrap_or_default();
        let online = self.remote_online(index).unwrap_or(players.len());
        let problem = self.local_console_problem(index).or_else(|| self.remote_roster_problem(index));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Online").small().strong().color(MUTED));
            let count = if problem.is_some() && online == 0 {
                format!("? / {max}")
            } else {
                format!("{online} / {max}")
            };
            ui.label(RichText::new(count).small().monospace().color(MUTED));
        });
        if let Some(reason) = problem {
            ui.label(RichText::new(reason).color(MUTED));
        } else if players.is_empty() {
            let message = if online > 0 {
                "The host has not provided player names yet."
            } else {
                "Nobody is online yet. Players appear here as they join."
            };
            ui.label(RichText::new(message).color(MUTED));
        }
        let server = self.endpoint_of(index);
        egui::ScrollArea::vertical().id_salt(&server).show(ui, |ui| {
            for player in players {
                ui.push_id((&server, &player.id), |ui| {
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                        paint_badge(ui.painter(), rect, &player.name, false);
                        let label = ui
                            .add(egui::Label::new(&player.name).truncate().sense(Sense::click()))
                            .on_hover_text("Right click for actions");
                        context_menu(&label, |ui| self.player_menu(ui, index, &player.id, &player.name));
                    })
                });
            }
        });
    }

    fn server_running(&self, index: usize) -> bool {
        self.engine.live().get(index).is_some_and(|live| live.state != State::Stopped)
    }

    /// Only pages that can change how a running server behaves on its next start are locked.
    fn page_can_lock(&self, index: usize) -> bool {
        matches!(self.page, Page::GameSettings | Page::Launch | Page::Mods)
            && self.engine.config().lock_while_running
            && self.server_running(index)
            // Unlocking would change nothing.
            && !(self.page == Page::GameSettings && self.host_keeps_ini(index).is_some())
    }

    /// True when the page shows the "Settings are locked" banner.
    fn page_locked(&self, index: usize) -> bool {
        self.page_can_lock(index) && self.settings_locked(index)
    }

    /// Whether this server's settings are locked now, asked by pop-ups that outlive the page's frame.
    fn settings_locked(&self, index: usize) -> bool {
        if !self.engine.config().lock_while_running || !self.server_running(index) {
            return false;
        }
        let endpoint = self.endpoint_of(index);
        self.unlocked.is_none() || self.unlocked != endpoint
    }

    /// The permanent name of the server at `index`, which profiles sharing a folder don't share.
    fn endpoint_of(&self, index: usize) -> Option<String> {
        self.engine.config().servers.get(index).map(|s| s.local_name(index))
    }

    /// An unlock lasts until that server stops, wherever the user is looking at the time.
    fn forget_unlock(&mut self) {
        let Some(endpoint) = self.unlocked.clone() else { return };
        let index = self
            .engine
            .config()
            .servers
            .iter()
            .enumerate()
            .position(|(i, s)| s.local_name(i) == endpoint);
        if index.is_none_or(|i| !self.server_running(i)) {
            self.unlocked = None;
        }
    }

    fn draw_page(&mut self, ui: &mut Ui, index: usize) {
        if let Some(why) = self.client_page_refusal(index) {
            banner(ui, MUTED, why, None);
            return;
        }
        if !self.page_can_lock(index) {
            self.page_body(ui, index);
            return;
        }
        let endpoint = self.endpoint_of(index);
        if self.unlocked.is_some() && self.unlocked == endpoint {
            if banner(ui, WARN, "Settings are unlocked while the server runs.", Some("Lock")) {
                self.unlocked = None;
            }
            self.page_body(ui, index);
        } else {
            if banner(
                ui,
                WARN,
                "Settings are locked while the server runs, so nothing changes by accident.",
                Some("Unlock"),
            ) {
                self.unlocked.clone_from(&endpoint);
            }
            // Not the whole page: a turned-off area ignores the mouse wheel and scrollbar, and its tabs and search.
            self.locked = self.unlocked.is_none() || self.unlocked != endpoint;
            self.page_body(ui, index);
            self.locked = false;
        }
    }

    fn page_body(&mut self, ui: &mut Ui, index: usize) {
        match self.page {
            Page::Overview => self.overview(ui, index),
            Page::Stats => self.server_stats(ui, index),
            Page::Console => self.console_page(ui, index),
            Page::Players => self.players_page(ui, index),
            Page::GameSettings => game_settings::with_room(ui, |ui| self.game_settings(ui, index)),
            Page::Launch => self.launch_options(ui, index),
            Page::Mods => self.mods_page(ui, index),
            Page::Live => self.live_settings(ui, index),
            Page::ServerApi => self.server_api_page(ui, index),
            Page::Schedule => self.schedule_page(ui, index),
            Page::Updates => self.updates_page(ui, index),
            Page::Messages => self.messages_page(ui, index),
            Page::Backups => self.backups_page(ui, index),
            Page::Alerts => self.alerts_page(ui, index),
        }
    }

    fn show_toasts(&mut self, ctx: &egui::Context) {
        let incoming: Vec<_> = crate::engine::lock(&self.engine.toasts).drain(..).collect();
        self.toasts.extend(incoming.into_iter().map(ShownToast::new));
        // Longer messages stay longer, so there's time to read them.
        self.toasts.retain(|shown| shown.left().is_some());
        if self.toasts.len() > MAX_TOASTS {
            let extra = self.toasts.len() - MAX_TOASTS;
            self.toasts.drain(..extra);
        }
        if self.toasts.is_empty() {
            return;
        }
        let mut dismissed = None;
        // Held to the corner by its size, which changes as toasts come and go.
        let id = egui::Id::unique("toasts");
        let before = area_size(ctx, id);
        let shown = egui::Area::new(id)
            .anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -16.0])
            .order(egui::Order::Foreground)
            .layout(egui::Layout::top_down(egui::Align::Max))
            .show(ctx, |ui| {
                for (i, shown) in self.toasts.iter_mut().enumerate() {
                    let toast = &shown.toast;
                    use crate::notices::Tone;
                    let text = &toast.text;
                    let border = if toast.tone == Tone::Bad { BAD } else { LINE };
                    let (mark, colour) = match toast.tone {
                        Tone::Bad => (icon::ERROR, BAD),
                        Tone::Good => (icon::CHECK, GOOD),
                        Tone::Info => (icon::INFO, MUTED),
                    };
                    let frame = Frame::new()
                        .fill(POPUP)
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(PANEL_RADIUS)
                        .inner_margin(Margin::symmetric(14, 10))
                        .shadow(lift_shadow())
                        .show(ui, |ui| {
                            ui.set_max_width(360.0);
                            // Set by hand, as a row inside the right-aligned stack would run right to left.
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Min), |ui| {
                                // The alert below owns the announcement, including the message.
                                let decorative = |response: egui::Response| {
                                    ctx.accesskit_node_builder(response.id, |node| {
                                        node.set_hidden();
                                        node.clear_value();
                                    });
                                };
                                decorative(ui.add(egui::Label::new(RichText::new(mark).color(colour)).selectable(false)));
                                // Constrain only the message. Resizing the row resets its cursor over the icon.
                                ui.vertical(|ui| {
                                    ui.set_width(312.0);
                                    let text = both_ways(ui, RichText::new(text));
                                    decorative(ui.add(egui::Label::new(text).selectable(false).wrap()));
                                });
                                // The whole toast remains a single click target, including this hint.
                                decorative(ui.add(egui::Label::new(RichText::new(icon::CLOSE).color(MUTED)).selectable(false)));
                            });
                        });
                    let toast = frame
                        .response
                        .interact(Sense::click())
                        .on_hover_text("Click to dismiss, right click to copy");
                    // Read out as it appears, without taking the keyboard from where it is.
                    let bad = shown.toast.tone == Tone::Bad;
                    ctx.accesskit_node_builder(toast.id, |node| {
                        node.set_role(egui::Role::Alert);
                        node.set_label(text.as_str());
                        node.set_live(if bad {
                            egui::accesskit::Live::Assertive
                        } else {
                            egui::accesskit::Live::Polite
                        });
                    });
                    if toast.secondary_clicked() {
                        ctx.copy_text(text.clone());
                        self.engine.toast("Copied");
                    }
                    if toast.clicked() {
                        dismissed = Some(i);
                    }
                    // A pointer left there, as in a disconnected session, reads nothing.
                    let held = toast.contains_pointer() && ui.input(|i| i.pointer.time_since_last_movement()) < HOLD_AFTER_MOVE;
                    if held || shown.held {
                        shown.since = Instant::now();
                    }
                    shown.held = held;
                }
            });
        keep_in_place(ctx, before, &shown.response);
        if let Some(i) = dismissed {
            self.toasts.remove(i);
        }
        // Drawn again when the next one is due to go, and not before.
        if let Some(left) = self.toasts.iter().filter_map(ShownToast::left).min() {
            ctx.request_repaint_after(left + Duration::from_millis(50));
        }
    }

    /// Makes every message on screen that much older.
    #[cfg(test)]
    fn age_toasts(&mut self, by: Duration) {
        self.toasts.iter_mut().for_each(|shown| shown.since -= by);
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.screenshot.as_ref() else { return };
        self.frames += 1;
        if self.frames == SCREENSHOT_FRAME {
            let (path, closer) = (path.clone(), ctx.clone());
            ctx.request_screenshot(move |image| {
                if let Err(error) = write_png(&path, &image) {
                    eprintln!("could not save screenshot: {error}");
                }
                let (ram, own) = crate::process::own_peak_memory();
                eprintln!("peak memory: {} MB in RAM, {} MB private", ram >> 20, own >> 20);
                closer.send_viewport_cmd(egui::ViewportCommand::Close);
                closer.request_repaint();
            });
        }
        ctx.request_repaint();
    }
}

/// One line of text that ends in dots rather than running out of the rail.
fn rail_label(painter: &egui::Painter, left: f32, middle: f32, text: &str, size: f32, colour: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), egui::FontId::proportional(size), colour);
    job.wrap = egui::text::TextWrapping::truncate_at_width(RAIL_TEXT);
    let galley = painter.layout_job(job);
    painter.galley(egui::Pos2::new(left, middle - galley.size().y / 2.0), galley, colour);
}

/// A change picked from a server's right-click menu.
#[derive(Clone, Copy)]
enum TabChange {
    Move(usize, usize),
    SortByName,
}

fn tab_menu(ui: &mut Ui, index: usize, position: usize, count: usize) -> Option<TabChange> {
    let last = count.saturating_sub(1);
    let mut change = None;
    let mut item = |ui: &mut Ui, enabled: bool, text: &str, picked: TabChange| {
        if menu_item_if(ui, enabled, text, "") {
            change = Some(picked);
        }
    };
    item(ui, position > 0, "Move up", TabChange::Move(index, position.saturating_sub(1)));
    item(ui, position < last, "Move down", TabChange::Move(index, position + 1));
    item(ui, position > 0, "Move to top", TabChange::Move(index, 0));
    item(ui, position < last, "Move to bottom", TabChange::Move(index, last));
    menu_line(ui);
    item(ui, count > 1, "Sort all A to Z", TabChange::SortByName);
    change
}

/// Where a dragged tab lands: after every other tab whose middle is above the mouse.
fn drop_position(centres: &[f32], y: f32) -> usize {
    centres.iter().filter(|centre| **centre < y).count()
}

/// One row of the page list, highlighted when current.
fn nav_item(ui: &mut Ui, mark: &str, text: &str, selected: bool, height: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let fill = if selected {
        CARD
    } else if response.hovered() {
        HOVER
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
    if selected {
        let bar = egui::Rect::from_min_size(rect.left_center() - Vec2::new(0.0, 10.0), Vec2::new(3.0, 20.0));
        ui.painter().rect_filled(bar, CornerRadius::same(2), ACCENT);
    }
    let colour = if selected || response.hovered() { TEXT } else { MUTED };
    let middle = rect.left_center();
    ui.painter().text(
        middle + Vec2::new(11.0, 0.0),
        egui::Align2::LEFT_CENTER,
        mark,
        egui::FontId::proportional(scale::LEAD),
        if selected { ACCENT } else { colour },
    );
    ui.painter().text(
        middle + Vec2::new(36.0, 0.0),
        egui::Align2::LEFT_CENTER,
        text,
        egui::FontId::proportional(scale::BODY),
        colour,
    );
    spoken_tab(&response, text, selected);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn write_png(path: &std::path::Path, image: &egui::ColorImage) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, image.width() as u32, image.height() as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let bytes: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
    encoder.write_header()?.write_image_data(&bytes)?;
    Ok(())
}

/// In software mode, discrete mouse-wheel notches apply in one frame instead of egui's ~15-frame
/// exponential smoothing tail, coalescing multiple notches queued during a slow frame. Trackpad
/// gestures and explicit touch phases are passed through unchanged.
pub(super) fn direct_wheel_events(events: &mut Vec<egui::Event>) {
    let has_discrete = events.iter().any(|event| {
        matches!(
            event,
            egui::Event::MouseWheel {
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel | egui::MouseWheelSource::Unknown,
                ..
            }
        )
    });
    if !has_discrete {
        return;
    }
    let mut out = Vec::with_capacity(events.len() + 2);
    let mut pending: Option<(egui::MouseWheelUnit, Vec2, egui::Modifiers)> = None;
    let flush = |pending: &mut Option<(egui::MouseWheelUnit, Vec2, egui::Modifiers)>, out: &mut Vec<egui::Event>| {
        if let Some((unit, delta, modifiers)) = pending.take() {
            if delta != Vec2::ZERO {
                out.push(egui::Event::MouseWheel {
                    unit,
                    delta: Vec2::ZERO,
                    phase: egui::TouchPhase::Start,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers,
                });
                out.push(egui::Event::MouseWheel {
                    unit,
                    delta,
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers,
                });
            }
        }
    };
    for event in std::mem::take(events) {
        match event {
            egui::Event::MouseWheel {
                unit,
                delta,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel | egui::MouseWheelSource::Unknown,
                modifiers,
            } => match &mut pending {
                Some((p_unit, p_delta, p_mod)) if *p_unit == unit && *p_mod == modifiers => {
                    *p_delta += delta;
                }
                _ => {
                    flush(&mut pending, &mut out);
                    pending = Some((unit, delta, modifiers));
                }
            },
            other => {
                flush(&mut pending, &mut out);
                out.push(other);
            }
        }
    }
    flush(&mut pending, &mut out);
    *events = out;
}

impl eframe::App for App {
    /// Solid and the page's own colour, so a resize or slow frame never shows the toolkit's grey.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        MAIN.to_normalized_gamma_f32()
    }

    /// `--page menu:N` right clicks the first server, then rests the mouse N points down the menu.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        // The text atlas is as wide as this (up to 16384), and every row of it is kept twice; the app needs no more.
        raw.max_texture_side = Some(raw.max_texture_side.map_or(MAX_TEXTURE_SIDE, |side| side.min(MAX_TEXTURE_SIDE)));
        if theme::software() {
            direct_wheel_events(&mut raw.events);
        }
        // `--page overview-end` scrolls down, to check what's at the bottom of the page.
        if self.preview_scroll && self.frames == 40 {
            raw.events.push(egui::Event::PointerMoved(egui::pos2(680.0, 400.0)));
        }
        if self.preview_scroll && (41..60).contains(&self.frames) {
            raw.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -200.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
        }
        let (Some(offset), Some(card)) = (self.preview_menu, self.card_rects.first()) else {
            return;
        };
        let pos = card.left_center() + Vec2::new(300.0, 0.0);
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        match self.frames {
            40 => raw.events.push(egui::Event::PointerMoved(pos)),
            41 => raw.events.push(press(true)),
            42 => raw.events.push(press(false)),
            60 => raw.events.push(egui::Event::PointerMoved(pos + Vec2::new(90.0, offset))),
            _ => {}
        }
    }

    /// Runs before every `ui`, and on its own while the window is minimized, when eframe doesn't call `ui` at all.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        crate::hang::frame(true);
        self.poll_settings_edits(ctx);
        if !self.on_client() {
            self.plugins.poll_write(ctx, &self.engine);
        }
        // Here rather than in `ui`, which doesn't run while minimized, so closing from the taskbar still asks.
        self.confirm_close(ctx);
        self.hosts.close_when_saved(ctx);
        self.close_when_folder_checked(ctx);
        // Here too, so "Stop servers and close" still closes the app if it was minimized meanwhile.
        self.close_when_stopped(ctx);
        self.close_for_update(ctx);
        self.tidy_after_update();
        self.report_mesa();
        self.report_background_panics();
        self.note_shown(ctx, crate::crash::window_shown());
        if let Some(tray) = &mut self.tray {
            tray.running(self.engine.live().iter().filter(|l| l.state == State::Running).count());
        }
        if self.session.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            self.keep_for_close();
            self.session.store(2, std::sync::atomic::Ordering::SeqCst);
        }
        // The minimized window only wakes to collect edit results.
        let hidden = ctx.input(|i| i.viewport().visible() == Some(false) || i.viewport().minimized == Some(true));
        if self.page != Page::ServerApi
            || !matches!(self.view, View::Server(_))
            || self.on_client()
            || self.quick_nav.is_some()
            || self.wizard.is_some()
            || self.locked
            || self.dialog.is_some()
        {
            self.plugins.hide();
        } else if hidden || !ctx.input(|i| i.focused) {
            self.plugins.cover();
        }
        if hidden || !ctx.input(|i| i.focused) {
            ctx.data_mut(|d| d.remove::<egui::Id>(egui::Id::unique("api-key-new")));
        }
        if hidden {
            ctx.request_repaint_after(Duration::from_secs(3));
        }
        // Once on minimizing: nothing is drawn meanwhile, so what drawing used goes back to Windows.
        static TRIMMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if TRIMMED.swap(hidden, std::sync::atomic::Ordering::Relaxed) != hidden && hidden {
            crate::process::give_back_memory(true);
        }
        crate::hang::frame(false);
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        crate::hang::frame(true);
        redraw::note_frame(ui.ctx(), frame.info().cpu_usage);
        redraw::bench(ui.ctx());
        self.draw(ui);
        self.poll_settings_edits(ui.ctx());
        crate::hang::frame(false);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // A password or port still being typed when the window closes is taken as a click elsewhere would. Before the
        // check below, as it only changes the settings in memory.
        self.settle_web_drafts(false);
        self.hosts.shut();
        // A screenshot run shows sample servers, which must never reach the real settings.
        if self.screenshot.is_some() {
            return;
        }
        self.keep_for_close();
        host_runtime::shutdown(&self.engine, self.notices_ready.take(), CLOSE_WRITE);
        self.engine.offsite.shutdown();
        if self.reopen && !crate::process::reopen() {
            crate::desktop::tell("The app couldn't open itself again, so please open it yourself.");
        }
    }
}

impl App {
    /// Takes in what is typed and where the window is, as on every way the app ends. What it changes is saved after.
    fn keep_for_close(&mut self) {
        // A web password or port still being typed. `on_exit` has done it by now, the end of the session hasn't.
        self.settle_web_drafts(false);
        self.finish_name_edits(None, false);
        self.finish_folder_draft(None);
        // The check of a typed folder runs on a worker, and the save below would otherwise keep the old one. The close
        // hold has normally waited for it already, so this is only for exits that didn't pass through it.
        if !self.engine.wait_for_folder_changes(host_runtime::FOLDER_WAIT) {
            crate::engine::write_app_log(
                "app",
                "A changed install folder was still being checked when the app closed, so it wasn't kept.",
            );
        }
        if !self.flush_settings_within(CLOSE_WRITE) {
            crate::engine::write_app_log(
                "app",
                "The last edits to a server's settings files didn't reach disk before the window closed.",
            );
        }
        let mut config = self.engine.config();
        let open = if let View::Server(index) = self.view {
            config.servers.get(index).map(|server| {
                if server.endpoint.is_empty() {
                    server.folder.clone()
                } else {
                    server.endpoint.clone()
                }
            })
        } else {
            None
        };
        config.last_server = open.unwrap_or_default();
        config.window_size = self.window_size.or(config.window_size);
        config.window_maximized = self.window_maximized;
        config.window_pos = self.window_pos.or(config.window_pos);
    }

    /// Everything in the window, each frame; apart from eframe so tests can draw the whole app.
    fn draw(&mut self, ui: &mut Ui) {
        if self.players.ops_scope.is_some() {
            self.sync_player_ops_scope();
        }
        let ctx = ui.ctx().clone();
        self.popup_open = egui::Popup::is_any_open(&ctx);
        self.fit_text_size(&ctx);
        self.take_screenshot(&ctx);
        self.update_title(&ctx);
        self.note_window(&ctx);
        self.find_grip(&ctx);
        self.refresh_home_facts(&ctx);
        // A web password or port typed and left behind by another tab or page still counts.
        self.settle_web_tab();
        // A log can be megabytes, so it's only kept while it's on screen.
        if self.logs.is_open() && !(self.view == View::AppSettings && self.tab == log_viewer::LOG_TAB) {
            self.logs.put_away();
            self.give_back_later(true);
        }
        // Release cached thumbnails, search results and the open log when closing the view.
        let on_server = matches!(self.view, View::Server(_));
        if !(on_server && self.page == Page::Mods) && self.mods.leave() {
            self.give_back_later(true);
        }
        if !(on_server && self.page == Page::Console) && self.console.put_log_away() {
            self.give_back_later(true);
        }
        self.give_back(&ctx);
        self.forget_unlock();
        // On every page, so an import finishes and reports even after leaving App settings.
        self.finish_import_picks(&ctx);
        self.backups.finish_restore();
        self.receive_found_mods();
        // Live data changes off-screen; the redraw watcher asks for a frame when it does.
        redraw::showing(self.on_screen());

        name_edits::begin_frame(&mut self.name_edits);
        // What was sent from the screens of a connected host not shown still gets its answer, naming that host.
        let away = self.hosts.tend_others();
        if !away.is_empty() {
            crate::engine::lock(&self.engine.toasts).extend(away);
        }
        // First, so it spans the whole width above the rail.
        self.title_bar(ui);
        if self.view != View::AppSettings || self.tab != app_settings::WEB_TAB || self.hosts.on_remote() {
            ctx.data_mut(|d| d.remove::<egui::Id>(egui::Id::unique("api-key-new")));
        }
        if let Some(host) = self.hosts.client_app() {
            // Desktop-local preferences belong to this window, including on the first frame after switching hosts.
            let desktop = {
                let c = self.engine.config();
                (
                    c.hide_public_ip,
                    c.ui_scale,
                    c.always_on_top,
                    c.tabs_locked,
                    c.tab_style,
                    c.title_style,
                    c.lock_while_running,
                )
            };
            {
                let mut hc = host.engine.config();
                let current = (
                    hc.hide_public_ip,
                    hc.ui_scale,
                    hc.always_on_top,
                    hc.tabs_locked,
                    hc.tab_style,
                    hc.title_style,
                    hc.lock_while_running,
                );
                if current != desktop {
                    (
                        hc.hide_public_ip,
                        hc.ui_scale,
                        hc.always_on_top,
                        hc.tabs_locked,
                        hc.tab_style,
                        hc.title_style,
                        hc.lock_while_running,
                    ) = desktop;
                }
            }
            // Another Hub's screens replace this PC's rail and pages, so nothing from here shows as the host's.
            host.draw_client(ui, &ctx);
            let open_hosts = host.client.as_mut().is_some_and(|link| std::mem::take(&mut link.open_hosts));
            let client_toasts: Vec<_> = crate::engine::lock(&host.engine.toasts).drain(..).collect();
            let updated = {
                let hc = host.engine.config();
                (
                    hc.hide_public_ip,
                    hc.ui_scale,
                    hc.always_on_top,
                    hc.tabs_locked,
                    hc.tab_style,
                    hc.title_style,
                    hc.lock_while_running,
                )
            };
            if updated != desktop {
                {
                    let mut c = self.engine.config();
                    (
                        c.hide_public_ip,
                        c.ui_scale,
                        c.always_on_top,
                        c.tabs_locked,
                        c.tab_style,
                        c.title_style,
                        c.lock_while_running,
                    ) = updated;
                }
                let hide_only = updated.0 != desktop.0
                    && updated.1 == desktop.1
                    && updated.2 == desktop.2
                    && updated.3 == desktop.3
                    && updated.4 == desktop.4
                    && updated.5 == desktop.5
                    && updated.6 == desktop.6;
                if updated.0 != desktop.0 && crate::remote_host::this_pc().is_some() {
                    self.hosts.set_hide_public_ip(updated.0);
                }
                if !hide_only || crate::remote_host::this_pc().is_none() {
                    self.touched();
                }
            }
            if !client_toasts.is_empty() {
                crate::engine::lock(&self.engine.toasts).extend(client_toasts);
            }
            if open_hosts {
                self.hosts.open_window();
            }
        } else if self.hosts.on_remote() {
            let main = Frame::new().fill(MAIN).inner_margin(Margin::symmetric(24, 18));
            egui::CentralPanel::default().frame(main).show(ui, |ui| self.hosts.page(ui));
        } else {
            set_host_paths(&ctx, None);
            self.draw_this_pc(ui, &ctx);
        }
        self.offsite.finish_frame();
        self.finish_name_edits(Some(&ctx), false);
        self.finish_folder_draft(Some(&ctx));
        self.notification_centre(&ctx);
        self.show_dialog(&ctx);
        self.hosts.windows(&ctx);
        self.pending_changes_window(&ctx);
        focus_ring(&ctx);
        self.show_wizard(&ctx);
        self.show_toasts(&ctx);
        self.title_bar_behind_pop_up(&ctx);
        illustrations::finish_frame(&ctx);
        self.resize_from_edges(&ctx);
        self.typing = ctx.text_edit_focused();
    }

    /// The rail and this PC's pages.
    fn draw_this_pc(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let rail_width = self.rail_panel(ui);

        let count = self.engine.config().servers.len();
        if matches!(self.view, View::Server(i) if i >= count) {
            self.view = View::Home;
            self.current_server = None;
        }
        let main = Frame::new().fill(MAIN).inner_margin(Margin::symmetric(24, 18));
        match self.view {
            View::Home => {
                egui::CentralPanel::default().frame(main).show(ui, |ui| {
                    self.client_strip(ui, None);
                    self.home(ui);
                });
            }
            View::AppSettings => {
                // Each tab gets its own ids, so its scroll position isn't shared with the dashboard or another tab.
                let key = ("app-settings", self.tab);
                egui::CentralPanel::default().frame(main).show(ui, |ui| {
                    self.client_strip(ui, None);
                    ui.push_id(key, |ui| self.app_settings(ui));
                });
            }
            View::Server(index) => {
                egui::Panel::left("pages")
                    .exact_size(216.0)
                    .resizable(false)
                    .frame(Frame::new().fill(SIDE).inner_margin(Margin::same(14)))
                    .show(ui, |ui| self.sidebar(ui, index));
                egui::Panel::top("head")
                    .resizable(false)
                    .frame(Frame::new().fill(SIDE).inner_margin(Margin::symmetric(24, 12)))
                    .show(ui, |ui| self.page_head(ui, index));
                let up = self
                    .engine
                    .state_of(index)
                    .is_some_and(|state| matches!(state, State::Running | State::Starting | State::Stopping));
                if up
                    && matches!(self.page, Page::Overview | Page::Console)
                    && ctx.content_rect().width() - (rail_width - RAIL_NARROW) >= WIDE_ENOUGH_FOR_PLAYERS
                {
                    egui::Panel::right("online")
                        .exact_size(204.0)
                        .resizable(false)
                        .frame(Frame::new().fill(SIDE).inner_margin(Margin::same(14)))
                        .show(ui, |ui| self.players_panel(ui, index));
                }
                // Each page and tab gets its own ids, so one page's scroll position doesn't carry over to the next.
                // Each server too: egui keeps a text box's undo, a shown password and an armed button by id, and one
                // server's would reach the next.
                let key = (self.endpoint_of(index), self.page as u8, self.tab);
                egui::CentralPanel::default().frame(main).show(ui, |ui| {
                    ui.push_id(key, |ui| {
                        self.client_strip(ui, Some(index));
                        if !self.on_client() {
                            let warning = self.engine.live().get(index).and_then(|entry| match (entry.api_mode, entry.state) {
                                (crate::engine::ApiMode::Bypassed, State::Running) => {
                                    Some("Running without ArkAPI. Server plugins are unavailable.".to_owned())
                                }
                                (crate::engine::ApiMode::Bypassed, State::Starting) => Some("Starting once without ArkAPI.".to_owned()),
                                (_, State::Starting | State::Stopped) => entry.api_warning.clone(),
                                _ => None,
                            });
                            if let Some(warning) = warning {
                                ui.colored_label(WARN, warning);
                            }
                        }
                        self.draw_page(ui, index);
                    })
                });
            }
        }
        self.show_quick_nav(ctx);
    }

    /// What is on screen that changes by itself, for the redraw watcher.
    fn on_screen(&self) -> redraw::Shown {
        let (console, figures) = match self.view {
            View::Home => (None, redraw::Figures::Every),
            View::Server(index) if matches!(self.page, Page::Overview | Page::Stats) => (None, redraw::Figures::One(index)),
            View::Server(index) if self.page == Page::Console => (Some(index), redraw::Figures::None),
            View::Server(_) | View::AppSettings => (None, redraw::Figures::None),
        };
        let events = if let Some(dialogs::Dialog::Monitor { index, players: false }) = self.dialog {
            Some(index)
        } else {
            None
        };
        let tools = self.view == View::AppSettings && self.tab == cli_tools::CLI_TAB;
        redraw::Shown {
            console,
            events,
            figures,
            tools,
        }
    }
}

/// The Mesa tip is only for a window WARP draws: never with a graphics card, and not once Mesa's
/// opengl32.dll is beside the exe. Mesa being here switches it off only when no fetch ran in this
/// run, as one that did finished too late for this window and a restart still makes it fast.
fn wants_mesa_tip(cpu_adapter: bool, mesa_beside_exe: bool, fetch: &crate::mesa::Fetch) -> bool {
    cpu_adapter && (!mesa_beside_exe || *fetch != crate::mesa::Fetch::Idle)
}

/// The notice and toast for a new Mesa fetch state, if it is worth one. `hidden` is the person's
/// "Don't show this again", which silences a failure.
fn mesa_notice(fetch: &crate::mesa::Fetch, hidden: bool) -> Option<(crate::notices::Tone, String)> {
    use crate::mesa::Fetch;
    use crate::notices::Tone;
    match fetch {
        Fetch::Ready => Some((Tone::Good, "Mesa is downloaded. Press Restart now on the dashboard, or close the app and open it again, and this window is drawn about ten times faster. Running servers keep running.".to_string())),
        Fetch::Failed(_) if hidden => None,
        Fetch::Failed(why) => Some((Tone::Bad, format!("Mesa couldn't be downloaded, so this window stays slow: {why}. Try again from the dashboard."))),
        Fetch::Idle | Fetch::Downloading(_) | Fetch::Unpacking => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mesa_tip_is_only_for_software_drawing_without_mesa() {
        use crate::mesa::Fetch;
        assert!(wants_mesa_tip(true, false, &Fetch::Idle));
        // Mesa is here but couldn't draw, as after --no-mesa.
        assert!(!wants_mesa_tip(true, true, &Fetch::Idle));
        // The wait before the window ran out and the download ended just before this window.
        assert!(wants_mesa_tip(true, true, &Fetch::Ready));
        assert!(wants_mesa_tip(true, true, &Fetch::Unpacking));
        // A graphics card drew it, or OpenGL did and there is no wgpu adapter (desktop::drawn).
        assert!(!wants_mesa_tip(false, false, &Fetch::Idle));
        assert!(!wants_mesa_tip(false, true, &Fetch::Ready));
    }

    #[test]
    fn the_mesa_notice_says_ready_and_failed_on_every_page() {
        use crate::mesa::Fetch;
        use crate::notices::Tone;
        for quiet in [Fetch::Idle, Fetch::Downloading(5), Fetch::Unpacking] {
            assert_eq!(mesa_notice(&quiet, false), None);
        }
        // Good news is told even when the failure note was hidden.
        let (tone, text) = mesa_notice(&Fetch::Ready, true).unwrap();
        assert!(
            tone == Tone::Good && text.contains("Restart now") && text.contains("Running servers keep running"),
            "{text}"
        );
        let failed = Fetch::Failed("status 404".to_string());
        let (tone, text) = mesa_notice(&failed, false).unwrap();
        assert!(
            tone == Tone::Bad && text.contains("status 404") && text.contains("Try again"),
            "{text}"
        );
        assert_eq!(mesa_notice(&failed, true), None);
    }
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    /// Counts the memory each thread holds, so a test sees the app's own use apart from other tests.
    struct Counting;

    thread_local! {
        /// Bytes held now, and the most held since the last reset.
        static HELD: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
    }

    thread_local! {
        /// Allocations made on this thread, for tests that count them.
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// Allocations this thread has made so far.
    pub(super) fn allocations_now() -> usize {
        ALLOCATIONS.with(Cell::get)
    }

    fn note(change: isize) {
        if change > 0 {
            let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        }
        let _ = HELD.try_with(|held| {
            let (now, most) = held.get();
            held.set((now + change, most.max(now + change)));
        });
    }

    // SAFETY: every call goes straight to the system allocator; only the count is added.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note(layout.size() as isize);
            // SAFETY: the caller's layout goes to the system allocator unchanged.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note(layout.size() as isize);
            // SAFETY: the caller's layout goes to the system allocator unchanged.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            note(-(layout.size() as isize));
            // SAFETY: `ptr` came from this allocator, which got it from System with this layout.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            note(size as isize - layout.size() as isize);
            // SAFETY: `ptr` came from this allocator, which got it from System with this layout.
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// Most memory the app's own data and drawing may take, about twice the 6 MB it took when set, so a change that grows it fails here.
    const MEMORY_BUDGET: isize = 12 << 20;

    #[test]
    fn every_page_draws_within_the_memory_budget() {
        HELD.with(|held| held.set((held.get().0, held.get().0)));
        let start = HELD.with(Cell::get).0;
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let draw = |app: &mut App| {
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| app.draw(ui)).textures_delta.clear();
            }
        };
        draw(&mut app);
        app.view = View::AppSettings;
        draw(&mut app);
        app.view = View::Server(0);
        let pages = [
            Page::Overview,
            Page::Stats,
            Page::Console,
            Page::Players,
            Page::GameSettings,
            Page::Launch,
            Page::Mods,
            Page::Live,
            Page::ServerApi,
            Page::Schedule,
            Page::Updates,
            Page::Messages,
            Page::Backups,
            Page::Alerts,
        ];
        for page in pages {
            app.open_page(page);
            draw(&mut app);
        }
        let after_pages = HELD.with(Cell::get).0 - start;
        // Going round every page again must not keep more: what a page holds is let go or reused.
        for page in pages {
            app.open_page(page);
            draw(&mut app);
        }
        let (now, most) = HELD.with(Cell::get);
        assert!(
            most - start < MEMORY_BUDGET,
            "drawing every page took {} MB at once",
            (most - start) >> 20
        );
        assert!(
            now - start < after_pages + (1 << 20),
            "a second round of pages kept {} KB more",
            (now - start - after_pages) >> 10
        );
    }

    // The tiny-button, shared-control and wrapping-row checks live in `guards.rs`, which reads every source file
    // from disk instead of a list kept here.

    #[test]
    fn server_controls_leave_room_for_the_title_in_every_state() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        apply(&ctx);
        const MOST: f32 = 470.0;
        let states = [
            State::Stopped,
            State::Starting,
            State::Running,
            State::Stopping,
            State::Updating,
            State::Installing,
            State::Busy,
        ];
        for state in states {
            app.engine.live()[0].state = state;
            app.engine.live()[0].countdown = (state == State::Stopping).then_some(90);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 600.0));
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut width = 0.0;
            ctx.run_ui(input, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    app.server_controls(ui, 0);
                    width = ui.min_rect().width();
                });
            })
            .textures_delta
            .clear();
            assert!(width <= MOST, "{state:?} needs {width}");
        }
    }

    #[test]
    fn drop_position_counts_tabs_above_the_mouse() {
        assert_eq!(drop_position(&[100.0, 160.0], 50.0), 0);
        assert_eq!(drop_position(&[100.0, 160.0], 130.0), 1);
        assert_eq!(drop_position(&[100.0, 160.0], 400.0), 2);
    }

    fn frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(200.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| app.rail(ui)).textures_delta.clear();
    }

    fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn right_click(ctx: &egui::Context, app: &mut App, pos: egui::Pos2, draw: &mut dyn FnMut(&mut App, &mut Ui)) {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 800.0));
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![],
            vec![egui::Event::PointerMoved(pos)],
            vec![press(true)],
            vec![press(false)],
            vec![],
            vec![],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            ctx.run_ui(input, |ui| draw(app, ui)).textures_delta.clear();
        }
    }

    /// What one headless frame drew: its text, and its accessible nodes as (role, name, greyed, where).
    pub(super) struct Drawn {
        pub text: String,
        pub nodes: Vec<(egui::accesskit::Role, String, bool, Option<egui::Rect>)>,
    }

    impl Drawn {
        /// The node with this name, the topmost and leftmost when several have it (the order of the tree is not the page's).
        pub(super) fn named(&self, name: &str) -> Option<&(egui::accesskit::Role, String, bool, Option<egui::Rect>)> {
            let at = |node: &&(egui::accesskit::Role, String, bool, Option<egui::Rect>)| {
                node.3.map_or((f32::MAX, f32::MAX), |rect| (rect.min.y, rect.min.x))
            };
            self.nodes
                .iter()
                .filter(|node| node.1 == name)
                .min_by(|a, b| at(a).partial_cmp(&at(b)).unwrap_or(std::cmp::Ordering::Equal))
        }

        /// The middle of the node with this name, where a click lands.
        pub(super) fn centre(&self, name: &str) -> egui::Pos2 {
            self.named(name)
                .and_then(|node| node.3)
                .unwrap_or_else(|| {
                    panic!(
                        "nothing named {name:?} on screen: {:?}",
                        self.nodes.iter().map(|n| n.1.as_str()).collect::<Vec<_>>()
                    )
                })
                .center()
        }
    }

    fn collect_text(shape: &egui::epaint::Shape, out: &mut String) {
        match shape {
            egui::epaint::Shape::Text(text) => {
                out.push_str(text.galley.text());
                out.push('\n');
            }
            egui::epaint::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_text(shape, out)),
            _ => {}
        }
    }

    /// Draws one frame of `draw` with `events`, and reports what it put on screen.
    pub(super) fn draw_headless(ctx: &egui::Context, size: Vec2, events: Vec<egui::Event>, draw: &mut dyn FnMut(&mut Ui)) -> Drawn {
        ctx.enable_accesskit();
        // A tenth of a second a frame, so what waits on the clock (a second click) can come round.
        let time = ctx.data_mut(|d| {
            let now = d.get_temp::<f64>(egui::Id::unique("headless-clock")).unwrap_or(0.0) + 0.1;
            d.insert_temp(egui::Id::unique("headless-clock"), now);
            now
        });
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            time: Some(time),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| draw(ui));
        output.textures_delta.clear();
        let mut text = String::new();
        output.shapes.iter().for_each(|clipped| collect_text(&clipped.shape, &mut text));
        let nodes = output.platform_output.accesskit_update.map_or_else(Vec::new, |update| {
            update
                .nodes
                .into_iter()
                .map(|(_, node)| {
                    let bounds = node
                        .bounds()
                        .map(|b| egui::Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32)));
                    (node.role(), node.label().unwrap_or_default().to_owned(), node.is_disabled(), bounds)
                })
                .collect()
        });
        Drawn { text, nodes }
    }

    /// Presses and lets go of the node named `name`, over the frames a pointer needs. Returns the last frame.
    pub(super) fn click_named(ctx: &egui::Context, size: Vec2, name: &str, draw: &mut dyn FnMut(&mut Ui)) -> Drawn {
        let at = draw_headless(ctx, size, Vec::new(), draw).centre(name);
        click_pos(ctx, size, at, draw)
    }

    /// The same at a place on screen.
    pub(super) fn click_pos(ctx: &egui::Context, size: Vec2, at: egui::Pos2, draw: &mut dyn FnMut(&mut Ui)) -> Drawn {
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw_headless(ctx, size, vec![egui::Event::PointerMoved(at)], draw);
        draw_headless(ctx, size, vec![press(true)], draw);
        draw_headless(ctx, size, vec![press(false)], draw);
        draw_headless(ctx, size, Vec::new(), draw)
    }

    /// Bytes this thread holds now.
    pub(super) fn held_now() -> isize {
        HELD.with(Cell::get).0
    }

    pub(super) fn test_app(ctx: &egui::Context) -> App {
        // Settings of its own, never read from disk, where other tests running alongside save theirs: the
        // two servers a screenshot run shows, each with its own id as a loaded file gives them.
        let servers = vec![
            Server {
                name: "The Island PvE".into(),
                endpoint: crate::config::new_id(),
                ..Server::default()
            },
            Server {
                name: "Ragnarok Cluster".into(),
                map: "Ragnarok_WP".into(),
                port: 7779,
                rcon_port: 27021,
                endpoint: crate::config::new_id(),
                ..Server::default()
            },
        ];
        let config = Config {
            servers,
            no_save: true,
            ..Config::default()
        };
        let mut app = App::with_config(ctx, config, Some(PathBuf::from("unused.png")), None);
        while app.engine.config().servers.len() < 2 {
            app.engine.add_server(Server::default());
        }
        app.view = View::Home;
        app
    }

    /// Runs `step` on another thread until it calls the pause it is given, and returns once it has. It goes on when
    /// the returned sender sends or is dropped.
    pub(super) fn paused<T: Send + 'static>(
        step: impl FnOnce(&dyn Fn()) -> T + Send + 'static,
    ) -> (std::thread::JoinHandle<T>, std::sync::mpsc::Sender<()>) {
        let (reached, at_pause) = std::sync::mpsc::channel();
        let (go, resume) = std::sync::mpsc::channel::<()>();
        let job = std::thread::spawn(move || {
            step(&|| {
                let _ = reached.send(());
                let _ = resume.recv();
            })
        });
        at_pause.recv().unwrap();
        (job, go)
    }

    /// The window the pop-up and page tests draw in.
    pub(super) const TALL: Vec2 = Vec2::new(1200.0, 1400.0);

    /// Draws the pop-up for long enough that a slip guard has passed.
    pub(super) fn dialog_frames(ctx: &egui::Context, app: &mut App) -> Drawn {
        for _ in 0..6 {
            draw_headless(ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()));
        }
        draw_headless(ctx, TALL, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()))
    }

    /// Clicks the pop-up's button `name`, then the one it turns into if it asks again. Returns what the pop-up
    /// said before the first click, and the armed button's name if there was one.
    pub(super) fn confirm_named(ctx: &egui::Context, app: &mut App, name: &str) -> (String, Option<String>) {
        let before = dialog_frames(ctx, app);
        let known: Vec<String> = before.nodes.iter().map(|node| node.1.clone()).collect();
        click_named(ctx, TALL, name, &mut |ui| app.show_dialog(ui.ctx()));
        let armed = dialog_frames(ctx, app);
        let again = armed
            .nodes
            .iter()
            // A copy already in progress can finish between frames. Its background
            // action is optional, and never a second confirmation.
            .find(|node| node.0 == egui::accesskit::Role::Button && node.1 != "Run in background" && !known.contains(&node.1))
            .map(|node| node.1.clone());
        let again = again.filter(|_| app.dialog.is_some());
        if let Some(again) = &again {
            click_named(ctx, TALL, again, &mut |ui| app.show_dialog(ui.ctx()));
        }
        (before.text, again)
    }

    fn rail_at(ctx: &egui::Context, app: &mut App, window: f32, events: Vec<egui::Event>) -> f32 {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(window, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        let mut width = 0.0;
        ctx.run_ui(input, |ui| width = app.rail_panel(ui)).textures_delta.clear();
        width
    }

    /// Runs long enough for the slide to finish.
    fn settled_rail(ctx: &egui::Context, app: &mut App, window: f32) -> f32 {
        (0..40).map(|_| rail_at(ctx, app, window, Vec::new())).last().unwrap()
    }

    fn click_rail_toggle(ctx: &egui::Context, app: &mut App) -> f32 {
        let pos = app.rail_toggle.expect("the button should be showing").center();
        rail_at(ctx, app, 1280.0, vec![egui::Event::PointerMoved(pos)]);
        rail_at(ctx, app, 1280.0, vec![button(pos, true)]);
        rail_at(ctx, app, 1280.0, vec![button(pos, false)]);
        settled_rail(ctx, app, 1280.0)
    }

    #[test]
    fn cached_ui120_the_rail_and_the_overview_show_what_another_thread_changed_in_the_next_frame() {
        type Change = fn(&mut Config);
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        let changes: [Change; 8] = [
            |_| {},
            |c| c.servers[0].name = "Renamed".into(),
            |c| c.tab_style = 3,
            |c| c.servers[1].session_name = "Night".into(),
            |c| c.servers[1].map = "Aberration_WP".into(),
            |c| c.move_tab(0, 1),
            |c| c.tabs_locked = true,
            |c| c.servers.swap(0, 1),
        ];
        for (at, change) in changes.into_iter().enumerate() {
            // Tests alongside may count an edit of their own in between, so not always the first time.
            assert!(
                (0..1000).any(|_| Arc::ptr_eq(&app.rail_copy(), &app.rail_copy())),
                "with nothing changed it isn't worked out again"
            );
            for _ in 0..3 {
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.rail(ui));
                draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.overview(ui, 1));
            }
            let engine = app.engine.clone();
            std::thread::spawn(move || change(&mut engine.config())).join().unwrap();
            let expected: Vec<String> = {
                let config = app.engine.config();
                config
                    .tab_order()
                    .into_iter()
                    .map(|i| format!("{}, Needs folder", tab_label(&config.servers[i], config.tab_style)))
                    .collect()
            };
            let mut rail = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.rail(ui)).nodes;
            rail.retain(|node| expected.contains(&node.1));
            rail.sort_by(|a, b| a.3.map_or(0.0, |r| r.top()).total_cmp(&b.3.map_or(0.0, |r| r.top())));
            assert_eq!(rail.iter().map(|node| node.1.clone()).collect::<Vec<_>>(), expected, "change {at}");
            let search = format!(
                "Search for \"{}\" in the Unofficial list",
                app.engine.config().servers[1].session_name
            );
            let page = draw_headless(&ctx, TALL, Vec::new(), &mut |ui| app.overview(ui, 1)).text;
            assert!(page.replace('\n', " ").contains(&search), "change {at}: {search} in {page}");
        }
    }

    #[test]
    fn the_rail_expands_to_show_names_and_goes_back_exactly() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().rail_wide = false;
        assert_eq!(settled_rail(&ctx, &mut app, 1280.0), RAIL_NARROW);
        assert_eq!(app.tab_rects[0].1.width(), RAIL_ICON);

        assert_eq!(click_rail_toggle(&ctx, &mut app), RAIL_WIDE);
        assert!(
            app.engine.config().rail_wide && app.engine.config_edit_due().is_some(),
            "the choice must be saved"
        );
        let row = app.tab_rects[0].1;
        assert_eq!(row.width(), RAIL_WIDE - RAIL_NARROW + RAIL_ICON);
        assert!(row.right() < RAIL_WIDE, "rows must stay inside the rail");
        assert!(
            row.left() + RAIL_ICON + RAIL_GAP + RAIL_TEXT < row.right(),
            "names must stay inside their row"
        );

        assert_eq!(click_rail_toggle(&ctx, &mut app), RAIL_NARROW);
        assert!(!app.engine.config().rail_wide);
        assert_eq!(app.tab_rects[0].1.width(), RAIL_ICON);
    }

    #[test]
    fn a_small_window_keeps_the_rail_narrow_so_pages_keep_their_room() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().rail_wide = true;
        assert_eq!(settled_rail(&ctx, &mut app, 1000.0), RAIL_NARROW);
        assert!(app.rail_toggle.is_none(), "a button that does nothing must not show");
        assert_eq!(settled_rail(&ctx, &mut app, WIDE_ENOUGH_FOR_NAMES), RAIL_WIDE);
        assert!(app.rail_toggle.is_some());
    }

    #[test]
    fn locked_tabs_cannot_be_dragged() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().tabs_locked = true;
        frame(&ctx, &mut app, Vec::new());
        frame(&ctx, &mut app, Vec::new());
        let start = app.tab_rects[0].1.center();
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(start)]);
        frame(&ctx, &mut app, vec![button(start, true)]);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(start + Vec2::new(0.0, 80.0))]);
        assert_eq!(app.dragging, None);
    }

    #[test]
    fn setting_pages_only_lock_when_asked_and_while_running() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.page = Page::GameSettings;
        app.engine.config().lock_while_running = false;
        app.engine.live()[0].state = State::Running;
        assert!(!app.page_can_lock(0));
        app.engine.config().lock_while_running = true;
        assert!(app.page_can_lock(0));
        app.page = Page::Console;
        assert!(!app.page_can_lock(0), "the console stays usable");
        app.page = Page::GameSettings;
        app.unlocked = app.endpoint_of(0);
        app.forget_unlock();
        assert!(app.unlocked.is_some(), "the unlock lasts while the server runs");
        app.engine.live()[0].state = State::Stopped;
        assert!(!app.page_can_lock(0));
        app.forget_unlock();
        assert_eq!(app.unlocked, None, "stopping the server locks it again");
    }

    #[test]
    fn close_asks_while_a_backup_runs() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        let close = || {
            let mut raw = egui::RawInput::default();
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
            raw
        };
        ctx.run_ui(close(), |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(app.dialog.is_none(), "idle and stopped, the app just closes");
        assert!(!app.backups_running());
        // A stopped server's backup runs detached and leaves the server Stopped.
        app.engine.live()[0].backing_up = true;
        assert!(app.backups_running());
        ctx.run_ui(close(), |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(matches!(app.dialog, Some(dialogs::Dialog::ConfirmClose)));
        app.dialog = None;
        app.engine.live()[0].backing_up = false;
        // So does a settings zip started by hand, wherever the user is by now.
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        app.backups.settings_job = Some(done.clone());
        assert!(app.backups_running());
        done.store(true, std::sync::atomic::Ordering::Release);
        assert!(!app.backups_running());
        // And a timed settings zip, which no page tracks.
        let timed = app.engine.settings_zip_started();
        assert!(app.backups_running());
        drop(timed);
        assert!(!app.backups_running());
    }

    #[test]
    fn a_refusal_made_after_the_first_drain_still_holds_the_close() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        // The worker refused and finished between the drain and the pending check.
        app.engine
            .fail_folder_for_test("one", "Another server already uses that folder. Pick a different one.");
        app.reopen = true;
        let mut held = false;
        ctx.run_ui(egui::RawInput::default(), |ui| held = app.settle_folder_close(ui.ctx()))
            .textures_delta
            .clear();
        assert!(held && !app.reopen, "the close stays off");
        ctx.run_ui(egui::RawInput::default(), |ui| held = app.settle_folder_close(ui.ctx()))
            .textures_delta
            .clear();
        assert!(!held, "seen once");
    }

    #[test]
    fn a_refused_folder_calls_off_the_restart_too() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        // The folder was refused by a worker, whichever way it was committed (focus lost, or the close itself).
        app.engine
            .fail_folder_for_test("one", "Another server already uses that folder. Pick a different one.");
        (app.reopen, app.elevate_after_close, app.close_after_folder) = (true, true, true);
        app.close_confirmed = true;
        ctx.run_ui(egui::RawInput::default(), |ui| app.close_when_folder_checked(ui.ctx()))
            .textures_delta
            .clear();
        assert!(!app.reopen && !app.elevate_after_close && !app.close_after_folder);
        assert!(!app.close_confirmed, "the next close asks again");
    }

    #[test]
    fn a_close_called_off_by_the_folder_check_asks_again_next_time() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.close_confirmed = true;
        app.engine
            .fail_folder_for_test("one", "Another server already uses that folder. Pick a different one.");
        ctx.run_ui(egui::RawInput::default(), |ui| {
            app.settle_folder_close(ui.ctx());
        })
        .textures_delta
        .clear();
        assert!(!app.close_confirmed);
        app.engine.live()[0].state = State::Running;
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
        assert!(
            matches!(app.dialog, Some(dialogs::Dialog::ConfirmClose)),
            "with a server running the question is asked"
        );
    }

    #[test]
    fn twins_sharing_a_folder_unlock_separately() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().lock_while_running = true;
        for server in &mut app.engine.config().servers {
            server.folder = "C:/Shared".into();
        }
        app.engine.live()[0].state = State::Running;
        app.engine.live()[1].state = State::Running;
        app.unlocked = app.endpoint_of(0);
        assert!(!app.settings_locked(0));
        assert!(app.settings_locked(1), "unlocking one profile leaves its twin locked");
        // The unlock isn't forgotten because the first server with that folder is stopped.
        app.unlocked = app.endpoint_of(1);
        app.engine.live()[0].state = State::Stopped;
        app.forget_unlock();
        assert!(app.unlocked.is_some(), "the unlocked twin still runs");
        // Typed text stays with the profile it was typed for.
        let (first, second) = (app.endpoint_of(0).unwrap(), app.endpoint_of(1).unwrap());
        assert_ne!(first, second);
        let mut kept = HashMap::new();
        let mut console = console::ConsoleState::default();
        console.switch_to(first.clone(), &mut kept);
        console.switch_to(second, &mut kept);
        assert!(kept.contains_key(&first) && kept.len() == 1);
    }

    #[test]
    fn a_settings_pop_up_closes_once_its_server_locks() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.engine.config().lock_while_running = true;
        let show = |app: &mut App| {
            ctx.run_ui(egui::RawInput::default(), |ui| app.show_dialog(ui.ctx()))
                .textures_delta
                .clear()
        };
        app.dialog = Some(dialogs::Dialog::ResetPage { index: 0, group: 0 });
        show(&mut app);
        assert!(app.dialog.is_some(), "a stopped server's pop-up stays open");
        app.engine.live()[0].state = State::Running;
        show(&mut app);
        assert!(app.dialog.is_none(), "its confirm can't run once the server locks");
        app.unlocked = app.endpoint_of(0);
        app.dialog = Some(dialogs::Dialog::ResetPage { index: 0, group: 0 });
        show(&mut app);
        assert!(app.dialog.is_some(), "an unlocked server's pop-up stays open");
        app.dialog = Some(dialogs::Dialog::Notice("hi".into()));
        app.unlocked = None;
        show(&mut app);
        assert!(app.dialog.is_some(), "pop-ups that change no settings are left alone");
    }

    /// Draws the open server page as the window does, and returns where its controls were.
    fn page_at(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> Vec<egui::WidgetRect> {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 500.0));
        let input = egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| app.draw_page(ui, 0)).textures_delta.clear();
        ctx.viewport(|v| v.prev_pass.widgets.layers().flat_map(|(_, rects)| rects.iter().cloned()).collect())
    }

    /// A page locked because its server runs, drawn until what it reads in the background has come.
    fn locked_page(ctx: &egui::Context, page: Page) -> (App, Vec<egui::WidgetRect>) {
        let mut app = test_app(ctx);
        app.page = page;
        // This fixture must be editable once unlocked. A profile without a folder
        // stays read-only and offers a separate route to Overview.
        app.engine.config().servers[0].folder = std::env::temp_dir().join(crate::config::new_id()).display().to_string();
        app.engine.config().lock_while_running = true;
        app.engine.live()[0].state = State::Running;
        let mut widgets = Vec::new();
        for _ in 0..40 {
            widgets = page_at(ctx, &mut app, Vec::new());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.page_locked(0));
        (app, widgets)
    }

    fn clickable(widgets: &[egui::WidgetRect]) -> Vec<egui::WidgetRect> {
        let mut found: Vec<egui::WidgetRect> = widgets.iter().filter(|w| w.enabled && w.sense.senses_click()).cloned().collect();
        found.sort_by(|a, b| (a.rect.top(), a.rect.left()).partial_cmp(&(b.rect.top(), b.rect.left())).unwrap());
        found
    }

    /// The banner's Unlock button: the right-most control in the banner along the top.
    fn unlock_button(widgets: &[egui::WidgetRect]) -> egui::Rect {
        clickable(widgets)
            .into_iter()
            .filter(|w| w.rect.top() < 40.0)
            .max_by(|a, b| a.rect.right().total_cmp(&b.rect.right()))
            .expect("an Unlock button")
            .rect
    }

    fn click_at(ctx: &egui::Context, app: &mut App, pos: egui::Pos2) -> Vec<egui::WidgetRect> {
        page_at(ctx, app, vec![egui::Event::PointerMoved(pos)]);
        page_at(ctx, app, vec![button(pos, true)]);
        page_at(ctx, app, vec![button(pos, false)]);
        page_at(ctx, app, Vec::new())
    }

    fn scroll_locked_page(ctx: &egui::Context, app: &mut App) -> Vec<egui::WidgetRect> {
        let middle = egui::pos2(500.0, 300.0);
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -400.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        };
        page_at(ctx, app, vec![egui::Event::PointerMoved(middle), wheel]);
        (0..60).map(|_| page_at(ctx, app, Vec::new())).last().unwrap()
    }

    #[test]
    fn a_locked_page_still_scrolls_and_switches_tabs() {
        let ctx = egui::Context::default();
        let (mut app, before) = locked_page(&ctx, Page::Launch);
        let after = scroll_locked_page(&ctx, &mut app);
        assert!(
            before
                .iter()
                .any(|w| after.iter().any(|a| a.id == w.id && a.rect.top() < w.rect.top() - 50.0)),
            "the wheel must scroll a locked page"
        );

        let (mut app, widgets) = locked_page(&ctx, Page::GameSettings);
        app.tab = 0;
        // The tabs are the first row of five or more clickable labels, under the banner.
        let found = clickable(&widgets);
        let row = found
            .iter()
            .map(|w| w.rect.top())
            .find(|top| found.iter().filter(|w| w.rect.top() == *top).count() >= 5)
            .expect("a row of tabs");
        let tabs: Vec<_> = found.iter().filter(|w| w.rect.top() == row).collect();
        click_at(&ctx, &mut app, tabs[1].rect.center());
        assert_eq!(app.tab, 1, "the tabs must still switch while locked");
    }

    #[test]
    fn nothing_changes_on_a_locked_page_until_it_is_unlocked() {
        let ctx = egui::Context::default();
        for page in [Page::Launch, Page::GameSettings] {
            let (mut app, widgets) = locked_page(&ctx, page);
            let saved = serde_json::to_string(&app.engine.config().servers[0]).unwrap();
            let unlock = unlock_button(&widgets);
            for y in (0..20).map(|row| row as f32 * 25.0 + 12.0) {
                for x in (0..40).map(|column| column as f32 * 25.0 + 12.0) {
                    let pos = egui::pos2(x, y);
                    if unlock.expand(4.0).contains(pos) {
                        continue;
                    }
                    click_at(&ctx, &mut app, pos);
                    page_at(&ctx, &mut app, vec![egui::Event::Text("7".into())]);
                    // Only the Settings tab, as the others have buttons that open Explorer.
                    app.tab = 0;
                }
            }
            assert_eq!(
                serde_json::to_string(&app.engine.config().servers[0]).unwrap(),
                saved,
                "a locked page changed a setting"
            );
            assert!(app.engine.config_edit_due().is_none() && app.unlocked.is_none());

            // The sweep can open the read-only comparison over the banner. Dismiss it
            // before locating Unlock in the current layout, keeping the same search and filters.
            for pressed in [true, false, true, false] {
                page_at(
                    &ctx,
                    &mut app,
                    vec![egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            let current = page_at(&ctx, &mut app, vec![]);
            let unlock = unlock_button(&current);
            let enabled_before = clickable(&current).len();
            let unlocked = click_at(&ctx, &mut app, unlock.center());
            assert!(!app.page_locked(0), "Unlock must unlock");
            assert!(clickable(&unlocked).len() > enabled_before, "Unlock must turn the controls back on");
        }
        // Once unlocked, a control that was off changes the server again.
        let (mut app, _) = locked_page(&ctx, Page::Launch);
        // Network stays disabled on a running server. Bring the editable Players controls into view.
        let widgets = scroll_locked_page(&ctx, &mut app);
        let was_on: Vec<egui::Id> = clickable(&widgets).iter().map(|w| w.id).collect();
        let unlocked = click_at(&ctx, &mut app, unlock_button(&widgets).center());
        assert!(!app.page_locked(0));
        let before = serde_json::to_string(&app.engine.config().servers[0]).unwrap();
        for control in clickable(&unlocked).iter().filter(|w| !was_on.contains(&w.id)) {
            click_at(&ctx, &mut app, control.rect.center());
            if app.engine.config_edit_due().is_some() {
                assert_ne!(serde_json::to_string(&app.engine.config().servers[0]).unwrap(), before);
                return;
            }
        }
        panic!("no control changed anything after Unlock");
    }

    #[test]
    fn tabs_and_the_title_follow_the_chosen_style() {
        let mut server = Server {
            name: "Alpha".into(),
            map: "TheIsland_WP".into(),
            session_name: "PvE".into(),
            ..Default::default()
        };
        let all: Vec<String> = (0..TAB_STYLES.len() as u8).map(|style| tab_label(&server, style)).collect();
        let expected = [
            "Alpha",
            "Alpha (The Island)",
            "PvE",
            "PvE (The Island)",
            "The Island",
            "Alpha, PvE (The Island)",
            "The Island: PvE, Alpha",
        ];
        assert_eq!(all, expected);
        server.session_name = "  ".into();
        assert_eq!(tab_label(&server, 2), "No session name");
        server.session_name = "Alpha".into();
        assert_eq!(
            (tab_label(&server, 5), tab_label(&server, 6)),
            ("Alpha (The Island)".into(), "The Island: Alpha".into()),
            "a session named like the server is said once"
        );
        server.session_name = "  ".into();
        let now = chrono::Local::now();
        server.dynamic_profiles = vec![crate::config::DynamicProfile {
            name: "Weekend".into(),
            ..Default::default()
        }];
        server.dynamic_override = "Weekend".into();
        server.dynamic_override_until = Some(now.timestamp() + 600);
        assert_eq!(
            title_label(&server, 0, now),
            "Alpha",
            "live rates only show while live settings are on"
        );
        server.dynamic_enabled = true;
        assert_eq!(title_label(&server, 0, now), "Alpha, event rates: Weekend");

        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.update_title(&ctx);
        assert_eq!(app.window_title, APP_TITLE);
        app.engine.config().title_style = 0;
        let name = app.engine.config().servers[0].name.clone();
        app.view = View::Server(0);
        app.update_title(&ctx);
        assert_eq!(app.window_title, format!("{name} - {APP_TITLE}"));
    }

    #[test]
    fn right_clicking_a_server_tab_opens_its_menu() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        frame(&ctx, &mut app, Vec::new());
        frame(&ctx, &mut app, Vec::new());
        let pos = app.tab_rects[0].1.center();
        right_click(&ctx, &mut app, pos, &mut |app, ui| app.rail(ui));
        assert!(egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn right_clicking_a_server_on_the_home_page_opens_its_menu() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let pos = egui::Pos2::new(120.0, 0.0);
        let mut draw = |app: &mut App, ui: &mut Ui| app.home(ui);
        right_click(&ctx, &mut app, pos, &mut draw);
        assert!(!egui::Popup::is_any_open(&ctx), "the page heading has no menu");
        let card = app.card_rects[0].center();
        right_click(&ctx, &mut app, card, &mut draw);
        assert!(egui::Popup::is_any_open(&ctx));
    }

    #[test]
    fn dragging_a_server_down_the_rail_moves_it() {
        let ctx = egui::Context::default();
        // A screenshot app starts nothing. Other tests share its settings file, so start from a known list.
        let mut app = App::with_context(&ctx, Some(PathBuf::from("unused.png")), None);
        while app.engine.config().servers.len() < 3 {
            app.engine.add_server(Server::default());
        }
        frame(&ctx, &mut app, Vec::new());
        frame(&ctx, &mut app, Vec::new());
        let order = app.engine.config().tab_order();
        let first = order[0];
        let start = app.tab_rects[0].1.center();
        let end = app.tab_rects.last().unwrap().1.center() + Vec2::new(0.0, 20.0);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(start)]);
        frame(&ctx, &mut app, vec![button(start, true)]);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(start + Vec2::new(0.0, 30.0))]);
        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(end)]);
        assert_eq!(app.dragging, Some(first));
        frame(&ctx, &mut app, vec![button(end, false)]);
        frame(&ctx, &mut app, Vec::new());
        assert_eq!(app.dragging, None);
        let moved = app.engine.config().tab_order();
        assert_eq!(moved.last(), Some(&first), "the first server should now be last");
        assert!(app.view == View::Home, "a drag must not open the server");
    }
}
