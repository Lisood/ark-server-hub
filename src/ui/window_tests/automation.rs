//! The Automation pages: nothing they offer may go missing, and every control still changes the setting it changed.
use super::*;
use crate::config::Server;
use crate::engine::lock;
use crate::host::api::mirror;
use crate::remote_host::{Command, APP_SETTINGS};
use serde_json::{json, Map, Value};
use std::sync::mpsc::Receiver;

type Place = (Page, usize);
type Way = (&'static str, fn(&mut Window));

const RESTARTS: Place = (Page::Schedule, 0);
const GAME_UPDATES: Place = (Page::Updates, 0);
const MOD_UPDATES: Place = (Page::Mods, 0);
const CRASHES: Place = (Page::Updates, 0);
const WARNINGS: Place = (Page::Messages, 0);
const CHAT: Place = (Page::Messages, 1);

/// Each control that changes one setting of the open server: where it is, what is done to it, and that setting.
const SETTINGS: [(Place, &str, &str, &str); 11] = [
    (GAME_UPDATES, "Look for updates", "Every hour", "update_check_minutes"),
    (GAME_UPDATES, "Install game updates automatically", "", "auto_update"),
    (GAME_UPDATES, "Warn players", "15 min before", "update_warn_minutes"),
    (CRASHES, "Keep this server running", "", "auto_start"),
    (CRASHES, "Restart a stuck start", "After 20 min", "startup_timeout_minutes"),
    (
        MOD_UPDATES,
        "Hold starts and restarts if all active mods disappear",
        "",
        "hold_empty_mods",
    ),
    (
        MOD_UPDATES,
        "Download mods fresh on every scheduled restart",
        "",
        "reset_mods_on_restart",
    ),
    (MOD_UPDATES, "Restart when a mod updates", "", "restart_on_mod_update"),
    (MOD_UPDATES, "Clear mod files before every start", "", "clean_mods_on_start"),
    (
        WARNINGS,
        "Send restart and dino notices as on-screen messages",
        "",
        "advanced_messages",
    ),
    (CHAT, "Pause messages on this server", "", "pause_messages"),
];

/// Everything on, so nothing is hidden for being off.
fn busy_server(server: &mut Server) {
    server.auto_update = true;
    server.auto_start = true;
    server.update_check_minutes = 0;
    server.update_warn_minutes = None;
    server.startup_timeout_minutes = 0;
    server.auto_managed_mods = true;
    server.hold_empty_mods = true;
    server.restart_on_mod_update = false;
    server.advanced_messages = false;
    server.warning_times.clear();
    server.extra_args.clear();
    server.restart_enabled = true;
    server.dino_wipe = true;
}

fn local() -> Window {
    let mut w = Window::new();
    w.size = Vec2::new(1280.0, 2600.0);
    {
        let mut config = w.app.engine.config();
        config.curseforge_key = "fixture".into();
        config.stop_countdown = true;
        busy_server(&mut config.servers[0]);
    }
    w.app.open_server(0);
    w
}

fn go(w: &mut Window, (page, tab): Place) {
    w.app.open_page(page);
    w.app.tab = tab;
    w.settle();
    if (page, tab) == MOD_UPDATES {
        open_mod_options(w);
    }
}

/// Ticks a box, or picks `choice` from the list of that name.
fn set(w: &mut Window, name: &str, choice: &str) {
    if choice.is_empty() {
        w.press(name);
    } else {
        let list = w.nodes.iter().find(|n| n.role == Role::ComboBox && n.name == name);
        let at = list.unwrap_or_else(|| panic!("no list called {name}")).rect.center();
        w.click(at);
        w.frames(3);
        w.press(choice);
    }
    w.frames(3);
}

fn changed(w: &Window, was: &Server) -> Vec<String> {
    client::edits_between(was, &w.app.engine.config().servers[0])
        .into_iter()
        .map(|(_, field, _)| field)
        .collect()
}

#[test]
fn every_automation_control_still_changes_its_own_setting_and_no_other() {
    let mut w = local();
    for (place, name, choice, field) in SETTINGS {
        go(&mut w, place);
        let (was, other) = {
            let config = w.app.engine.config();
            (config.servers[0].clone(), config.servers[1].clone())
        };
        set(&mut w, name, choice);
        assert_eq!(changed(&w, &was), [field], "{name}");
        assert!(
            client::edits_between(&other, &w.app.engine.config().servers[1]).is_empty(),
            "{name}"
        );
        if field == "auto_update" {
            w.app.engine.config().servers[0].auto_update = true;
        }
    }
    go(&mut w, WARNINGS);
    let was = w.app.engine.config().servers[0].clone();
    w.press("Scheduled restart warnings in minutes");
    w.frame(vec![Event::Text("10, 5, 1".into())]);
    w.frames(2);
    assert_eq!(changed(&w, &was), ["warning_times"]);
    assert_eq!(w.app.engine.config().servers[0].warning_times, "10, 5, 1");
    // The list for every server is the Hub's own setting.
    go(&mut w, CHAT);
    let was = w.app.engine.config().servers[0].clone();
    w.press("Send these on all servers instead of each server's own");
    assert!(w.app.engine.config().global_messages_enabled && changed(&w, &was).is_empty());
}

#[test]
fn every_automation_link_still_opens_what_it_names() {
    let mut w = local();
    w.app.engine.config().stop_countdown = false;
    for (from, name, to) in [
        (GAME_UPDATES, "Open restart schedule", RESTARTS),
        (GAME_UPDATES, "Edit player warnings", WARNINGS),
        (GAME_UPDATES, "Open Mods for mod updates", MOD_UPDATES),
        (WARNINGS, "Change the warning before updates", GAME_UPDATES),
        (RESTARTS, "Automatic game update settings", GAME_UPDATES),
        (RESTARTS, "Edit player warnings", WARNINGS),
        (RESTARTS, "Wild dino wipes", (Page::Schedule, 1)),
    ] {
        go(&mut w, from);
        w.press(name);
        w.frames(3);
        assert!(w.app.page == to.0 && w.app.tab == to.1, "{name}");
    }
    for (from, name) in [
        (GAME_UPDATES, "Stop options"),
        (RESTARTS, "Stop options"),
        (WARNINGS, "Edit countdowns for all servers"),
    ] {
        go(&mut w, from);
        w.press(name);
        w.frames(3);
        assert!(w.app.dialog.take().is_some(), "{name}");
        w.frames(3);
    }
    // What stands in the way of the mod options says where to go.
    w.app.engine.config().servers[0].auto_managed_mods = false;
    go(&mut w, MOD_UPDATES);
    w.press("Launch options");
    w.frames(3);
    assert!(w.app.page == Page::Launch);
    go(&mut w, CRASHES);
    w.press("Change the manual stop wait for all servers");
    w.frames(3);
    assert!(w.app.view == View::AppSettings && w.app.tab == 0);
}

/// The settings that are saved together, with a value none of them starts with.
const FIVE: [(Place, &str, &str, &str); 5] = [
    (GAME_UPDATES, "Look for updates", "Every hour", "Every 10 minutes"),
    (GAME_UPDATES, "Warn players", "15 min before", "Same as restarts"),
    (GAME_UPDATES, "Install game updates automatically", "", ""),
    (CRASHES, "Keep this server running", "", ""),
    (CRASHES, "Restart a stuck start", "After 20 min", "Off"),
];

fn five(server: &Server) -> (bool, u32, Option<u32>, bool, u32) {
    (
        server.auto_update,
        server.update_check_minutes,
        server.update_warn_minutes,
        server.auto_start,
        server.startup_timeout_minutes,
    )
}

#[test]
fn updates_and_crash_recovery_save_all_five_settings_and_put_them_back() {
    let mut w = local();
    let was = w.app.engine.config().servers[0].clone();
    for (place, name, choice, _) in FIVE {
        go(&mut w, place);
        set(&mut w, name, choice);
    }
    assert_eq!(five(&w.app.engine.config().servers[0]), (false, 60, Some(15), false, 20));
    assert_eq!(changed(&w, &was).len(), 5);
    assert!(
        w.app.engine.config_edit_due().is_some(),
        "the edit waits to be written to the settings file"
    );
    for (place, name, _, before) in FIVE.into_iter().rev() {
        go(&mut w, place);
        if before.is_empty() {
            set(&mut w, name, "");
        } else {
            // The first choice names the value it stands for, so only its start is fixed.
            let list = w.nodes.iter().find(|n| n.role == Role::ComboBox && n.name == name).unwrap();
            let at = list.rect.center();
            w.click(at);
            w.frames(3);
            let choice = w
                .nodes
                .iter()
                .filter(|n| n.role != Role::ComboBox && n.focusable && n.rect.is_positive())
                .find(|n| n.name.starts_with(before))
                .unwrap_or_else(|| panic!("{before} is not in {name}"))
                .rect
                .center();
            w.click(choice);
            w.frames(3);
        }
    }
    assert_eq!(five(&w.app.engine.config().servers[0]), five(&was));
    assert!(changed(&w, &was).is_empty());
}

/// This window on a host's screens, with the settings of its first server and the countdowns read.
fn connected() -> (Window, Receiver<Command>) {
    let (app, commands) = client::live_host(&["profiles", "profileEdit", "appSettings"], json!({}));
    let mut w = Window::new();
    w.painter = Some(Default::default());
    super::theme::apply(&w.ctx);
    w.app = app;
    w.size = Vec2::new(1280.0, 2600.0);
    {
        let mut view = lock(&w.app.client.as_ref().unwrap().session.view);
        let mut server = Server {
            name: "The Island".into(),
            map: "TheIsland_WP".into(),
            ..Default::default()
        };
        busy_server(&mut server);
        let settings = mirror::settings_of(&server);
        let revisions: Map<String, Value> = settings.keys().map(|g| (g.clone(), json!("r1"))).collect();
        view.settings
            .insert("one".into(), json!({"settings": settings, "revisions": revisions}));
        view.finish_app_load(Ok(json!({
            "settings": {"app": {"restart_countdown": 15, "stop_countdown": true, "auto_start_pause_minutes": 30}},
            "revisions": {"app": "a1"}
        })));
        view.generation += 1;
    }
    w.app.open_server(0);
    w.settle();
    (w, commands)
}

#[test]
fn countdowns_a_host_keeps_to_itself_say_where_they_are() {
    let (mut w, _commands) = connected();
    let words = "Find them in App settings on that PC.";
    for shown in [true, false] {
        if !shown {
            lock(&w.app.client.as_ref().unwrap().session.view).settings.remove(APP_SETTINGS);
        }
        for place in [RESTARTS, GAME_UPDATES, WARNINGS] {
            go(&mut w, place);
            assert_eq!(says(&w, words), !shown, "{:?}", place.1);
        }
        if !shown {
            w.settle_at(Vec2::new(1280.0, 800.0), 1.0);
            w.picture("host-countdowns-not-in");
        }
    }
}

fn drafts(w: &Window) -> Vec<(String, Value)> {
    let view = lock(&w.app.client.as_ref().unwrap().session.view);
    assert!(view.drafts.iter().all(|d| d.profile_id == "one" && d.profile_id != APP_SETTINGS));
    let mut found: Vec<_> = view.drafts.iter().map(|d| (d.field.clone(), d.value.clone())).collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

#[test]
fn the_same_five_settings_of_a_host_are_drafts_until_saved_and_can_be_discarded() {
    let (mut w, commands) = connected();
    let was = w.app.engine.config().servers[0].clone();
    let edit = |w: &mut Window| {
        for (place, name, choice, _) in FIVE {
            go(w, place);
            set(w, name, choice);
        }
    };
    edit(&mut w);
    let wanted = [
        ("auto_start".to_owned(), json!(false)),
        ("auto_update".to_owned(), json!(false)),
        ("startup_timeout_minutes".to_owned(), json!(20)),
        ("update_check_minutes".to_owned(), json!(60)),
        ("update_warn_minutes".to_owned(), json!(15)),
    ];
    assert_eq!(drafts(&w), wanted);
    let saves = |commands: &Receiver<Command>| commands.try_iter().filter(|c| matches!(c, Command::Save(_))).count();
    assert_eq!(saves(&commands), 0, "nothing goes to the host until it is asked to save");
    w.press("Discard changes");
    w.settle();
    assert!(drafts(&w).is_empty());
    assert_eq!(five(&w.app.engine.config().servers[0]), five(&was));

    edit(&mut w);
    w.press("Save to Box");
    let sent: Vec<_> = commands
        .try_iter()
        .filter_map(|c| match c {
            Command::Save(drafts) => Some(drafts),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].len(), 5, "the five are sent together");
}

/// The names of what can be used on the page, whatever it changes.
fn offered(w: &Window) -> Vec<String> {
    let mut found: Vec<_> = w
        .nodes
        .iter()
        .filter(|n| n.focusable && n.rect.is_positive() && n.role != Role::Label)
        .map(|n| format!("{:?} {}", n.role, n.name))
        .collect();
    found.sort();
    found
}

/// What each page offered before the pages were joined, and where that is now. Yearly events have a test of their own.
#[test]
fn nothing_the_automation_pages_offered_is_missing() {
    let lists: [(Place, &[&str]); 8] = [
        (
            RESTARTS,
            &[
                "Button Copy exactly to...",
                "Button Copy to all servers",
                "Button Copy to this cluster",
                "Button Mon",
                "Button Sun",
                "CheckBox Restart after a set number of hours",
                "CheckBox Restart on a schedule",
                "CheckBox Restart when memory use stays high",
                "CheckBox Space restarts evenly through the day",
                "CheckBox Update the server during restarts",
                "Link Automatic game update settings",
                "Link Edit player warnings",
                "Link Wild dino wipes",
                "SpinButton Hour",
                "SpinButton Minute",
                "SpinButton min apart",
            ],
        ),
        (
            (Page::Schedule, 1),
            &[
                "Button Copy the world wipe schedule to all servers",
                "Button Start wiping on this schedule",
                "Button month",
                "Button week",
                "CheckBox Clear wild dinos on a timer",
                "CheckBox Replace all wild dinos after a scheduled restart",
                "ComboBox Sunday",
                "SpinButton minutes",
            ],
        ),
        (
            GAME_UPDATES,
            &[
                "Button Open restart schedule",
                "CheckBox Install game updates automatically",
                "ComboBox Look for updates",
                "ComboBox Warn players",
                "Link Edit player warnings",
            ],
        ),
        (
            MOD_UPDATES,
            &[
                "CheckBox Clear mod files before every start",
                "CheckBox Download mods fresh on every scheduled restart",
                "CheckBox Hold starts and restarts if all active mods disappear",
                "CheckBox Restart when a mod updates",
            ],
        ),
        (
            CRASHES,
            &[
                "CheckBox Keep this server running",
                "ComboBox Restart a stuck start",
                "Link Change the manual stop wait for all servers",
            ],
        ),
        (
            WARNINGS,
            &[
                "Button Edit countdowns for all servers",
                "CheckBox Send restart and dino notices as on-screen messages",
                "TextInput Scheduled restart warnings in minutes",
            ],
        ),
        (
            CHAT,
            &[
                "Button Add a message",
                "Button Clear other servers' individual messages...",
                "CheckBox Pause messages on this server",
                "CheckBox Send these on all servers instead of each server's own",
            ],
        ),
        (
            (Page::Alerts, 0),
            &[
                "Button Copy these alerts to all servers",
                "Button Send a test",
                "Button Show Webhook link",
                "CheckBox Admin commands",
                "CheckBox Chat messages",
                "CheckBox Crashes and failures",
                "CheckBox Include the last 10 seconds of the countdown",
                "CheckBox Players join or leave",
                "CheckBox Server is up",
                "CheckBox Server not responding",
                "CheckBox Server shutting down",
                "CheckBox Server starting",
                "CheckBox Server stopped",
                "CheckBox Server updating",
                "CheckBox Shutdown countdown",
                "CheckBox Use the folder name instead of the server name in alerts",
                "PasswordInput Webhook link",
                "TextInput Server is up message",
                "TextInput Server not responding message",
                "TextInput Server shutting down message",
                "TextInput Server starting message",
                "TextInput Server stopped message",
                "TextInput Server updating message",
            ],
        ),
    ];
    let mut w = local();
    for (place, names) in lists {
        go(&mut w, place);
        let found = offered(&w);
        for name in names {
            assert_eq!(found.iter().filter(|n| n == name).count(), 1, "{name}: {found:?}");
        }
    }
    let automation = NAV.iter().find(|(group, _)| *group == "Automation").unwrap().1;
    let names: Vec<_> = automation.iter().map(|(_, name, _)| *name).collect();
    assert_eq!(names, ["Restarts & Events", "Updates and crashes", "Player messages", "Alerts"]);
}

#[test]
fn each_setting_that_moved_has_one_home() {
    let mut w = local();
    for (name, homes) in [
        ("ComboBox Warn players", vec![GAME_UPDATES]),
        ("CheckBox Restart when a mod updates", vec![MOD_UPDATES]),
        ("CheckBox Hold starts and restarts if all active mods disappear", vec![MOD_UPDATES]),
        ("CheckBox Keep this server running", vec![CRASHES]),
        ("Button Edit countdowns for all servers", vec![WARNINGS]),
    ] {
        let mut found = Vec::new();
        for place in [RESTARTS, GAME_UPDATES, MOD_UPDATES, WARNINGS, CHAT] {
            go(&mut w, place);
            if offered(&w).iter().any(|n| n == name) {
                found.push(place);
            }
        }
        assert!(found == homes, "{name}: {}", found.len());
    }
}

fn says(w: &Window, words: &str) -> bool {
    w.nodes.iter().any(|n| n.name.contains(words))
}

#[test]
fn the_updates_page_says_what_a_mod_update_does_and_the_warnings_page_what_an_update_does() {
    let mut w = local();
    let mut check = |change: &dyn Fn(&mut Server), words: &str| {
        change(&mut w.app.engine.config().servers[0]);
        go(&mut w, GAME_UPDATES);
        assert!(says(&w, words), "{words}");
    };
    check(&|s| s.mods.clear(), "No mods are selected.");
    check(
        &|s| {
            s.mods = vec![101, 102];
            s.disabled_mods.clear();
            s.hold_empty_mods = false;
        },
        "Doesn't restart when a mod updates. New versions load at the next start.",
    );
    check(
        &|s| (s.restart_on_mod_update, s.hold_empty_mods) = (true, true),
        "Restarts when a mod updates. Checks for missing mods before a start.",
    );
    check(&|s| s.auto_managed_mods = false, "Mod downloads are off, so mods aren't updated.");
    check(&|s| s.disabled_mods = vec![101, 102], "No mods are selected.");
    for (warning, words) in [
        (None, "Before an update: same as restarts ("),
        (Some(0), "Before an update: no warning"),
        (Some(15), "Before an update: 15 min"),
    ] {
        w.app.engine.config().servers[0].update_warn_minutes = warning;
        go(&mut w, WARNINGS);
        assert!(says(&w, words), "{words}");
    }
}

#[test]
fn old_names_still_find_the_settings() {
    let mut w = local();
    for (query, row, place) in [
        ("recovery", "Updates and crashes", GAME_UPDATES),
        ("keep running", "Updates and crashes", GAME_UPDATES),
        ("stuck", "Updates and crashes", GAME_UPDATES),
        ("player warnings", "Warnings", WARNINGS),
        ("mod updates", "Mod updates", MOD_UPDATES),
        ("messages", "Scheduled messages", CHAT),
    ] {
        w.size = Vec2::new(1280.0, 2600.0);
        w.app.open_page(Page::Overview);
        w.settle();
        w.key(Key::K, Modifiers::COMMAND);
        w.frames(4);
        w.frame(vec![Event::Text(query.into())]);
        w.frames(3);
        let found = w
            .nodes
            .iter()
            .find(|n| n.focusable && n.rect.is_positive() && n.name.starts_with(&format!("{row}, ")))
            .unwrap_or_else(|| panic!("{query} does not offer {row}"));
        let at = found.rect.center();
        w.click(at);
        w.frames(4);
        assert!(w.app.page == place.0 && w.app.tab == place.1, "{query}");
    }
}

/// They are folded while all of them are off, and lower on the page than a small window shows.
#[test]
fn every_way_to_the_mod_update_options_shows_them_open() {
    let ways: [Way; 3] = [
        ("the button", |w| {
            go(w, GAME_UPDATES);
            w.press("Open Mods for mod updates");
        }),
        ("Go to", |w| {
            w.app.open_page(Page::Overview);
            w.settle();
            w.key(Key::K, Modifiers::COMMAND);
            w.frames(4);
            w.frame(vec![Event::Text("mod updates".into())]);
            w.key(Key::Enter, Modifiers::NONE);
        }),
        ("the old name", |w| w.app.preview("updates:1")),
    ];
    for (way, open) in ways {
        let mut w = local();
        // As in a picture run, no mod is looked up at CurseForge.
        w.app.screenshot = Some("unused.png".into());
        w.painter = Some(Default::default());
        {
            let mut config = w.app.engine.config();
            let server = &mut config.servers[0];
            server.hold_empty_mods = false;
            server.reset_mods_on_restart = false;
            server.restart_on_mod_update = false;
            server.clean_mods_on_start = false;
            server.mods = (1..60).collect();
        }
        w.size = Vec2::new(860.0, 620.0);
        // The page was left far down its list.
        w.app.open_page(Page::Mods);
        w.settle();
        let list = w.size.to_pos2() - Vec2::new(200.0, 100.0);
        w.frame(vec![Event::PointerMoved(list)]);
        for _ in 0..10 {
            w.frame(vec![Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -400.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Trackpad,
                modifiers: Modifiers::NONE,
            }]);
        }
        go(&mut w, (Page::Overview, 0));
        w.app.open_page(Page::Mods);
        w.settle();
        let title = w.named("Mod updates and startup").rect;
        assert!(title.bottom() < 0.0, "{way}: still in view at {title:?}");
        go(&mut w, (Page::Overview, 0));
        open(&mut w);
        w.settle();
        assert!(w.app.page == Page::Mods && w.app.tab == 0, "{way}");
        let end = w.named("Restart when a mod updates").rect.bottom();
        let title = w.named("Mod updates and startup").rect;
        assert!(
            title.top() > 0.0 && end < w.size.y,
            "{way}: the options are in view, not at {title:?} to {end}"
        );
        let focus = w.ctx.memory(|m| m.focused()).and_then(|id| w.ctx.read_response(id));
        assert_eq!(focus.map(|r| r.rect.center().y), Some(title.center().y), "{way}");
        if way == "the button" {
            w.looks_checked("mod-update-options", |_, _| {});
            w.settle_at(Vec2::new(860.0, 620.0), 1.0);
        }
        // Asked for once: whoever folds it again keeps it folded.
        w.press("Mod updates and startup");
        w.settle();
        assert!(w.find("Restart when a mod updates").is_none(), "{way}");
    }
}

#[test]
fn turning_keep_running_on_ends_the_wait_after_a_manual_stop() {
    let mut w = local();
    let waits = |w: &Window| w.app.engine.live()[0].auto_start_paused_until.is_some();
    w.app.engine.config().servers[0].auto_start = false;
    w.app.engine.live()[0].auto_start_paused_until = Some(std::time::Instant::now() + Duration::from_secs(3600));
    go(&mut w, GAME_UPDATES);
    set(&mut w, "Install game updates automatically", "");
    assert!(waits(&w), "another setting leaves it");
    set(&mut w, "Keep this server running", "");
    assert!(w.app.engine.config().servers[0].auto_start && !waits(&w));
}

#[test]
fn the_rail_goes_back_to_the_tab_player_messages_was_left_on() {
    let mut w = local();
    w.settle();
    w.press("Player messages");
    w.frames(3);
    assert_eq!(w.app.tab, 0);
    w.press("Scheduled messages");
    w.frames(3);
    w.press("Alerts");
    w.frames(3);
    w.press("Player messages");
    w.frames(3);
    assert!(w.app.page == Page::Messages && w.app.tab == 1);
}

/// Every new page in each window and text size, with nothing cut off, on this PC and on a host.
#[test]
fn the_joined_pages_fit_every_window() {
    let fits = |w: &mut Window, look: &str| {
        for node in w.nodes.iter().filter(|n| n.focusable && n.rect.is_positive()) {
            assert!(node.rect.right() <= w.size.x + 0.5, "{look}: {:?} is cut off", node.name);
        }
        for (_, label, _) in NAV.iter().flat_map(|(_, pages)| pages.iter()) {
            assert!(w.find(label).is_some(), "{look}: {label}");
        }
    };
    let mut w = local();
    w.painter = Some(Default::default());
    {
        let mut config = w.app.engine.config();
        config.servers[0].mods = vec![101, 102];
        config.servers[0].disabled_mods.clear();
        config.servers[0].restart_on_mod_update = true;
    }
    go(&mut w, GAME_UPDATES);
    w.looks_checked("updates-and-crashes", |w, look| {
        fits(w, look);
        if look == "860" {
            let end = w.named("Open Mods for mod updates").rect.bottom();
            assert!(end < w.size.y, "game and mod updates show without scrolling, not {end}");
        }
    });
    w.app.engine.config().stop_countdown = false;
    w.app.open_page(Page::Overview);
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    w.press("Keep running: on");
    w.looks_checked("crash-recovery-from-overview", fits);
    // A taller window in between scrolls back to the top, so the largest text gets its own way in.
    w.app.open_page(Page::Overview);
    w.settle();
    w.press("Keep running: on");
    w.settle();
    w.picture("crash-recovery-from-overview-1920-text175");
    let end = w.named("Restart a stuck start").rect.bottom();
    assert!(end < w.size.y, "crash recovery is in view, not at {end}");
    go(&mut w, WARNINGS);
    w.looks_checked("player-messages-warnings", fits);
    w.app.engine.config().servers[0].messages = vec![crate::config::Message {
        text: "Boss fight tonight at the Volcano".into(),
        ..Default::default()
    }];
    go(&mut w, CHAT);
    w.looks_checked("player-messages-scheduled", fits);
    // The note about letters the game's console can't show takes a line under the box.
    let noted = |w: &mut Window| {
        fits(w, "noted");
        assert!(w.nodes.iter().any(|n| n.name.starts_with("ARK can't show letters like")));
    };
    w.app.engine.config().servers[0].messages[0].text = "Rendez-vous au caf\u{e9}".into();
    w.looks("letters-scheduled", noted);
    w.app.console.command = "ServerChat Rendez-vous au caf\u{e9}".into();
    w.app.console.say = "Rendez-vous au caf\u{e9}".into();
    for (tab, name) in ["letters-command", "letters-chat"].into_iter().enumerate() {
        w.app.open_page(Page::Console);
        w.app.tab = tab;
        w.looks(name, noted);
    }

    let (mut w, _commands) = connected();
    go(&mut w, GAME_UPDATES);
    w.looks_checked("host-updates-and-crashes", fits);
    go(&mut w, WARNINGS);
    w.looks_checked("host-player-messages-warnings", fits);
    // A save the host's lock refused, with its way on.
    {
        let mut view = lock(&w.app.client.as_ref().unwrap().session.view);
        let id = view.servers[0].id.clone();
        assert!(view.set_ini_draft(&id, "Game.ini", "r1", "[Game]\nA=1\n", "[Game]\nA=2\n"));
        let refused = crate::remote_host::SaveState::NotSaved(crate::remote_host::LOCKED_THERE.into());
        view.saves.insert(id, refused);
    }
    w.looks_checked("host-locked-save", |w, look| {
        fits(w, look);
        w.named("Unlock and save");
    });
}
