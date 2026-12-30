//! Game settings of a connected host: what is said about a running server, and whether the list can still be reached.
use super::*;
use crate::remote_host::Fetched;
use serde_json::json;
use std::time::Instant;

/// A host's running server on its Game settings page, unlocked by nobody yet.
fn host() -> Window {
    let (app, commands) = client::live_host(&["iniRead", "iniEdit", "profiles", "profileEdit"], json!({}));
    std::mem::forget(commands);
    let mut w = Window::new();
    super::theme::apply(&w.ctx);
    w.app = app;
    w.painter = Some(Default::default());
    crate::engine::lock(&w.app.client.as_ref().unwrap().session.view).reads.insert(
        "ini:one".into(),
        Fetched {
            at: Instant::now(),
            result: Ok(json!({"files": {
                "Game.ini": {"revision": "g", "content": ""},
                "GameUserSettings.ini": {"revision": "u", "content": "[ServerSettings]\r\nDifficultyOffset=1\r\n"}
            }})),
        },
    );
    w.app.open_server_at(0, Some((Page::GameSettings, 0)));
    w.app.settings.group = crate::catalog::GROUPS.iter().position(|(id, _)| *id == "world").unwrap();
    w.settle();
    w
}

/// The messages above the list once took all the room the smallest window has.
#[test]
fn settings_can_be_reached_under_every_message_in_the_smallest_window() {
    let mut w = host();
    w.press("Unlock");
    w.settle_at(Vec2::new(1280.0, 800.0), 1.0);
    w.press("Reset Difficulty Offset");
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    w.named("Save to Box");
    let row = "Dino Count Multiplier";
    let seen = |w: &Window| {
        w.find(row)
            .is_some_and(|node| node.rect.is_positive() && node.rect.bottom() < 600.0)
    };
    assert!(!seen(&w), "the messages leave room for the list");
    w.frame(vec![Event::PointerMoved(w.named("Search all settings").rect.center())]);
    for _ in 0..4 {
        w.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, -100.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }]);
    }
    w.frames(12);
    w.frame(vec![Event::PointerMoved(Pos2::ZERO)]);
    w.frames(3);
    w.picture("settings-host-draft-860");
    assert!(seen(&w));
}

/// A locked page can't be changed, so what happens to a change is said once it is unlocked, as on this PC.
#[test]
fn a_locked_page_of_a_host_shows_one_warning() {
    let mut w = host();
    let kept = "The server is running on Box. A saved change is kept there and takes effect after a restart.";
    assert!(w.find(kept).is_none());
    w.press("Unlock");
    w.frames(3);
    w.named(kept);
}

/// A key that may only look gets no box that takes a change it can't save, and no Unlock that changes nothing.
#[test]
fn a_host_that_keeps_its_settings_greys_them_and_says_why() {
    let mut w = host();
    let enabled = |w: &Window| !w.named("Reset Difficulty Offset").disabled;
    w.press("Unlock");
    w.settle_at(Vec2::new(1280.0, 800.0), 1.0);
    assert!(enabled(&w));
    {
        let mut view = crate::engine::lock(&w.app.client.as_ref().unwrap().session.view);
        view.operations = json!({"iniRead": 1, "profiles": 1});
        for operation in ["iniEdit", "stop", "profileEdit"] {
            view.refused_operations.insert(operation.into());
        }
    }
    w.frames(3);
    assert!(!enabled(&w));
    w.named("You can only look at these settings from here. This access key can only watch.");
    assert!(w.find("Lock").is_none() && w.find("Unlock").is_none());
}

/// The address the game reads has no spaces to break at, and once pushed the page past the window's edge.
#[test]
fn live_rates_stay_inside_the_smallest_window() {
    let mut w = Window::new();
    w.app.engine.config().servers[0].dynamic_enabled = true;
    w.app.open_server_at(0, Some((Page::Live, 0)));
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    w.press("View live rates");
    w.settle();
    let address = w
        .nodes
        .iter()
        .find(|node| node.name.contains("/dynamicconfig/"))
        .expect("the address");
    assert!(address.rect.right() < 824.0, "{:?}", address.rect);
}

/// Eight servers in `root`, one of them running and one without a folder.
fn eight_servers(root: &std::path::Path) -> Window {
    let names = [
        "The Island PvE",
        "Ragnarok Cluster",
        "The Fellowship of the Extinction Survivors, 5x harvest, no wipe, all maps cluster",
        "Scorched Earth",
        "Aberration",
        "The Center",
        "Valguero",
        "Lost Colony",
    ];
    let w = super::notices::installed(root, &names);
    super::theme::apply(&w.ctx);
    w.app.engine.config().servers_folder = root.join("servers").to_string_lossy().into_owned();
    for server in &w.app.engine.config().servers {
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(
            server.ini_dir().join("GameUserSettings.ini"),
            "[ServerSettings]\nDifficultyOffset=1\n",
        )
        .unwrap();
    }
    w.app.engine.live()[1].state = State::Running;
    w.app.engine.config().servers[4].folder.clear();
    // One that runs from another's install, and a source with a change waiting for its next start.
    let shared = w.app.engine.config().servers[6].folder.clone();
    w.app.engine.config().servers[7].folder = shared;
    let edit = ["GameUserSettings.ini", "ServerSettings", "XPMultiplier", "2"].map(String::from);
    w.app.engine.config().servers[0].pending_ini = vec![edit];
    w
}

