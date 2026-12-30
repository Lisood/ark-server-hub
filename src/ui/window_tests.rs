//! Drives the whole window with no screen: real frames, real clicks and keys, and the tree a screen reader gets.
use super::dialogs::Dialog;
use super::tests::test_app;
use super::*;
use crate::paths::own_dir;
use egui::accesskit::{Action, Live, Toggled};
use egui::{Event, Key, Modifiers, Pos2, Rect, Role, ViewportCommand};

mod automation;
mod backups;
mod general;
mod import;
mod notices;
mod pictures;
mod restore;
mod settings;

#[test]
fn go_to_finds_tasks_asks_which_server_and_leaves_confirmations_alone() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.frames(5);
    w.key(Key::K, Modifiers::COMMAND);
    w.frames(4);
    assert!(w.app.quick_nav.is_some());
    w.frame(vec![Event::Text("ports".into())]);
    w.key(Key::Enter, Modifiers::NONE);
    w.frames(3);
    w.frame(vec![Event::Text("Ragnarok".into())]);
    w.key(Key::Enter, Modifiers::NONE);
    assert!(w.app.view == View::Server(1) && w.app.page == Page::Launch);
    w.frames(3);
    w.press("Go to");
    w.frames(3);
    assert!(w.app.quick_nav.is_some(), "clicking the title bar should open the picker");
    w.frame(vec![Event::Text("Discord bot".into())]);
    assert!(
        w.find("Discord bot, App settings").is_some(),
        "the picker should filter settings tabs"
    );
    w.key(Key::Enter, Modifiers::NONE);
    assert!(w.app.view == View::AppSettings && w.app.tab == app_settings::BOT_TAB);
    w.frames(4);
    w.press("Go to");
    w.key(Key::Escape, Modifiers::NONE);
    assert!(w.app.quick_nav.is_none() && w.app.view == View::AppSettings);
    w.app.dialog = Some(Dialog::ConfirmClose);
    w.frames(4);
    w.key(Key::K, Modifiers::COMMAND);
    assert!(w.app.quick_nav.is_none() && matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
}

#[test]
fn go_to_opens_specific_tabs_even_when_picking_a_server_first() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.frames(5);
    for (query, page, tab) in [
        ("whitelist players", Page::Players, 3),
        ("unban", Page::Players, 2),
        ("Wipes", Page::Schedule, 1),
        ("wild dinos", Page::Schedule, 1),
        ("Events", Page::Schedule, 2),
        ("restart schedule", Page::Schedule, 0),
        ("mod updates", Page::Mods, 0),
        ("automatic server updates", Page::Updates, 0),
        ("keep this server running", Page::Updates, 0),
        ("countdowns", Page::Messages, 0),
        ("install game updates automatically", Page::Updates, 0),
        ("profiles backup", Page::Backups, 1),
        ("Game.ini", Page::GameSettings, 1),
        ("chat", Page::Console, 1),
        ("automation messages", Page::Messages, 0),
        ("automation alerts", Page::Alerts, 0),
        ("world launch options", Page::Launch, 0),
        ("world mod updates", Page::Mods, 0),
        ("scheduled messages", Page::Messages, 1),
    ] {
        w.key(Key::K, Modifiers::COMMAND);
        w.frames(4);
        w.frame(vec![Event::Text(query.into())]);
        w.key(Key::Enter, Modifiers::NONE);
        if w.app.view == View::Home {
            w.frames(4);
            w.frame(vec![Event::Text("Ragnarok".into())]);
            w.key(Key::Enter, Modifiers::NONE);
        }
        w.frames(4);
        assert!(w.app.view == View::Server(1) && w.app.page == page && w.app.tab == tab, "{query}");
    }
}

#[test]
fn go_to_follows_the_highlighted_server_and_rejects_a_replacement() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.frames(5);
    w.app.open_guide_task(Page::Messages, 1, "Scheduled messages");
    w.frames(5);
    w.key(Key::ArrowDown, Modifiers::NONE);
    let chosen = w.app.endpoint_of(1);
    w.app.engine.config().servers.swap(0, 1);
    w.key(Key::Enter, Modifiers::NONE);
    assert_eq!(w.app.endpoint_of(0), chosen);
    assert!(w.app.view == View::Server(0) && w.app.page == Page::Messages && w.app.tab == 1);

    w.app.view = View::Home;
    w.app.open_guide_task(Page::Updates, 0, "Updates and crashes");
    w.frames(5);
    w.app.engine.config().servers[0].endpoint = crate::config::new_id();
    w.key(Key::Enter, Modifiers::NONE);
    assert!(w.app.view == View::Home && w.app.quick_nav.is_some());
}

#[test]
fn a_new_dashboard_has_one_way_to_add_a_server_and_no_bulk_actions_in_the_toolbar() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.preview("empty-home");
    w.frames(5);
    assert!(w.find("Start all").is_none());
    assert!(w.find("More").is_some());
    w.press("Add server");
    assert!(w.app.wizard.is_some());
}

#[test]
fn welcome_art_is_small_reused_and_released_when_hidden() {
    let mut w = Window::new();
    w.settle();
    assert!(Art::FirstServer.cached(&w.ctx).is_none());
    w.app.preview("empty-home");
    w.settle();
    let art = Art::FirstServer.cached(&w.ctx).unwrap();
    assert_eq!(art.size(), [192, 192]);
    let id = art.id();
    w.frames(4);
    assert_eq!(Art::FirstServer.cached(&w.ctx).unwrap().id(), id);
    w.size = SMALLEST_PAGE;
    w.settle();
    assert!(Art::FirstServer.cached(&w.ctx).is_none());
    w.size = Vec2::new(1280.0, 800.0);
    w.settle();
    assert!(Art::FirstServer.cached(&w.ctx).is_some());
    w.app.view = View::AppSettings;
    w.settle();
    assert!(Art::FirstServer.cached(&w.ctx).is_none());
}

#[test]
fn compact_console_keeps_spoken_action_names_and_releases_its_icon_sheet() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.preview("console:1");
    w.frames(5);
    let sheet = Art::Actions.cached(&w.ctx).unwrap();
    for name in ["Say", "Broadcast"] {
        let button = w.named(name);
        assert!(button.disabled, "{name} must still be disabled with no message");
        assert!(button.rect.right() <= w.size.x && button.rect.bottom() <= w.size.y, "{name}");
    }
    w.press("Live output");
    w.frames(3);
    assert!(w.named("Send").disabled);
    assert_eq!(Art::Actions.cached(&w.ctx).unwrap().id(), sheet.id());
    w.press("Log files");
    w.frames(3);
    assert!(Art::Actions.cached(&w.ctx).is_none());
    assert!(w.named("Open a file...").focusable);
}

#[test]
fn illustrations_leave_room_for_host_setup_and_mod_actions() {
    let mut w = Window::new();
    w.app.preview("hosts");
    w.frames(5);
    assert!(Art::RemoteHost.cached(&w.ctx).is_some());
    w.press("Host runs Linux");
    w.frames(3);
    assert!(w.named("Copy command").focusable);
    w.size = SMALLEST_PAGE;
    w.frames(5);
    assert!(Art::RemoteHost.cached(&w.ctx).is_none());
    assert!(w.named("Add and connect").rect.bottom() <= w.size.y);
    w.press("Close");
    w.app.preview("mods");
    w.size = Vec2::new(1280.0, 800.0);
    w.frames(5);
    assert!(Art::Mods.cached(&w.ctx).is_some());
    assert!(w.named("Browse CurseForge").focusable);
    w.app.view = View::Home;
    w.frames(2);
    assert!(Art::Mods.cached(&w.ctx).is_none());
}

#[test]
fn illustrations_only_show_the_archive_for_an_idle_empty_world() {
    let dir = own_dir("world-art");
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder.clear();
    w.app.preview("backups");
    w.frames(4);
    assert!(Art::WorldBackup.cached(&w.ctx).is_none());
    w.app.engine.config().servers[0].folder = dir.display().to_string();
    w.settle();
    assert!(Art::WorldBackup.cached(&w.ctx).is_some());
    assert!(w.named("Review backup schedule").focusable);
    w.app.engine.live()[0].backing_up = true;
    w.frames(2);
    assert!(Art::WorldBackup.cached(&w.ctx).is_none());
    w.app.engine.live()[0].backing_up = false;
    let path = w.app.engine.config().servers[0].backups_dir();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "a file in place of the folder").unwrap();
    w.settle();
    assert!(Art::WorldBackup.cached(&w.ctx).is_none());
    assert!(w.nodes.iter().any(|n| n.name.contains("Could not read all world backups")));
    assert!(w.find("Choose backup folder").is_some());
    w.app.engine.config().servers[0].backup_dir = dir.join("missing-drive").display().to_string();
    w.settle();
    assert!(Art::WorldBackup.cached(&w.ctx).is_none());
    assert!(w.nodes.iter().any(|n| n.name.contains("Could not read all world backups")));
}

#[test]
fn dashboard_more_keeps_the_server_after_reordering_and_closes_on_replacement() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.engine.config().servers[1].name = "The Island PvE 2".into();
    w.settle();
    let more = "More for The Island PvE 2";
    assert!(w.named(more).focusable);
    let reached = (0..60).any(|_| {
        w.key(Key::Tab, Modifiers::NONE);
        w.ctx
            .memory(|m| m.focused())
            .and_then(|id| w.ctx.read_response(id))
            .is_some_and(|r| r.rect.center().distance(w.named(more).rect.center()) < 1.0)
    });
    assert!(reached, "Tab missed the second row's menu");
    w.key(Key::Enter, Modifiers::NONE);
    w.frames(3);
    assert!(w.app.view == View::Home);
    assert!(w.find("Open server").is_some(), "Enter on the second row must open its menu");
    w.key(Key::Escape, Modifiers::NONE);
    w.frames(3);
    assert!(w.app.view == View::Home && w.find("Open server").is_none());
    let focus = w.ctx.memory(|m| m.focused()).and_then(|id| w.ctx.read_response(id));
    assert!(
        focus.is_some_and(|r| r.rect.center().distance(w.named(more).rect.center()) < 1.0),
        "Escape should return to the menu trigger"
    );
    w.press(more);
    w.app.engine.config().move_tab(1, 0);
    w.settle();
    assert!(w.named(more).rect.top() < w.named("More for The Island PvE").rect.top());
    assert!(w.find("Open server").is_some(), "an open menu should follow its server");
    w.press("Open server");
    assert!(w.app.view == View::Server(1));
    w.app.view = View::Home;
    w.settle();
    w.press(more);
    assert!(w.find("Open server").is_some());
    w.app.engine.config().servers[1].endpoint = crate::config::new_id();
    w.settle();
    assert!(w.app.view == View::Home && w.find("Open server").is_none());
}

#[test]
fn unresponsive_server_has_the_same_status_in_navigation_and_actions() {
    let mut w = Window::new();
    {
        let mut live = w.app.engine.live();
        live[0].state = State::Running;
        live[0].not_responding = true;
    }
    for width in [860.0, 1000.0, 1180.0, 1280.0] {
        w.size.x = width;
        w.settle();
        assert_eq!(w.named("The Island PvE, Not responding").role, Role::Tab);
        let status = w.named("Not responding").rect;
        let menu = w.named("More for The Island PvE").rect;
        assert!(
            status.right() <= menu.left() && menu.right() <= width / w.ctx.zoom_factor(),
            "{width}: {status:?}, {menu:?}"
        );
    }
    w.press("More for The Island PvE");
    assert!(w
        .nodes
        .iter()
        .any(|n| n.role == Role::Label && n.name == "The Island PvE, Not responding"));
    w.press("Open server");
    w.settle();
    assert!(w.find("Not responding").is_some());
}

#[test]
fn missing_folder_routes_to_setup_and_does_not_offer_a_doomed_install() {
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder.clear();
    w.app.page = Page::Mods;
    w.settle();
    w.press("Set up");
    w.settle();
    assert!(w.app.view == View::Server(0) && w.app.page == Page::Overview);
    assert_eq!(w.named("The Island PvE, Needs folder").role, Role::Tab);
    assert!(w.named("Install server").disabled);
    assert!(w.named("Browse").rect.top() < w.named("How players join").rect.top());
    w.app.open_page(Page::Stats);
    w.settle();
    w.press("Show the last 30 days");
    w.settle();
    assert_eq!(w.named("30 days").toggled, Some(Toggled::True));
    w.press("Set up server");
    w.settle();
    assert!(w.app.page == Page::Overview);
    w.size.y = 3600.0;
    w.settle();
    assert!(w.named("Wipe world").disabled && w.named("Move or rename folder...").disabled);
    assert!(!w.named("Remove from app...").disabled);
}

#[test]
fn missing_folder_keeps_ban_actions_scoped_to_configured_servers() {
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder.clear();
    w.app.engine.config().servers[1].folder = own_dir("other-ban-target").display().to_string();
    w.app.dialog = Some(Dialog::ConfirmBan {
        index: 0,
        id: "a".repeat(32),
        name: "Rex".into(),
    });
    w.frames(5);
    assert!(w.named("Ban").disabled);
    assert!(!w.named("Ban on all configured servers").disabled);
    w.press("Cancel");
    assert!(w.app.dialog.is_none());
}

#[test]
fn missing_install_folder_keeps_settings_browsable_and_offers_a_way_to_fix_it() {
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder.clear();
    w.app.open_server(0);
    w.app.open_page(Page::GameSettings);
    w.settle();
    w.press("Copy and import");
    assert!(w.named("Choose an INI file…").disabled);
    w.press("Open Overview");
    assert!(w.app.page == Page::Overview);
    assert!(!w.named("Browse").disabled);
}

#[test]
fn compact_navigation_keeps_the_last_page_visible_and_preserves_the_active_tab() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.open_server(0);
    w.app.open_page(Page::Players);
    w.settle();
    assert!(w.named("Alerts").rect.bottom() <= w.size.y, "last page is clipped");
    w.app.engine.live()[0].update_available = true;
    w.settle();
    assert!(w.named("Alerts").rect.bottom() <= w.size.y, "update notice clips the last page");
    w.press("Banned");
    w.settle();
    assert!(w.named("Banned").rect.height() >= 30.0);
    w.press("Players");
    w.settle();
    assert_eq!(w.named("Banned").selected, Some(true));
}

#[test]
fn storage_preview_is_a_draft_until_applied() {
    let mut w = Window::new();
    w.size = Vec2::new(1060.0, 1280.0);
    w.app.open_general_section(&w.ctx, "Storage locations");
    let parent = std::env::temp_dir().join("hub-storage-preview");
    w.app.engine.config().update_cache_parent = parent.display().to_string();
    w.frames(6);
    w.press("Use server location");
    assert!(w.find("Apply storage changes").is_some());
    assert!(w.find("Copy the completed build if the destination is new").is_some());
    assert_eq!(w.app.engine.config().update_cache(), parent.join("UpdateCache"));
    w.press("Reset");
    assert!(w.find("Apply storage changes").is_none());
    assert!(w.find("Use server location").is_some());
}

#[test]
fn startup_queue_shows_order_and_cancels_only_the_selected_server() {
    use crate::engine::{lock, Queued};
    let mut w = Window::new();
    w.size = Vec2::new(1060.0, 720.0);
    for entry in w.app.engine.live().iter_mut() {
        entry.state = State::Stopped;
    }
    w.app.engine.start_available.store(2 << 30, std::sync::atomic::Ordering::Relaxed);
    lock(&w.app.engine.queue).extend([Queued::Start(1), Queued::Start(0)]);
    w.frames(4);
    assert!(w.named("Start all").disabled);
    assert!(w.nodes.iter().any(|node| node.name.contains("2.0 GiB available")));
    assert!(w.named("Queued #2").rect.top() < w.named("Queued #1").rect.top());
    assert_eq!(w.named("The Island PvE, Queued #2").role, Role::Tab);
    w.press("More for The Island PvE");
    assert!(w
        .nodes
        .iter()
        .any(|node| node.role == Role::Label && node.name == "The Island PvE, Queued #2"));
    w.key(Key::Escape, Modifiers::NONE);
    w.frames(3);
    let cancel = "Cancel queued work for The Island PvE";
    assert!(w.named(cancel).rect.right() <= w.size.x);
    w.press(cancel);
    assert_eq!(w.app.engine.waiting_for(0), None);
    assert_eq!(w.app.engine.waiting_for(1), Some("start"));
    assert!(w.find("Queued #2").is_none());
    w.press("Startup settings");
    w.frames(10);
    assert!(w.app.view == View::AppSettings);
    assert_eq!(w.app.tab, 0);
    let toggle = "Manage startup load";
    let maximum = "Maximum simultaneous starts";
    assert!((0.0..w.size.y).contains(&w.named(toggle).rect.center().y));
    w.press(toggle);
    assert!(!w.app.engine.config().one_start_at_a_time);
    assert!(w.named("Minimum available memory in GiB").disabled);
    assert!(w.named(maximum).disabled);
    w.press(toggle);
    assert!(w.app.engine.config().one_start_at_a_time);
    assert!(!w.named("Minimum available memory in GiB").disabled);
    assert!(!w.named(maximum).disabled);
    w.press(maximum);
    w.frame(vec![Event::Text("1".into())]);
    assert_eq!(
        w.app.engine.config().max_parallel_starts,
        crate::config::MAX_PARALLEL_STARTS,
        "the limit changes only on commit"
    );
    w.key(Key::Enter, Modifiers::NONE);
    assert_eq!(w.app.engine.config().max_parallel_starts, 1);
    assert!(w
        .find("The next server can start as soon as the previous one finishes loading or exits.")
        .is_some());
    w.press(maximum);
    w.frame(vec![Event::Text("99".into())]);
    w.key(Key::Enter, Modifiers::NONE);
    assert_eq!(w.app.engine.config().max_parallel_starts, crate::config::MAX_PARALLEL_STARTS);
    assert!(w.nodes.iter().any(|node| node.name.contains("at least 10 seconds")));
    w.press("Minimum available memory in GiB");
    w.frame(vec![Event::Text("0".into())]);
    assert_eq!(w.app.engine.config().start_memory_gib, 4, "typing must not release the queue");
    w.key(Key::Enter, Modifiers::NONE);
    assert_eq!(w.app.engine.config().start_memory_gib, 0);
    assert!(w.find("Memory check off. Servers still start one at a time.").is_some());
    w.press("Reset to 4 GiB");
    assert_eq!(w.app.engine.config().start_memory_gib, 4);
}

struct Node {
    role: Role,
    /// Its label, or a label's value.
    name: String,
    value: String,
    disabled: bool,
    focusable: bool,
    selected: Option<bool>,
    toggled: Option<Toggled>,
    live: Option<Live>,
    rect: Rect,
}

struct Window {
    ctx: egui::Context,
    app: App,
    size: Vec2,
    time: f64,
    nodes: Vec<Node>,
    commands: Vec<ViewportCommand>,
    repaint: Duration,
    /// Set once pictures are asked for.
    painter: Option<pictures::Painter>,
    /// Every line of text as it is seen, letter by letter from the left. Filled once asked for.
    lines: Option<Vec<String>>,
}

