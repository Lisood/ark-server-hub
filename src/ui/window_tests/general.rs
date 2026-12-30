//! App settings, General: nothing it offers may go missing, and every way in lands on its section.
use super::app_settings::SECTIONS;
use super::*;
use crate::engine::lock;
use serde_json::json;
use std::sync::mpsc::Receiver;

const UNREADABLE: &str = "Unreadable secrets";
const HOST_DISPLAY: &str = "Display on this PC";
const STOP_OPTIONS: &str = "Countdown and stop options...";
const HOST: &str = "Host only";

/// Every control of the General tab as it was in one long column, and the section it has now. A second entry with the
/// same name is a second control. `STOP_OPTIONS` is that window on this PC, and Stopping servers on a host's screens.
#[rustfmt::skip]
const CONTROLS: &[(&str, &str)] = &[
    ("button Forget unreadable secrets", UNREADABLE),
    ("slider ", "Display"),
    ("number 100%", "Display"),
    ("button Reset text size", "Display"),
    ("tick Hide my public address", "Display"),
    ("tick Open this app when I sign in to Windows", "Starting with Windows"),
    ("tick Open it as administrator with no prompt", "Starting with Windows"),
    ("text New servers go in", "Server files"),
    ("button Browse", "Server files"),
    ("button Set up SteamCMD for me", "Server files"),
    ("button Check now", "App updates"),
    ("button Choose version", "App updates"),
    ("button Use official project", "App updates"),
    ("tick Include test releases", "App updates"),
    ("text ", "App updates"),
    ("tick Manage startup load", "Starting servers"),
    ("number Maximum maps loading at once", "Starting servers"),
    ("number Minimum available memory", "Starting servers"),
    ("button Reset to 4 GiB", "Starting servers"),
    ("text Default reason", STOP_OPTIONS),
    ("number Countdown for automatic restarts and updates", STOP_OPTIONS),
    ("tick Skip the countdown when nobody is online", STOP_OPTIONS),
    ("tick Stay quiet during countdowns when nobody is online", STOP_OPTIONS),
    ("tick Use countdowns for stops and game updates on all servers", HOST),
    ("button Countdown and stop options...", "Stopping servers"),
    ("tick Force stop with players online if the console can't connect", "Stopping servers"),
    ("tick Restart one server at a time", "Restarting servers"),
    ("tick Restart servers when my public address changes", "Restarting servers"),
    ("number Wait after a manual stop", "Restarting servers"),
    ("number Warn when a running server stops answering for", "Watching servers"),
    ("tick Warn when two servers have the same session name", "Watching servers"),
    ("tick Warn when alerts are on but have no working link", "Watching servers"),
    ("tick Show changed settings file lines in the console", "Watching servers"),
    ("tick Warn when a settings file changes while a server runs", "Watching servers"),
    ("tick Lock setting pages while a server runs", "Watching servers"),
    ("tick Check all files on every update (slower)", "Server updates"),
    ("tick Download mods again after a server update", "Server updates"),
    ("tick Download updates to a cache, then copy them to each server", "Server updates"),
    ("tick Use Smart Copy", "Server updates"),
    ("tick Update servers set to auto update when using Start all", "Server updates"),
    ("tick Allow dev mode on individual mods", "Server updates"),
    ("number Tries before an update gives up", "Server updates"),
    ("text Steam cache parent", "Storage locations"),
    ("button Browse", "Storage locations"),
    ("text Default cluster folder", "Storage locations"),
    ("button Browse", "Storage locations"),
    ("tick Show the console when I start a server", "Server windows and CPU"),
    ("tick Use each server's CPU and priority settings", "Server windows and CPU"),
    ("list Server window", "Server windows and CPU"),
    ("text SteamCMD program", "SteamCMD"),
    ("button Browse", "SteamCMD"),
    ("tick Always open as administrator", "Administrator and certificates"),
    ("tick Check for certificates the game needs", "Administrator and certificates"),
    ("text CurseForge API key", "Mod search"),
    ("button Show CurseForge API key", "Mod search"),
    ("button Remove key", "Mod search"),
    ("text Client ID", "Epic online lookups"),
    ("text Client secret", "Epic online lookups"),
    ("button Show Client secret", "Epic online lookups"),
    ("text Deployment ID", "Epic online lookups"),
    ("button Use built-in connection", "Epic online lookups"),
    ("button Test connection", "Epic online lookups"),
    ("tick Lock the server order on the left", "Server list and title bar"),
    ("list Server tabs show", "Server list and title bar"),
    ("list Title bar shows", "Server list and title bar"),
    ("list Open settings files with", "Editor"),
    ("text Settings file editor", "Editor"),
    ("text Editor arguments", "Editor"),
    ("button Import a list...", "Creature and item lists"),
    ("button Manage", "Creature and item lists"),
    ("button Remove list", "Creature and item lists"),
    ("button Import a list...", "Creature and item lists"),
    ("button Manage", "Creature and item lists"),
    ("button Remove list", "Creature and item lists"),
];