#[test]
fn copy_game_settings_pictures() {
    let root = own_dir("copy-pictures");
    let mut w = eight_servers(&root);
    w.app.ask_copy_game_settings(0);
    // Few enough that the smallest window shows the notes and the button without scrolling.
    if let Some(super::dialogs::Dialog::CopyGameSettings { targets, .. }) = &mut w.app.dialog {
        targets.retain(|(at, _, _)| [1, 4, 6, 7].contains(at));
    }
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    assert!(w.named("Ragnarok Cluster").disabled && w.find("Stop it first").is_some());
    w.press("All servers");
    w.press("Lost Colony");
    w.looks("copy-game-settings", |_| {});
    // Asked again for a few seconds only, so its picture is taken at once.
    for (look, size) in [("860", Vec2::new(860.0, 620.0)), ("1280", Vec2::new(1280.0, 800.0))] {
        w.settle_at(size, 1.0);
        w.press("Copy");
        assert!(w.find("Replace settings on 1 server").is_some());
        w.picture(&format!("copy-game-settings-sure-{look}"));
        w.time += 60.0;
    }
    w.app.dialog = Some(super::dialogs::Dialog::CopySettings { from: 0, to: 6 });
    w.looks("copy-settings-one", |_| {});
    w.app.dialog = None;

    w.app.open_server_at(0, Some((Page::GameSettings, 3)));
    w.looks("copy-and-import", |_| {});
}

#[test]
fn decay_and_demolition_pictures() {
    let root = own_dir("decay-pictures");
    let mut w = eight_servers(&root);
    w.app.open_server_at(0, Some((Page::GameSettings, 0)));
    w.app.settings.filter = "AutoDestroyStructures".into();
    w.looks("demolition-note", |_| {});
    w.app.settings.filter = "Decay".into();
    w.looks("pvp-decay", |_| {});
    w.app.settings.filter.clear();
    w.app.open_server_at(0, Some((Page::Launch, 0)));
    w.looks("launch-gameplay", |w| {
        let gameplay = w
            .nodes
            .iter()
            .filter(|node| node.name == "Gameplay" && node.focusable)
            .map(|node| node.rect.center())
            .next();
        w.click(gameplay.expect("the way to that part of the page"));
    });
}

#[test]
fn setup_and_alert_notice_pictures() {
    let root = own_dir("setup-pictures");
    let mut w = eight_servers(&root);
    w.app.view = View::Home;
    w.app.engine.refresh_check_issues();
    *crate::engine::lock(&w.app.engine.app_update) = Some(super::update_offer());
    w.app.notices_open = true;
    w.looks("alert-notice", |_| {});
    assert!(w.nodes.iter().any(|node| node.name.starts_with("Open alerts")));
    w.app.notices_open = false;

    w.app.view = View::AppSettings;
    w.looks("alert-notice-switch", |w| {
        w.app.open_general_section(&w.ctx, "Watching servers");
    });

    w.app.wizard = Some(super::wizard::Wizard::default());
    w.settle_at(Vec2::new(860.0, 620.0), 1.0);
    w.press("Create a new server");
    w.looks("setup-details", |_| {});
    for _ in 0..2 {
        w.press("Continue");
        w.settle();
    }
    assert!(w.find("Every platform").is_some(), "the review says who can join");
    w.looks("setup-review", |_| {});
}

#[test]
fn copying_on_a_host_picture() {
    let (app, _commands) = client::live_host(&["settingsCopy", "profiles", "profileCreate", "profileCreatePlatforms"], json!({}));
    let mut w = Window::new();
    super::theme::apply(&w.ctx);
    w.app = app;
    w.app.client_open_import(3);
    w.looks("new-server-on-a-host", |_| {});
    assert!(w.find("Every platform").is_some());
    w.press("Cancel");
    {
        let mut view = crate::engine::lock(&w.app.client.as_ref().unwrap().session.view);
        for (id, name, state) in [("three", "Aberration", "stopped"), ("four", "Valguero", "working")] {
            let mut server = view.servers[1].clone();
            (server.id, server.name, server.state) = (id.into(), name.into(), state.into());
            view.servers.push(server);
        }
        view.settings.insert(
            "three".into(),
            json!({"settings": {"identity_and_network": {"folder": "/srv/ark/island"}}, "revisions": {}}),
        );
        view.generation += 1;
    }
    w.frames(3);
    w.app.open_server_at(1, Some((Page::Overview, 0)));
    w.app.client_ask_open(client::pages::Ask::CopySettings {
        id: "two".into(),
        to: vec!["three".into()],
    });
    w.looks("copy-on-a-host", |_| {});
    assert!(w.named("The Island").disabled, "it runs");
}