fn seen_lines(shape: &egui::Shape, lines: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(text) => {
            for row in &text.galley.rows {
                // Segoe UI draws the dots of some Arabic letters apart, with no width of their own.
                let letters = row.glyphs.iter().filter(|g| g.advance_width > 0.0);
                let mut glyphs: Vec<_> = letters.map(|g| (g.pos.x, g.chr)).collect();
                glyphs.sort_by(|a, b| a.0.total_cmp(&b.0));
                lines.push(glyphs.into_iter().map(|(_, letter)| letter).collect());
            }
        }
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| seen_lines(shape, lines)),
        _ => {}
    }
}

impl Window {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = test_app(&ctx);
        app.screenshot = None;
        app.wizard = None;
        Self {
            ctx,
            app,
            size: Vec2::new(1280.0, 800.0),
            time: 0.0,
            nodes: Vec::new(),
            commands: Vec::new(),
            repaint: Duration::MAX,
            painter: None,
            lines: None,
        }
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.time += 0.1;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
            events,
            time: Some(self.time),
            ..Default::default()
        };
        let app = &mut self.app;
        let mut output = self.ctx.run_ui(input, |ui| {
            if app.on_client() {
                // A host's screens, which the window draws in place of its own.
                let ctx = ui.ctx().clone();
                app.fit_text_size(&ctx);
                app.draw_client(ui, &ctx);
                focus_ring(&ctx);
            } else {
                app.draw(ui);
            }
        });
        if let Some(lines) = &mut self.lines {
            lines.clear();
            output.shapes.iter().for_each(|clipped| seen_lines(&clipped.shape, lines));
        }
        if let Some(painter) = &mut self.painter {
            painter.take(&mut output);
        }
        output.textures_delta.clear();
        let root = &output.viewport_output[&egui::ViewportId::ROOT];
        (self.commands, self.repaint) = (root.commands.clone(), root.repaint_delay);
        self.nodes = output.platform_output.accesskit_update.map_or_else(Vec::new, |update| {
            update
                .nodes
                .into_iter()
                .map(|(_, node)| Node {
                    role: node.role(),
                    name: node.label().or(node.value()).unwrap_or_default().to_owned(),
                    value: node.value().unwrap_or_default().to_owned(),
                    disabled: node.is_disabled(),
                    focusable: node.supports_action(Action::Focus),
                    selected: node.is_selected(),
                    toggled: node.toggled(),
                    live: node.live(),
                    rect: node.bounds().map_or(Rect::NOTHING, |b| {
                        Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
                    }),
                })
                .collect()
        });
    }

    /// What eframe runs before each frame, and on its own while nothing is drawn.
    fn logic(&mut self) {
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut self.app;
        let mut output = self
            .ctx
            .run_ui(egui::RawInput::default(), |ui| eframe::App::logic(app, ui.ctx(), &mut frame));
        output.textures_delta.clear();
    }

    fn frames(&mut self, count: usize) {
        for _ in 0..count {
            self.frame(Vec::new());
        }
    }

    /// Until what the pages ask the disk has come.
    fn settle(&mut self) {
        for _ in 0..40 {
            self.frame(Vec::new());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn click(&mut self, at: Pos2) {
        let press = |pressed| Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![press(true)]);
        self.frame(vec![press(false)]);
        // A pop-up that the click made taller is back in the middle a frame after it is drawn.
        self.frames(3);
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.frame(vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }]);
        self.frames(1);
    }

    fn undo(&mut self) {
        self.key(Key::Z, Modifiers::COMMAND);
    }

    fn find(&self, name: &str) -> Option<&Node> {
        self.nodes
            .iter()
            .filter(|node| node.name == name && node.rect.is_positive())
            .min_by(|a, b| (a.rect.top(), a.rect.left()).partial_cmp(&(b.rect.top(), b.rect.left())).unwrap())
    }

    fn named(&self, name: &str) -> &Node {
        self.find(name).unwrap_or_else(|| {
            panic!(
                "nothing named {name:?}: {:?}",
                self.nodes
                    .iter()
                    .map(|n| n.name.as_str())
                    .filter(|n| !n.is_empty())
                    .collect::<Vec<_>>()
            )
        })
    }

    fn press(&mut self, name: &str) {
        let at = self.named(name).rect.center();
        self.click(at);
    }

    /// The text boxes on screen, from the top.
    fn boxes(&self) -> Vec<&Node> {
        let mut found: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| matches!(n.role, Role::TextInput | Role::MultilineTextInput | Role::PasswordInput))
            .collect();
        found.sort_by(|a, b| (a.rect.top(), a.rect.left()).partial_cmp(&(b.rect.top(), b.rect.left())).unwrap());
        found
    }

    fn box_holding(&self, text: &str) -> Pos2 {
        self.boxes()
            .iter()
            .find(|n| n.value == text)
            .unwrap_or_else(|| {
                panic!(
                    "no box holds {text:?}: {:?}",
                    self.boxes().iter().map(|n| n.value.as_str()).collect::<Vec<_>>()
                )
            })
            .rect
            .center()
    }

    fn close_asked(&mut self) {
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let app = &mut self.app;
        self.ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx())).textures_delta.clear();
    }
}

#[test]
fn undo_on_one_server_never_brings_anothers_text() {
    let mut w = Window::new();
    for (server, link) in w
        .app
        .engine
        .config()
        .servers
        .iter_mut()
        .zip(["https://one.example/hook", "https://two.example/hook"])
    {
        server.webhook_url = link.into();
    }
    w.app.open_server(0);
    w.app.open_page(Page::Alerts);
    w.frames(3);
    assert!(w
        .boxes()
        .iter()
        .any(|node| node.role == Role::PasswordInput && node.name == "Webhook link"));
    w.press("Show Webhook link");
    let at = w.box_holding("https://one.example/hook");
    w.click(at);
    w.frames(15);
    w.app.open_server(1);
    w.app.open_page(Page::Alerts);
    w.frames(3);
    assert!(w
        .boxes()
        .iter()
        .any(|node| node.role == Role::PasswordInput && node.name == "Webhook link"));
    w.press("Show Webhook link");
    let at = w.box_holding("https://two.example/hook");
    w.click(at);
    w.frames(15);
    for _ in 0..3 {
        w.undo();
    }
    assert_eq!(
        w.app.engine.config().servers[1].webhook_url,
        "https://two.example/hook",
        "Ctrl+Z wrote the first server's link"
    );
    assert!(w.app.engine.config_edit_due().is_none());
}

#[test]
fn keeping_a_steam_branch_does_not_wait_for_disk_on_the_ui_thread() {
    let mut w = Window::new();
    let root = own_dir("keep-steam-branch");
    std::fs::create_dir_all(root.0.join("steamapps")).unwrap();
    std::fs::write(
        root.0.join("steamapps/appmanifest_2430930.acf"),
        include_str!("../../tests/fixtures/steam-branches/older.acf"),
    )
    .unwrap();
    let engine = w.app.engine.clone();
    {
        let mut config = engine.config();
        config.no_save = true;
        config.servers[0].folder = root.0.to_string_lossy().into_owned();
        config.servers[0].steam_auto_branch = None;
    }
    w.app.open_server(0);
    w.app.open_page(Page::Updates);
    w.settle();
    w.press("Open overview");
    w.settle();
    assert!(w.app.page == Page::Overview);
    let (done, clicked) = std::sync::mpsc::channel();
    let (held, locked) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _save = crate::engine::lock(&engine.save_lock);
        held.send(()).unwrap();
        clicked.recv_timeout(Duration::from_secs(20)).is_ok()
    });
    locked.recv().unwrap();
    w.press("Keep this branch");
    let _ = done.send(());
    assert!(worker.join().unwrap(), "the click had to wait for the settings file");
    assert_eq!(
        w.app.engine.config().servers[0]
            .steam_auto_branch
            .as_ref()
            .map(|(_, branch)| branch.as_str()),
        Some("public_test_realm")
    );
    w.app.open_page(Page::Updates);
    w.settle();
    assert!(w.find("Open overview").is_none());
}

#[test]
fn a_password_shown_on_one_server_stays_hidden_on_the_next() {
    let mut w = Window::new();
    w.app.open_server(0);
    w.app.open_page(Page::Overview);
    w.settle();
    w.press("Show Admin password");
    assert!(w.find("Hide Admin password").is_some());
    assert!(w.find("Show Join password").is_some());
    w.app.open_server(1);
    w.settle();
    assert!(
        w.find("Show Admin password").is_some(),
        "another server's password was shown in clear"
    );
    w.app.open_server(0);
    w.settle();
    assert!(w.find("Show Admin password").is_some(), "returning should require another reveal");
}

#[test]
fn undo_in_a_pop_up_never_brings_back_what_an_earlier_one_held() {
    let mut w = Window::new();
    w.app.dialog = Some(Dialog::MoveFolder {
        index: 0,
        target: "C:/One".into(),
        asked: Default::default(),
    });
    w.frames(20);
    w.app.dialog = None;
    w.frames(3);
    w.app.dialog = Some(Dialog::MoveFolder {
        index: 1,
        target: "C:/Two".into(),
        asked: Default::default(),
    });
    w.frames(20);
    for _ in 0..3 {
        w.undo();
    }
    assert!(
        matches!(&w.app.dialog, Some(Dialog::MoveFolder { target, .. }) if target == "C:/Two"),
        "the other server's folder came back"
    );
}

#[test]
fn undo_in_the_wizard_never_brings_back_an_earlier_servers_password() {
    let mut w = Window::new();
    let open = |w: &mut Window| {
        w.app.wizard = Some(wizard::Wizard::default());
        w.frames(3);
        w.press("Create a new server");
        // The join password, after the name.
        let at = w.boxes().last().unwrap().rect.center();
        w.click(at);
        w.frames(3);
    };
    open(&mut w);
    w.press("Show Join password");
    let at = w.boxes().last().unwrap().rect.center();
    w.click(at);
    w.frame(vec![Event::Text("hunter2".into())]);
    w.frames(20);
    assert!(w.boxes().iter().any(|n| n.value == "hunter2"), "typed");
    w.press("Not now");
    assert!(w.app.wizard.is_none());
    open(&mut w);
    w.frames(20);
    for _ in 0..3 {
        w.undo();
    }
    assert!(w.find("Hide Join password").is_none(), "the box is hidden again");
    w.press("Show Join password");
    assert!(
        w.boxes().iter().all(|n| !n.value.contains("hunter2")),
        "the last server's join password came back"
    );
}

#[test]
fn the_title_bar_works_behind_a_pop_up() {
    let mut w = Window::new();
    w.app.wizard = Some(wizard::Wizard::default());
    w.frames(3);
    let press = |pos, pressed| Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let mut click = |x: f32| {
        let at = egui::pos2(x, 18.0);
        w.frame(vec![Event::PointerMoved(at)]);
        w.frame(vec![press(at, true)]);
        w.frame(vec![press(at, false)]);
        let commands = std::mem::take(&mut w.commands);
        w.frames(10);
        commands
    };
    assert!(click(1280.0 - 23.0).iter().any(|c| matches!(c, ViewportCommand::Close)), "Close");
    assert!(
        click(1280.0 - 69.0).iter().any(|c| matches!(c, ViewportCommand::Maximized(true))),
        "Maximize"
    );
    assert!(
        click(1280.0 - 115.0).iter().any(|c| matches!(c, ViewportCommand::Minimized(true))),
        "Minimize"
    );
    assert!(!click(500.0).iter().any(|c| matches!(
        c,
        ViewportCommand::Close | ViewportCommand::Maximized(_) | ViewportCommand::Minimized(_)
    )));
    // Dragging the bar moves the window, asked for once.
    let at = egui::pos2(500.0, 18.0);
    w.frame(vec![Event::PointerMoved(at)]);
    w.frame(vec![press(at, true)]);
    let mut drags = 0;
    for step in 1..6 {
        w.frame(vec![Event::PointerMoved(at + Vec2::new(step as f32 * 20.0, 0.0))]);
        drags += w.commands.iter().filter(|c| matches!(c, ViewportCommand::StartDrag)).count();
    }
    assert_eq!(drags, 1);
}

#[test]
fn a_server_reopened_by_way_of_the_dashboard_starts_at_its_first_tab() {
    let mut w = Window::new();
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.frames(2);
    (w.app.view, w.app.tab) = (View::AppSettings, 7);
    w.frames(2);
    w.app.view = View::Home;
    w.frames(2);
    assert!(w.app.open_server(0));
    assert_eq!(w.app.tab, 0, "App settings' tab number means nothing on a server page");
    // Going on within the same server keeps its tab.
    w.app.tab = 2;
    w.app.open_server(0);
    assert_eq!(w.app.tab, 2);
}

#[test]
fn winit_hears_of_a_window_that_another_copy_shows() {
    let mut w = Window::new();
    // The first egui frame also sends the theme selected during initialization.
    w.frames(1);
    let mut look = |shown| {
        let app = &mut w.app;
        let mut output = w.ctx.run_ui(egui::RawInput::default(), |ui| app.note_shown(ui.ctx(), shown));
        output.textures_delta.clear();
        output.viewport_output[&egui::ViewportId::ROOT].commands.clone()
    };
    assert_eq!(look(false), [], "hidden");
    assert_eq!(
        look(true),
        [ViewportCommand::Visible(true)],
        "shown past winit, by the copy a shortcut started"
    );
    assert_eq!(look(true), [], "said once");
    assert_eq!(look(false), [], "a hidden one isn't brought back");
    assert_eq!(look(true), [ViewportCommand::Visible(true)], "and again the next time");
}

#[test]
fn reg_f1_quit_from_the_tray_shows_a_hidden_window_to_ask_while_a_server_runs() {
    let mut w = Window::new();
    w.frames(1);
    fn quit(w: &mut Window, hidden: bool) -> Vec<ViewportCommand> {
        // Only Windows has the icon, and Wayland brings nothing forward.
        crate::desktop::pretend_window_system(Some(crate::desktop::WindowSystem::Windows));
        crate::desktop::pretend_hidden(hidden);
        // The tray's Quit is the window's own close, which reaches the app as this.
        let mut raw = egui::RawInput::default();
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let app = &mut w.app;
        let mut output = w.ctx.run_ui(raw, |ui| app.confirm_close(ui.ctx()));
        crate::desktop::pretend_hidden(false);
        crate::desktop::pretend_window_system(None);
        output.textures_delta.clear();
        output.viewport_output[&egui::ViewportId::ROOT].commands.clone()
    }
    assert!(
        !quit(&mut w, true).contains(&ViewportCommand::CancelClose),
        "with nothing running it just closes"
    );
    w.app.engine.live()[0].state = State::Running;
    let commands = quit(&mut w, true);
    assert!(commands.contains(&ViewportCommand::CancelClose), "{commands:?}");
    assert!(
        commands.contains(&ViewportCommand::Visible(true)),
        "the question would be on a hidden window: {commands:?}"
    );
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
    assert!(
        !quit(&mut w, false).contains(&ViewportCommand::Visible(true)),
        "a window already shown is only brought forward"
    );
}

#[test]
fn reg_f1_a_close_refused_for_a_typed_folder_shows_a_hidden_window_for_its_toast() {
    let mut w = Window::new();
    w.frames(1);
    // Refused at once, and refused once the check that the close waited for came back.
    for waited in [false, true] {
        w.app
            .engine
            .fail_folder_for_test("one", "Another server already uses that folder. Pick a different one.");
        crate::desktop::pretend_window_system(Some(crate::desktop::WindowSystem::Windows));
        crate::desktop::pretend_hidden(true);
        let app = &mut w.app;
        app.close_after_folder = waited;
        let mut output = w.ctx.run_ui(egui::RawInput::default(), |ui| {
            if waited {
                app.close_when_folder_checked(ui.ctx());
            } else {
                assert!(app.settle_folder_close(ui.ctx()), "the close is refused");
            }
        });
        crate::desktop::pretend_hidden(false);
        crate::desktop::pretend_window_system(None);
        output.textures_delta.clear();
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(!commands.contains(&ViewportCommand::Close), "waited {waited}: {commands:?}");
        assert!(commands.contains(&ViewportCommand::Visible(true)), "waited {waited}: {commands:?}");
    }
}

#[test]
fn the_close_question_brings_back_the_pop_up_it_covered() {
    let mut w = Window::new();
    w.app.engine.live()[0].backing_up = true;
    w.app.dialog = Some(Dialog::MoveFolder {
        index: 0,
        target: "C:/Typed".into(),
        asked: Default::default(),
    });
    w.frames(3);
    w.close_asked();
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
    // Asked a second time while it is up, it still isn't lost.
    w.close_asked();
    w.frames(3);
    w.press("Keep it open");
    assert!(
        matches!(&w.app.dialog, Some(Dialog::MoveFolder { target, .. }) if target == "C:/Typed"),
        "what was typed is gone"
    );
    w.close_asked();
    w.frames(3);
    w.key(Key::Escape, Modifiers::NONE);
    assert!(
        matches!(w.app.dialog, Some(Dialog::MoveFolder { .. })),
        "Escape answers the question, not the pop-up under it"
    );
}

#[test]
fn one_escape_is_taken_by_one_layer() {
    let mut w = Window::new();
    // A pop-up over the notification list.
    w.app.notices_open = true;
    w.app.dialog = Some(Dialog::Notice("hi".into()));
    w.frames(3);
    w.key(Key::Escape, Modifiers::NONE);
    assert!(w.app.dialog.is_none() && w.app.notices_open, "the pop-up takes the first");
    w.key(Key::Escape, Modifiers::NONE);
    assert!(!w.app.notices_open, "and the list the second");

    // The wizard's map drop-down, and its text boxes.
    w.app.wizard = Some(wizard::Wizard::default());
    w.frames(3);
    w.press("Create a new server");
    let combo = w.nodes.iter().find(|n| n.role == Role::ComboBox).expect("the map").rect.center();
    w.click(combo);
    assert!(egui::Popup::is_any_open(&w.ctx));
    w.key(Key::Escape, Modifiers::NONE);
    assert!(
        !egui::Popup::is_any_open(&w.ctx) && w.find("About your server").is_some(),
        "only the drop-down closed"
    );
    let name = w.boxes()[0].rect.center();
    w.click(name);
    w.key(Key::Escape, Modifiers::NONE);
    assert!(w.find("About your server").is_some(), "Escape left the box, not the step");
    w.key(Key::Escape, Modifiers::NONE);
    assert!(
        w.find("About your server").is_none(),
        "with nothing else to leave it goes back a step"
    );
}

#[test]
fn a_message_under_the_pointer_stays() {
    let mut w = Window::new();
    w.app
        .engine
        .toast_only_with(crate::notices::Tone::Info, "A long explanation worth reading to its end");
    w.frames(3);
    let at = w
        .find("A long explanation worth reading to its end")
        .expect("the message")
        .rect
        .center();
    w.frame(vec![Event::PointerMoved(at)]);
    w.frames(1);
    w.app.age_toasts(Duration::from_secs(60));
    w.frames(2);
    assert_eq!(w.app.toasts.len(), 1, "gone halfway through being read");
    // It gets its whole time again once the pointer leaves, and then goes.
    w.frame(vec![Event::PointerMoved(Pos2::new(300.0, 300.0))]);
    w.frames(2);
    assert_eq!(w.app.toasts.len(), 1);
    w.app.age_toasts(Duration::from_secs(60));
    w.frames(2);
    assert!(w.app.toasts.is_empty());
}