/// Not on a host's screens, as before.
const LOCAL_ONLY: [&str; 7] = [
    "tick Open this app when I sign in to Windows",
    "tick Open it as administrator with no prompt",
    "button Set up SteamCMD for me",
    "button Reset to 4 GiB",
    "button Test connection",
    "button Forget unreadable secrets",
    "button Countdown and stop options...",
];

/// The page with every optional control on it: unreadable secrets, no SteamCMD, sign-in on, an editor to choose.
fn show_all(config: &mut crate::config::Config) {
    config.kept[0] = "kept".into();
    config.steamcmd_path = "C:/hub-test-nowhere/steamcmd.exe".into();
    config.start_memory_gib = 7;
    config.editor_mode = 0;
    config.stop_countdown = true;
    config.ui_scale = 1.0;
}

fn local() -> Window {
    let mut w = Window::new();
    w.app.run_at_login = Some(true);
    w.app.view = View::AppSettings;
    w.app.tab = 0;
    w
}

/// This window on the screens of a connected host. Its settings are read once `serve` gives them.
fn connected(operations: &[&str]) -> (Window, Receiver<crate::remote_host::Command>) {
    let (app, commands) = client::live_host(operations, json!({}));
    let mut w = Window::new();
    super::theme::apply(&w.ctx);
    w.app = app;
    w.app.view = View::AppSettings;
    w.app.tab = 0;
    (w, commands)
}

fn serve(w: &Window) {
    let config = crate::config::Config {
        editor_mode: 0,
        ..Default::default()
    };
    let settings = crate::host::api::app_settings::mirror::groups_of(&config);
    lock(&w.app.client.as_ref().unwrap().session.view).finish_app_load(Ok(json!({
        "settings": settings, "revisions": {"app": "a1", "passwords": "p1"}
    })));
}

fn section_titles(w: &Window) -> Vec<(&'static str, Rect)> {
    let names = SECTIONS.iter().map(|s| s.name).chain([UNREADABLE, HOST_DISPLAY]);
    names
        .filter_map(|name| {
            let title = |n: &&Node| n.role == Role::Label && n.name == name && n.rect.is_positive();
            w.nodes.iter().find(title).map(|n| (name, n.rect))
        })
        .collect()
}

/// Each control of the page as its name and section. One with no name of its own takes the label on its left.
fn controls(w: &Window) -> Vec<(String, &'static str)> {
    let titles = section_titles(w);
    let mut found = Vec::new();
    for n in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
        let kind = match n.role {
            Role::CheckBox => "tick",
            Role::Button => "button",
            Role::TextInput | Role::PasswordInput => "text",
            Role::SpinButton => "number",
            Role::ComboBox => "list",
            Role::Slider => "slider",
            _ => continue,
        };
        let above = titles
            .iter()
            .filter(|(_, r)| r.top() < n.rect.bottom() && r.left() <= n.rect.left() + 1.0);
        let Some(&(section, _)) = above.max_by(|a, b| a.1.top().total_cmp(&b.1.top())) else {
            continue;
        };
        if n.name == "Jump to section" {
            continue;
        }
        let label = w
            .nodes
            .iter()
            .filter(|l| l.role == Role::Label && l.rect.right() <= n.rect.left() + 1.0)
            .filter(|l| l.rect.top() < n.rect.center().y && l.rect.bottom() > n.rect.center().y)
            .max_by(|a, b| a.rect.right().total_cmp(&b.rect.right()));
        let name = match (label, n.role) {
            // A box says what it holds, so its row says what it is.
            (Some(label), Role::ComboBox | Role::SpinButton | Role::TextInput) => label.name.as_str(),
            _ => n.name.as_str(),
        };
        found.push((format!("{kind} {name}"), section));
    }
    found.sort();
    found
}

/// The whole page on one tall window, with every closed part open.
fn open_everything(w: &mut Window) {
    w.size = Vec2::new(1280.0, 9000.0);
    w.settle();
    for closed in [
        "Advanced settings",
        "CurseForge access",
        "Custom connection (advanced)",
        "GitHub project",
    ] {
        if w.find(closed).is_some() {
            w.press(closed);
        }
    }
    w.settle();
}

