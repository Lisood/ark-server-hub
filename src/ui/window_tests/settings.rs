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