#[test]
fn a_pointer_left_on_a_message_doesnt_keep_it_for_ever() {
    let mut w = Window::new();
    w.app
        .engine
        .toast_only_with(crate::notices::Tone::Info, "Nobody is here to read this");
    w.frames(3);
    let at = w.find("Nobody is here to read this").expect("the message").rect.center();
    w.frame(vec![Event::PointerMoved(at)]);
    w.frames(2);
    w.app.age_toasts(Duration::from_secs(60));
    // Longer than a pointer is taken to be someone reading.
    w.time += 61.0;
    w.frames(2);
    w.app.age_toasts(Duration::from_secs(60));
    w.frames(2);
    assert!(w.app.toasts.is_empty(), "a disconnected session would draw it for ever");
}

#[test]
fn a_pop_up_from_an_earlier_close_question_stays_gone() {
    let mut w = Window::new();
    w.app.engine.live()[0].backing_up = true;
    w.app.dialog = Some(Dialog::MoveFolder {
        index: 0,
        target: "C:/Old".into(),
        asked: Default::default(),
    });
    w.frames(2);
    w.close_asked();
    // The question goes without an answer, as when what it asked about is settled elsewhere.
    w.app.dialog = None;
    w.close_asked();
    w.frames(3);
    w.press("Keep it open");
    assert!(w.app.dialog.is_none(), "an old pop-up came back");
}

#[test]
fn every_picker_belongs_to_the_window() {
    let unowned = concat!("FileDialog", "::new(");
    let places: Vec<String> = super::guards::every_source()
        .into_iter()
        .flat_map(|(name, code)| {
            code.lines()
                .filter(|line| line.contains(unowned))
                .map(|line| format!("{name}: {}", line.trim()))
                .collect::<Vec<_>>()
        })
        .collect();
    // The one the others start from, and an empty one before there is a window.
    assert_eq!(
        places,
        ["theme.rs: let _ = PICKER.set(rfd::FileDialog::new().set_parent(window));"],
        "use picker()"
    );
}

#[test]
fn the_join_card_lists_the_data_port_when_one_is_set() {
    let mut w = Window::new();
    w.app.open_server(0);
    w.settle();
    assert!(w.find("Forward UDP port 7777 on your router so others can reach you.").is_some());
    w.app.engine.config().servers[0].udp_port = Some(27016);
    w.frames(3);
    assert!(w
        .find("Forward UDP ports 7777 and 27016 on your router so others can reach you.")
        .is_some());
}

fn private_use(text: &str) -> bool {
    text.chars().any(|c| ('\u{E000}'..='\u{F8FF}').contains(&c))
}

#[test]
fn the_window_has_names_and_roles_for_a_screen_reader() {
    let mut w = Window::new();
    for wide in [false, true] {
        w.app.engine.config().rail_wide = wide;
        w.app.open_server(0);
        w.app.open_page(Page::Overview);
        w.settle();
        let tab = |w: &Window, name: &str| {
            // The page's heading says the same as its place in the list.
            let node = w
                .nodes
                .iter()
                .find(|n| n.name == name && n.role == Role::Tab)
                .unwrap_or_else(|| w.named(name));
            (node.role, node.selected)
        };
        assert_eq!(tab(&w, "Dashboard"), (Role::Tab, Some(false)), "wide rail {wide}");
        assert_eq!(tab(&w, "The Island PvE, Needs folder"), (Role::Tab, Some(true)));
        assert_eq!(tab(&w, "Ragnarok Cluster, Needs folder"), (Role::Tab, Some(false)));
        assert_eq!(tab(&w, "App settings"), (Role::Tab, Some(false)));
        assert_eq!(w.named("Add a server").role, Role::Button);
        assert_eq!(tab(&w, "Overview"), (Role::Tab, Some(true)), "the page list");
        assert_eq!(
            tab(&w, "Game settings"),
            (Role::Tab, Some(false)),
            "by its title, not by its other names"
        );
        assert_eq!(w.named("Install server").role, Role::Button, "with no icon's code point in it");
    }
    w.app.open_page(Page::Backups);
    w.frames(3);
    assert_eq!(
        (w.named("World backups").role, w.named("World backups").selected),
        (Role::Tab, Some(true))
    );
    assert_eq!(w.named("Options").selected, Some(false));
    // A message is announced.
    w.app.engine.toast_only_with(crate::notices::Tone::Bad, "It broke");
    w.app.engine.toast_only_with(crate::notices::Tone::Good, "It works");
    w.frames(2);
    let live = |name: &str| {
        w.nodes
            .iter()
            .find(|n| n.name == name && n.live.is_some())
            .map(|n| (n.role, n.live))
    };
    assert_eq!(live("It broke"), Some((Role::Alert, Some(Live::Assertive))));
    assert_eq!(live("It works"), Some((Role::Alert, Some(Live::Polite))));
    for text in ["It broke", "It works"] {
        assert_eq!(
            w.nodes.iter().filter(|n| n.name == text).count(),
            1,
            "duplicate announcement for {text}"
        );
    }
    for node in &w.nodes {
        assert!(!private_use(&node.name), "unexpected icon in {:?} {:?}", node.role, node.name);
    }
}

#[test]
fn update_and_connection_labels_expose_the_message_without_icons() {
    let mut w = Window::new();
    w.app.open_server(0);
    w.app.engine.live()[0].update_available = true;
    w.frames(3);
    assert_eq!(w.named("Update available").value, "Update available");

    w.app.open_general_section(&w.ctx, "Epic online lookups");
    w.size.y = 5000.0;
    for (success, text) in [(true, "Connection succeeded"), (false, "Connection failed")] {
        let result = if success { Ok(text.into()) } else { Err(text.into()) };
        *crate::engine::lock(&w.app.engine.eos_test) = Some(Some(result));
        w.frames(2);
        assert_eq!(w.named(text).value, text);
    }
}

#[test]
fn copy_access_key_names_the_action_without_announcing_the_key() {
    let mut w = Window::new();
    w.app.view = View::AppSettings;
    w.app.tab = app_settings::WEB_TAB;
    w.size.y = 2400.0;
    let example = "example-only-key";
    let mut issued = crate::config::new_api_key("Example").unwrap();
    issued.key = example.to_owned();
    let new_id = egui::Id::unique("api-key-new");
    w.ctx.data_mut(|data| data.insert_temp(new_id, egui::Id::unique(&issued.key)));
    w.app.engine.config().api_keys.push(issued);
    w.frames(3);
    assert_eq!(w.named("Copy access key").role, Role::Button);
    assert!(w
        .nodes
        .iter()
        .all(|node| !node.name.contains(example) && !node.value.contains(example)));
    w.app.tab = 0;
    w.frames(2);
    assert!(w.ctx.data_mut(|data| data.get_temp::<egui::Id>(new_id)).is_none());
    w.app.tab = app_settings::WEB_TAB;
    w.ctx.data_mut(|data| data.insert_temp(new_id, egui::Id::unique(example)));
    let input = egui::RawInput {
        focused: false,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let _ = w.ctx.run_ui(input, |ui| eframe::App::logic(&mut w.app, ui.ctx(), &mut frame));
    assert!(w.ctx.data_mut(|data| data.get_temp::<egui::Id>(new_id)).is_none());
}

#[test]
fn nothing_the_keyboard_reaches_is_nameless_on_any_server_page() {
    let mut w = Window::new();
    let mut bad = Vec::new();
    let mut look = |w: &Window, what: &str| {
        for n in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
            let typed = matches!(
                n.role,
                Role::TextInput | Role::MultilineTextInput | Role::PasswordInput | Role::SpinButton | Role::ScrollBar | Role::ComboBox
            );
            let nameless = n.name.trim().is_empty() && !typed;
            if nameless || private_use(&n.name) && matches!(n.role, Role::Button | Role::Tab) {
                bad.push(format!("{what}: {:?} {:?} at {:?}", n.role, n.name, n.rect));
            }
        }
    };
    w.settle();
    look(&w, "dashboard");
    w.app.open_server(0);
    for (page, label, _) in NAV.iter().flat_map(|(_, pages)| pages.iter()) {
        w.app.open_page(*page);
        w.settle();
        look(&w, label);
        if *page == Page::Mods {
            for node in &w.nodes {
                assert!(
                    !private_use(&node.name) && !private_use(&node.value),
                    "icon in {:?} {:?}",
                    node.role,
                    node.name
                );
            }
        }
    }
    w.app.preview_cli();
    w.app.open_cli_tab();
    w.settle();
    look(&w, "CLI and MCP");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn all_page_tabs_keep_keyboard_controls_in_reach() {
    let mut bad = Vec::new();
    for size in [SMALLEST_PAGE, Vec2::new(1280.0, 800.0)] {
        let mut w = Window::new();
        // Use the offline preview path so browsing mods never contacts CurseForge.
        w.app.screenshot = Some(Default::default());
        w.size = size;
        let mut check = |w: &mut Window, label: &str, tab: usize| {
            w.app.tab = tab;
            w.frames(4);
            for n in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
                let unnamed =
                    matches!(n.role, Role::Button | Role::Tab | Role::CheckBox) && (n.name.trim().is_empty() || private_use(&n.name));
                if unnamed || n.rect.right() > size.x + 1.0 || n.rect.left() < -1.0 {
                    bad.push(format!("{size:?} {label} tab {tab}: {:?} {:?} at {:?}", n.role, n.name, n.rect));
                }
            }
        };
        check(&mut w, "Dashboard", 0);
        w.app.open_server(0);
        for &(page, label, _) in NAV.iter().flat_map(|(_, pages)| pages.iter()) {
            w.app.open_page(page);
            for tab in 0..quick_nav::tasks(page, false).len().max(1) {
                check(&mut w, label, tab);
            }
        }
        w.app.view = View::AppSettings;
        for (tab, label) in app_settings::TABS.iter().enumerate() {
            check(&mut w, label, tab);
        }
        assert_eq!(w.named("General").rect.top(), w.named("Help").rect.top(), "App tabs at {size:?}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_notice_can_be_dismissed_from_the_keyboard() {
    let mut w = Window::new();
    w.app.engine.notify_unlogged(None, crate::notices::Tone::Bad, "Crashed");
    w.app.notices_open = true;
    w.frames(3);
    assert_eq!(w.named("Dismiss").role, Role::Button, "there without the pointer on the row");
    for _ in 0..60 {
        w.key(Key::Tab, Modifiers::NONE);
        let at = w.named("Dismiss").rect;
        if w.ctx
            .memory(|m| m.focused())
            .and_then(|id| w.ctx.read_response(id))
            .is_some_and(|r| r.rect == at)
        {
            w.key(Key::Enter, Modifiers::NONE);
            break;
        }
    }
    assert!(crate::engine::lock(&w.app.engine.notices).list().is_empty());
}

#[test]
fn start_waits_grey_until_the_disk_has_answered() {
    let mut w = Window::new();
    let dir = own_dir("u1-known");
    let folder = dir.join("server");
    w.app.engine.config().servers[0].folder = folder.to_string_lossy().into_owned();
    w.app.open_server(0);
    w.frame(Vec::new());
    if let Some(start) = w.find("Start") {
        assert!(start.disabled, "an uninstalled server offered Start before anything was known");
    }
    assert!(w.find("Install server").is_none() || w.find("Start").is_none());
    w.settle();
    assert!(w.find("Start").is_none() && w.find("Install server").is_some_and(|n| !n.disabled));
}

#[test]
fn the_profile_that_was_open_comes_back_not_its_twin() {
    let mut w = Window::new();
    for server in &mut w.app.engine.config().servers {
        server.folder = "C:/Shared".into();
    }
    w.app.open_server(1);
    w.app.keep_for_close();
    w.app.view = View::Home;
    w.app.current_server = None;
    w.app.open_last_server();
    assert!(w.app.view == View::Server(1));
    // Settings from before hold the folder.
    w.app.engine.config().last_server = "C:/Shared".into();
    w.app.current_server = None;
    w.app.open_last_server();
    assert!(w.app.view == View::Server(0));
}

#[test]
fn all_server_switches_ask_and_leave_out_those_left_out() {
    use super::home::Switch;
    let mut w = Window::new();
    {
        let mut config = w.app.engine.config();
        config.servers[0].skip_multi = true;
        config.servers[0].auto_update = false;
        config.servers[0].auto_start = false;
        config.servers[0].rollback_manifest = "123".into();
        config.servers[1].auto_update = false;
        config.servers[1].auto_start = false;
        config.servers[1].rollback_manifest = "456".into();
    }
    let paused = Instant::now() + Duration::from_secs(600);
    w.app
        .engine
        .live()
        .iter_mut()
        .for_each(|l| l.auto_start_paused_until = Some(paused));
    let values = |w: &Window| {
        w.app
            .engine
            .config()
            .servers
            .iter()
            .map(|s| (s.auto_start, s.auto_update))
            .collect::<Vec<_>>()
    };
    for (item, expected) in [
        ("Auto update all servers...", (false, true)),
        ("Keep all servers running...", (true, true)),
        ("Turn off auto update for all servers...", (true, false)),
        ("Turn off Keep running for all servers...", (false, false)),
    ] {
        let before = values(&w);
        w.frames(3);
        w.press("More");
        w.press(item);
        w.frames(2);
        assert_eq!(values(&w), before, "{item} acted on one click");
        assert!(w.app.dialog.is_some(), "{item} asks");
        w.key(Key::Escape, Modifiers::NONE);
        assert_eq!(values(&w), before, "{item} was called off");
        w.press("More");
        w.press(item);
        w.frames(2);
        assert!(
            w.nodes
                .iter()
                .any(|n| n.name.contains("1 server left out of multi-server commands"))
                || item.starts_with("Turn off"),
            "{item} says who is left out"
        );
        if item.starts_with("Auto update") {
            assert!(
                w.nodes
                    .iter()
                    .any(|n| n.name.contains("Ragnarok Cluster went back to an older version")),
                "the rolled-back one is named"
            );
        }
        let go = if item.starts_with("Keep") {
            "Keep them running"
        } else {
            "Change 1 server"
        };
        w.press(go);
        assert_eq!(values(&w), [(false, false), expected], "{item}");
    }
    assert_eq!(
        w.app
            .engine
            .live()
            .iter()
            .map(|l| l.auto_start_paused_until.is_some())
            .collect::<Vec<_>>(),
        [true, false],
        "the left out server's pause stays"
    );
    // The same for a cluster.
    w.app.engine.config().servers.iter_mut().for_each(|s| s.cluster_id = "main".into());
    w.app.dialog = Some(Dialog::SwitchAll {
        switch: Switch::AutoUpdate,
        cluster: Some("main".into()),
    });
    w.frames(3);
    w.press("Change 1 server");
    assert_eq!(values(&w), [(false, false), (false, true)]);
}

#[test]
fn closing_notifications_and_the_server_menu_leaves_the_window_and_history_alone() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.open_server(0);
    w.app.engine.notify_unlogged(None, crate::notices::Tone::Bad, "Crashed");
    w.app.notices_open = true;
    for notices in [true, false] {
        w.frames(4);
        if !notices {
            w.press("More");
            assert!(w.find("Maintenance").is_some());
        }
        let close = w
            .nodes
            .iter()
            .find(|node| node.name == "Close" && node.role == Role::Button && node.rect.top() > 35.0)
            .expect("the popup has its own close button")
            .rect;
        assert!(close.right() <= w.size.x && close.bottom() <= w.size.y);
        w.click(close.center());
        assert!(!w.app.notices_open && w.find("Maintenance").is_none());
        assert_eq!(crate::engine::lock(&w.app.engine.notices).list().len(), 1);
        assert!(!w.commands.contains(&ViewportCommand::Close));
    }
}

#[test]
fn backups_without_a_folder_keeps_options_but_does_not_offer_a_broken_backup() {
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder.clear();
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.frames(4);
    assert!(w.named("Back up now").disabled && w.named("Open folder").disabled);
    w.press("Settings files");
    assert!(w.named("Back up settings now").disabled);
    w.press("Options");
    assert_eq!(w.app.tab, 3);
}

#[test]
fn clear_all_asks_twice() {
    let mut w = Window::new();
    w.app.engine.notify_unlogged(None, crate::notices::Tone::Bad, "Crashed");
    w.app.notices_open = true;
    w.frames(3);
    w.press("Clear all");
    assert_eq!(
        crate::engine::lock(&w.app.engine.notices).list().len(),
        1,
        "one slip lost the history"
    );
    w.frames(5);
    w.press("Clear them");
    assert!(crate::engine::lock(&w.app.engine.notices).list().is_empty());
}

#[test]
fn the_servers_menu_is_reached_from_its_pages() {
    let mut w = Window::new();
    w.app.open_server(0);
    for width in [1280.0, 1000.0] {
        w.size.x = width;
        w.settle();
        w.press("More");
        assert!(
            w.find("Maintenance").is_some() && w.find("Arrange").is_some(),
            "the menu of the right click"
        );
        w.key(Key::Escape, Modifiers::NONE);
    }
}

#[test]
fn automatic_updates_are_per_server_and_independent_of_scheduled_restarts() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    {
        let mut config = w.app.engine.config();
        config.stop_countdown = false;
        config.servers[0].auto_update = false;
        config.servers[0].restart_enabled = false;
        config.servers[0].restart_update = true;
        config.servers[0].update_check_minutes = 0;
        config.servers[0].update_warn_minutes = None;
        config.servers[1].auto_update = false;
    }
    w.app.open_server(0);
    w.settle();
    w.press("Updates and crashes");
    w.settle();
    assert!(w.app.page == Page::Updates);
    assert!(w.find("Look for updates").is_none());
    w.press("Install game updates automatically");
    w.settle();
    assert!(w.find("Look for updates").is_some() && w.find("Warn players").is_some());
    assert!(w.find("Stop options").is_some());
    for (name, choice) in [("Look for updates", "Every hour"), ("Warn players", "15 min before")] {
        let at = w
            .nodes
            .iter()
            .find(|n| n.role == Role::ComboBox && n.name == name)
            .unwrap()
            .rect
            .center();
        w.click(at);
        w.settle();
        w.press(choice);
        w.settle();
    }
    {
        let config = w.app.engine.config();
        assert!(config.servers[0].auto_update && !config.servers[1].auto_update);
    }
    // Tall enough for the row under Crash recovery.
    w.size.y = 1200.0;
    w.settle();
    w.press("Open restart schedule");
    w.settle();
    assert!(w.app.page == Page::Schedule && w.app.tab == 0);
    assert!(w.find("Install game updates automatically").is_none());
    w.press("Automatic game update settings");
    w.settle();
    let cancel = {
        let mut live = w.app.engine.live();
        live[0].state = State::Stopping;
        live[0].countdown = Some(120);
        live[0].cancel.clone()
    };
    w.settle();
    assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
    w.press("Install game updates automatically");
    w.settle();
    assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
    assert!(w.find("Look for updates").is_none());
    assert!(w.find("Warn players").is_some(), "manual and mod updates share the countdown");
    let config = w.app.engine.config();
    let server = &config.servers[0];
    assert!(!server.auto_update && !server.restart_enabled && server.restart_update);
    assert_eq!((server.update_check_minutes, server.update_warn_minutes), (60, Some(15)));
}