fn expected(keep: impl Fn(&str, &'static str) -> Option<&'static str>) -> Vec<(String, &'static str)> {
    let mut all: Vec<_> = CONTROLS
        .iter()
        .filter_map(|(control, section)| keep(control, section).map(|section| ((*control).to_owned(), section)))
        .collect();
    all.sort();
    all
}

fn same(found: &[(String, &str)], wanted: &[(String, &str)]) {
    let missing: Vec<_> = wanted.iter().filter(|c| !found.contains(c)).collect();
    let extra: Vec<_> = found.iter().filter(|c| !wanted.contains(c)).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "missing: {missing:#?}\nnot listed: {extra:#?}"
    );
    assert_eq!(found.len(), wanted.len(), "a control is there twice, or once instead of twice");
}

#[test]
fn every_general_setting_is_still_offered() {
    let mut w = local();
    show_all(&mut w.app.engine.config());
    let versions = w.app.app_install.available();
    open_everything(&mut w);
    let wanted = expected(|control, section| {
        let here = !matches!(section, HOST | STOP_OPTIONS) && (versions || control != "button Choose version");
        here.then_some(section)
    });
    same(&controls(&w), &wanted);

    // What left the page. The pin in the title bar is the same setting as the tick it had.
    w.press("Keep this window on top of others");
    assert!(w.app.engine.config().always_on_top);
    // A scheduled restart warns players even with countdowns off, so Stop options offers these either way.
    for countdown in [true, false] {
        w.app.engine.config().stop_countdown = countdown;
        w.press(STOP_OPTIONS);
        w.frames(3);
        for control in [
            "Reason",
            "Countdown for automatic restarts and updates",
            "Skip the countdown if nobody is online",
            "Don't send messages if nobody is online",
        ] {
            assert!(w.find(control).is_some(), "{control} with countdowns {countdown}");
        }
        assert_eq!(w.find("Countdown").is_some(), countdown);
        w.press("Cancel");
        w.frames(3);
    }
}

#[test]
fn every_general_setting_of_a_host_is_still_offered() {
    let (mut w, _commands) = connected(&["appSettings", "appSettingsEdit"]);
    w.settle();
    serve(&w);
    open_everything(&mut w);
    let wanted = expected(|control, section| match section {
        _ if LOCAL_ONLY.contains(&control) => None,
        "App updates" | "Storage locations" => None,
        "Display" => Some(HOST_DISPLAY),
        HOST | STOP_OPTIONS => Some("Stopping servers"),
        _ => Some(section),
    });
    same(&controls(&w), &wanted);
}

/// Asks for a section as a button on the screens now drawn does.
fn ask_for(w: &mut Window, section: &'static str) {
    set_screen_salt(w.app.client.as_ref().map(client::ClientLink::salt));
    w.app.open_general_section(&w.ctx, section);
    set_screen_salt(None);
}

/// The section must be in view, with the keyboard on its first control.
fn lands_on(w: &mut Window, section: &str) {
    w.settle();
    assert!(w.app.view == View::AppSettings && w.app.tab == 0, "{section}");
    let titles = section_titles(w);
    let title = titles.iter().find(|(name, _)| *name == section);
    let title = title.unwrap_or_else(|| panic!("no section {section}: {titles:?}")).1;
    let shown = Rect::from_min_max(Pos2::new(0.0, w.named("General").rect.bottom()), w.size.to_pos2());
    assert!(shown.contains_rect(title), "{section} is at {title:?}");
    let next = titles
        .iter()
        .map(|(_, r)| r.top())
        .filter(|top| *top > title.bottom())
        .fold(f32::MAX, f32::min);
    let id = w.ctx.memory(|m| m.focused());
    let id = id.unwrap_or_else(|| panic!("{section}: nothing has the keyboard"));
    let focus = w.ctx.read_response(id).expect("it is drawn").rect;
    assert!(
        focus.top() >= title.bottom() - 1.0 && focus.top() < next,
        "{section} at {title:?}, the keyboard at {focus:?}"
    );
}

/// Away from the page with Advanced closed, as when the app starts.
fn start_over(w: &mut Window) {
    set_screen_salt(w.app.client.as_ref().map(client::ClientLink::salt));
    w.ctx.data_mut(|d| d.insert_temp(screen_id("general-advanced"), false));
    set_screen_salt(None);
    w.app.view = View::Home;
    w.frames(2);
}