#[test]
fn automation_previews_keep_the_legacy_schedule_and_settings_repair_shortcuts() {
    let mut w = Window::new();
    w.app.preview("schedule:1");
    assert!(w.app.page == Page::Schedule && w.app.tab == 1);
    w.app.preview("server-recovery");
    assert!(w.app.page == Page::Updates && w.app.tab == 0 && w.app.dialog.is_none());
    for (old, page, tab) in [
        ("updates", Page::Updates, 0),
        ("updates:1", Page::Mods, 0),
        ("player-warnings", Page::Messages, 0),
        ("messages", Page::Messages, 1),
        ("updates-and-crashes", Page::Updates, 0),
        ("player-messages:1", Page::Messages, 1),
    ] {
        w.app.preview(old);
        assert!(w.app.page == page && w.app.tab == tab, "{old}");
    }
    w.app.preview("recovery");
    assert!(w.app.dialog.is_some());
}

#[test]
fn automation_links_edit_only_the_selected_server_and_leave_world_wipes_alone() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    {
        let mut config = w.app.engine.config();
        for s in &mut config.servers {
            s.auto_start = false;
            s.dino_wipe = false;
            s.respawn_after_restart = false;
            s.restart_enabled = true;
            s.next_wipe = None;
        }
    }
    w.app.open_server(0);
    w.settle();
    let interval = w.app.engine.config().servers[0].backup_period();
    let backup = w.named(&format!("Backups: every {interval} min")).rect;
    w.click(backup.center());
    w.frames(4);
    assert!(
        w.app.page == Page::Backups && w.app.tab == 3,
        "backup shortcut {backup:?}, on backups {}, tab {}",
        w.app.page == Page::Backups,
        w.app.tab
    );
    w.press("Overview");
    w.frames(4);
    w.press("Keep running: off");
    w.frames(4);
    assert!(w.app.page == Page::Updates);
    let keep = w.named("Keep this server running").rect;
    assert!(
        w.ctx.content_rect().contains_rect(keep),
        "{keep:?} is brought into view at the smallest size"
    );
    let focused = w.ctx.memory(|m| m.focused()).expect("a control has the focus");
    assert_eq!(w.ctx.read_response(focused).unwrap().rect.center(), keep.center());
    w.press("Keep this server running");
    w.press("Restarts & Events");
    w.frames(4);
    assert!(w.find("Keep this server running").is_none());
    w.press("Wipes");
    w.frames(4);
    w.press("Clear wild dinos on a timer");
    w.press("Replace all wild dinos after a scheduled restart");
    let config = w.app.engine.config();
    let first = &config.servers[0];
    let other = &config.servers[1];
    assert!(first.auto_start && first.dino_wipe && first.respawn_after_restart);
    assert!(!other.auto_start && !other.dino_wipe && !other.respawn_after_restart);
    assert!(first.next_wipe.is_none() && w.app.dialog.is_none());
}

#[test]
fn mod_update_controls_respect_the_running_lock_and_download_settings() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    {
        let mut config = w.app.engine.config();
        config.lock_while_running = true;
        let server = &mut config.servers[0];
        server.auto_managed_mods = true;
        server.restart_on_mod_update = false;
        server.extra_args.clear();
    }
    w.app.engine.live()[0].state = State::Running;
    w.app.open_server(0);
    w.app.open_page(Page::Mods);
    w.settle();
    open_mod_options(&mut w);
    let restart = "Restart when a mod updates";
    assert!(w.named(restart).disabled);
    w.press(restart);
    assert!(!w.app.engine.config().servers[0].restart_on_mod_update);
    w.app.engine.live()[0].state = State::Stopped;
    w.frames(4);
    assert_eq!(w.named(restart).disabled, !cfg!(asa_client));
    w.app.engine.config().curseforge_key = "fixture".into();
    w.frames(4);
    assert!(!w.named(restart).disabled);
    w.press(restart);
    assert!(w.app.engine.config().servers[0].restart_on_mod_update);
    w.app.engine.config().servers[0].auto_managed_mods = false;
    w.frames(4);
    w.press(restart);
    assert!(!w.app.engine.config().servers[0].restart_on_mod_update);
    assert!(w.named(restart).disabled);
    w.press("Updates and crashes");
    w.size.y = 1200.0;
    w.settle();
    w.press("Edit player warnings");
    w.frames(4);
    assert!(w.app.page == Page::Messages && w.app.tab == 0);
    w.press("Edit countdowns for all servers");
    assert!(w.app.dialog.is_some());
}

#[test]
fn chips_say_whether_they_are_on() {
    let mut w = Window::new();
    {
        let mut config = w.app.engine.config();
        config.servers[0].restart_enabled = true;
        config.servers[0].restart_days = 1;
    }
    w.app.open_server(0);
    w.app.open_page(Page::Schedule);
    w.settle();
    assert_eq!(w.named("Mon").toggled, Some(Toggled::True));
    assert_eq!(w.named("Tue").toggled, Some(Toggled::False));
}

#[test]
fn the_dashboards_buttons_fit_a_small_window_during_a_countdown() {
    let mut w = Window::new();
    {
        let mut live = w.app.engine.live();
        (live[0].state, live[0].countdown) = (State::Stopping, Some(754));
    }
    // 1280x720 at 150%, the smallest page there is.
    w.size = SMALLEST_PAGE;
    w.settle();
    let zoom = w.ctx.zoom_factor();
    let edge = w.size.x / zoom - 24.0;
    let opens: Vec<Rect> = w.nodes.iter().filter(|n| n.name == "Open").map(|n| n.rect).collect();
    assert_eq!(opens.len(), 2);
    for name in ["More for The Island PvE", "More for Ragnarok Cluster"] {
        let menu = w.named(name).rect;
        assert!(menu.right() <= edge && opens.iter().all(|open| !open.intersects(menu)));
    }
    for rect in opens.iter().chain([&w.named("Cancel countdown").rect]) {
        assert!(rect.right() <= edge, "{rect:?} runs past {edge}");
    }
    let said = w.named("Stopping in 12:34").rect;
    assert!(said.width() > 85.0, "the time left is cut short: {said:?}");
    assert!(!said.intersects(w.named("Cancel countdown").rect));
}

#[test]
fn the_log_tab_remembers_its_file_and_filters() {
    let mut w = Window::new();
    let dir = own_dir("u1-log");
    let file = dir.join("server.log");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    w.app.logs.open_for_test(&file, "two");
    w.app.view = View::AppSettings;
    w.app.tab = log_viewer::LOG_TAB;
    w.settle();
    w.app.view = View::Home;
    w.frames(3);
    assert!(!w.app.logs.is_open(), "the text is let go of");
    w.app.view = View::AppSettings;
    let deadline = Instant::now() + Duration::from_secs(60);
    while w.app.logs.chosen_for_test().0.is_none() && Instant::now() < deadline {
        w.settle();
    }
    assert_eq!(w.app.logs.chosen_for_test(), (Some(file.clone()), "two".to_string()));
}

#[test]
fn cli_tools_start_off_and_apply_access_to_the_chosen_server() {
    let mut w = Window::new();
    let connect = "Let AI assistants and scripts connect";
    let risky = "Also let tools force stop, wipe, restore backups and send console commands on servers they control";
    let unshared = "No servers are shared yet, so tools see nothing. Choose some below.";
    let island = "AI and script access for The Island PvE";
    {
        let config = w.app.engine.config();
        assert!(!config.cli_enabled && !config.cli_allow_risky);
        assert!(config.servers.iter().all(|server| server.tool_access == 0));
    }
    w.app.open_cli_tab();
    w.frames(3);
    assert_eq!(w.named(connect).toggled, Some(Toggled::False));
    assert_eq!(w.named(risky).toggled, Some(Toggled::False));
    w.named("Off");
    w.named("No tools connected");
    w.named("AI and script access for Ragnarok Cluster");
    assert!(w.find(unshared).is_none());
    w.press(connect);
    assert!(w.app.engine.config().cli_enabled);
    w.named(unshared);
    w.press(island);
    w.named("Hidden");
    w.press("Control");
    let access: Vec<_> = w.app.engine.config().servers.iter().map(|server| server.tool_access).collect();
    assert_eq!(access, [2, 0]);
    assert!(w.app.engine.config_edit_due().is_some());
    assert!(w.find(unshared).is_none());

    w.app.open_server(0);
    w.size.y = 1000.0;
    w.frames(3);
    w.named("AI and script access");
    w.press(island);
    w.press("Watch only");
    assert_eq!(w.app.engine.config().servers[0].tool_access, 1);
    w.app.engine.config().cli_enabled = false;
    w.frames(3);
    assert!(w.find("AI and script access").is_none());
    assert!(w.find(island).is_none());
}

#[test]
fn cli_tools_badges_reflect_access_and_the_title_mark_opens_settings() {
    let mut w = Window::new();
    let title = "2 tools connected, open CLI and MCP settings";
    w.frames(3);
    assert!(w.find(title).is_none());
    assert!(w.find("AI can watch").is_none() && w.find("AI can control").is_none());
    w.app.preview_cli();
    w.frames(3);
    w.named("AI can watch");
    w.named("AI can control");
    w.press(title);
    assert!(w.app.view == View::AppSettings);
    assert_eq!(w.app.tab, cli_tools::CLI_TAB);
    w.named("Listening");
    w.named("2 tools connected");
    w.app.engine.config().cli_enabled = false;
    w.app.view = View::Home;
    w.frames(3);
    assert!(w.find("AI can watch").is_none() && w.find("AI can control").is_none());
}

#[test]
fn cli_tools_fit_the_settings_page_at_each_width() {
    for width in [860.0, 1000.0, 1280.0] {
        let mut w = Window::new();
        w.size = Vec2::new(width, 940.0);
        let config = crate::config::Config {
            no_save: true,
            ..Default::default()
        };
        w.app = App::with_config(&w.ctx, config, Some("unused.png".into()), Some("cli".into()));
        w.app.screenshot = None;
        assert_ne!(w.app.engine.server(0).unwrap().endpoint, w.app.engine.server(1).unwrap().endpoint);
        w.frames(3);
        for label in [
            "Help",
            "Let AI assistants and scripts connect",
            "AI and script access for The Island PvE",
            "AI and script access for Ragnarok Cluster",
            "Copy MCP settings for Claude Desktop",
            "Copy MCP settings for Claude Code",
            "Copy MCP settings for Cursor",
            "Copy MCP settings for VS Code",
            "Copy MCP settings for Codex",
            "Copy command line program path",
            "Recent activity",
        ] {
            let rect = w.named(label).rect;
            assert!(
                rect.left() >= 72.0 && rect.right() <= width,
                "{label} at {rect:?} out of bounds at {width}"
            );
        }
        for label in [
            "AI and script access for The Island PvE",
            "AI and script access for Ragnarok Cluster",
        ] {
            let rect = w.named(label).rect;
            assert!(rect.bottom() <= 622.0, "{label} at {rect:?} below the fold at {width} by 640");
        }
    }
}

#[test]
fn an_idle_window_asks_for_no_frame_on_any_page() {
    let settled = |w: &mut Window, what: &str| {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let mut live = w.app.engine.live();
            for l in live.iter_mut() {
                (l.state, l.memory, l.cpu) = (State::Running, 14 << 30, 3.0);
            }
        }
        w.settle();
        // Longer than every check's age, so the next frame starts them all again.
        std::thread::sleep(Duration::from_millis(3200));
        let count = asked.clone();
        w.ctx.set_request_repaint_callback(move |info| {
            if info.delay < Duration::from_secs(1) {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let before = asked.load(std::sync::atomic::Ordering::SeqCst);
        w.frame(Vec::new());
        let delay = w.repaint;
        // Time for what that frame asked the disk to come back.
        std::thread::sleep(Duration::from_millis(600));
        let after = asked.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(after - before, 0, "{what}: one idle frame asked for {} more", after - before);
        assert!(delay >= Duration::from_secs(1), "{what}: drawn again after {delay:?}");
    };
    // Each in a window of its own at the same time, as each takes seconds to go idle. A page is come to from the dashboard.
    std::thread::scope(|scope| {
        for page in [
            Page::Overview,
            Page::Stats,
            Page::Console,
            Page::Backups,
            Page::Schedule,
            Page::Updates,
            Page::Messages,
            Page::Alerts,
        ] {
            scope.spawn(move || {
                let mut w = Window::new();
                w.frames(2);
                w.app.open_server(0);
                w.app.open_page(page);
                settled(
                    &mut w,
                    NAV.iter().flat_map(|(_, pages)| pages.iter()).find(|(p, ..)| *p == page).unwrap().1,
                );
            });
        }
        scope.spawn(|| settled(&mut Window::new(), "dashboard"));
        for (tab, label) in [(0, "app settings"), (cli_tools::CLI_TAB, "CLI and MCP")] {
            scope.spawn(move || {
                let mut w = Window::new();
                w.frames(2);
                w.app.view = View::AppSettings;
                w.app.tab = tab;
                settled(&mut w, label);
            });
        }
    });
}

#[test]
fn the_watcher_is_told_what_is_on_screen() {
    use redraw::{Figures, Shown};
    let mut w = Window::new();
    assert_eq!(
        w.app.on_screen(),
        Shown {
            figures: Figures::Every,
            ..Shown::default()
        }
    );
    w.app.open_server(1);
    for (page, shown) in [
        (
            Page::Overview,
            Shown {
                figures: Figures::One(1),
                ..Shown::default()
            },
        ),
        (
            Page::Stats,
            Shown {
                figures: Figures::One(1),
                ..Shown::default()
            },
        ),
        (
            Page::Console,
            Shown {
                console: Some(1),
                ..Shown::default()
            },
        ),
        (Page::Mods, Shown::default()),
        (Page::GameSettings, Shown::default()),
    ] {
        w.app.open_page(page);
        assert_eq!(w.app.on_screen(), shown);
    }
    w.app.dialog = Some(Dialog::Monitor { index: 0, players: false });
    assert_eq!(w.app.on_screen().events, Some(0), "the events pop-up stays live over any page");
    w.app.view = View::AppSettings;
    w.app.dialog = None;
    assert_eq!(w.app.on_screen(), Shown::default());
    w.app.open_cli_tab();
    assert_eq!(
        w.app.on_screen(),
        Shown {
            tools: true,
            ..Shown::default()
        }
    );
}

#[cfg(windows)]
#[test]
fn a_restart_after_a_stuck_shutdown_is_still_no_setup_program() {
    use crate::session_end::{tests::send_with, watch};
    const CLOSE_APP: isize = 1;
    let w = Window::new();
    let ending = &w.app.engine;
    let hidden = watch(w.app.session_steps(&w.ctx, || {}), Duration::from_secs(20)).expect("a hidden window");
    assert_eq!(
        send_with(hidden, 0x11, 0, CLOSE_APP),
        0,
        "a setup program's, while the session goes on"
    );
    // Said for longer than the engine believes it.
    ending.pretend_session_ending.store(true, std::sync::atomic::Ordering::SeqCst);
    ending.pretend_session_end_stuck();
    assert!(!ending.session_ending(), "servers are looked after again");
    assert_eq!(send_with(hidden, 0x11, 0, CLOSE_APP), 1, "it was refused, and nothing saved");
    send_with(hidden, 0x16, 0, 0);
}

#[test]
fn a_web_password_that_would_keep_the_page_shut_isnt_taken_when_the_session_ends() {
    for (text, lan) in [("", false), ("", true), ("short", true)] {
        let mut w = Window::new();
        w.size = Vec2::new(1280.0, 1800.0);
        {
            let mut config = w.app.engine.config();
            config.web_password = "old-password-1".into();
            config.web_lan = lan;
        }
        (w.app.view, w.app.tab) = (View::AppSettings, 2);
        w.settle();
        w.press("Web page password");
        w.key(Key::A, Modifiers::COMMAND);
        w.key(Key::Backspace, Modifiers::NONE);
        if !text.is_empty() {
            w.frame(vec![Event::Text(text.into())]);
        }
        w.app.session.store(1, std::sync::atomic::Ordering::SeqCst);
        w.logic();
        assert_eq!(w.app.session.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            w.app.engine.config().web_password,
            "old-password-1",
            "{text:?}, network {lan}: the page wouldn't open at the next start"
        );
    }
}

#[test]
fn reg_f3_each_web_key_has_a_level_picker_and_a_new_key_only_watches() {
    use crate::config::{new_api_key, ApiKey, CONTROL, WATCH_ONLY};
    let mut w = Window::new();
    w.size = Vec2::new(1280.0, 1800.0);
    w.app.engine.config().api_keys = vec![
        ApiKey {
            access: CONTROL,
            ..new_api_key("Discord bot").unwrap()
        },
        new_api_key("Dashboard").unwrap(),
    ];
    (w.app.view, w.app.tab) = (View::AppSettings, 2);
    w.settle();
    w.named("Watch only: can read status, players and settings, with passwords left out.");
    w.named("Control: can also start, stop, update and change settings, and is needed to connect another Hub.");
    w.named("Access for the key Discord bot");
    w.press("Access for the key Dashboard");
    assert!(w.find("Hidden").is_none(), "a key that may do nothing is revoked instead");
    w.press("Control");
    assert_eq!(w.app.engine.config().api_keys[1].access, CONTROL, "the page's next request has it");
    assert!(w.app.engine.config_edit_due().is_some(), "and it is saved");
    w.press("Access for the key Discord bot");
    w.press("Watch only");
    assert_eq!(w.app.engine.config().api_keys[0].access, WATCH_ONLY);
    // The form makes a Watch only key unless Control is chosen first, and goes back to Watch only after.
    let name = |w: &mut Window, text: &str| {
        w.ctx
            .data_mut(|d| d.insert_temp(egui::Id::unique("api-key-name"), text.to_string()));
        w.frames(2);
    };
    name(&mut w, "Remote Hub");
    w.press("Access for the new key");
    w.press("Control");
    w.press("Make a key");
    name(&mut w, "Status board");
    w.press("Make a key");
    let made: Vec<_> = w
        .app
        .engine
        .config()
        .api_keys
        .iter()
        .map(|k| (k.description.clone(), k.access))
        .collect();
    assert_eq!(
        made[2..],
        [("Remote Hub".to_string(), CONTROL), ("Status board".to_string(), WATCH_ONLY)]
    );
}

#[test]
fn a_web_password_still_being_typed_is_kept_when_the_session_ends() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut w = Window::new();
    w.size = Vec2::new(1280.0, 1800.0);
    w.app.engine.config().web_password = "old-password-1".into();
    let typed = |w: &mut Window, text: &str| {
        (w.app.view, w.app.tab) = (View::AppSettings, 2);
        w.settle();
        w.press("Web page password");
        w.key(Key::End, Modifiers::NONE);
        w.frame(vec![Event::Text(text.into())]);
        assert_eq!(
            w.app.engine.config().web_password,
            "old-password-1",
            "half typed, it isn't the live one"
        );
        w.app.session.store(1, SeqCst);
        w.logic();
        assert_eq!(w.app.session.load(SeqCst), 2);
    };
    typed(&mut w, "-more");
    assert_eq!(w.app.engine.config().web_password, "old-password-1-more");
}

#[test]
fn a_background_panic_is_told_once_and_stays_on_screen() {
    let mut w = Window::new();
    let failures = crate::notices::BackgroundFailures::default();
    let worker = failures.start(&w.app.engine).unwrap();
    for _ in 0..3 {
        failures.record(false, "u1 window test");
    }
    drop(failures);
    worker.join().unwrap();
    w.logic();
    let told = || {
        crate::engine::lock(&w.app.engine.notices)
            .list()
            .iter()
            .filter(|n| n.text.contains("the u1 window test thread"))
            .count()
    };
    assert_eq!(told(), 1);
    w.frames(3);
    assert!(w.find("Restart the app").is_some(), "the dashboard says so until then");
    w.press("Restart the app");
    assert!(w.app.reopen);
}

#[cfg(windows)]
#[test]
fn what_is_typed_and_the_settings_are_saved_when_the_session_ends() {
    use crate::session_end::{tests::send_with, watch};
    use std::sync::atomic::Ordering::SeqCst;
    const QUERY: u32 = 0x11;
    const END: u32 = 0x16;
    let mut w = Window::new();
    let root = std::env::temp_dir().join(format!("hub-u1-session-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("config.json");
    w.app.engine.config().no_save = false;
    w.app.engine.use_test_settings_target(&file);
    w.app.open_server(1);
    // Typed, and its box still has the keyboard, so nothing has kept it yet.
    w.settle();
    let at = w
        .boxes()
        .iter()
        .find(|n| n.rect.width() > 200.0 && n.value.is_empty())
        .expect("the empty install folder box")
        .rect
        .center();
    w.click(at);
    let typed = root.join("Typed").to_string_lossy().into_owned();
    w.frame(vec![Event::Text(typed.clone())]);
    let endpoint = w.app.engine.config().servers[1].endpoint.clone();
    let left = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let leave = left.clone();
    let hidden = watch(
        w.app.session_steps(&w.ctx, move || drop(leave.fetch_add(1, SeqCst).to_string())),
        Duration::from_secs(20),
    )
    .expect("a hidden window");
    let windows = std::thread::spawn(move || {
        let agreed = send_with(hidden, QUERY, 0, 0);
        send_with(hidden, END, 1, 0);
        agreed
    });
    // The window goes on as eframe has it meanwhile.
    while !windows.is_finished() {
        w.logic();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!((windows.join().unwrap(), left.load(SeqCst)), (1, 1));
    let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).expect("the settings were saved")).unwrap();
    assert_eq!(saved["last_server"], endpoint.as_str(), "with the server that was open");
    assert_eq!(saved["servers"][1]["folder"], typed.as_str(), "and what was typed");

    // A window that never answers isn't waited for long, and a session that goes on leaves the app as it was.
    let hidden = watch(w.app.session_steps(&w.ctx, || panic!("it went on")), Duration::from_secs(20)).expect("a hidden window");
    let began = Instant::now();
    assert_eq!(send_with(hidden, QUERY, 0, 0), 1);
    send_with(hidden, END, 0, 0);
    assert!(began.elapsed() < Duration::from_secs(8));
    assert_eq!(w.app.session.load(SeqCst), 0);
    // What was begun still saves there for a moment.
    let _ = std::fs::remove_dir_all(root);
}

/// Two running servers with changes waiting, and the checks' answer in.
fn two_need_a_restart(w: &mut Window, root: &std::path::Path) {
    for (i, server) in w.app.engine.config().servers.iter_mut().enumerate() {
        // Nothing else to say about them, so the bell's list needs no scrolling.
        (server.rcon_password, server.session_name) = (format!("a-long-password-{i}"), format!("Server {i}"));
        server.folder = root.join(i.to_string()).to_string_lossy().into_owned();
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), "").unwrap();
    }
    for l in w.app.engine.live().iter_mut() {
        (l.state, l.applied_line) = (State::Running, "something else".into());
    }
    crate::engine::CheckClock::default().tick(&w.app.engine, Instant::now());
    w.frames(1);
    assert!(w
        .app
        .engine
        .check_issues()
        .iter()
        .any(|issue| matches!(issue.fix, Some(crate::checks::Fix::RestartNeeded(_)))));
}