#[test]
fn every_way_in_opens_its_section() {
    let mut w = local();
    show_all(&mut w.app.engine.config());
    w.settle();
    for section in &SECTIONS {
        start_over(&mut w);
        ask_for(&mut w, section.name);
        lands_on(&mut w, section.name);
    }
    for name in super::help::general_targets() {
        assert!(SECTIONS.iter().any(|s| s.name == name), "Help points to {name}");
    }
    // Again where it already is: the keyboard stays on its first control.
    for _ in 0..2 {
        ask_for(&mut w, "Stopping servers");
        w.settle();
        let held = w.ctx.memory(|m| m.focused()).and_then(|id| w.ctx.read_response(id)).unwrap().rect;
        assert_eq!(held, w.named(STOP_OPTIONS).rect);
    }
    // Quick search, from its window.
    for (query, section) in [
        ("text size", "Display"),
        ("curseforge", "Mod search"),
        ("memory", "Starting servers"),
        ("cluster folder", "Storage locations"),
        ("steam program", "SteamCMD"),
        ("on top", "Server list and title bar"),
        ("pin", "Server list and title bar"),
        // The words on the controls themselves.
        ("hide my public address", "Display"),
        ("sign in", "Starting with Windows"),
        ("new servers go in", "Server files"),
        ("test releases", "App updates"),
        ("startup load", "Starting servers"),
        ("force stop", "Stopping servers"),
        ("public address changes", "Restarting servers"),
        ("same session name", "Watching servers"),
        ("lock pages", "Watching servers"),
        ("smart copy", "Server updates"),
        ("dev mode", "Server updates"),
        ("show console", "Server windows and CPU"),
        ("client id", "Epic online lookups"),
        ("open settings files with", "Editor"),
        ("import a list", "Creature and item lists"),
    ] {
        start_over(&mut w);
        w.key(Key::K, Modifiers::COMMAND);
        w.frames(4);
        w.frame(vec![Event::Text(query.into())]);
        w.frames(4);
        w.press(&format!("{section}, App settings"));
        lands_on(&mut w, section);
    }
    // Tools had the switch that hides the address, and still shows the address.
    start_over(&mut w);
    (w.app.view, w.app.tab) = (View::AppSettings, 5);
    w.settle();
    w.press("Hide or show my address");
    lands_on(&mut w, "Display");
    // The list on the page itself, which offers only what isn't in view already.
    start_over(&mut w);
    w.app.view = View::AppSettings;
    w.size.y = 1400.0;
    w.settle();
    let card = |w: &Window| w.nodes.iter().filter(|n| n.name == "Server files").count();
    let before = card(&w);
    w.press("Jump to section");
    assert!(w.find("Starting servers").is_some());
    assert_eq!(card(&w), before, "only its card");
    w.press("Restarting servers");
    lands_on(&mut w, "Restarting servers");
}

#[test]
fn every_way_in_opens_its_section_on_a_host() {
    let (mut w, _commands) = connected(&["appSettings", "appSettingsEdit"]);
    w.settle();
    // Asked for before the host answered, and kept until then.
    ask_for(&mut w, "Watching servers");
    w.settle();
    assert!(w.find("Watching servers").is_none());
    serve(&w);
    lands_on(&mut w, "Watching servers");
    for section in SECTIONS.iter().filter(|s| !matches!(s.name, "App updates" | "Storage locations")) {
        start_over(&mut w);
        ask_for(&mut w, section.name);
        if section.name == "Starting with Windows" {
            // Only a sentence there, so the keyboard goes to the next control.
            w.settle();
            assert!(w.find(section.name).is_some());
            continue;
        }
        lands_on(&mut w, if section.name == "Display" { HOST_DISPLAY } else { section.name });
    }
}

#[test]
fn the_first_screen_fits_and_advanced_opens_with_the_keyboard() {
    let mut w = local();
    show_all(&mut w.app.engine.config());
    w.app.engine.config().kept = Default::default();
    w.size = SMALLEST_PAGE;
    w.settle();
    let open = |w: &Window| section_titles(w).iter().any(|(name, _)| *name == "Starting servers");
    for control in [
        "Hide my public address",
        "Open this app when I sign in to Windows",
        "New servers go in",
    ] {
        let rect = w.named(control).rect;
        assert!(rect.bottom() <= SMALLEST_PAGE.y - 16.0, "{control} at {rect:?}");
    }
    w.size.y = 1400.0;
    w.settle();
    assert!(!open(&w), "Advanced is closed when the app starts");
    let line = w.named("Advanced settings").rect.center();
    let reached = (0..60).any(|_| {
        w.key(Key::Tab, Modifiers::NONE);
        let id = w.ctx.memory(|m| m.focused());
        id.and_then(|id| w.ctx.read_response(id)).is_some_and(|r| r.rect.contains(line))
    });
    assert!(reached, "Tab never reached Advanced");
    w.key(Key::Enter, Modifiers::NONE);
    w.frames(3);
    assert!(open(&w));
    w.key(Key::Space, Modifiers::NONE);
    w.frames(3);
    assert!(!open(&w));
    // It stays as it was left while the app is open.
    w.key(Key::Enter, Modifiers::NONE);
    w.app.view = View::Home;
    w.frames(3);
    w.app.view = View::AppSettings;
    w.frames(3);
    assert!(open(&w));
}