#[test]
fn restart_these_in_the_bell_asks_about_the_servers_it_counted() {
    let dir = own_dir("f2-restart");
    let mut w = Window::new();
    two_need_a_restart(&mut w, &dir.0);
    w.app.set_notices_open(true);
    w.frames(3);
    w.press("Restart these");
    assert!(
        matches!(w.app.dialog, Some(Dialog::Bulk { .. })),
        "{:?}",
        w.app.engine.check_issues()
    );
    let said = |w: &Window| w.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join("\n");
    assert!(w.find("Restart 2 servers").is_some_and(|n| !n.disabled), "{}", said(&w));
    // The number follows at once when one no longer needs it.
    w.app.engine.live()[1].state = State::Stopped;
    w.frames(2);
    assert!(w.find("Restart 1 server").is_some_and(|n| !n.disabled), "{}", said(&w));
}

#[test]
fn a_crash_in_the_bell_opens_its_log_and_can_be_put_away() {
    let dir = own_dir("bell-crash");
    let mut w = Window::new();
    let endpoint = {
        let mut config = w.app.engine.config();
        config.servers[1].name = "Ragnarok".into();
        config.servers[1].folder = dir.0.to_string_lossy().into_owned();
        std::fs::create_dir_all(config.servers[1].logs_dir()).unwrap();
        std::fs::write(config.servers[1].logs_dir().join("ShooterGame.log"), "one\nthe last line\n").unwrap();
        config.servers[1].endpoint.clone()
    };
    let run = crate::checks::RunLog {
        from: 1,
        to: i64::MAX,
        file: "ShooterGame".into(),
    };
    let crash = || crate::checks::Issue {
        id: format!("crashed:1:{endpoint}"),
        level: crate::checks::Level::Problem,
        text: "Ragnarok crashed at 14:02 and is stopped.".into(),
        fix: Some(crate::checks::Fix::OpenLog(endpoint.clone(), Some(run.clone()))),
        servers: vec![1],
        peers: Vec::new(),
    };
    let server = w.app.engine.server(1);
    let text = "Crashed after 3 h 12 min and is stopped.";
    w.app.engine.notify_unlogged(server.as_ref(), crate::notices::Tone::Bad, text);
    w.app.engine.link_notice(&endpoint, text, Some(run.clone()), true);

    for name in ["Open log for Ragnarok", "Open the log for Ragnarok"] {
        w.app.engine.set_check_issues_for_test(vec![crash()]);
        (w.app.view, w.app.notices_open) = (View::Home, true);
        w.frames(3);
        assert!(!crate::engine::lock(&w.app.engine.notices).unread_bad(), "counted once");
        w.press(name);
        assert!(
            w.app.view == View::Server(1) && w.app.page == Page::Console && w.app.tab == 2,
            "{name}"
        );
        let began = Instant::now();
        while w.find("the last line").is_none() && began.elapsed() < Duration::from_secs(10) {
            w.settle();
        }
        w.named("the last line");
    }

    w.app.engine.set_check_issues_for_test(vec![crash()]);
    w.app.notices_open = true;
    w.frames(3);
    w.press("Dismiss Ragnarok crashed");
    assert!(w.app.engine.check_issues().is_empty());
}

#[test]
fn keeping_the_new_world_from_the_bell_ends_the_hold_and_open_backups_goes_there() {
    let dir = own_dir("bell-shrank");
    let mut w = Window::new();
    let server = {
        let mut config = w.app.engine.config();
        config.servers[1].name = "Ragnarok".into();
        config.servers[1].folder = dir.0.to_string_lossy().into_owned();
        config.servers[1].clone()
    };
    std::fs::create_dir_all(server.win64()).unwrap();
    std::fs::write(server.server_exe(), "").unwrap();
    w.app.engine.live()[1].shrank = Some(crate::backup::Shrank {
        was: 412 << 20,
        now: 38 << 20,
        since: chrono::Local::now(),
        kept: 0,
        trimmed: false,
        at_start: false,
        dinos: false,
    });
    let show = |w: &mut Window| {
        w.app.engine.refresh_check_issues();
        (w.app.view, w.app.notices_open) = (View::Home, true);
        w.frames(3);
    };
    show(&mut w);
    w.press("Open backups for Ragnarok");
    assert!(w.app.view == View::Server(1) && w.app.page == Page::Backups && w.app.tab == 0);
    show(&mut w);
    w.press("Keep the new world for Ragnarok");
    w.settle();
    w.press("Cancel");
    assert!(w.app.engine.world_lost(&server.endpoint).is_some());
    show(&mut w);
    w.press("Keep the new world for Ragnarok");
    w.settle();
    w.press("Keep the new world");
    let began = Instant::now();
    while w.app.engine.live()[1].shrank.is_some() && began.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(w.app.engine.live()[1].shrank.is_none() && w.app.engine.world_mark(&server).is_some());
    show(&mut w);
    assert!(w.find("Keep the new world for Ragnarok").is_none());
}

#[test]
fn a_full_backup_drive_is_named_on_the_backups_page_too() {
    let dir = own_dir("page-no-room");
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder = dir.0.to_string_lossy().into_owned();
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.settle();
    let runs = "Automatic backups run every 15 minutes while the server is running.";
    assert!(w.find(runs).is_some());
    w.app.engine.live()[0].no_room = Some(crate::backup::NoRoom {
        drive: "D:".into(),
        free: 1 << 30,
        need: 5 << 30,
    });
    w.frames(2);
    w.named("World backups have stopped for The Island PvE. D: has 1.0 GB free and a backup needs about 5.0 GB.");
    assert!(w.find(runs).is_none(), "the bell says they have stopped");
}

#[test]
fn each_backup_kept_outside_the_limits_says_why_on_its_row() {
    let dir = own_dir("page-kept");
    let mut w = Window::new();
    let server = {
        let mut config = w.app.engine.config();
        config.servers[0].folder = dir.0.to_string_lossy().into_owned();
        config.servers[0].clone()
    };
    let saves = server.saves_dir();
    std::fs::create_dir_all(&saves).unwrap();
    let make = |size: usize, build: Option<&str>, manual: bool| {
        // Backups are listed by the second they were made in.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(saves.join(format!("{}.ark", server.map)), vec![0; size]).unwrap();
        let what = crate::backup::Contents {
            map: server.map.clone(),
            advanced: false,
            profiles: false,
            cluster: None,
            settings: Vec::new(),
            mods: Vec::new(),
            save_games: None,
            server: None,
            before_update: build.map(str::to_owned),
        };
        crate::backup::create_made_owned(&saves, &server.backups_dir(), manual, &what, false, &server.endpoint).unwrap();
    };
    make(8 << 20, Some("1"), false);
    make(8 << 20, None, true);
    make(2 << 20, None, false);
    make(2 << 20, Some("2"), false);
    make(2 << 20, None, false);
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.app.tab = 0;
    w.looks_checked("backups-kept", |w, look| {
        let edge = w.size.x - 16.0;
        // The newest first. The last one, from before the loss too, says what matters more.
        let mut pills = Vec::new();
        for node in w
            .nodes
            .iter()
            .filter(|node| node.name.starts_with("Kept: ") || node.name == "Manual")
        {
            assert!(node.rect.right() <= edge, "{look}: {} {:?} runs past {edge}", node.name, node.rect);
            pills.push((node.rect.top(), node.name.clone()));
        }
        pills.sort_by(|a, b| a.0.total_cmp(&b.0));
        let pills: Vec<&str> = pills.iter().map(|(_, name)| name.as_str()).collect();
        let all = [
            "Kept: before an update",
            "Kept: after the world shrank",
            "Manual",
            "Kept: before the world shrank",
        ];
        assert!(
            all.starts_with(&pills) && !pills.is_empty() || look.starts_with("860"),
            "{look}: {pills:?}"
        );
        assert!(look != "1920" || pills == all, "{pills:?}");
    });
}

#[test]
fn a_damaged_world_in_the_bell_leads_to_the_backups_with_the_log_beside_them() {
    let mut w = Window::new();
    let endpoint = {
        let mut config = w.app.engine.config();
        config.servers[1].name = "Ragnarok".into();
        config.servers[1].endpoint.clone()
    };
    let damaged = crate::checks::Issue {
        id: format!("start-failed:1:{endpoint}"),
        level: crate::checks::Level::Problem,
        text: format!(
            "Ragnarok didn't start. The game closed 40 seconds after it was started.{}",
            crate::supervise::WORLD_DAMAGED
        ),
        fix: Some(crate::checks::Fix::OpenBackups(endpoint)),
        servers: vec![1],
        peers: Vec::new(),
    };
    let show = |w: &mut Window| {
        w.app.engine.set_check_issues_for_test(vec![damaged.clone()]);
        (w.app.view, w.app.notices_open) = (View::Home, true);
        w.frames(3);
    };
    w.painter = Some(Default::default());
    show(&mut w);
    w.looks_checked("bell-damaged-world", |w, look| {
        for name in ["Open backups for Ragnarok", "Open log for Ragnarok"] {
            let rect = w.named(name).rect;
            assert!(rect.is_positive() && rect.right() <= w.size.x, "{look}: {name} at {rect:?}");
        }
    });
    for (name, page) in [
        ("Open backups for Ragnarok", Page::Backups),
        ("Open log for Ragnarok", Page::Console),
    ] {
        show(&mut w);
        w.press(name);
        assert!(w.app.view == View::Server(1) && w.app.page == page, "{name}");
    }
}

#[test]
fn a_backup_waiting_its_turn_shows_on_the_page_and_can_be_cancelled() {
    let dir = own_dir("page-waiting");
    let mut w = Window::new();
    w.app.engine.config().servers[0].folder = dir.0.to_string_lossy().into_owned();
    let line = w.app.engine.backup_line.clone();
    let _turns = [line.try_enter(false, "a").unwrap(), line.try_enter(false, "b").unwrap()];
    w.app.open_server(0);
    w.app.open_page(Page::Backups);
    w.app.tab = 0;
    w.frames(3);
    w.press("Back up now");
    w.frames(2);
    assert!(w.named("Back up now").disabled);
    w.press("Cancel backup");
    let began = Instant::now();
    while w.app.engine.live()[0].backup_waiting.is_some() && began.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(10));
    }
    w.frames(2);
    assert!(w.find("Cancel backup").is_none() && !w.named("Back up now").disabled);
}

#[test]
fn a_history_row_fits_its_page_at_every_width() {
    for width in [860.0, 1000.0, 1105.0, 1150.0, 1280.0] {
        let mut w = Window::new();
        w.size = Vec2::new(width, 800.0);
        // The widest of each: a long name, a wide date, and the longer words of both buttons.
        w.app.engine.config().servers[0].history = Arc::new(vec![crate::config::HistoryEntry {
            name: "A player with quite a long name".into(),
            id: "a".repeat(32),
            first_seen: "2026-11-25 02:50".into(),
            last_seen: "2026-11-25 22:50".into(),
            sessions: 300,
            ..Default::default()
        }]);
        {
            let mut config = w.app.engine.config();
            (config.servers[0].manage_admins, config.servers[0].admins) = (true, vec!["a".repeat(32)]);
        }
        w.app.open_server(0);
        w.app.open_page(Page::Players);
        w.app.tab = 1;
        w.settle();
        let edge = width / w.ctx.zoom_factor() - 24.0;
        let menu = w.named("More for A player with quite a long name").rect;
        assert!(menu.right() <= edge, "{width}: the menu {menu:?} runs past {edge}");
        for button in ["Ban", "Remove admin"] {
            if let Some(node) = w.find(button) {
                assert!(node.rect.right() <= edge, "{width}: {button} {:?} runs past {edge}", node.rect);
            }
        }
        let (first, last) = (w.named("First seen").rect, w.named("Last seen").rect);
        assert!(
            first.right() < last.left() && last.right() < menu.left(),
            "{width}: {first:?} {last:?} {menu:?}"
        );
        // With no room for the buttons the menu does what they do.
        if w.find("Ban").is_none() {
            assert!(width < 1150.0, "{width}: there is room for the buttons");
            let at = menu.center();
            w.click(at);
            assert!(
                w.find("Ban").is_some() && w.find("Revoke admin status").is_some(),
                "{width}: the menu has neither"
            );
        }
    }
}

/// A server to move or copy, with its settings saved in a folder of the test's own.
fn movable(w: &mut Window, root: &std::path::Path) -> std::path::PathBuf {
    let install = root.join("server");
    std::fs::create_dir_all(install.join("ShooterGame").join("Binaries")).unwrap();
    std::fs::write(install.join("ShooterGame").join("world.ark"), vec![7; 1 << 16]).unwrap();
    w.app.engine.use_test_settings_target(&root.join("app").join("config.json"));
    let mut config = w.app.engine.config();
    config.no_save = false;
    config.servers[0].folder = install.to_string_lossy().into_owned();
    install
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn cancel_while_the_folders_are_checked_moves_nothing() {
    let dir = own_dir("f2-move");
    let mut w = Window::new();
    let install = movable(&mut w, &dir.0);
    let target = dir.0.join("moved");
    w.app.dialog = Some(Dialog::MoveFolder {
        index: 0,
        target: target.to_string_lossy().into_owned(),
        asked: Default::default(),
    });
    w.frames(10);
    let engine = w.app.engine.clone();
    // Its last checks wait for a save that is going on.
    let saving = crate::engine::lock(&engine.save_lock);
    w.press("Move");
    until("the move never began", || engine.state_of(0) == Some(State::Busy));
    w.frames(2);
    assert!(w.find("Checking the folders...").is_some());
    w.press("Cancel");
    assert!(w.app.dialog.is_none());
    drop(saving);
    until("the server was never given back", || engine.state_of(0) == Some(State::Stopped));
    assert!(install.is_dir() && !target.exists(), "the folder moved after it was cancelled");
    until("nothing was said", || {
        crate::engine::lock(&engine.toasts)
            .iter()
            .any(|toast| toast.text.contains("Nothing was moved"))
    });
    // Publishing the move needs the Linux PR 4 file adapter.
    #[cfg(windows)]
    {
        w.app.dialog = Some(Dialog::MoveFolder {
            index: 0,
            target: target.to_string_lossy().into_owned(),
            asked: Default::default(),
        });
        w.frames(10);
        w.press("Move");
        until("the move never ended", || {
            target.is_dir() && engine.state_of(0) == Some(State::Stopped)
        });
        assert!(!install.exists());
    }
}

#[test]
fn a_move_or_copy_called_off_before_it_acts_changes_nothing() {
    let dir = own_dir("f2-copy");
    let mut w = Window::new();
    let install = movable(&mut w, &dir.0);
    let engine = w.app.engine.clone();
    let target = dir.0.join("new");
    let there = target.to_string_lossy().into_owned();
    let off = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let count = engine.config().servers.len();
    for told in [
        engine.copy_server_unless(0, "Copy", &there, true, &off),
        engine.copy_server_unless(0, "Copy", &there, false, &off),
        engine.move_server_unless(0, &there, &off),
        engine.move_folder_unless(0, &there, &off),
    ] {
        assert_eq!(told, Err(crate::engine::TRANSFER_OFF.to_string()));
        assert_eq!(engine.state_of(0), Some(State::Stopped), "given back");
        assert!(install.is_dir() && !target.exists() && engine.config().servers.len() == count);
    }
    // Publishing the copy needs the Linux PR 4 file adapter.
    #[cfg(windows)]
    {
        off.store(false, std::sync::atomic::Ordering::SeqCst);
        let saving = crate::engine::lock(&engine.save_lock);
        engine.copy_server_unless(0, "Copy", &there, true, &off).unwrap();
        assert!(Arc::ptr_eq(&engine.live()[0].cancel_job, &off));
        drop(saving);
        until("the copy never ended", || engine.state_of(0) == Some(State::Stopped));
        assert!(
            target.is_dir() && engine.config().servers.len() == count + 1,
            "and not called off, it copies"
        );
    }
}

#[test]
fn escape_and_enter_at_the_close_question_leave_the_wizard_alone() {
    let mut w = Window::new();
    w.app.engine.live()[0].backing_up = true;
    w.app.wizard = Some(wizard::Wizard::default());
    w.frames(3);
    w.press("Create a new server");
    let name = w.boxes()[0].rect.center();
    w.click(name);
    w.frame(vec![Event::Text("Typed".into())]);
    w.close_asked();
    w.frames(3);
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
    w.key(Key::Escape, Modifiers::NONE);
    // Where the wizard is, by its title, with what was typed still in its box.
    let on = |w: &Window, title: &str| w.find(title).is_some();
    let typed = |w: &Window| w.boxes().iter().any(|n| n.value.contains("Typed"));
    assert!(on(&w, "About your server") && typed(&w), "Escape went to the wizard");
    assert!(w.app.dialog.is_none(), "and not to the question");
    w.close_asked();
    w.frames(3);
    // With nothing in it focused, Enter is still not the wizard's.
    if let Some(focused) = w.ctx.memory(|m| m.focused()) {
        w.ctx.memory_mut(|m| m.surrender_focus(focused));
    }
    w.frame(vec![Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    w.frames(2);
    assert!(on(&w, "About your server"), "Enter went on a step under the question");
    w.key(Key::Escape, Modifiers::NONE);
    assert!(w.app.dialog.is_none() && on(&w, "About your server"));
    w.key(Key::Escape, Modifiers::NONE);
    w.frames(2);
    assert!(!on(&w, "About your server"), "with the question gone Escape is the wizard's again");
}

#[test]
fn every_pop_ups_buttons_stay_inside_it() {
    let mut w = Window::new();
    w.size = Vec2::new(860.0, 800.0);
    {
        let mut config = w.app.engine.config();
        config.servers[0].name = "W".repeat(40);
        for server in &mut config.servers {
            (server.cluster_id, server.restart_enabled) = ("c".into(), true);
        }
    }
    w.app.engine.add_server(crate::config::Server {
        name: "Third".into(),
        endpoint: crate::config::new_id(),
        ..Default::default()
    });
    w.app.engine.live()[0].backing_up = true;
    w.app.engine.live()[1].state = State::Running;
    w.app.settings.loaded_for = Some(0);
    w.app.settings.draft_for_test();
    let server = w.app.engine.server(0).unwrap();
    let targets = || vec![(1, "Ragnarok Cluster".to_string(), true), (2, "Third".to_string(), true)];
    let player = || ("a".repeat(32), "Rex".to_string());
    let delete = "Also delete its install folder (only if safe and not shared)";
    let questions: Vec<(Dialog, Option<&str>)> = vec![
        (
            Dialog::ConfirmBan {
                index: 0,
                id: player().0,
                name: player().1,
            },
            None,
        ),
        (
            Dialog::ConfirmUnban {
                index: 0,
                id: player().0,
                name: player().1,
            },
            None,
        ),
        (Dialog::ConfirmClose, None),
        (Dialog::remove(0, &server), None),
        (Dialog::remove(0, &server), Some(delete)),
        (Dialog::StartWipes { index: 0, first: None }, Some("Start wiping")),
        (
            Dialog::CopyToAll {
                index: 1,
                what: super::schedule::WIPE_SCHEDULE,
                copy: |_, to| to.wipe_frequency = 1,
                targets: vec![(0, "W".into(), true)],
                link: false,
            },
            Some("Copy"),
        ),
        (
            Dialog::CopyToAll {
                index: 0,
                what: "Scheduled messages",
                copy: |_, _| {},
                targets: targets(),
                link: false,
            },
            Some("Copy"),
        ),
        (
            Dialog::CopyList {
                index: 0,
                what: "whitelist",
                path: crate::config::Server::join_list,
                targets: targets(),
            },
            Some("Replace"),
        ),
        (
            Dialog::Recovery {
                problem: "It is damaged".into(),
                note: None,
                items: Vec::new(),
                picked: None,
                pending: None,
                asking: None,
                cleaning: None,
            },
            None,
        ),
    ];
    let mut wrong = Vec::new();
    w.settle();
    for (n, (question, press)) in questions.into_iter().enumerate() {
        w.app.dialog = None;
        w.frames(5);
        // What is under the pop-up, which its backdrop covers.
        let under: Vec<(String, Rect)> = w.nodes.iter().map(|n| (n.name.clone(), n.rect)).collect();
        let recovery = matches!(&question, Dialog::Recovery { asking: None, .. });
        w.app.dialog = Some(question);
        w.frames(8);
        if let Some(press) = press {
            w.press(press);
            w.frames(4);
        }
        // The centred question has a symmetrical 430 point body with Close in its top header row.
        let middle = w.size.x / w.ctx.zoom_factor() / 2.0;
        let left = middle - 430.0 / 2.0;
        let sides = egui::Rangef::new(left - 1.0, left + 431.0);
        let own: Vec<(String, Rect)> = w
            .nodes
            .iter()
            .filter(|n| n.role == Role::Button && n.rect.is_positive())
            .map(|n| (n.name.clone(), n.rect))
            .filter(|node| !under.contains(node))
            .collect();
        assert!(own.len() > 1, "{n}: {own:?}");
        let dismiss = if recovery { "Exit" } else { "Close" };
        assert!(own.iter().any(|(name, _)| name == dismiss), "{n}: missing {dismiss} button");
        for (at, (name, rect)) in own.iter().enumerate() {
            let sides = if name == "Close" {
                egui::Rangef::new(left + 430.0 - 33.0, left + 431.0)
            } else {
                sides
            };
            if rect.left() < sides.min || rect.right() > sides.max {
                wrong.push(format!("{n}: {name:?} {rect:?} hangs out of {sides:?}"));
            }
            for (other, over) in &own[at + 1..] {
                if rect.shrink(1.0).intersects(*over) {
                    wrong.push(format!("{n}: {name:?} lies over {other:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_wipe_question_is_drawn_again_as_soon_as_the_saves_are_found() {
    let mut w = Window::new();
    w.app.dialog = Some(Dialog::Wipe(0));
    // The pop-up alone, as the pages ask for frames of their own.
    let size = w.size;
    let draw = |w: &mut Window| {
        let (ctx, app) = (w.ctx.clone(), &mut w.app);
        super::tests::draw_headless(&ctx, size, Vec::new(), &mut |ui| app.show_dialog(ui.ctx()))
    };
    for _ in 0..20 {
        draw(&mut w);
        std::thread::sleep(Duration::from_millis(10));
    }
    let soon = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (count, window) = (soon.clone(), std::thread::current().id());
    w.ctx.set_request_repaint_callback(move |info| {
        if info.delay.is_zero() && std::thread::current().id() != window {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    // Saves at another place are looked for anew, in a window that has come to rest: egui tells of a request only
    // when none is waiting already, as one is while the pop-up opens.
    let dir = own_dir("f2-none");
    w.app.engine.config().servers[0].folder = dir.join("server").to_string_lossy().into_owned();
    draw(&mut w);
    until("nothing asked for the frame that lights the button up", || {
        soon.load(std::sync::atomic::Ordering::SeqCst) > 0
    });
    assert!(draw(&mut w).named("Wipe world").is_some_and(|button| !button.2));
}

#[test]
fn an_idle_players_page_is_drawn_only_when_its_lists_change() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let dir = own_dir("f2-players");
    let mut w = Window::new();
    let server = {
        let mut config = w.app.engine.config();
        config.servers[0].folder = dir.0.to_string_lossy().into_owned();
        config.servers[0].history = Arc::new(vec![crate::config::HistoryEntry {
            name: "Amy".into(),
            id: "a".repeat(32),
            ..Default::default()
        }]);
        config.servers[0].clone()
    };
    std::fs::create_dir_all(server.ban_list().parent().unwrap()).unwrap();
    std::fs::write(server.ban_list(), "").unwrap();
    w.app.open_server(0);
    w.app.open_page(Page::Players);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    w.ctx.set_request_repaint_callback(move |info| {
        if info.delay < Duration::from_secs(1) {
            count.fetch_add(1, SeqCst);
        }
    });
    // A frame that finds the lists old and reads them again, in a window that has come to rest. How many frames come
    // of that, and when the next is due.
    let read_again = |w: &mut Window, tab: usize| {
        w.app.tab = tab;
        w.settle();
        w.app.players.read_again_for_test();
        let before = asked.load(SeqCst);
        w.frame(Vec::new());
        let delay = w.repaint;
        std::thread::sleep(Duration::from_millis(600));
        (asked.load(SeqCst) - before, delay)
    };
    let seen: Vec<(usize, Duration)> = (0..5).map(|tab| read_again(&mut w, tab)).collect();
    assert!(
        seen.iter().all(|(more, _)| *more == 0),
        "the same lists again were drawn again: {seen:?}"
    );
    assert!(
        seen[..2].iter().all(|(_, delay)| *delay > Duration::from_secs(3600)),
        "Online or History is drawn on a timer: {seen:?}"
    );
    assert!(
        seen[2..]
            .iter()
            .all(|(_, delay)| (Duration::from_secs(29)..Duration::from_secs(60)).contains(delay)),
        "the others aren't read again: {seen:?}"
    );
    // What changed is drawn at once, on the history too, which says who is banned.
    for (tab, text, shown) in [(1, "a".repeat(32), "Unban"), (2, String::new(), "Banned players: 0")] {
        std::fs::write(server.ban_list(), text).unwrap();
        assert!(read_again(&mut w, tab).0 > 0, "tab {tab}: a changed list wasn't drawn");
        w.frames(2);
        assert!(w.find(shown).is_some(), "tab {tab} doesn't say {shown}");
    }
}

#[test]
fn update_anyway_keeps_its_buttons_in_view() {
    let mut w = cluster_up();
    let id = {
        let mut config = w.app.engine.config();
        config.servers[0].name = "A server with quite a long name, as some of them have, for a second line".into();
        config.servers[0].endpoint.clone()
    };
    for size in [Vec2::new(860.0, 640.0), SMALLEST_PAGE] {
        w.size = size;
        for fix in [checks::Fix::UpdateAnyway(vec![id.clone()]), checks::Fix::Update(id.clone())] {
            w.app.dialog = Some(Dialog::check_restart(0, true, fix));
            w.frames(6);
            let choices = w.named("Warn players with a countdown first").rect;
            for button in ["Cancel", "Update and restart"] {
                let rect = w.named(button).rect;
                assert!(
                    rect.bottom() <= size.y - 8.0 && rect.top() > choices.bottom(),
                    "{button} is at {rect:?} of {size:?}"
                );
            }
        }
    }
}

/// The stand-in cannot run, so Steam gives no answer of its own.
fn update_steamcmd(dir: &std::path::Path) -> std::path::PathBuf {
    let steamcmd = dir.join("steamcmd.txt");
    std::fs::write(&steamcmd, "not a program").unwrap();
    steamcmd
}

/// Presses Update all (None) or a cluster's Update, as Steam has to be asked first.
fn press_update(w: &mut Window, steamcmd: &std::path::Path, cluster: Option<&str>) {
    *crate::engine::lock(&w.app.engine.latest_build) = None;
    w.app.engine.config().steamcmd_path = steamcmd.to_string_lossy().into_owned();
    w.app.ask_update_all(cluster);
    assert!(w.app.dialog.is_none(), "Steam is asked first");
}

/// Steam's answer to a press, as it came `ago` seconds ago.
fn steam_answers(w: &mut Window, cluster: Option<&str>, ago: u64) {
    let now = Instant::now();
    let app_info =
        r#""2430930" { "depots" { "branches" { "public" { "buildid" "5" } } "2430931" { "manifests" { "public" { "gid" "55" } } } } }"#;
    *crate::engine::lock(&w.app.engine.steam_app_info) = Some((now, app_info.into()));
    *crate::engine::lock(&w.app.engine.latest_build) = Some((now, Some("5".into())));
    crate::engine::lock(&w.app.engine.update_all_ask).push((
        cluster.map(str::to_string),
        Instant::now().checked_sub(Duration::from_secs(ago)).unwrap(),
    ));
}

/// Whose question is up.
fn update_asked(w: &Window) -> Option<Option<String>> {
    if let Some(Dialog::UpdateAll { cluster, .. }) = &w.app.dialog {
        Some(cluster.clone())
    } else {
        None
    }
}

/// Two running servers in one cluster.
fn cluster_up() -> Window {
    let w = Window::new();
    w.app.engine.config().servers.iter_mut().for_each(|s| s.cluster_id = "c".into());
    w.app.engine.live().iter_mut().for_each(|l| l.state = State::Running);
    w
}

#[test]
fn update_all_pressed_long_ago_asks_nothing() {
    let dir = own_dir("f2-update-old");
    let steamcmd = update_steamcmd(&dir);
    let mut w = cluster_up();
    press_update(&mut w, &steamcmd, None);
    steam_answers(&mut w, None, 61);
    w.frames(2);
    assert_eq!(update_asked(&w), None, "it acted on an answer from long ago");
    assert!(
        w.app
            .toasts
            .iter()
            .any(|shown| shown.toast.text.contains("Update all was not started")),
        "and says so"
    );
    assert!(crate::engine::lock(&w.app.engine.update_all_ask).is_empty());
}

#[test]
fn two_presses_waiting_for_steam_are_both_asked_about() {
    let dir = own_dir("f2-update-two");
    let steamcmd = update_steamcmd(&dir);
    for presses in [[None, Some("c")], [Some("c"), None]] {
        // Their answers come in turn, or both before a frame.
        for together in [false, true] {
            let mut w = cluster_up();
            for press in presses {
                press_update(&mut w, &steamcmd, press);
            }
            steam_answers(&mut w, presses[0], 0);
            if together {
                steam_answers(&mut w, presses[1], 0);
            }
            w.frames(2);
            assert_eq!(
                update_asked(&w),
                Some(presses[0].map(str::to_string)),
                "the first press was dropped"
            );
            if !together {
                steam_answers(&mut w, presses[1], 0);
            }
            w.frames(2);
            w.press("Cancel");
            w.frames(2);
            assert_eq!(
                update_asked(&w),
                Some(presses[1].map(str::to_string)),
                "the second press was dropped"
            );
        }
    }
}

#[test]
fn a_slow_answer_from_steam_is_still_acted_on() {
    let dir = own_dir("f2-update-slow");
    let steamcmd = update_steamcmd(&dir);
    let mut w = cluster_up();
    press_update(&mut w, &steamcmd, None);
    // However long ago it was pressed, the answer has only just come.
    steam_answers(&mut w, None, 0);
    w.frames(2);
    assert_eq!(update_asked(&w), Some(None), "the person who waited was refused");
}

#[test]
fn mods_found_on_disk_are_taken_in_on_any_page_and_a_broken_search_lets_go() {
    let mut w = Window::new();
    let server = w.app.engine.server(0).unwrap();
    let endpoint = server.endpoint.clone();
    let found = w.app.mods.begin_disk_search(&server);
    w.frames(2);
    found.send(Ok(vec![4242])).unwrap();
    w.frames(2);
    assert!(!w.app.mods.looking_for_test(), "the dashboard should have received the disk scan");
    let deadline = Instant::now() + Duration::from_secs(60);
    while w.app.engine.mod_import_progress(&endpoint).is_some() {
        assert!(Instant::now() < deadline, "the mod import did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        w.app.engine.server(0).unwrap().mods,
        [4242],
        "on the dashboard, not once the Mods page is opened again"
    );
    drop(w.app.mods.begin_disk_search(&server));
    w.frames(2);
    assert!(!w.app.mods.looking_for_test(), "still grey, as if it went on");
}

#[test]
fn the_page_title_keeps_its_room_in_a_small_window() {
    let mut wrong = Vec::new();
    for width in [860.0, 1000.0, 1105.0, 1280.0] {
        for (state, countdown) in [
            (State::Stopped, None),
            (State::Starting, None),
            (State::Running, None),
            (State::Stopping, Some(754)),
            (State::Stopping, None),
            (State::Updating, None),
            (State::Busy, None),
        ] {
            let mut w = Window::new();
            w.size = Vec2::new(width, 800.0);
            {
                let mut live = w.app.engine.live();
                (live[0].state, live[0].countdown) = (state, countdown);
            }
            w.app.open_server(0);
            for (page, title, _) in NAV.iter().flat_map(|(_, pages)| pages.iter()) {
                w.app.open_page(*page);
                w.frames(3);
                let shown = w
                    .nodes
                    .iter()
                    .find(|n| n.name == *title && n.rect.left() > 280.0 && n.rect.top() < 100.0)
                    .expect("the title")
                    .rect;
                let needs = w.ctx.fonts_mut(|f| {
                    f.layout_no_wrap(title.to_string(), egui::FontId::new(scale::TITLE, semibold()), TEXT)
                        .size()
                        .x
                });
                // The longest, beside the longest state, loses its last letters and has them on hover.
                if shown.width() < needs.min(TITLE_ROOM) - 1.0 || shown.right() > w.named("More").rect.left() {
                    wrong.push(format!("{width} {state:?}: {title} gets {shown:?} of {needs}"));
                }
                let help = w
                    .nodes
                    .iter()
                    .find(|n| n.name == page.help() && n.rect.top() < 100.0)
                    .map(|n| n.rect.width());
                if help.is_some_and(|help| help < 80.0) {
                    wrong.push(format!("{width} {state:?} {title}: a scrap of help, {help:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn reordering_saved_commands_cancels_a_pending_removal() {
    let mut w = Window::new();
    {
        let mut config = w.app.engine.config();
        config.rcon_profiles.clear();
        config.rcon_commands = vec!["ListPlayers".into(), "SaveWorld".into()];
    }
    w.size = Vec2::new(1280.0, 1100.0);
    w.app.view = View::AppSettings;
    w.app.tab = app_settings::REMOTE_TAB;
    w.frames(4);
    w.press("Remove");
    assert!(w.find("Remove it").is_some());
    w.press("Down");
    assert_eq!(w.app.engine.config().rcon_commands[0], "SaveWorld");
    assert!(w.find("Remove it").is_none(), "a different command inherited the first click");
}

#[test]
fn the_remote_consoles_two_lists_arm_apart() {
    let mut w = Window::new();
    {
        let mut config = w.app.engine.config();
        config.rcon_profiles = vec![crate::config::RconProfile {
            port: 27020,
            ..Default::default()
        }];
        config.rcon_commands = vec!["SaveWorld".into()];
    }
    w.size = Vec2::new(1280.0, 1600.0);
    w.app.view = View::AppSettings;
    let tab = (0..12).find(|tab| {
        w.app.tab = *tab;
        w.frames(3);
        w.find("Saved commands").is_some()
    });
    w.app.tab = tab.expect("the Remote console tab");
    w.frames(3);
    assert_eq!(w.nodes.iter().filter(|n| n.name == "Remove").count(), 2);
    w.press("Remove");
    assert_eq!(w.nodes.iter().filter(|n| n.name == "Remove it").count(), 1, "one click armed both");
}

#[test]
fn a_preview_shows_its_findings_without_keeping_notices() {
    let w = Window::new();
    let issues = w.app.engine.check_issues();
    assert!(
        issues.iter().any(|issue| matches!(issue.fix, Some(crate::checks::Fix::Install(_)))),
        "{issues:?}"
    );
    assert!(crate::engine::lock(&w.app.engine.notices).keys().next().is_none());
}

#[test]
fn the_pin_and_its_setting_are_hidden_on_wayland_and_the_setting_is_kept() {
    let pin = "Keep this window on top of others";
    for (system, shown) in [
        (crate::desktop::WindowSystem::X11, true),
        (crate::desktop::WindowSystem::Wayland, false),
    ] {
        crate::desktop::pretend_window_system(Some(system));
        let mut w = Window::new();
        w.frames(3);
        assert_eq!(w.find(pin).is_some(), shown, "{system:?}");
        w.app.engine.config().always_on_top = true;
        w.frames(1);
        let raised = w.commands.iter().any(|c| matches!(c, ViewportCommand::WindowLevel(_)));
        crate::desktop::pretend_window_system(None);
        assert_eq!(raised, shown, "{system:?}");
        assert!(w.app.engine.config().always_on_top, "the setting stays as it was");
    }
}

fn update_offer() -> crate::appupdate::Release {
    use crate::appupdate::{Asset, Package, Release};
    let asset = |name: &str, size| Asset {
        name: name.into(),
        url: format!("https://github.com/me/hub/releases/download/v9.0.0/{name}"),
        size,
    };
    Release {
        version: "9.0.0".into(),
        page: "https://github.com/me/hub/releases/tag/v9.0.0".into(),
        notes: None,
        package: Some(Package {
            archive: asset("ark-server-hub-9.0.0.zip", 31_000_000),
            sums: asset("SHA256SUMS.txt", 200),
            signature: asset("SHA256SUMS.txt.minisig", 300),
        }),
    }
}

#[test]
fn title_bar_update_shortcut_opens_the_right_step_without_restarting() {
    use crate::engine::lock;
    use crate::selfupdate::Stage;
    let mut w = Window::new();
    w.frames(3);
    let bell = w.named("Notifications").rect;
    assert!(w.find("App update available").is_none());
    let offer = update_offer();
    let page = offer.page.clone();
    *lock(&w.app.engine.app_update) = Some(offer);
    w.frames(3);
    let button = w.named("App update available");
    assert!(button.focusable && button.rect.width() > 120.0 && button.rect.right() <= bell.left());
    assert_eq!(bell, w.named("Notifications").rect);
    w.press("App update available");
    if cfg!(windows) {
        assert!(w.named("Download update").focusable);
        w.press("Cancel");
    } else {
        assert!(w.named("Open release page").focusable);
        w.key(Key::Escape, Modifiers::NONE);
    }
    assert_eq!(w.app.app_install.progress().stage, Stage::Idle);
    *lock(&w.app.engine.app_update) = None;
    w.frames(2);
    assert!(w.find("App update available").is_none());
    w.size = Vec2::new(460.0, 560.0);
    w.app.app_install.set_stage("9.0.0", &page, Stage::Verifying);
    w.frames(3);
    let compact = w.named("Preparing update");
    assert!(compact.focusable && compact.rect.width() <= 48.0 && compact.rect.left() > 0.0);
    w.press("Preparing update");
    w.press("Hide");
    w.app.app_install.set_stage("9.0.0", &page, Stage::Failed("Connection lost".into()));
    w.frames(3);
    w.press("Update failed");
    assert!(w.find("Open release page").is_some());
    w.key(Key::Escape, Modifiers::NONE);
    w.app.app_install.set_stage("9.0.0", &page, Stage::Installed);
    w.frames(3);
    w.press("Ready to install");
    assert!(w.named("Restart now").focusable && !w.app.update_restart);
    w.press("Later");
    assert!(w.named("Ready to install").focusable && !w.app.update_restart);
    assert!(w.find("Restart now").is_none());
}

#[test]
fn app_updates_panel_reviews_an_offer_and_resumes_progress_without_the_bell() {
    use crate::engine::lock;
    use crate::selfupdate::Stage;
    use crate::supervise::AppCheckStatus;
    let mut w = Window::new();
    w.size = Vec2::new(474.0, 560.0);
    let mut offer = update_offer();
    let page = offer.page.clone();
    offer.notes = Some(crate::appupdate::Notes {
        name: "Highlights".into(),
        body: "Faster backups.\n".repeat(200),
    });
    let package = offer.package.take();
    *lock(&w.app.engine.app_update) = Some(offer);
    lock(&w.app.engine.app_checks).status = AppCheckStatus::Checked(chrono::Local::now(), Some("9.0.0".into()));
    w.app.show_app_updates(&w.ctx);
    w.frames(3);
    assert!(w.named("Open release page").focusable && w.find("Review update").is_none());
    if !cfg!(windows) {
        return;
    }
    lock(&w.app.engine.app_update).as_mut().unwrap().package = package;
    w.frames(3);
    assert!(w.named("Review update").focusable);
    w.press("Review update");
    w.frames(3);
    assert!(w.find("Check now").is_none());
    w.press("What's new");
    w.frames(4);
    assert!(w.nodes.iter().any(|n| n.name.contains("Faster backups.")));
    for name in ["Cancel", "Open release page", "Download update"] {
        let button = w.named(name);
        assert!(
            button.focusable && Rect::from_min_size(egui::Pos2::ZERO, w.size).contains_rect(button.rect),
            "{name} {:?}",
            button.rect
        );
    }
    w.press("Cancel");
    assert_eq!(w.app.app_install.progress().stage, Stage::Idle);
    w.app
        .app_install
        .set_stage("9.0.0", &page, Stage::Downloading { done: 55, total: 100 });
    w.app.show_app_updates(&w.ctx);
    w.frames(3);
    assert!(w.find("Check now").is_none());
    w.press("Show progress");
    w.frames(3);
    assert!(w.named("Cancel download").focusable);
    w.press("Hide");
    w.app.app_install.set_stage("9.0.0", &page, Stage::Installed);
    w.app.show_app_updates(&w.ctx);
    w.frames(3);
    w.press("Review and restart");
    w.frames(3);
    assert!(w.named("Restart now").focusable);
    w.press("Later");
    assert!(!w.app.update_restart);
    assert_eq!(w.app.app_install.progress().stage, Stage::Installed);
}

#[test]
fn reg_f4_the_bell_offers_the_install_and_its_window_shows_each_step() {
    use crate::engine::lock;
    use crate::selfupdate::Stage;
    let mut w = Window::new();
    *lock(&w.app.engine.app_update) = Some(update_offer());
    w.app.set_notices_open(true);
    w.frames(3);
    // A build with no release key offers the release page, never an install.
    w.app.app_install = crate::selfupdate::Installer::with_keys(Vec::new());
    w.frames(2);
    assert!(w.find("Open release page").is_some() && w.find("Prepare update").is_none());
    // With a release key embedded, on Windows, it offers the install.
    w.app.app_install = crate::selfupdate::Installer::with_keys(vec![crate::release_sig::tests::Signer::new("k").key]);
    w.frames(2);
    if !cfg!(windows) {
        assert!(w.find("Open release page").is_some() && w.find("Prepare update").is_none());
        return;
    }
    let said = |w: &Window| w.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join("\n");
    let toasted = |w: &Window, what: &str| lock(&w.app.engine.toasts).iter().any(|t| t.text.contains(what));

    // An hourly refresh must never change the target of an open download confirmation.
    w.press("Prepare update");
    let original = lock(&w.app.engine.app_update).clone();
    lock(&w.app.engine.app_update).as_mut().unwrap().page = "https://github.com/other/hub/releases/tag/v9.0.0".into();
    w.frames(2);
    assert!(w.find("Download update").is_none() && said(&w).contains("available update changed"));
    *lock(&w.app.engine.app_update) = original.clone();
    w.app.set_notices_open(true);
    w.frames(2);
    w.press("Prepare update");
    lock(&w.app.engine.app_update).as_mut().unwrap().version = "9.0.1".into();
    w.frames(2);
    assert!(w.find("Download update").is_none());
    *lock(&w.app.engine.app_update) = original;
    w.app.set_notices_open(true);
    w.frames(2);

    // A server busy updating holds the restart: the window says why, and "Check again" asks once it is done.
    w.app.engine.live()[0].state = State::Updating;
    w.press("Prepare update");
    let text = said(&w);
    assert!(text.contains("Prepare version 9.0.0?"), "{text}");
    assert!(text.contains("You choose when to restart"), "{text}");
    assert!(text.contains("(29.6 MB) from GitHub, checks its signature"), "{text}");
    assert!(text.contains("Running servers keep running while the app restarts"), "{text}");
    assert!(text.contains("It can't restart right now:"), "{text}");
    assert!(w.find("Download update").is_none(), "{text}");
    for button in ["Cancel", "Open release page", "Check again"] {
        assert!(w.find(button).is_some_and(|n| n.focusable), "{button}: {text}");
    }
    w.app.engine.live()[0].state = State::Running;
    w.frames(2);
    assert!(
        said(&w).contains("It can't restart right now:"),
        "asked on the click, not every frame"
    );
    w.press("Check again");
    assert!(!said(&w).contains("It can't restart right now:"), "{}", said(&w));
    // A server that begins updating after the window opened, before Install is clicked: the click says why and
    // starts nothing.
    w.app.engine.live()[0].state = State::Updating;
    w.press("Download update");
    assert!(said(&w).contains("It can't restart right now:"), "{}", said(&w));
    assert_eq!(w.app.app_install.progress().stage, Stage::Idle);
    w.app.engine.live()[0].state = State::Running;
    w.press("Check again");
    // Until this start's pass over what an earlier update left has run, an install waits for it.
    w.press("Download update");
    let told = |w: &Window, what: &str| lock(&w.app.engine.notices).list().iter().any(|n| n.text.contains(what));
    assert!(told(&w, "still checking what an earlier update left"));
    // Running servers don't hold it. This test program isn't ark-server-hub.exe, so the install is refused before
    // anything is downloaded.
    w.app.app_install.settle_previous(None);
    w.press("Download update");
    assert_eq!(w.app.app_install.progress().stage, Stage::Idle);
    assert!(told(&w, "can't replace itself"));

    // Each step of an install, in the window and in the bell. Only a download can be cancelled.
    let page = "https://github.com/me/hub/releases/tag/v9.0.0";
    for (stage, shown, cancel) in [
        (
            Stage::Downloading {
                done: 10_000_000,
                total: 31_000_000,
            },
            "Downloading: 9.5 MB of 29.6 MB",
            true,
        ),
        (Stage::Verifying, "Checking its signature", false),
        (Stage::Installing, "Getting the new version ready", false),
    ] {
        w.app.app_install.set_stage("9.0.0", page, stage);
        w.app
            .engine
            .notify_unlogged(None, crate::notices::Tone::Info, "keeps the bell open");
        w.app.set_notices_open(true);
        w.frames(2);
        let text = said(&w);
        assert!(text.contains("Preparing version 9.0.0") && text.contains(shown), "{text}");
        assert!(
            text.contains(&format!("Preparing version 9.0.0. {shown}.")),
            "the bell says it too: {text}"
        );
        assert!(w.find("Hide").is_some(), "{text}");
        assert_eq!(w.find("Cancel download").is_some(), cancel, "{text}");
        if cancel {
            // Cancelling says so at once, and can't be asked twice.
            w.press("Cancel download");
            w.app.set_notices_open(true);
            w.frames(2);
            assert!(said(&w).contains("Cancelling the download"), "{}", said(&w));
            assert!(w.find("Cancel download").is_none());
        }
    }
    // Retrying a failed download asks for confirmation again. No files are fetched just by clicking Try again.
    w.app
        .app_install
        .set_stage("9.0.0", page, Stage::Failed("The connection was lost".into()));
    w.app.set_notices_open(false);
    w.frames(2);
    w.press("Try again");
    assert_eq!(w.app.app_install.progress().stage, Stage::Idle);
    assert!(w.find("Download update").is_some(), "{}", said(&w));
    // A failure keeps the page of the release it was about, even once a newer one is on offer.
    w.app.app_install.set_stage(
        "9.0.0",
        page,
        Stage::Failed("Windows doesn't let the app write to its own folder, C:\\Hub".into()),
    );
    lock(&w.app.engine.app_update).as_mut().unwrap().page = "https://github.com/me/hub/releases/tag/v9.1.0".into();
    w.frames(2);
    let text = said(&w);
    assert!(
        text.contains("Couldn't install version 9.0.0") && text.contains("its own folder, C:\\Hub."),
        "{text}"
    );
    assert!(text.contains("Your current version is unchanged."), "{text}");
    assert!(w.find("Try again").is_none(), "a changed release isn't retried as the old one");
    w.press("Open release page");
    assert_eq!(super::title_bar::OPENED.with(|o| o.borrow().last().cloned()).as_deref(), Some(page));
    w.app.set_notices_open(true);
    w.frames(2);
    assert!(w.find("Dismiss").is_some(), "the bell keeps it until it is put away: {}", said(&w));
    w.press("Open release page");
    assert_eq!(super::title_bar::OPENED.with(|o| o.borrow().last().cloned()).as_deref(), Some(page));

    // Installed: the restart closes the app, and running servers don't hold that close.
    w.app.app_install.set_stage("9.0.0", page, Stage::Installed);
    w.app.set_notices_open(true);
    w.frames(2);
    assert!(said(&w).contains("Version 9.0.0 is ready"), "{}", said(&w));
    w.logic();
    assert!(!w.app.update_restart, "the update waits for an explicit restart");
    w.app.engine.live()[0].state = State::Updating;
    w.press("Restart now");
    w.logic();
    assert!(!w.app.update_restart && toasted(&w, "can't restart right now"));
    w.app.engine.live()[0].state = State::Running;
    w.app.set_notices_open(true);
    w.frames(2);
    w.press("Restart now");
    w.logic();
    assert!(w.app.update_restart, "the close for the update has begun");
    // A server on its way up or down would be cut off, so the close asks as any close does.
    w.app.engine.live()[0].state = State::Starting;
    w.close_asked();
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
    w.frames(2);
    w.press("Keep it open");
    assert!(
        !w.app.update_restart && w.app.dialog.is_none(),
        "called off, the update stays installed"
    );
    assert_eq!(w.app.app_install.progress().stage, Stage::Installed);
    w.app.engine.live()[0].state = State::Running;
    w.app.set_notices_open(true);
    w.frames(2);
    // While a restart as administrator the person asked for is pending, "Restart now" is greyed out and says why,
    // and a restart asked for anyway isn't taken.
    w.app.elevate_after_close = true;
    w.frames(2);
    assert!(w.find("Restart now").is_some_and(|n| n.disabled), "{}", said(&w));
    assert!(said(&w).contains("restarting as administrator"), "{}", said(&w));
    w.app.app_install.ask_restart();
    w.logic();
    assert!(!w.app.update_restart && w.app.elevate_after_close);
    assert!(toasted(&w, "restarting as administrator"));
    assert_eq!(w.app.app_install.progress().stage, Stage::Installed);
    w.app.elevate_after_close = false;
    w.app.set_notices_open(true);
    w.frames(2);
    w.press("Restart now");
    w.logic();
    assert!(w.app.update_restart);
    // A plain reopening pending with it gives way, so only one copy would follow this one.
    w.app.reopen = true;
    w.close_asked();
    assert!(w.app.dialog.is_none(), "a running server doesn't ask to stop it");
    // No new copy is started in a test, which stands in for one that fails to start: the app stays open and says so,
    // and nothing else is restarted instead.
    assert!(!w.app.update_restart && !w.app.reopen);
    assert!(toasted(&w, "No update is waiting"));
    // An elevation the person asked for, made while the update's close was already under way, goes ahead instead,
    // and is settled first, so its close still asks about the running server as any close does.
    w.app.app_install.set_stage("9.0.0", page, Stage::Installed);
    (w.app.update_restart, w.app.elevate_after_close) = (true, true);
    lock(&w.app.engine.toasts).clear();
    w.close_asked();
    assert!(toasted(&w, "restarting as administrator"), "said why");
    assert!(!toasted(&w, "No update is waiting"), "the update's restart wasn't tried");
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)), "the usual question");
    assert!(
        !w.app.update_restart && w.app.elevate_after_close,
        "the elevation is kept, not dropped"
    );

    // What an earlier update left is settled only once this copy is really up: never before its window is shown.
    w.app.update_tidy = Some(std::time::Instant::now() - Duration::from_secs(60));
    w.logic();
    assert!(w.app.update_tidy.is_some());
}

#[test]
fn reg_f4_a_hidden_start_settles_what_an_update_left() {
    // A --background start, hidden as Windows says: once it has run a while, what an update left is settled without
    // waiting for the window to be shown; not before.
    let mut w = Window::new();
    crate::desktop::pretend_hidden(true);
    w.app.update_tidy = Some(std::time::Instant::now());
    w.logic();
    assert!(w.app.update_tidy.is_some(), "not at once");
    w.app.update_tidy = Some(std::time::Instant::now() - Duration::from_secs(31));
    w.logic();
    crate::desktop::pretend_hidden(false);
    assert!(w.app.update_tidy.is_none(), "settled after the hidden delay");
    // The elevation note says what the bell offers after that restart: the update again, not a restart.
    assert!(super::title_bar::ELEVATION_FIRST.ends_with("so the update waits. Install it again from the bell afterwards."));
}

#[test]
fn server_stats_shows_the_selected_servers_readings_and_fits_a_small_window() {
    let mut w = Window::new();
    w.size = SMALLEST_PAGE;
    w.app.open_server(0);
    {
        let mut live = w.app.engine.live();
        live[0].state = State::Running;
        // A newly booted Windows runner may have less uptime than a simulated long session.
        live[0].started = Some(Instant::now());
        live[0].cpu = 47.0;
        live[0].memory = 4 << 30;
    }
    w.settle();
    let stats = w.named("Server stats");
    assert!(stats.focusable);
    w.click(stats.rect.center());
    w.settle();
    assert!(w.app.page == Page::Stats);
    for label in ["Current status", "47%", "< 1 min", "Server information", "30 days"] {
        let rect = w.named(label).rect;
        assert!(rect.right() <= w.size.x / w.ctx.zoom_factor(), "{label} overflows: {rect:?}");
    }
    w.app.engine.live()[0].state = State::Stopped;
    w.frames(3);
    assert!(w.find("47%").is_none());
    assert!(w.nodes.iter().any(|n| n.name.starts_with("Live readings appear")));
    assert!(w.named("7 days").focusable);
    w.press("View port settings");
    assert!(w.app.page == Page::Launch);
}

#[test]
fn server_stats_keeps_populated_charts_aligned_and_gaps_empty() {
    let mut w = Window::new();
    w.app.open_server(0);
    w.app.preview_stats();
    let chart = |w: &Window, metric: &str| {
        let label = format!("{metric} over the last 1 hour: Latest");
        w.nodes
            .iter()
            .find(|n| n.role == Role::Image && n.name.starts_with(&label))
            .unwrap()
            .rect
    };
    for size in [Vec2::new(1280.0, 800.0), SMALLEST_PAGE] {
        w.size = size;
        w.frames(6);
        let players = chart(&w, "Players");
        assert!(
            players.bottom() < size.y / w.ctx.zoom_factor(),
            "players should be visible without scrolling"
        );
        for metric in ["CPU", "Memory"] {
            let rect = chart(&w, metric);
            assert_eq!(rect.x_range(), players.x_range(), "{metric} should share the time axis");
            assert!(rect.right() < size.x / w.ctx.zoom_factor(), "{metric} overflows: {rect:?}");
        }
        if size == SMALLEST_PAGE {
            assert!(w.named("Uptime").rect.top() > w.named("33%").rect.bottom());
        } else {
            assert!(chart(&w, "Memory").bottom() < size.y / w.ctx.zoom_factor());
            assert_eq!(w.named("Uptime").rect.top(), w.named("CPU").rect.top());
        }
    }
    let players = chart(&w, "Players");
    let hover = |w: &mut Window, minute: f32| {
        let x = 64.0 + (players.width() - 68.0) * minute / 60.0;
        w.frame(vec![Event::PointerMoved(players.left_center() + Vec2::new(x, 0.0))]);
        w.frames(10);
        w.nodes.iter().any(|node| node.name.contains("\nPlayers: "))
    };
    assert!(hover(&mut w, 20.5), "a recorded interval has a tooltip");
    assert!(!hover(&mut w, 24.5), "a missing interval has no reading");
    w.app.engine.live()[0].not_responding = true;
    w.frames(4);
    assert!(w.find("28 last seen").is_some());
    assert!(w.nodes.iter().any(|n| n.name.starts_with("The server isn't answering")));
}

#[test]
fn server_stats_switching_ranges_during_a_read_only_fetches_the_last_choice() {
    let mut w = Window::new();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads = calls.clone();
    *crate::engine::lock(&w.app.engine.history.before_read) = Some(Box::new(move || {
        reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = crate::engine::lock(&held).recv();
    }));
    w.app.open_server(0);
    w.app.open_page(Page::Stats);
    w.frames(4);
    w.press("24 hours");
    w.press("7 days");
    w.press("30 days");
    drop(release);
    w.settle();
    assert!(w
        .find("No readings in the last 30 days. Recording starts when the server runs.")
        .is_some());
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn reg_f5_overview_charts_each_servers_own_history_with_ranges_and_words() {
    let dir = crate::paths::TestDir::new("hub-history-window");
    let mut w = Window::new();
    w.size = Vec2::new(1280.0, 3000.0);
    let endpoint = w.app.engine.config().servers[0].endpoint.clone();
    w.app.engine.history.keep_at(dir.join("history.db"));
    let now = chrono::Utc::now().timestamp();
    let sample = |players, cpu, memory| crate::history::Sample { players, cpu, memory };
    w.app
        .engine
        .history
        .record(now - 120, &[(endpoint.clone(), sample(2, 10.0, 4 << 30))]);
    w.app.engine.history.record(now - 60, &[(endpoint, sample(3, 20.0, 6 << 30))]);
    w.app.open_server(0);
    w.app.open_page(Page::Overview);
    w.settle();
    let named = |w: &Window, start: &str| w.nodes.iter().filter(|node| node.name.starts_with(start)).count();
    let hour = w.named("1 hour");
    assert_eq!(
        (hour.role, hour.toggled),
        (Role::Button, Some(Toggled::True)),
        "the range is a picked button"
    );
    assert_eq!(w.named("24 hours").toggled, Some(Toggled::False));
    assert!(w.named("30 days").focusable, "ranges are reached by keyboard");
    assert_eq!(named(&w, "Players over the last 1 hour: Latest 3, sampled peak 3, average 2.5"), 1);
    assert_eq!(
        named(&w, "CPU over the last 1 hour: Latest 20.0%, sampled peak 20.0%, average 15.0%"),
        1
    );
    assert_eq!(named(&w, "Memory over the last 1 hour: Latest 6"), 1);
    assert!(
        w.find("Latest 3, sampled peak 3, average 2.5").is_some(),
        "the same in words on screen"
    );

    let chart = w.named("Players over the last 1 hour: Latest 3, sampled peak 3, average 2.5");
    assert_eq!(chart.role, Role::Image, "each chart is a picture with its place on screen");
    // Near its left edge.
    let at = chart.rect.left_center() + Vec2::new(80.0, 0.0);
    w.frame(vec![Event::PointerMoved(at)]);
    // Past the tooltip's delay.
    w.frames(10);
    assert!(
        // The earlier point is the nearer one, this far left.
        w.nodes.iter().any(|node| node.name.ends_with("\nPlayers: 2")),
        "the value under the pointer is shown: {:?}",
        w.nodes
            .iter()
            .map(|node| &node.name)
            .filter(|name| name.contains("Players"))
            .collect::<Vec<_>>()
    );

    w.press("30 days");
    w.settle();
    assert_eq!(w.named("30 days").toggled, Some(Toggled::True));
    assert_eq!(named(&w, "Players over the last 30 days: Latest 3"), 1);

    w.app.open_server(1);
    w.settle();
    assert!(w
        .find("No readings in the last 30 days. Recording starts when the server runs.")
        .is_some());
    assert_eq!(named(&w, "Players over the last"), 0, "another server's history isn't shown");
    drop(w);
}

#[test]
fn reg_f5_overview_history_says_while_it_reads_and_when_it_cant() {
    let dir = crate::paths::TestDir::new("hub-history-unreadable");
    // A folder where the file should be can never be opened as one.
    std::fs::create_dir_all(dir.join("history.db")).unwrap();
    let mut w = Window::new();
    w.size = Vec2::new(1280.0, 3000.0);
    w.app.engine.history.keep_at(dir.join("history.db"));
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);
    *crate::engine::lock(&w.app.engine.history.before_read) = Some(Box::new(move || {
        let _ = crate::engine::lock(&held).recv();
    }));
    w.app.open_server(0);
    w.app.open_page(Page::Overview);
    w.settle();
    assert!(w.find("Reading the history…").is_some(), "while the read is held");
    assert!(w.find("Basics").is_some(), "the rest of the page is drawn meanwhile");
    assert!(
        w.repaint >= Duration::from_millis(50),
        "a spinner alone doesn't redraw every frame: {:?}",
        w.repaint
    );
    drop(release);
    w.settle();
    assert!(w.find("Reading the history…").is_none());
    assert!(
        w.nodes
            .iter()
            .any(|node| node.name.starts_with("The history couldn't be read (") && node.name.ends_with("It is tried again in a minute.")),
        "the read failed and says so"
    );
    drop(w);
}

#[test]
fn an_ordinary_close_warns_before_discarding_an_app_update() {
    use crate::selfupdate::Stage;
    let mut w = Window::new();
    for (stage, warning) in [
        (Stage::Downloading { done: 0, total: 100 }, "cancels the app update"),
        (Stage::Verifying, "cancels the app update"),
        (Stage::Installing, "cancels the app update"),
        (Stage::Installed, "discards the prepared app update"),
    ] {
        w.app.app_install.set_stage("9.0.0", "", stage.clone());
        w.close_asked();
        assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
        w.frames(2);
        assert!(w.nodes.iter().any(|node| node.name.contains(warning)));
        w.press("Keep it open");
        assert_eq!(w.app.app_install.progress().stage, stage);
        assert!(w.app.dialog.is_none());
    }
}

#[test]
fn reg_f4_an_update_restart_keeps_a_hidden_app_hidden() {
    use crate::engine::lock;
    use crate::selfupdate::Stage;
    // One pass of the window's per-frame logic, which starts the update's close and settles a close asked for: the
    // window shown or hidden as Windows says (by Run in the background or a --background start, which winit doesn't
    // report), minimised or not.
    let pass = |w: &mut Window, visible: bool, minimized: bool, close: bool| {
        let mut raw = egui::RawInput::default();
        let root = raw.viewports.entry(egui::ViewportId::ROOT).or_default();
        (root.occluded, root.minimized) = (Some(false), Some(minimized));
        if close {
            root.events.push(egui::ViewportEvent::Close);
        }
        crate::desktop::pretend_hidden(!visible);
        let mut frame = eframe::Frame::_new_kittest();
        let app = &mut w.app;
        w.ctx
            .run_ui(raw, |ui| eframe::App::logic(app, ui.ctx(), &mut frame))
            .textures_delta
            .clear();
        crate::desktop::pretend_hidden(false);
    };
    // An update ready, and "Restart now" clicked.
    let ready = |w: &mut Window| {
        w.app.app_install.set_stage("9.0.0", "", Stage::Installed);
        w.app.app_install.set_installed(std::path::Path::new(r"C:\Hub"));
        w.app.app_install.ask_restart();
    };
    // Whether the app would have been reopened with --background: a test run reports what it would have launched.
    let reopens_hidden = |w: &Window| {
        let toasts = lock(&w.app.engine.toasts);
        let args = toasts
            .iter()
            .rev()
            .find_map(|toast| toast.text.split_once("it would reopen the app with: "))
            .map(|(_, args)| args.split(')').next().unwrap_or_default().to_string())
            .expect("the restart was tried");
        args.split(' ').any(|arg| arg == "--background")
    };
    // The close question asks while a server is starting, and "Close anyway" lets the close through.
    let ask_then_close_anyway = |w: &mut Window, visible_after: bool| {
        w.app.engine.live()[0].state = State::Starting;
        pass(w, !visible_after, false, true);
        assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)), "the close asked");
        w.app.engine.live()[0].state = State::Running;
        (w.app.dialog, w.app.close_confirmed) = (None, true);
        pass(w, visible_after, false, true);
    };

    // Hidden when the update's close began, then shown by the close question: still reopened hidden.
    let mut w = Window::new();
    ready(&mut w);
    pass(&mut w, false, false, false);
    assert!(w.app.update_restart);
    ask_then_close_anyway(&mut w, true);
    assert!(reopens_hidden(&w), "a hidden app shown by the close question reopens hidden");

    // Minimised when it began, restored by the time the close runs: still reopened hidden.
    let mut w = Window::new();
    ready(&mut w);
    pass(&mut w, true, true, false);
    pass(&mut w, true, false, true);
    assert!(reopens_hidden(&w), "a minimised app reopens hidden");

    // Shown by the tray's Open before the close began: reopened visible.
    let mut w = Window::new();
    pass(&mut w, false, false, false);
    pass(&mut w, true, false, false);
    ready(&mut w);
    pass(&mut w, true, false, false);
    pass(&mut w, true, false, true);
    assert!(!reopens_hidden(&w), "a window shown before the close began reopens visible");

    // Hidden when it began, the close called off, the window shown, then the restart asked for again: visible.
    let mut w = Window::new();
    ready(&mut w);
    pass(&mut w, false, false, false);
    w.app.engine.live()[0].state = State::Starting;
    pass(&mut w, false, false, true);
    assert!(matches!(w.app.dialog, Some(Dialog::ConfirmClose)));
    w.app.dialog = None;
    w.app.cancel_restart();
    w.app.engine.live()[0].state = State::Running;
    w.app.app_install.set_installed(std::path::Path::new(r"C:\Hub"));
    w.app.app_install.ask_restart();
    pass(&mut w, true, false, false);
    pass(&mut w, true, false, true);
    assert!(!reopens_hidden(&w), "shown again before the retried close, it reopens visible");
}

struct SoftwareGuard;

impl SoftwareGuard {
    fn set(on: bool) -> Self {
        theme::pretend_software(Some(on));
        Self
    }
}

impl Drop for SoftwareGuard {
    fn drop(&mut self) {
        theme::pretend_software(None);
    }
}

#[test]
fn software_mode_disables_feathering_shadows_and_scroll_animations_without_changing_gpu_mode() {
    {
        let _gpu = SoftwareGuard::set(false);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        assert!(ctx.tessellation_options(|o| o.feathering), "GPU mode keeps feathering on");
        let style = ctx.global_style();
        assert_eq!(style.visuals.popup_shadow, theme::LIFT, "GPU mode keeps popup drop shadow");
        assert_eq!(theme::modal_frame().shadow, theme::LIFT, "GPU mode keeps modal drop shadow");
        assert!(style.spacing.scroll.fade.strength > 0.0, "GPU mode keeps scroll fade");
        assert!(style.spacing.scroll.kinetic.decay_time > 0.0, "GPU mode keeps kinetic scroll");
        assert!(style.spacing.scroll.kinetic.rubber_band, "GPU mode keeps rubber-banding");
        assert!(style.scroll_animation.duration.max > 0.0, "GPU mode keeps scroll animation");
    }
    {
        let _sw = SoftwareGuard::set(true);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        assert!(!ctx.tessellation_options(|o| o.feathering), "software mode disables feathering");
        let style = ctx.global_style();
        assert_eq!(style.visuals.popup_shadow, egui::Shadow::NONE, "software mode drops popup shadow");
        assert_eq!(style.visuals.window_shadow, egui::Shadow::NONE, "software mode drops window shadow");
        assert_eq!(theme::modal_frame().shadow, egui::Shadow::NONE, "software mode drops modal shadow");
        assert_eq!(style.spacing.scroll.fade.strength, 0.0, "software mode disables scroll fade");
        assert_eq!(
            style.spacing.scroll.kinetic.decay_time, 0.0,
            "software mode disables kinetic scroll"
        );
        assert!(!style.spacing.scroll.kinetic.rubber_band, "software mode disables rubber-banding");
        assert_eq!(
            style.scroll_animation,
            egui::style::ScrollAnimation::none(),
            "software mode disables programmatic scroll animation"
        );
    }
}

#[test]
fn software_mode_wheel_scrolls_immediately_without_a_multi_frame_smoothing_tail() {
    let measure = |software: bool| {
        let _guard = SoftwareGuard::set(software);
        let mut w = Window::new();
        // Fill dashboard with enough servers to scroll cleanly at 1280x800.
        {
            let mut config = w.app.engine.config();
            let base = config.servers.len();
            for i in base..24 {
                config.servers.push(crate::config::Server {
                    name: format!("Scroll Server {i}"),
                    endpoint: format!("scroll-server-{i}"),
                    ..Default::default()
                });
            }
            drop(config);
            let mut live = w.app.engine.live();
            live.resize_with(24, Default::default);
        }
        w.app.view = View::Home;
        let run_with_hook = |w: &mut Window, dt: f64, events: Vec<Event>| {
            w.time += dt;
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, w.size)),
                events,
                time: Some(w.time),
                ..Default::default()
            };
            eframe::App::raw_input_hook(&mut w.app, &w.ctx, &mut raw);
            let app = &mut w.app;
            let mut output = w.ctx.run_ui(raw, |ui| app.draw(ui));
            output.textures_delta.clear();
            w.repaint = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        };
        let pointer = Pos2::new(640.0, 400.0);
        w.settle();
        run_with_hook(&mut w, 0.016, vec![Event::PointerMoved(pointer)]);
        for _ in 0..4 {
            run_with_hook(&mut w, 0.016, Vec::new());
        }
        let top_before = w.app.card_rects.first().expect("server rows drawn").top();
        run_with_hook(
            &mut w,
            0.016,
            vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, -3.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers: Modifiers::NONE,
            }],
        );
        // One follow-up frame handles egui's post-event pass; measure scroll applied immediately and
        // count how many frames the scroll position continues moving plus how many immediate repaints follow.
        run_with_hook(&mut w, 0.016, Vec::new());
        let mut last_top = w.app.card_rects.first().expect("server rows drawn").top();
        let moved_immediate = top_before - last_top;
        let mut extra_scroll_frames = 0usize;
        let mut immediate_repaints = 0usize;
        for _ in 0..30 {
            if !w.repaint.is_zero() {
                break;
            }
            immediate_repaints += 1;
            run_with_hook(&mut w, 0.016, Vec::new());
            let now_top = w.app.card_rects.first().expect("server rows drawn").top();
            if (now_top - last_top).abs() > 0.1 {
                extra_scroll_frames += 1;
                last_top = now_top;
            }
        }
        let moved_total = top_before - last_top;
        (moved_immediate, moved_total, extra_scroll_frames, immediate_repaints, w.repaint)
    };

    let (sw_first, sw_total, sw_extra_scroll, sw_tail, sw_repaint) = measure(true);
    let (gpu_first, gpu_total, gpu_extra_scroll, gpu_tail, _) = measure(false);
    assert!(sw_first > 100.0, "software wheel must apply the full notch immediately: {sw_first}");
    assert!(
        (sw_total - sw_first).abs() < 0.5,
        "software wheel should not drift after the notch: first {sw_first}, total {sw_total}"
    );
    assert_eq!(sw_extra_scroll, 0, "software wheel must finish scrolling in one frame");
    assert!(
        sw_tail <= 2,
        "software wheel must settle without a multi-frame smoothing tail (tail {sw_tail}, repaint {sw_repaint:?})"
    );
    assert!(
        sw_repaint > Duration::from_millis(100),
        "software wheel settles without immediate repaints: {sw_repaint:?}"
    );
    assert!(gpu_total > 100.0, "GPU wheel must still scroll the full notch: {gpu_total}");
    assert!(
        gpu_first < gpu_total * 0.75,
        "GPU wheel keeps gradual smoothing on frame 1: first {gpu_first}, total {gpu_total}"
    );
    assert!(
        gpu_extra_scroll >= 5 && gpu_tail >= 10,
        "GPU mode keeps smooth wheel animation tail: extra_scroll {gpu_extra_scroll}, tail {gpu_tail}"
    );
}

#[test]
fn direct_wheel_events_coalesces_notches_and_preserves_trackpad_and_modifiers() {
    let wheel = |delta: Vec2, modifiers: Modifiers| Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers,
    };
    let trackpad = Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, -4.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Trackpad,
        modifiers: Modifiers::NONE,
    };
    let mut events = vec![
        wheel(Vec2::new(0.0, -3.0), Modifiers::NONE),
        wheel(Vec2::new(0.0, -3.0), Modifiers::NONE),
        wheel(Vec2::new(0.0, -1.0), Modifiers::SHIFT),
        trackpad.clone(),
    ];
    direct_wheel_events(&mut events);
    assert_eq!(
        events.len(),
        5,
        "two coalesced Start+Move pairs plus untouched trackpad: {events:?}"
    );
    assert_eq!(
        events[0],
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::ZERO,
            phase: egui::TouchPhase::Start,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }
    );
    assert_eq!(events[1], wheel(Vec2::new(0.0, -6.0), Modifiers::NONE));
    assert_eq!(
        events[2],
        Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: Vec2::ZERO,
            phase: egui::TouchPhase::Start,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::SHIFT,
        }
    );
    assert_eq!(events[3], wheel(Vec2::new(0.0, -1.0), Modifiers::SHIFT));
    assert_eq!(events[4], trackpad);
}

/// A panel that grows past its width is moved off the window, and its own left side is cut off.
#[test]
fn a_long_player_name_stays_inside_the_online_panel() {
    let mut w = Window::new();
    let name = "A player with a really long name";
    {
        let mut live = w.app.engine.live();
        live[0].state = State::Running;
        live[0].players.push(crate::logwatch::Player {
            name: name.into(),
            id: "p1".into(),
            profile: String::new(),
        });
    }
    w.app.open_server(0);
    for page in [Page::Overview, Page::Console] {
        w.app.open_page(page);
        w.frames(5);
        let rect = w.named(name).rect;
        assert!(rect.right() <= w.size.x, "{rect:?}");
    }
}

/// The mod options are folded away until one of them is on.
fn open_mod_options(w: &mut Window) {
    if w.find("Restart when a mod updates").is_none() {
        let title = w.nodes.iter().find(|n| n.name.starts_with("Mod updates and startup"));
        let at = title.expect("the mod options are on the page").rect.center();
        w.click(at);
        w.settle();
    }
}