#[test]
fn opening_general_changes_nothing_that_was_saved() {
    let mut w = local();
    {
        let mut c = w.app.engine.config();
        show_all(&mut c);
        c.shutdown_reason = "Back soon".into();
        c.restart_countdown = 7;
        c.always_on_top = true;
        c.hide_public_ip = true;
        c.ui_scale = 1.25;
        c.tab_style = 1;
    }
    let before = serde_json::to_value(&*w.app.engine.config()).unwrap();
    open_everything(&mut w);
    let after = serde_json::to_value(&*w.app.engine.config()).unwrap();
    assert!(before == after, "opening the page changed a setting");
}

#[test]
fn stopping_servers_says_how_players_are_warned() {
    let mut w = local();
    w.size.y = 9000.0;
    w.settle();
    w.press("Advanced settings");
    for (countdown, minutes, says) in [
        (true, 15, "Players get 15 minutes of warning before automatic restarts and updates."),
        (true, 1, "Players get 1 minute of warning before automatic restarts and updates."),
        (true, 0, "Players get no warning before automatic restarts and updates."),
        (false, 15, "Countdowns are off for stops and game updates."),
    ] {
        {
            let mut c = w.app.engine.config();
            (c.stop_countdown, c.restart_countdown) = (countdown, minutes);
        }
        w.frames(2);
        assert!(w.find(says).is_some(), "{says}");
    }
}

#[test]
fn text_size_is_offered_whatever_a_host_answers() {
    let closed = "App settings for Box can only be opened on that PC.";
    for (operations, says) in [(&["profiles"][..], closed), (&["appSettings"][..], "Reading Box's app settings")] {
        let (mut w, _commands) = connected(operations);
        w.settle();
        assert!(w.find(says).is_some(), "{says}");
        assert!(w.find("Host settings are read-only.").is_none(), "{says}");
        assert!(w.find("Advanced settings").is_none() && w.find("Jump to section").is_none());
        w.press("Hide my public address");
        assert!(w.app.engine.config().hide_public_ip);
        w.app.engine.config().ui_scale = 1.1;
        w.size = Vec2::new(1400.0, 1000.0);
        w.frames(3);
        w.press("Reset text size");
        assert!((w.app.engine.config().ui_scale - 1.0).abs() < f32::EPSILON);
        lock(&w.app.client.as_ref().unwrap().session.view).machine.conn = crate::remote_host::Conn::Connecting;
        w.settle();
        assert!(w.find(closed).is_none(), "a host still being reached has refused nothing");
        assert!(w.find("Hide my public address").is_some());
    }
}

#[test]
fn a_tall_window_leaves_no_gap_around_the_command_line_program() {
    let mut w = local();
    w.app.tab = super::cli_tools::CLI_TAB;
    w.size = Vec2::new(1280.0, 1600.0);
    w.settle();
    let above = w.named("Copy settings for").rect.bottom();
    let program = w.named("Copy command line program path").rect.top();
    assert!(program - above < 120.0, "{above} to {program}");
}

#[test]
fn general_pictures() {
    let mut w = local();
    w.app.engine.config().servers_folder = "D:/ASA Servers".into();
    w.looks("general", |_| {});
    show_all(&mut w.app.engine.config());
    w.looks("general-everything", |_| {});
    w.app.engine.config().kept = Default::default();
    for section in ["Starting servers", "Stopping servers", "Server list and title bar"] {
        w.looks(&format!("general-{}", section.replace(' ', "-")), |w| ask_for(w, section));
    }
    for (name, operations, answered) in [
        ("host-refused", &["profiles"][..], false),
        ("host-loading", &["appSettings"][..], false),
        ("host", &["appSettings", "appSettingsEdit"][..], true),
        ("host-read-only", &["appSettings"][..], true),
    ] {
        let (mut w, _commands) = connected(operations);
        w.settle_at(w.size, 1.0);
        if answered {
            serve(&w);
        }
        w.looks(&format!("general-{name}"), |_| {});
        if answered {
            w.looks(&format!("general-{name}-stopping"), |w| ask_for(w, "Stopping servers"));
        }
    }
}
