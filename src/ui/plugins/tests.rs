use super::*;
use crate::ui::tests::{click_named, draw_headless, test_app};

const SCREEN: egui::Vec2 = egui::vec2(1120., 1300.);

#[test]
fn a_report_never_survives_a_stopped_or_replaced_run() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut manager = Manager::default();
    let server = Arc::new(crate::config::Server::default());
    let first = Launch {
        index: 1,
        generation: 33,
        pid: 42,
        since: std::time::SystemTime::now(),
        state: State::Running,
    };
    for next in [
        None,
        Some(Launch { generation: 34, ..first }),
        Some(Launch { pid: 43, ..first }),
        Some(Launch { index: 2, ..first }),
    ] {
        manager.launch = Some(first);
        manager.reports.insert("Shop".into(), "Loaded");
        let (send, rx) = mpsc::sync_channel(1);
        send.send(Ok(manager.reports.clone())).unwrap();
        manager.reading = Some(rx);
        manager.observe(&ctx, next, server.clone(), &app.engine);
        assert!(manager.reports.is_empty() && manager.reading.is_none());
    }
}

#[test]
fn loader_problems_and_crash_markers_are_visible_without_disabling_repairs() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let mut manager = Manager {
        filter: list::Filter::Attention,
        ..Default::default()
    };
    manager.reports.insert("Shop".into(), "Failed");
    let report = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(report.named("Shop, version 2.1, On, Didn't load").is_some());
    assert!(!report.named("Turn off Shop").unwrap().2);
    manager.reset_reports();
    inventory.plugins[0].crash_marker = true;
    let crash = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(crash.named("Shop, version 2.1, On, Check log").is_some());
    assert!(!crash.named("Settings for Shop").unwrap().2);

    // The list scrolls by a fixed stride, so a row with a status is no taller than one without.
    let mut plain = inventory.plugins[0].clone();
    (plain.name, plain.crash_marker) = ("Chat".into(), false);
    inventory.plugins.push(plain);
    let mut manager = Manager::default();
    let rows = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    let height = |name| rows.named(name).unwrap().3.unwrap().height();
    assert_eq!(height("Shop, version 2.1, On, Check log"), 48.);
    assert_eq!(height("Chat, version 2.1, On"), 48.);
}
#[test]
fn batch_confirmation_requires_every_package_and_respects_version_holds() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    let mut second = scan.inventory.plugins[0].clone();
    second.name = "Chat".into();
    second.enabled = false;
    Arc::get_mut(&mut scan).unwrap().inventory.plugins.push(second);
    let archives = scan
        .inventory
        .plugins
        .iter()
        .map(|p| Archive {
            package: Package {
                name: p.name.clone(),
                version: "2.2".into(),
                sha256: "a".repeat(64),
                schema: None,
                min_api_version: "2.11".into(),
                dependencies: vec![],
                files: vec![],
                size: 123,
                changelog: None,
            },
            path: PathBuf::from(format!("{}.zip", p.name)),
            source: None,
            release: None,
            download: None,
        })
        .collect();
    let mut manager = Manager {
        review: Some(Review::batch(archives)),
        ..Default::default()
    };
    let draw = |manager: &mut Manager| {
        draw_headless(&ctx, egui::vec2(1000., 1600.), vec![], &mut |ui| {
            manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
        })
    };
    manager.review.as_mut().unwrap().additional[0].trusted = true;
    manager.review.as_mut().unwrap().additional[0].merges.insert(
        "config.json".into(),
        plugins::MergeChoice {
            revision: "a".repeat(64),
            result: "b".repeat(64),
        },
    );
    manager.hide();
    assert!(manager.review.as_ref().unwrap().additional[0].merges.contains_key("config.json"));
    let frame = draw(&mut manager);
    assert!(frame.text.contains("Shop 2.1 to 2.2") && frame.text.contains("Chat 2.1 to 2.2"));
    assert!(frame.text.contains("The plugin stays off."));
    assert!(frame.named("Update 2 plugins").unwrap().2);
    manager.review.as_mut().unwrap().additional[1].trusted = true;
    assert!(!draw(&mut manager).named("Update 2 plugins").unwrap().2);
    manager.checks.pinned.insert("Shop".into(), "2.1".into());
    let held = draw(&mut manager);
    assert!(held.text.contains("Shop is locked to version 2.1") && held.named("Update 2 plugins").unwrap().2);
    manager.checks.pinned.clear();
    manager.review.as_mut().unwrap().additional[1]
        .archive
        .as_mut()
        .unwrap()
        .package
        .name = "Kits".into();
    let new = draw(&mut manager);
    assert!(new
        .text
        .contains("Kits is new. Cancel, choose only the ZIPs of plugins you already have, then add Kits on its own."));
    assert!(new.named("Update 2 plugins").unwrap().2);
    assert!(!manager.writing && manager.job.is_none());
}

fn zip(name: &str, version: &str) -> Box<Archive> {
    Box::new(Archive {
        package: Package {
            name: name.into(),
            version: version.into(),
            sha256: "a".repeat(64),
            schema: None,
            min_api_version: "2.11".into(),
            dependencies: vec![],
            files: vec![format!("{name}.dll")],
            size: 99,
            changelog: None,
        },
        path: PathBuf::from(format!("{name}.zip")),
        source: None,
        release: None,
        download: None,
    })
}

#[test]
fn a_plugin_the_hub_has_no_record_of_updates_in_place_and_says_so() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    Arc::get_mut(&mut scan).unwrap().inventory.plugins[0].managed = false;
    let mut manager = Manager {
        review: Some(Review::archive(zip("Shop", "2.2"))),
        ..Default::default()
    };
    let review = manager.review.as_mut().unwrap();
    assert!(matches!(
        review.update_action(&scan.inventory),
        Some(Action::UpdateSelected { packages }) if packages.len() == 1 && packages[0].name == "Shop" && packages[0].sha256 == "a".repeat(64)
    ));
    review.trusted = true;
    let mut draw = |ui: &mut Ui| manager.review_ui(ui, 0, app.engine.clone(), &scan, true);
    let frame = draw_headless(&ctx, SCREEN, vec![], &mut draw);
    assert!(frame.text.contains("start keeping track of the files of Shop"));
    assert!(!frame.named("Update Shop").unwrap().2);
    // A new plugin stays an install, which the engine checks against an existing folder.
    assert!(Review::archive(zip("Kits", "1.0")).update_action(&scan.inventory).is_none());
    let mut known = scan.inventory.clone();
    known.plugins[0].managed = true;
    assert!(Review::archive(zip("Shop", "2.2")).update_action(&known).is_none());
}

#[test]
fn running_servers_are_warned_and_stopped_or_the_settings_wait() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("hub-review");
    let root = {
        let mut config = app.engine.config();
        config.servers[0].folder = folder.display().to_string();
        config.servers[0].win64()
    };
    std::fs::create_dir_all(&root).unwrap();
    app.engine.live()[0].state = State::Running;
    let mut scan = scan();
    // These names never match the engine's, so a confirmed change is refused before anything is stopped.
    Arc::get_mut(&mut scan).unwrap().maintenance = Some(app.engine.maintenance_plan(&root).unwrap());
    let save = || {
        Review::new(Action::SaveConfig {
            name: "Shop".into(),
            file: "config.json".into(),
            text: "{}".into(),
            revision: "a".repeat(64),
        })
    };
    let mut manager = Manager {
        root,
        run_state: State::Running,
        review: Some(save()),
        ..Default::default()
    };
    let draw = |m: &mut Manager, scan: &Arc<Scan>| {
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| m.review_ui(ui, 0, app.engine.clone(), scan, true))
    };
    const STOP: &str = "Warn players, stop and save settings";
    let frame = draw(&mut manager, &scan);
    assert!(frame.text.contains("The Island PvE: online count unknown") && frame.text.contains("five-minute warning"));
    assert!(frame.text.contains("Some servers may already be stopped"));
    assert!(frame.text.contains("2 servers use these plugins") && frame.text.contains("Island, Center"));
    assert!(!frame.named(STOP).unwrap().2 && !frame.named("Save for later").unwrap().2);
    assert!(frame.named("Start them again afterwards").is_some());

    // Waiting never enters maintenance. Stopping always can be cancelled.
    for (button, stops) in [("Save for later", false), (STOP, true)] {
        manager.review = Some(save());
        click_named(&ctx, SCREEN, button, &mut |ui| {
            if manager.review.is_some() {
                manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
            }
        });
        assert!(manager.writing && manager.review.is_none());
        assert_eq!(manager.maintenance_cancel.is_some(), stops);
        wait_for_job(&mut manager, &ctx, &app.engine);
        assert!(manager.error.contains("servers using this install changed"), "{}", manager.error);
        assert!(app.engine.live()[0].state == State::Running);
    }

    // Without a plan the Hub can't stop the server, but the settings can still wait.
    Arc::get_mut(&mut scan).unwrap().maintenance = None;
    manager.review = Some(save());
    let blocked = draw(&mut manager, &scan);
    assert!(blocked.text.contains("Stop the server first."));
    assert!(blocked.named("Save settings").unwrap().2 && !blocked.named("Save for later").unwrap().2);

    // The engine can only record a plugin while the servers are stopped, so waiting needs that record.
    Arc::get_mut(&mut scan).unwrap().inventory.plugins[0].managed = false;
    let untracked = draw(&mut manager, &scan);
    assert!(untracked.named("Save for later").unwrap().2);
    assert!(untracked.text.contains("settings here once with the servers stopped"));
    manager.run_state = State::Stopped;
    let stopped = draw(&mut manager, &scan);
    assert!(!stopped.named("Save settings").unwrap().2 && stopped.named("Save for later").is_none());
    // Another server in the folder can start before the save, so a tracked plugin can still wait.
    Arc::get_mut(&mut scan).unwrap().inventory.plugins[0].managed = true;
    let shared = draw(&mut manager, &scan);
    assert!(!shared.named("Save settings").unwrap().2 && !shared.named("Save for later").unwrap().2);

    // A backup is only deleted while everything is stopped, whatever has been ticked.
    manager.run_state = State::Running;
    manager.review = Some(Review::new(Action::DeleteRetained {
        name: "Shop".into(),
        export: "copy".into(),
    }));
    manager.review.as_mut().unwrap().trusted = true;
    assert!(draw(&mut manager, &scan).named("Delete backup").unwrap().2);
    manager.run_state = State::Stopped;
    assert!(!draw(&mut manager, &scan).named("Delete backup").unwrap().2);
    manager.review.as_mut().unwrap().trusted = false;
    assert!(draw(&mut manager, &scan).named("Delete backup").unwrap().2);
}

#[test]
fn a_plugin_others_need_cannot_be_removed_first() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    let list = &mut Arc::get_mut(&mut scan).unwrap().inventory.plugins;
    let mut other = list[0].clone();
    other.name = "Kits".into();
    other.dependencies = vec!["Shop".into()];
    list.push(other);
    let mut manager = Manager {
        review: Some(Review::new(Action::Remove { name: "Shop".into() })),
        ..Default::default()
    };
    let mut draw = |scan: &Arc<Scan>| {
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            manager.review_ui(ui, 0, app.engine.clone(), scan, true)
        })
    };
    let blocked = draw(&scan);
    assert!(blocked.text.contains("Kits needs Shop. Turn off Kits first."));
    assert!(blocked.named("Remove Shop").unwrap().2);
    Arc::get_mut(&mut scan).unwrap().inventory.plugins[1].enabled = false;
    assert!(!draw(&scan).named("Remove Shop").unwrap().2);
}

#[test]
fn checks_are_opt_in_and_version_holds_are_specific() {
    let mut manager = Manager {
        scan: Some(scan()),
        ..Default::default()
    };
    let p = &scan().inventory.plugins[0];
    assert!(!manager.checks.automatic);
    manager.advisory.insert(p.name.clone(), Ok("2.2".into()));
    assert!(manager.newer_source(p));
    manager.checks.skipped.insert(p.name.clone(), "2.2".into());
    assert!(!manager.newer_source(p));
    manager.advisory.insert(p.name.clone(), Ok("2.3".into()));
    assert!(manager.newer_source(p));
    manager.checks.pinned.insert(p.name.clone(), p.version.clone());
    assert!(!manager.newer_source(p));
    manager.checks.pinned.insert(p.name.clone(), "2.0".into());
    assert!(manager.newer_source(p));
    manager.advisory.insert(p.name.clone(), Err("offline".into()));
    assert!(!manager.newer_source(p));
}

fn scan() -> Arc<Scan> {
    Arc::new(Scan {
        maintenance: None,
        recovery: None,
        inventory: Inventory {
            revision: "revision".into(),
            plugins: vec![Plugin {
                name: "Shop".into(),
                enabled: true,
                managed: true,
                configs: vec!["config.json".into()],
                version: "2.1".into(),
                ..Default::default()
            }],
            warnings: vec![],
            history: vec![],
        },
        profiles: vec!["Island".into(), "Center".into()],
    })
}

#[test]
fn a_removed_plugin_offers_export_and_a_separate_cleanup_that_deletes_nothing() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut p = scan.inventory.plugins[0].clone();
    let mut manager = Manager::default();
    // An installed plugin has no backup to save or delete.
    let installed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(installed.named("Save a copy...").is_none() && installed.named("Delete backup...").is_none());
    p.removed = true;
    p.enabled = false;
    p.can_rollback = true;
    let removed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(!removed.named("Save a copy...").unwrap().2);
    assert!(!removed.named("Delete backup...").unwrap().2);
    assert!(removed.named("Delete backup").is_none());
    assert!(removed.text.contains("checks that copy before it deletes anything"));
    assert!(manager.job.is_none() && manager.review.is_none() && !manager.writing);
    // A running task or open review holds export back too.
    manager.stale = true;
    let busy = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(busy.named("Save a copy...").unwrap().2);
    assert!(busy.named("Delete backup...").unwrap().2);
}

#[test]
fn a_switch_asks_the_page_for_a_change_and_writes_nothing_itself() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut manager = Manager::default();
    click_named(&ctx, SCREEN, "Turn off Shop", &mut |ui| manager.installed(ui, &scan.inventory));
    assert!(matches!(manager.wanted, Some(Action::SetEnabled { enabled: false, .. })));
    assert!(manager.job.is_none() && manager.review.is_none());
    assert!(scan.inventory.plugins[0].enabled);
}

/// A scan the page can act on: checked just now, one stopped server, nothing running from the folder.
fn quiet_scan(app: &App) -> Scan {
    let folder = crate::paths::TestDir::new("hub-quiet");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.config().servers[0].win64();
    std::fs::create_dir_all(&root).unwrap();
    let mut scan = Arc::into_inner(scan()).unwrap();
    scan.inventory.revision = format!("{}:digest", chrono::Utc::now().timestamp());
    scan.profiles.truncate(1);
    scan.maintenance = Some(app.engine.maintenance_plan(&root).unwrap());
    scan
}

#[test]
fn only_a_reversible_change_to_one_stopped_server_skips_the_confirmation() {
    let app = test_app(&egui::Context::default());
    let turn_off = Action::SetEnabled {
        name: "Shop".into(),
        enabled: false,
    };
    let mut manager = Manager::default();
    assert!(manager.immediate(&quiet_scan(&app), &turn_off));
    for action in [
        Action::Remove { name: "Shop".into() },
        Action::Rollback { name: "Shop".into() },
        Action::SwitchGroup {
            name: "Shop".into(),
            names: vec!["Shop".into(), "Rewards".into()],
            enabled: false,
        },
    ] {
        assert!(!manager.immediate(&quiet_scan(&app), &action));
    }
    let changes: [fn(&mut Scan); 4] = [
        |scan| scan.profiles.push("Center".into()),
        |scan| scan.maintenance = None,
        |scan| scan.inventory.warnings.push("Folder changed".into()),
        |scan| scan.inventory.plugins[0].managed = false,
    ];
    for change in changes {
        let mut scan = quiet_scan(&app);
        change(&mut scan);
        assert!(!manager.immediate(&scan, &turn_off));
    }
    for state in [State::Starting, State::Running] {
        manager.run_state = state;
        assert!(!manager.immediate(&quiet_scan(&app), &turn_off));
    }
}

#[test]
fn a_wanted_change_waits_for_a_current_scan_and_is_dropped_if_the_plugins_changed() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let wanted = || Some(Action::Remove { name: "Shop".into() });
    let mut manager = Manager {
        scan: Some(Arc::new(quiet_scan(&app))),
        wanted: wanted(),
        ..Default::default()
    };
    manager.settle(&ctx, 0, app.engine.clone(), true);
    assert!(manager.wanted.is_none() && manager.review.is_some() && manager.job.is_none());

    // Too old to act on: look again first, and keep what was asked for.
    let mut old = quiet_scan(&app);
    old.inventory.revision = "1:digest".into();
    let mut manager = Manager {
        scan: Some(Arc::new(old)),
        wanted: wanted(),
        ..Default::default()
    };
    manager.settle(&ctx, 0, app.engine.clone(), true);
    assert!(manager.wanted.is_some() && manager.review.is_none() && manager.job.is_some());

    let arrive = |manager: &mut Manager, scan: Scan| {
        let (send, rx) = mpsc::sync_channel(1);
        send.send(Ok(Outcome::Scan(Arc::new(scan)))).unwrap();
        manager.job = Some(rx);
        manager.finish(&ctx, app.engine.clone());
    };
    arrive(&mut manager, quiet_scan(&app));
    assert!(manager.wanted.is_some() && manager.error.is_empty());
    let mut other = quiet_scan(&app);
    other.inventory.revision = format!("{}:other", chrono::Utc::now().timestamp());
    arrive(&mut manager, other);
    assert!(manager.wanted.is_none() && manager.error.contains("changed since you looked"));
    assert!(manager.review.is_none() && manager.job.is_none());
}

#[test]
fn a_narrow_list_opens_a_plugin_and_goes_back_without_changing_anything() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut manager = Manager::default();
    let compact = egui::vec2(490., 550.);
    let mut show = |ui: &mut Ui| manager.installed(ui, &scan.inventory);
    click_named(&ctx, compact, "Shop, version 2.1, On", &mut show);
    let details = draw_headless(&ctx, compact, vec![], &mut show);
    assert!(details.named("Turn off Shop").is_some() && details.named("Remove...").is_some());
    click_named(&ctx, compact, "Back to plugins", &mut show);
    let list = draw_headless(&ctx, compact, vec![], &mut show);
    assert!(list.named("Shop, version 2.1, On").is_some());
    assert!(list.named("Remove...").is_none() && list.named("Back to plugins").is_none());
    assert!(manager.job.is_none() && manager.review.is_none() && manager.wanted.is_none());
}

#[test]
fn plugins_that_need_something_come_first_and_removed_ones_stay_folded() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let named = |name: &str| Plugin {
        name: name.into(),
        ..inventory.plugins[0].clone()
    };
    let (chat, mut tasks, mut wipe) = (named("Chat"), named("Tasks"), named("Wipe"));
    tasks.warnings.push("Version changed".into());
    wipe.removed = true;
    wipe.can_rollback = true;
    inventory.plugins = vec![chat, inventory.plugins[0].clone(), tasks, wipe];
    let mut manager = Manager::default();
    manager.rebuild_list(&inventory);
    assert_eq!(manager.filtered.as_deref(), Some(&[2, 0, 1][..]));
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(page.named("Fix Tasks").is_some() && page.named("Turn off Tasks").is_none());
    assert!(page.named("Find a plugin").is_none());
    manager.query = "wip".into();
    manager.rebuild_list(&inventory);
    let found = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(found.named("Wipe, version 2.1, Removed").is_some() && found.named("Fix Tasks").is_none());
    // The next-plugin key walks the same list from a plugin's own page.
    manager.query = "p".into();
    (manager.selected, manager.drill) = (Some("Shop".into()), true);
    manager.rebuild_list(&inventory);
    let next = egui::Event::Key {
        key: egui::Key::F3,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    draw_headless(&ctx, SCREEN, vec![next], &mut |ui| manager.installed(ui, &inventory));
    assert_eq!(manager.selected.as_deref(), Some("Wipe"));
    manager.drill = false;
    manager.query.clear();
    manager.rebuild_list(&inventory);
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    assert!(page.named("Wipe, version 2.1, Removed").is_none());
    click_named(&ctx, SCREEN, "Show removed plugins (1)", &mut show);
    click_named(&ctx, SCREEN, "Wipe, version 2.1, Removed", &mut show);
    assert!(draw_headless(&ctx, SCREEN, vec![], &mut show).named("Save a copy...").is_some());
}

#[test]
fn a_zip_needs_specific_trust_and_a_recovery_decision() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let mut manager = Manager {
        review: Some(Review::archive(zip("Shop", "2.2"))),
        ..Default::default()
    };
    let draw = |manager: &mut Manager| {
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
        })
    };
    let first = draw(&mut manager);
    assert!(first.text.contains("Unverified origin"));
    // One statement covers both the origin and a backup of data the plugin keeps elsewhere.
    assert!(first.text.contains("publisher's notes and have a backup of any database"));
    assert!(first.named("Update Shop").unwrap().2);
    manager.review.as_mut().unwrap().trusted = true;
    assert!(!draw(&mut manager).named("Update Shop").unwrap().2);
    manager.review.as_mut().unwrap().archive.as_mut().unwrap().package.version = "2.01".into();
    let older = draw(&mut manager);
    assert!(older.text.contains("This may be an older version"));
    assert!(older.named("Change to 2.01").unwrap().2);
    manager.review.as_mut().unwrap().downgrade = true;
    assert!(!draw(&mut manager).named("Change to 2.01").unwrap().2);
    manager
        .review
        .as_mut()
        .unwrap()
        .archive
        .as_mut()
        .unwrap()
        .package
        .dependencies
        .push("Missing".into());
    let missing = draw(&mut manager);
    assert!(missing.text.contains("Add Missing first."));
    assert!(missing.named("Change to 2.01").unwrap().2);
    manager
        .review
        .as_mut()
        .unwrap()
        .archive
        .as_mut()
        .unwrap()
        .package
        .dependencies
        .clear();
    assert!(!draw(&mut manager).named("Change to 2.01").unwrap().2);
    manager.stale = true;
    assert!(draw(&mut manager).named("Change to 2.01").unwrap().2);
    manager.stale = false;
    manager.review.as_mut().unwrap().expires = Instant::now();
    assert!(draw(&mut manager).named("Change to 2.01").unwrap().2);
    assert!(manager.job.is_none());
}

#[test]
fn active_draft_survives_usage_markers_but_not_a_new_proposal() {
    let mut original = scan();
    Arc::get_mut(&mut original).unwrap().inventory.plugins[0].edit_identity = "bound".into();
    let mut updated = scan();
    let next = Arc::get_mut(&mut updated).unwrap();
    next.inventory.revision = "42:usage".into();
    next.inventory.plugins[0].edit_identity = "bound".into();
    assert!(original.same_draft(next, "Shop"));
    next.inventory.plugins[0].edit_identity = "other proposal".into();
    assert!(!original.same_draft(next, "Shop"));
    // Without a record there is nothing to say a changed folder still holds the plugin being edited.
    let first = &mut Arc::get_mut(&mut original).unwrap().inventory.plugins[0];
    first.edit_identity.clear();
    first.managed = false;
    assert!(!original.same_draft(next, "Shop"));
}

#[test]
fn rechecking_a_long_edit_requires_the_original_installation_and_proposals() {
    let mut original = scan();
    Arc::get_mut(&mut original).unwrap().inventory.revision = "1:digest".into();
    assert!(original.needs_refresh());
    let mut updated = scan();
    let next = Arc::get_mut(&mut updated).unwrap();
    next.inventory.revision = format!("{}:digest", chrono::Utc::now().timestamp());
    assert!(!next.needs_refresh());
    assert!(original.same_installation(next));
    next.recovery = Some("pending".into());
    assert!(!original.same_installation(next));
    next.recovery = None;
    next.profiles.pop();
    assert!(!original.same_installation(next));
    next.profiles.clone_from(&original.profiles);
    next.inventory.revision = "3:other".into();
    assert!(!original.same_installation(next));
}

#[test]
fn essential_plugins_stay_on_and_an_unknown_plugin_is_never_called_up_to_date() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].essential = true;
    let mut manager = Manager::default();
    let first = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(first.named("Turn off Shop").unwrap().2);
    assert!(!first.named("Settings for Shop").unwrap().2);
    click_named(&ctx, SCREEN, "Shop, version 2.1, On", &mut |ui| manager.installed(ui, &inventory));
    let detail = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(detail.named("Remove...").unwrap().2 && detail.named("Turn off Shop").unwrap().2);
    assert!(!detail.named("Update from ZIP").unwrap().2);
    let mut unknown = quiet_scan(&app);
    unknown.inventory.plugins[0].name = "NoVerifiedFeedFixture".into();
    let tools = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.toolbar(ui, &unknown);
    });
    assert!(tools.named("Check for updates").unwrap().2);
    assert!(!tools.text.contains("up to date"));
    assert!(manager.job.is_none() && manager.checking.is_none());
}

#[test]
fn removed_plugins_can_be_unlocked_before_they_are_added_again() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].removed = true;
    let plugin = &inventory.plugins[0];
    let mut manager = Manager::default();
    manager.checks.pinned.insert(plugin.name.clone(), plugin.version.clone());
    click_named(&ctx, SCREEN, "Unlock Shop", &mut |ui| manager.details(ui, &inventory, plugin));
    assert!(manager.checks.pinned.is_empty() && manager.save_checks);
}

#[test]
fn saved_settings_can_be_discarded_while_manual_changes_block_applying_them() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].staged.push("config.json".into());
    inventory.plugins[0].warnings.push("Version changed".into());
    inventory.plugins[0].files_changed = true;
    let mut manager = Manager::default();
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    click_named(&ctx, SCREEN, "Fix Shop", &mut show);
    let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(page.named("Open and apply").unwrap().2);
    assert!(page.named("Use these files").unwrap().2);
    click_named(&ctx, SCREEN, "Discard saved config.json", &mut show);
    assert!(matches!(manager.wanted, Some(Action::DiscardConfig { .. })));
}

#[test]
fn a_broken_plugin_offers_only_the_fixes_that_can_work() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let mut manager = Manager {
        scan: Some(scan()),
        ..Default::default()
    };
    // Replaced files can keep the version, so a plugin that looks fine has the way out in its menu.
    let healthy = inventory.clone();
    let mut show = |ui: &mut Ui| manager.details(ui, &healthy, &healthy.plugins[0]);
    let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(page.named("Use these files").is_none() && page.named("Scan again").is_none());
    click_named(&ctx, SCREEN, "More for Shop", &mut show);
    draw_headless(&ctx, SCREEN, vec![], &mut show);
    let menu = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(!menu.named("Use these files").unwrap().2);

    let ctx = egui::Context::default();
    apply(&ctx);
    inventory.plugins[0].warnings.push("The folder is missing".into());
    let missing = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.details(ui, &inventory, &inventory.plugins[0])
    });
    assert!(missing.named("Use these files").is_none());
    assert!(missing.named("Open plugin folder").is_some());
    assert!(missing.text.contains("The other buttons work again once this is fixed."));
    assert!(missing.named("Remove...").unwrap().2);
    inventory.plugins[0].files_changed = true;
    let changed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.details(ui, &inventory, &inventory.plugins[0])
    });
    assert!(!changed.named("Use these files").unwrap().2);
    // A problem with the whole folder comes first, because the engine refuses every change until it is gone.
    inventory.warnings.push("Two copies".into());
    let folder = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.details(ui, &inventory, &inventory.plugins[0])
    });
    assert!(folder.named("Use these files").is_none());

    click_named(&ctx, SCREEN, "Scan again", &mut |ui| {
        manager.details(ui, &inventory, &inventory.plugins[0])
    });
    assert!(manager.scan.is_none() && manager.job.is_none() && manager.wanted.is_none());
}

#[test]
fn escape_closes_an_open_menu_before_it_cancels_a_change() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let mut manager = Manager {
        review: Some(Review::new(Action::Remove { name: "Shop".into() })),
        ..Default::default()
    };
    let mut press = |menu: bool| {
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw_headless(&ctx, SCREEN, vec![escape], &mut |ui| {
            if menu {
                egui::Popup::open_id(ui.ctx(), egui::Id::unique("open-menu"));
            } else {
                egui::Popup::close_all(ui.ctx());
            }
            manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
        });
        manager.review.is_some()
    };
    assert!(press(true));
    assert!(!press(false));
}

#[test]
fn adding_a_plugin_says_when_load_plugins_is_off() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    let names: Vec<String> = {
        let mut config = app.engine.config();
        config.servers.iter_mut().for_each(|server| server.use_server_api = false);
        config.servers.iter().take(2).map(|server| server.name.clone()).collect()
    };
    let mut manager = Manager::default();
    let mut draw = |scan: &Arc<Scan>| {
        manager.review = Some(Review::archive(zip("Kits", "1.0")));
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            manager.review_ui(ui, 0, app.engine.clone(), scan, true)
        })
        .text
    };
    const OFF: &str = "Load plugins is off for";
    const LOADS: &str = "It loads the next time a server starts";
    Arc::get_mut(&mut scan).unwrap().profiles = names[..1].to_vec();
    let alone = draw(&scan);
    assert!(alone.contains("Load plugins is off for this server. Turn it on to load the plugin."));
    assert!(!alone.contains(LOADS));
    // Only the server that is off is named, and the other one still loads the plugin.
    Arc::get_mut(&mut scan).unwrap().profiles.clone_from(&names);
    app.engine.config().servers[1].use_server_api = true;
    let mixed = draw(&scan);
    assert!(mixed.contains(&format!("{OFF} {}. Turn it on there to load the plugin.", names[0])) && mixed.contains(LOADS));
    app.engine.config().servers[0].use_server_api = true;
    let on = draw(&scan);
    assert!(!on.contains(OFF) && on.contains(LOADS));

    // A server in another folder can have the same name. Its switch says nothing about this one.
    let root = {
        let mut config = app.engine.config();
        for (server, folder) in config.servers.iter_mut().zip(["hub-here", "hub-elsewhere"]) {
            server.name.clone_from(&names[0]);
            server.folder = std::env::temp_dir().join(folder).display().to_string();
        }
        config.servers[1].use_server_api = false;
        config.servers[0].win64()
    };
    Arc::get_mut(&mut scan).unwrap().profiles = names[..1].to_vec();
    let mut manager = Manager {
        root,
        review: Some(Review::archive(zip("Kits", "1.0"))),
        ..Default::default()
    };
    let twin = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(!twin.text.contains(OFF), "{}", twin.text);
}

#[cfg(windows)]
#[test]
fn reg_1222_u1_saved_examples_open_only_while_present() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let app = test_app(&ctx);
    let root = crate::paths::TestDir::new("hub-saved-example");
    std::fs::create_dir_all(&root).unwrap();
    let (bytes, sha256, _) = fake_plugin_zip("Shop", "2.1");
    let path = root.join("Shop.zip");
    std::fs::write(&path, bytes).unwrap();
    let run = |action| {
        let _lock = plugins::lock(&root).unwrap();
        plugins::apply(&root, "2.11", &plugins::inventory(&root).unwrap().revision, &action)
    };
    run(Action::Install { path, sha256 }).unwrap();
    let dir = plugins::folder(&root, "Shop", true);
    std::fs::write(dir.join("Uncommented.ini"), "x=1").unwrap();
    for (file, original, draft) in [("CoMmEnTeD.json", "{}", r#"{"x":1}"#), ("Config-COMMENTED.ini", "x=1", "x=2")] {
        let live = dir.join(file);
        std::fs::write(&live, original).unwrap();
        let configs = || plugins::inventory(&root).unwrap().plugins[0].configs.clone();
        assert_eq!(configs(), ["Uncommented.ini"]);
        let stage = || Action::StageConfig {
            name: "Shop".into(),
            file: file.into(),
            revision: plugins::sha(original.as_bytes()),
            text: draft.into(),
        };
        run(stage()).unwrap();
        let mut manager = Manager {
            root: root.to_path_buf(),
            ..Default::default()
        };
        let inv = plugins::inventory(&root).unwrap();
        let mut show = |ui: &mut Ui| manager.details(ui, &inv, &inv.plugins[0]);
        let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
        assert!(!page.named("Open and apply").unwrap().2, "{file}");
        click_named(&ctx, SCREEN, "Open and apply", &mut show);
        wait_for_job(&mut manager, &ctx, &app.engine);
        assert!(manager.editor.is_some(), "{}", manager.error);
        let review = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            manager.editor.as_mut().unwrap().draw(ui, &root);
        });
        assert!(!review.named("Apply now").unwrap().2);
        assert_eq!(plugins::read_staged(&root, "Shop", file).unwrap().text, draft);
        assert_eq!(std::fs::read(&live).unwrap(), original.as_bytes());
        let apply_saved = || Action::ApplyConfig {
            name: "Shop".into(),
            file: file.into(),
        };
        run(apply_saved()).unwrap();
        assert_eq!(std::fs::read(&live).unwrap(), draft.as_bytes());
        run(Action::Rollback { name: "Shop".into() }).unwrap();
        assert_eq!(std::fs::read(&live).unwrap(), original.as_bytes());
        assert_eq!(configs(), ["Uncommented.ini"]);

        run(stage()).unwrap();
        std::fs::write(&live, "changed").unwrap();
        assert!(run(apply_saved()).is_err());
        let discard = || Action::DiscardConfig {
            name: "Shop".into(),
            file: file.into(),
        };
        run(discard()).unwrap();
        assert_eq!(std::fs::read(&live).unwrap(), b"changed");
        std::fs::write(&live, original).unwrap();
        run(stage()).unwrap();
        std::fs::remove_file(&live).unwrap();
        let inv = plugins::inventory(&root).unwrap();
        let mut manager = Manager::default();
        let page = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &inv, &inv.plugins[0]));
        assert!(page.named("Open and apply").unwrap().2);
        run(discard()).unwrap();
        assert!(!live.exists());
    }
}

#[test]
fn settings_saved_for_later_are_offered_on_the_plugin_and_block_switching() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].staged.push("config.json".into());
    let mut manager = Manager::default();
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    let list = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(list.named("Turn off Shop").unwrap().2);
    assert!(!list.named("Settings for Shop").unwrap().2);
    click_named(&ctx, SCREEN, "Shop, version 2.1, On, Settings waiting", &mut show);
    let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(!page.named("Open and apply").unwrap().2);
    assert!(page.named("Remove...").unwrap().2 && page.named("Update from ZIP").unwrap().2);
    assert!(manager.job.is_none() && manager.review.is_none() && manager.wanted.is_none());
}

#[test]
fn reverse_search_wraps_to_the_last_visible_card_in_a_large_install() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins = (0..200)
        .map(|i| Plugin {
            name: format!("Shop{i}"),
            managed: true,
            enabled: true,
            version: "1.2".into(),
            ..Default::default()
        })
        .collect();
    let mut manager = Manager::default();
    let size = egui::vec2(900., 540.);
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    let start = draw_headless(&ctx, size, vec![], &mut show);
    assert!(start.named("Shop199, version 1.2, On").is_none());
    let event = egui::Event::Key {
        key: egui::Key::F3,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    };
    draw_headless(&ctx, size, vec![event], &mut show);
    let end = draw_headless(&ctx, size, vec![], &mut show);
    let rect = end.named("Shop199, version 1.2, On").unwrap().3.unwrap();
    assert!(rect.top() > 0. && rect.bottom() <= size.y);
    assert!(end.named("Shop0, version 1.2, On").is_none());
    assert!(manager.review.is_none() && manager.job.is_none());
}

#[test]
fn interrupted_worker_is_a_recoverable_error() {
    let (sender, receiver) = mpsc::channel::<Result<Outcome, String>>();
    assert!(poll(&receiver).is_none());
    drop(sender);
    assert!(matches!(poll(&receiver), Some(Err(_))));
}

#[test]
fn keyboard_navigation_only_selects_and_focuses_search() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    // Enough plugins for the search box to show.
    for name in ["Tasks", "Tribes", "Voting", "Welcome", "Wipe", "Zones"] {
        inventory.plugins.push(Plugin {
            name: name.into(),
            ..Default::default()
        });
    }
    let mut manager = Manager::default();
    let draw = |manager: &mut Manager, events| draw_headless(&ctx, SCREEN, events, &mut |ui| manager.installed(ui, &inventory));
    draw(&mut manager, vec![]);
    draw(&mut manager, key(egui::Key::F3, egui::Modifiers::NONE));
    assert_eq!(manager.selected.as_deref(), Some("Tasks"));
    // Enter opens the row F3 stopped at, although the search box doesn't have the keyboard.
    assert!(!manager.drill);
    draw(&mut manager, key(egui::Key::Enter, egui::Modifiers::NONE));
    assert!(std::mem::take(&mut manager.drill));
    draw(&mut manager, key(egui::Key::F, egui::Modifiers::COMMAND));
    draw(&mut manager, vec![egui::Event::Text("shop".into())]);
    assert_eq!(manager.query, "shop");
    assert_eq!(manager.selected.as_deref(), Some("Shop"));
    assert!(manager.job.is_none() && manager.review.is_none());
}

fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
    [true, false]
        .into_iter()
        .map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        })
        .collect()
}

#[test]
fn reg_1222_n2_scan_restored_plugin_checks_the_open_draft() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("draft-rescan");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.server(0).unwrap().win64();
    let dir = plugins::folder(&root, "Shop", true);
    let bytes = fake_plugin_zip("Shop", "2.1").0;
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .unwrap()
        .extract(dir.parent().unwrap())
        .unwrap();
    let info = dir.join("PluginInfo.json");
    let original = std::fs::read(&info).unwrap();
    let file = dir.join("config.json");
    std::fs::write(&file, b"{}").unwrap();
    let mut manager = Manager {
        root,
        ..Default::default()
    };
    let rescan = |manager: &mut Manager| {
        manager.refresh(&ctx, app.engine.clone());
        wait_for_job(manager, &ctx, &app.engine);
    };
    rescan(&mut manager);
    manager.open_file(&ctx, "Shop".into(), "config.json".into(), false);
    wait_for_job(&mut manager, &ctx, &app.engine);
    let draft = std::ptr::from_ref(manager.editor.as_deref().unwrap());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _held = std::fs::File::options().read(true).share_mode(0).open(&file).unwrap();
        rescan(&mut manager);
        assert!(!manager.stale && manager.error.is_empty(), "{}", manager.error);
    }
    std::fs::write(&info, br#"{"Version":3}"#).unwrap();
    rescan(&mut manager);
    assert!(manager.stale && manager.error.contains("Copy"));
    std::fs::write(&info, original).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&info)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1234567890))
        .unwrap();
    rescan(&mut manager);
    assert!(!manager.stale && manager.error.is_empty(), "{}", manager.error);
    std::fs::write(&file, br#"{"edited":1}"#).unwrap();
    rescan(&mut manager);
    assert!(
        manager.stale && manager.error.contains("config.json") && manager.error.contains("Copy"),
        "{}",
        manager.error
    );
    assert_eq!(std::fs::read(&file).unwrap(), br#"{"edited":1}"#);
    std::fs::write(&file, b"{}").unwrap();
    rescan(&mut manager);
    assert!(!manager.stale && manager.error.is_empty());
    assert_eq!(std::ptr::from_ref(manager.editor.as_deref().unwrap()), draft);
}

#[test]
fn reg_1222_n1_the_review_names_changed_and_deleted_files() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let mut manager = Manager {
        review: Some(Review::new(Action::Readopt {
            name: "Shop".into(),
            dll: "a".repeat(64),
            metadata: "b".repeat(64),
            symbols: None,
            other_files: Default::default(),
            changed: vec!["Shop.dll".into(), "README.md".into()],
            deleted: vec!["docs/notes.txt".into()],
        })),
        ..Default::default()
    };
    let page = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(page.text.contains("Changed or new: Shop.dll, README.md"), "{}", page.text);
    assert!(page.text.contains("Deleted: docs/notes.txt"), "{}", page.text);
}

/// A start writes its own notes in a plugin's folder. One broken plugin beside it must not turn that into a change.
#[test]
fn reg_1222_n2_a_broken_plugin_does_not_drop_a_review_after_a_start() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("review-rescan");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.server(0).unwrap().win64();
    let dir = plugins::folder(&root, "Shop", true);
    let bytes = fake_plugin_zip("Shop", "2.1").0;
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .unwrap()
        .extract(dir.parent().unwrap())
        .unwrap();
    std::fs::create_dir(plugins::folder(&root, "Broken", true)).unwrap();
    let mut manager = Manager {
        root,
        ..Default::default()
    };
    let rescan = |manager: &mut Manager| {
        manager.refresh(&ctx, app.engine.clone());
        wait_for_job(manager, &ctx, &app.engine);
    };
    rescan(&mut manager);
    manager.review = Some(Review::new(Action::Remove { name: "Shop".into() }));
    std::fs::write(dir.join("OffsetCrash.json"), b"{}").unwrap();
    rescan(&mut manager);
    assert!(manager.review.is_some() && manager.error.is_empty(), "{}", manager.error);
    std::fs::write(dir.join("PluginInfo.json"), br#"{"Version":3}"#).unwrap();
    rescan(&mut manager);
    assert!(manager.review.is_none() && !manager.error.is_empty());
}

/// Virus scanners and copies hold a DLL for a moment. The draft waits, and Scan again frees it.
#[cfg(windows)]
#[test]
fn reg_1222_n2_a_briefly_locked_dll_keeps_the_draft() {
    use std::os::windows::fs::OpenOptionsExt;
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("draft-lock");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.server(0).unwrap().win64();
    let dir = plugins::folder(&root, "Shop", true);
    let bytes = fake_plugin_zip("Shop", "2.1").0;
    zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .unwrap()
        .extract(dir.parent().unwrap())
        .unwrap();
    std::fs::write(dir.join("config.json"), b"{}").unwrap();
    let mut manager = Manager {
        root,
        ..Default::default()
    };
    let rescan = |manager: &mut Manager| {
        manager.refresh(&ctx, app.engine.clone());
        wait_for_job(manager, &ctx, &app.engine);
    };
    rescan(&mut manager);
    manager.open_file(&ctx, "Shop".into(), "config.json".into(), false);
    wait_for_job(&mut manager, &ctx, &app.engine);
    let held = std::fs::File::options()
        .read(true)
        .share_mode(0)
        .open(dir.join("Shop.dll"))
        .unwrap();
    rescan(&mut manager);
    assert!(manager.stale && manager.editor.is_some());
    drop(held);
    rescan(&mut manager);
    assert!(
        !manager.stale && manager.editor.is_some() && manager.error.is_empty(),
        "{}",
        manager.error
    );
}

#[test]
fn reg_1222_n3_dismiss_editor_refusal_preserves_draft() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("dismiss-draft");
    app.engine.config().servers[0].folder = folder.display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.scan = Some(scan());
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));
    app.plugins.editor = Some(Box::new(editor::Editor::sample("Shop".into())));
    for stale in [false, true] {
        app.plugins.stale = stale;
        app.plugins.error = "The change was refused.".into();
        click_named(&ctx, SCREEN, "Dismiss", &mut |ui| {
            app.plugin_manager(ui, 0);
        });
        assert!(app.plugins.editor.is_some() && app.plugins.error.is_empty());
        assert_eq!(app.plugins.stale, stale);
    }
}

#[test]
fn reg_1222_o4_closing_stale_settings_checks_again() {
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("hub-stale");
    app.engine.config().servers[0].folder = folder.display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.scan = Some(scan());
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));
    app.plugins.editor = Some(Box::new(editor::Editor::sample("Shop".into())));
    app.plugins.stale = true;
    app.plugins.error = "The plugin changed.".into();
    click_named(&ctx, SCREEN, "Back", &mut |ui| {
        app.plugin_manager(ui, 0);
    });
    assert!(app.plugins.editor.is_none());
    assert!(app.plugins.recheck || app.plugins.job.is_some() || !app.plugins.stale);
}

#[test]
fn reg_1222_a3_failed_scan_keeps_the_refusal_and_server_status() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut manager = Manager {
        editor: Some(Box::new(editor::Editor::sample("Shop".into()))),
        scan: Some(scan()),
        ..Default::default()
    };
    let message = "The change was not made. The servers are stopped.";
    let (send, rx) = mpsc::sync_channel(1);
    send.send(Ok(Outcome::Refused(message.into()))).unwrap();
    manager.job = Some(rx);
    manager.finish(&ctx, app.engine.clone());
    assert!(manager.editor.is_some());
    let (send, rx) = mpsc::sync_channel(1);
    send.send(Err("Copy your edits.".into())).unwrap();
    manager.job = Some(rx);
    manager.finish(&ctx, app.engine.clone());
    assert!(manager.editor.is_some() && manager.error.contains(message));
}

#[test]
fn reg_1222_a3_a_failed_scan_says_why_only_once() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let refused = "The change was not made. The servers are stopped.";
    let mut manager = Manager {
        error: refused.into(),
        ..Default::default()
    };
    // Each start or stop of the server scans again, and the message from before is put back first.
    for _ in 0..3 {
        let (send, rx) = mpsc::sync_channel(1);
        send.send(Err("Your edits are still here.".into())).unwrap();
        manager.job = Some(rx);
        manager.finish(&ctx, app.engine.clone());
        assert_eq!(manager.error, format!("{refused} Your edits are still here."));
    }
}

#[test]
fn a_finished_change_keeps_its_message_through_the_scan_that_follows() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut manager = Manager::default();
    let arrive = |manager: &mut Manager, outcome| {
        let (send, rx) = mpsc::sync_channel(1);
        send.send(Ok(outcome)).unwrap();
        manager.job = Some(rx);
        manager.finish(&ctx, app.engine.clone());
    };
    arrive(&mut manager, Outcome::Applied("Turned off Shop.".into()));
    assert!(manager.job.is_some() && manager.notice == "Turned off Shop.");
    assert_eq!(manager.busy_reason(), Some(WAIT));
    arrive(&mut manager, Outcome::Scan(Arc::new(quiet_scan(&app))));
    assert!(manager.job.is_none() && manager.notice == "Turned off Shop.");
    assert!(manager.busy_reason().is_none());
}

#[test]
fn a_background_answer_changes_pills_and_counts_but_moves_no_row() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut inventory = scan().inventory.clone();
    // Enough plugins for the filters to show.
    for name in ["Tasks", "Tribes", "Voting", "Welcome", "Wipe", "Zones"] {
        inventory.plugins.push(Plugin {
            name: name.into(),
            enabled: true,
            version: "1.0".into(),
            ..Default::default()
        });
    }
    let mut manager = Manager::default();
    let top = |page: &crate::ui::tests::Drawn, name: &str| page.named(name).unwrap().3.unwrap().top();
    let before = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));

    let (send, rx) = mpsc::sync_channel(1);
    send.send(Ok(Reports::from([("Zones".to_owned(), "Failed")]))).unwrap();
    manager.reading = Some(rx);
    manager.observe(&ctx, None, Arc::new(crate::config::Server::default()), &app.engine);
    let (send, rx) = mpsc::sync_channel(1);
    send.send(Ok(Advisories::from([("Wipe".to_owned(), Ok("1.1".to_owned()))])))
        .unwrap();
    manager.checking = Some(rx);
    manager.observe_checks(&ctx);

    let after = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    for (name, status) in [("Zones", "Didn't load"), ("Wipe", "Newer version")] {
        let plain = format!("{name}, version 1.0, On");
        assert_eq!(top(&before, &plain), top(&after, &format!("{plain}, {status}")));
    }
    assert!(after.named("Needs attention  2").is_some());

    // Coming back to the list puts them first.
    manager.drill = true;
    let back = click_named(&ctx, SCREEN, "Back to plugins", &mut |ui| manager.installed(ui, &inventory));
    assert!(top(&back, "Zones, version 1.0, On, Didn't load") < top(&back, "Shop, version 2.1, On"));

    // Under the Needs attention filter a new one joins below the others, so the number and the rows agree.
    click_named(&ctx, SCREEN, "Needs attention  2", &mut |ui| manager.installed(ui, &inventory));
    manager.reports.insert("Tasks".into(), "Failed");
    manager.recount = true;
    let more = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(more.named("Needs attention  3").is_some());
    assert!(top(&more, "Tasks, version 1.0, On, Didn't load") > top(&more, "Zones, version 1.0, On, Didn't load"));
}

#[test]
fn escape_and_find_leave_a_plugins_page_only_when_they_are_meant_for_it() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut manager = Manager {
        drill: true,
        selected: Some("Shop".into()),
        ..Default::default()
    };
    // As in the app, where Go to is drawn after the page under it.
    let draw = |manager: &mut Manager, go_to: bool, events| {
        draw_headless(&ctx, SCREEN, events, &mut |ui| {
            manager.installed(ui, &scan.inventory);
            if go_to {
                modal(ui.ctx(), "go-to", |ui| ui.label("Go to"));
            }
        })
    };
    let escape = || key(egui::Key::Escape, egui::Modifiers::NONE);
    draw(&mut manager, true, vec![]);
    draw(&mut manager, true, escape());
    assert!(manager.drill);
    draw(&mut manager, false, vec![]);

    click_named(&ctx, SCREEN, "More for Shop", &mut |ui| manager.installed(ui, &scan.inventory));
    assert!(egui::Popup::is_any_open(&ctx));
    draw(&mut manager, false, escape());
    assert!(manager.drill && !egui::Popup::is_any_open(&ctx));

    // One plugin has no search box to go back to.
    let find = || {
        let mut events = vec![egui::Event::ModifiersChanged(egui::Modifiers::COMMAND)];
        events.extend(key(egui::Key::F, egui::Modifiers::COMMAND));
        events
    };
    draw(&mut manager, false, find());
    assert!(manager.drill);
    manager.query = "shop".into();
    draw(&mut manager, false, find());
    assert!(!manager.drill);
    manager.drill = true;
    draw(&mut manager, false, vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
    draw(&mut manager, false, escape());
    assert!(!manager.drill);
}

#[test]
fn a_switch_used_from_the_keyboard_gets_it_back_when_the_change_is_done() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let mut manager = Manager::default();
    let draw = |manager: &mut Manager, inventory: &Inventory, other: bool, events| {
        draw_headless(&ctx, SCREEN, events, &mut |ui| {
            manager.installed(ui, inventory);
            let button = ui.button("Other");
            if other {
                button.request_focus();
            }
        });
    };
    let focused = || ctx.memory(|m| m.focused()).is_some();
    let press = |name| key(name, egui::Modifiers::NONE);
    draw(&mut manager, &inventory, false, vec![]);
    draw(&mut manager, &inventory, false, press(egui::Key::Tab));
    draw(&mut manager, &inventory, false, vec![]);
    for other in [false, true] {
        draw(&mut manager, &inventory, false, press(egui::Key::Space));
        let on = !inventory.plugins[0].enabled;
        assert!(matches!(manager.wanted.take(), Some(Action::SetEnabled { enabled, .. }) if enabled == on));
        let (_keep, rx) = mpsc::sync_channel(1);
        manager.job = Some(rx);
        draw(&mut manager, &inventory, false, vec![]);
        draw(&mut manager, &inventory, false, vec![]);
        assert!(!focused());
        draw(&mut manager, &inventory, other, vec![]);
        inventory.plugins[0].enabled = on;
        (manager.job, manager.filtered) = (None, None);
        draw(&mut manager, &inventory, false, vec![]);
        draw(&mut manager, &inventory, false, vec![]);
        assert!(focused());
    }
    // The second time another button had taken the keyboard, so it still has it.
    draw(&mut manager, &inventory, false, press(egui::Key::Space));
    assert!(manager.wanted.is_none() && manager.refocus.is_none());
}

#[test]
fn leaving_the_page_drops_what_was_pending_and_says_so() {
    let remove = || Action::Remove { name: "Shop".into() };
    let mut manager = Manager {
        wanted: Some(remove()),
        ..Default::default()
    };
    // Losing the window's focus, as the file picker makes it do, is not leaving.
    manager.cover();
    assert!(manager.wanted.is_some() && manager.error.is_empty());
    manager.editor = Some(Box::new(editor::Editor::sample("Shop".into())));
    manager.review = Some(Review::new(remove()));
    manager.cover();
    assert!(manager.wanted.is_some() && manager.review.is_some() && manager.error.is_empty());
    (manager.editor, manager.review) = (None, None);
    manager.returned();
    assert!(manager.wanted.is_none() && manager.error.contains("Choose it again."));

    manager.error = "The file is in use.".into();
    manager.editor = Some(Box::new(editor::Editor::sample("Shop".into())));
    manager.review = Some(Review::new(remove()));
    for _ in 0..2 {
        manager.hide();
        assert!(manager.review.is_none() && manager.editor.is_some());
        assert_eq!(
            manager.error,
            "The file is in use. The confirm screen closed because you left the page. Your edits are still here. Choose it again."
        );
    }
}

#[test]
fn recovery_keeps_the_package_only_option_and_checks_publisher_evidence() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    let p = &mut Arc::get_mut(&mut scan).unwrap().inventory.plugins[0];
    p.can_rollback = true;
    p.rollback_binaries = true;
    p.previous_version = "2.0".into();
    let mut manager = Manager {
        drill: true,
        filtered: Some(vec![0].into()),
        selected: Some("Shop".into()),
        ..Default::default()
    };
    let first = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &scan.inventory));
    assert!(first.named("Undo last change").is_some());
    assert!(first.text.contains("Previous version 2.0"));
    click_named(&ctx, SCREEN, "Go back to 2.0", &mut |ui| manager.installed(ui, &scan.inventory));
    manager.review = manager.wanted.take().map(Review::new);
    let review = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(review.named("Go back to previous version").unwrap().2);
    assert!(matches!(
        manager.review.as_ref().map(|r| &r.action),
        Some(Action::RollbackBinaries {
            compatibility_confirmed: false,
            ..
        })
    ));
}

#[test]
fn a_group_change_names_every_plugin_before_its_one_button() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let mut manager = Manager {
        review: Some(Review::new(Action::SwitchGroup {
            name: "Shop".into(),
            names: vec!["Shop".into(), "Rewards".into()],
            enabled: false,
        })),
        ..Default::default()
    };
    let frame = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    // The sentence names Shop once. The list names both.
    assert!(frame.text.matches("Shop").count() == 2 && frame.text.contains("Rewards"));
    assert!(!frame.named("Turn off 2 plugins").unwrap().2);
    assert!(manager.job.is_none() && manager.review.is_some());
}

/// ArkAPI brings its own Permissions plugin, so a list read before it was installed is out of date.
#[test]
fn installing_arkapi_reads_the_plugin_list_again() {
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx);
    app.engine.config().servers[0].folder = std::env::temp_dir().join(crate::config::new_id()).display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.scan = Some(scan());
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));
    let draw = |app: &mut App| {
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            app.plugin_manager(ui, 0);
        });
    };
    draw(&mut app);
    assert!(app.plugins.job.is_none());
    app.engine.config().servers[0].api_version = "9.9".into();
    draw(&mut app);
    assert_eq!(app.plugins.progress, "Checking plugin folders…");
    assert_eq!(app.plugins.api_version, "9.9");
}

/// Starting a server marks its undo copies as used. An open confirm must survive that, and use the new state.
#[test]
fn the_page_looks_again_when_the_server_starts_and_keeps_an_open_confirm() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let edit = |change: fn(&mut plugins::Inventory)| {
        let mut next = scan();
        change(&mut Arc::get_mut(&mut next).unwrap().inventory);
        next
    };
    let old = edit(|i| i.plugins.iter_mut().for_each(|p| p.edit_identity = "same".into()));
    let mut manager = Manager {
        scan: Some(old),
        review: Some(Review::new(Action::Remove { name: "Shop".into() })),
        notice: "Updated Shop 2.0".into(),
        run_state: State::Starting,
        ..Default::default()
    };
    manager.follow_state(&ctx, app.engine.clone());
    assert!(manager.job.is_none(), "a start still under way has nothing new to show");
    manager.run_state = State::Running;
    manager.follow_state(&ctx, app.engine.clone());
    assert!(manager.job.take().is_some() && manager.notice == "Updated Shop 2.0");
    manager.follow_state(&ctx, app.engine.clone());
    assert!(manager.job.is_none(), "one look is enough");

    let answer = |manager: &mut Manager, next: Arc<Scan>| {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Ok(Outcome::Scan(next))).unwrap();
        manager.job = Some(rx);
        manager.finish(&ctx, app.engine.clone());
    };
    answer(
        &mut manager,
        edit(|i| {
            i.revision = "1:after-the-start".into();
            i.plugins.iter_mut().for_each(|p| p.edit_identity = "same".into());
        }),
    );
    assert!(manager.review.is_some());
    answer(
        &mut manager,
        edit(|i| {
            i.revision = "1:other-files".into();
            i.plugins.iter_mut().for_each(|p| p.edit_identity = "different".into());
        }),
    );
    assert!(manager.review.is_none() && manager.error.contains("changed since you looked"));
}

/// The page once judged a restarted server by the list from before the change, so a plugin just turned on was reported as not loaded.
#[test]
fn a_restart_for_a_change_is_not_judged_by_the_old_list() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut manager = Manager {
        scan: Some(scan()),
        maintenance_cancel: Some(Default::default()),
        ..Default::default()
    };
    let launch = Launch {
        index: 0,
        generation: 1,
        pid: 1,
        since: std::time::SystemTime::now(),
        state: State::Running,
    };
    let server = Arc::new(crate::config::Server::default());
    manager.observe(&ctx, Some(launch), server.clone(), &app.engine);
    assert!(manager.reading.is_none());
    manager.maintenance_cancel = None;
    manager.observe(&ctx, Some(launch), server, &app.engine);
    assert!(manager.reading.is_some());
}

#[test]
fn plugin_task_destinations_follow_the_profile_and_never_advertise_remote_writes() {
    use crate::ui::{quick_nav::tasks, Page};
    assert!(tasks(Page::ServerApi, true).is_empty());
    if !Engine::API_BYPASS_SUPPORTED {
        assert!(tasks(Page::ServerApi, false).is_empty());
        return;
    }
    let ctx = egui::Context::default();
    let mut app = test_app(&ctx);
    let profile_dir = std::env::temp_dir().join(crate::config::new_id()).display().to_string();
    for p in &mut app.engine.config().servers {
        p.folder.clone_from(&profile_dir);
    }
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.scan = Some(scan());
    let labels = tasks(Page::ServerApi, false).iter().map(|(label, _)| *label).collect::<Vec<_>>();
    assert_eq!(labels, ["Plugins", "ArkAPI", "Plugin history"]);
    app.screenshot = None;
    for (index, tab) in [(0, 1), (1, 2), (0, 0), (1, 0)] {
        assert!(app.open_server_at(index, Some((Page::ServerApi, tab))));
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            assert_eq!(app.plugin_manager(ui, index), tab != ARKAPI);
        });
        assert_eq!(app.plugins.tab, tab);
        assert_eq!(app.plugins.profile, app.engine.config().servers[index].endpoint);
        assert!(app.plugins.job.is_none());
    }
}

#[test]
fn more_details_say_what_really_loaded_and_admit_what_is_unknown() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].changelog_file = Some("CHANGELOG.md".into());
    let mut manager = Manager {
        run_state: State::Running,
        run_mode: ApiMode::Loader,
        drill: true,
        filtered: Some(vec![0].into()),
        selected: Some("Shop".into()),
        ..Default::default()
    };

    // Running under ArkAPI without a clear log line: whether it loaded, and what last worked, stay unknown.
    ctx.all_styles_mut(|style| style.animation_time = 0.);
    click_named(&ctx, SCREEN, "More details", &mut |ui| manager.installed(ui, &inventory));
    let unknown = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(unknown
        .text
        .contains("Unknown. The startup log doesn't clearly mention this plugin."));
    assert!(unknown.text.contains("Not recorded yet"));
    assert!(unknown.named("Measure folder size").is_some());
    assert!(unknown.named("Read what changed").is_some());

    // Verified load report + last working version + measured data size + loaded changelog render distinctly.
    manager.reports.insert("Shop".into(), "Loaded");
    manager.verified.insert("Shop".into(), ("2.0".into(), "2026-12-19 10:00:00".into()));
    manager.sizes.insert(
        "Shop".into(),
        Ok(plugins::DataSize {
            total_bytes: 2048,
            owned_bytes: Some(512),
            data_bytes: Some(1536),
            files: 4,
            truncated: false,
        }),
    );
    manager.changelogs.insert(
        "Shop".into(),
        Ok(Some(plugins::Changelog {
            file: "CHANGELOG.md".into(),
            text: "Fixed shop balance sync".into(),
            truncated: false,
        })),
    );
    let verified = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(verified.text.contains("Loaded, according to this run's startup log."));
    assert!(verified.text.contains("Version 2.0 (2026-12-19 10:00:00)"));
    assert!(verified.text.contains("in 4 files") && verified.text.contains("of it is settings and data"));
    assert!(verified.text.contains("Fixed shop balance sync"));

    // A crash note outranks a Loaded line.
    inventory.plugins[0].crash_marker = true;
    let crashed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(crashed.text.contains("left a crash note (OffsetCrash.json)"));
    assert!(!crashed.text.contains("Loaded, according to"));

    // A run without ArkAPI never claims a plugin loaded.
    manager.run_mode = ApiMode::Bypassed;
    let bypassed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(bypassed.text.contains("Not loaded. This run started without plugins."));
}

#[test]
fn package_review_displays_changelog_when_present_and_reports_absence_honestly() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let archive = Box::new(Archive {
        package: Package {
            name: "Shop".into(),
            version: "2.2".into(),
            sha256: "a".repeat(64),
            schema: None,
            min_api_version: "2.11".into(),
            dependencies: vec![],
            files: vec!["Shop.dll".into(), "CHANGELOG.md".into()],
            size: 120,
            changelog: Some(plugins::Changelog {
                file: "CHANGELOG.md".into(),
                text: "v2.2: added safe migration check".into(),
                truncated: false,
            }),
        },
        path: PathBuf::from("Shop.zip"),
        source: None,
        release: None,
        download: None,
    });
    let mut manager = Manager {
        review: Some(Review::archive(archive)),
        ..Default::default()
    };
    let with_notes = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(with_notes.text.contains("What's new"));
    assert!(with_notes.text.contains("v2.2: added safe migration check"));

    manager.review.as_mut().unwrap().archive.as_mut().unwrap().package.changelog = None;
    let without_notes = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(without_notes.text.contains("This ZIP does not say what changed."));
}

fn fake_plugin_zip(name: &str, version: &str) -> (Vec<u8>, String, u64) {
    use std::io::Write;
    let mut dll = vec![0u8; 90];
    dll[0..2].copy_from_slice(b"MZ");
    dll[60..64].copy_from_slice(&64u32.to_le_bytes());
    dll[64..70].copy_from_slice(b"PE\0\0\x64\x86");
    dll[64 + 23] = 0x20;
    dll[64 + 24..64 + 26].copy_from_slice(&[0x0b, 0x02]);
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file(format!("{name}/{name}.dll"), opts).unwrap();
    writer.write_all(&dll).unwrap();
    writer.start_file(format!("{name}/PluginInfo.json"), opts).unwrap();
    let info = format!(r#"{{"FullName":"{name}","Version":{version},"MinApiVersion":2.11}}"#);
    writer.write_all(info.as_bytes()).unwrap();
    let bytes = writer.finish().unwrap().into_inner();
    let (sha256, size) = crate::hashing::sha256_of(&mut std::io::Cursor::new(&bytes)).unwrap();
    (bytes, sha256, size)
}

fn future_expiry() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

fn wait_for_job(manager: &mut Manager, ctx: &egui::Context, engine: &Arc<Engine>) {
    for _ in 0..400 {
        manager.finish(ctx, engine.clone());
        if manager.job.is_none() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("background plugin job did not finish in time");
}

fn wait_removed(path: &std::path::Path) {
    for _ in 0..400 {
        if !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("temporary download was not removed: {}", path.display());
}

#[test]
fn staged_download_review_shows_required_metadata_before_any_download() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let (_, sha256, size) = fake_plugin_zip("Shop", "2.2");
    let release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256, future_expiry());
    let expected = release.clone();
    let mut manager = Manager {
        tab: 1,
        test_release_check: Some(Arc::new(move |name| {
            if name.eq_ignore_ascii_case("Shop") {
                Ok(expected.clone())
            } else {
                Err("No independently verified package for this plugin.".into())
            }
        })),
        ..Default::default()
    };
    manager.feeds.insert(
        "Shop".into(),
        Feed {
            release: Some(release.clone()),
            checked: "12:00:00".into(),
            error: String::new(),
        },
    );

    let updates = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.details(ui, &scan.inventory, &scan.inventory.plugins[0])
    });
    assert!(!updates.named("Review download").unwrap().2);
    assert!(updates.named("Download and review").is_none());

    click_named(&ctx, SCREEN, "Review download", &mut |ui| {
        manager.details(ui, &scan.inventory, &scan.inventory.plugins[0])
    });
    assert!(manager.download_review.is_some());
    assert!(manager.job.is_none() && manager.review.is_none() && !manager.writing);

    let review = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.download_review_ui(ui, &scan, true));
    for (name, value) in [
        ("Checked release", release.reviewed_source.clone()),
        ("What's new", release.release_changes.clone()),
        ("Effect on other plugins", release.dependency_impact.clone()),
        ("Effect on your data", release.migration_risk.clone()),
        ("Download size", crate::process::format_bytes(release.size)),
        ("Check valid until", release.expiry_label()),
    ] {
        assert!(review.text.contains(&format!("{name}\n{value}\n")), "{name}");
    }
    // The fingerprint is one click away.
    click_named(&ctx, SCREEN, "Package details", &mut |ui| {
        manager.download_review_ui(ui, &scan, true)
    });
    let details = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.download_review_ui(ui, &scan, true));
    assert!(details.text.contains("Expected SHA-256") && details.text.contains(&release.sha256));
    assert!(!review.named("Download and review").unwrap().2);
    assert!(manager.job.is_none() && manager.review.is_none());

    click_named(&ctx, SCREEN, "Cancel", &mut |ui| manager.download_review_ui(ui, &scan, true));
    assert!(manager.download_review.is_none() && manager.job.is_none() && manager.review.is_none());
}

#[test]
fn cancellable_fake_download_stops_during_transfer_and_never_installs() {
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct BlockingFakeReader<'a> {
        bytes: Vec<u8>,
        pos: usize,
        started: Option<mpsc::Sender<()>>,
        cancel: &'a AtomicBool,
    }

    impl Read for BlockingFakeReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos == 0 {
                let take = 1.min(buf.len()).min(self.bytes.len());
                buf[..take].copy_from_slice(&self.bytes[..take]);
                self.pos = take;
                if let Some(tx) = self.started.take() {
                    let _ = tx.send(());
                }
                return Ok(take);
            }
            for _ in 0..400 {
                if self.cancel.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if self.pos >= self.bytes.len() {
                return Ok(0);
            }
            let take = 1.min(buf.len()).min(self.bytes.len() - self.pos);
            buf[..take].copy_from_slice(&self.bytes[self.pos..self.pos + take]);
            self.pos += take;
            Ok(take)
        }
    }

    let ctx = egui::Context::default();
    apply(&ctx);
    let app = test_app(&ctx);
    let scan = scan();
    let (zip_bytes, sha256, size) = fake_plugin_zip("Shop", "2.2");
    let release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256, future_expiry());
    let expected = release.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let started_tx = std::sync::Mutex::new(Some(started_tx));
    let mut manager = Manager {
        download_review: Some(DownloadReview {
            name: "Shop".into(),
            installed: "2.1".into(),
            release: release.clone(),
            checked: "12:00:00".into(),
            expires: Instant::now() + Duration::from_secs(300),
        }),
        test_release_check: Some(Arc::new(move |_| Ok(expected.clone()))),
        test_download: Some(Arc::new(move |rel, cancel| {
            let reader = BlockingFakeReader {
                bytes: zip_bytes.clone(),
                pos: 0,
                started: started_tx.lock().unwrap().take(),
                cancel,
            };
            plugin_feed::stage_reader(rel, reader, cancel)
        })),
        ..Default::default()
    };

    click_named(&ctx, SCREEN, "Download and review", &mut |ui| {
        manager.download_review_ui(ui, &scan, true)
    });
    assert!(manager.job.is_some());
    assert!(manager.download_cancel.is_some());
    assert!(manager.maintenance_cancel.is_none());
    assert!(!manager.writing);

    started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let progress = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.job_progress_ui(ui));
    assert!(!progress.named("Cancel download").unwrap().2);
    assert!(progress.named("Cancel this change").is_none());

    click_named(&ctx, SCREEN, "Cancel download", &mut |ui| manager.job_progress_ui(ui));
    assert!(manager.download_cancel.as_ref().unwrap().load(Ordering::Relaxed));

    wait_for_job(&mut manager, &ctx, &app.engine);
    assert!(manager.review.is_none());
    assert!(manager.download_cancel.is_none());
    assert!(!manager.writing);
    assert!(manager.error.is_empty());
    assert!(manager.notice.contains("Download cancelled"));
}

#[test]
fn late_cancellation_before_accepting_archive_discards_temp_file_without_review() {
    use std::sync::atomic::AtomicBool;

    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let (zip_bytes, sha256, size) = fake_plugin_zip("Shop", "2.2");
    let release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256, future_expiry());
    let path = plugin_feed::stage_reader(&release, zip_bytes.as_slice(), &AtomicBool::new(false)).unwrap();
    assert!(path.exists());
    let archive = Archive::inspect(path.clone(), Some(("Shop", &release))).unwrap();

    let (tx, rx) = mpsc::sync_channel(1);
    tx.send(Ok(Outcome::Archive(Some(Box::new(archive))))).unwrap();
    let mut manager = Manager {
        job: Some(rx),
        download_cancel: Some(Arc::new(AtomicBool::new(true))),
        ..Default::default()
    };

    manager.finish(&ctx, app.engine.clone());
    assert!(manager.job.is_none());
    assert!(manager.download_cancel.is_none());
    assert!(manager.review.is_none());
    assert!(manager.notice.contains("Download cancelled"));
    wait_removed(&path);
}

#[test]
fn fake_staged_download_opens_archive_review_without_installing_and_cleans_up_on_cancel() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let app = test_app(&ctx);
    let scan = scan();
    let (zip_bytes, sha256, size) = fake_plugin_zip("Shop", "2.2");
    let release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256, future_expiry());
    let expected = release.clone();
    let mut manager = Manager {
        download_review: Some(DownloadReview {
            name: "Shop".into(),
            installed: "2.1".into(),
            release: release.clone(),
            checked: "12:00:00".into(),
            expires: Instant::now() + Duration::from_secs(300),
        }),
        test_release_check: Some(Arc::new(move |_| Ok(expected.clone()))),
        test_download: Some(Arc::new(move |rel, cancel| {
            plugin_feed::stage_reader(rel, zip_bytes.as_slice(), cancel)
        })),
        ..Default::default()
    };

    click_named(&ctx, SCREEN, "Download and review", &mut |ui| {
        manager.download_review_ui(ui, &scan, true)
    });
    wait_for_job(&mut manager, &ctx, &app.engine);
    assert!(manager.review.is_some());
    assert!(!manager.writing);
    let staged_path = manager.review.as_ref().unwrap().archive.as_ref().unwrap().path.clone();
    assert!(staged_path.exists());

    let stage2 = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    for (name, value) in [
        ("Checked release", release.reviewed_source.clone()),
        ("Effect on your data", release.migration_risk.clone()),
        ("Check valid until", release.expiry_label()),
    ] {
        assert!(stage2.text.contains(&format!("{name}\n{value}\n")), "{name}");
    }
    // The statement about data keeps its own tick, and trusting a ZIP does not stand in for it.
    manager.review.as_mut().unwrap().trusted = true;
    click_named(&ctx, SCREEN, "Package details", &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    let blocked = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(blocked.text.contains(&release.url) && blocked.text.contains(&release.sha256));
    assert!(blocked.named("Update Shop").unwrap().2);
    manager.data_ready = true;
    let ready = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(!ready.named("Update Shop").unwrap().2);

    click_named(&ctx, SCREEN, "Cancel", &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(manager.review.is_none());
    wait_removed(&staged_path);
}

#[test]
fn qualification_recheck_blocks_download_and_clears_obsolete_states() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let ctx = egui::Context::default();
    apply(&ctx);
    let app = test_app(&ctx);
    let scan = scan();
    let (_, sha256, size) = fake_plugin_zip("Shop", "2.2");

    // With real empty PINS, an obsolete cached release is rejected and cleared immediately.
    let stale_release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256.clone(), future_expiry());
    let mut manager = Manager::default();
    manager.feeds.insert(
        "Shop".into(),
        Feed {
            release: Some(stale_release),
            checked: "11:00:00".into(),
            error: String::new(),
        },
    );
    let updates = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.details(ui, &scan.inventory, &scan.inventory.plugins[0])
    });
    assert!(updates.named("Review download").is_none());
    assert!(manager.feeds["Shop"].release.is_none());
    assert!(!manager.feeds["Shop"].error.is_empty());
    assert!(manager.available(&scan.inventory.plugins[0]).is_none());

    // Losing qualification while the pre-download review is open disables Download and clears stale state.
    let release = plugin_feed::Release::test_fixture("Shop", "2.2", size, sha256, future_expiry());
    let qualified = Arc::new(AtomicBool::new(true));
    let qualified_flag = qualified.clone();
    let expected = release.clone();
    let mut manager = Manager {
        download_review: Some(DownloadReview {
            name: "Shop".into(),
            installed: "2.1".into(),
            release: release.clone(),
            checked: "12:00:00".into(),
            expires: Instant::now() + Duration::from_secs(300),
        }),
        test_release_check: Some(Arc::new(move |_| {
            if qualified_flag.load(Ordering::Relaxed) {
                Ok(expected.clone())
            } else {
                Err("No independently verified package for this plugin.".into())
            }
        })),
        ..Default::default()
    };
    manager.feeds.insert(
        "Shop".into(),
        Feed {
            release: Some(release.clone()),
            checked: "12:00:00".into(),
            error: String::new(),
        },
    );
    qualified.store(false, Ordering::Relaxed);
    let blocked = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.download_review_ui(ui, &scan, true));
    assert!(blocked.named("Download and review").unwrap().2);

    manager.begin_staged_download(&ctx, &scan);
    assert!(manager.job.is_none());
    assert!(manager.download_review.is_none());
    assert!(manager.feeds["Shop"].release.is_none());
    assert!(!manager.error.is_empty());

    // Outcome::Checked with Err clears previous release and any matching download_review.
    manager.feeds.insert(
        "Shop".into(),
        Feed {
            release: Some(release.clone()),
            checked: "12:00:00".into(),
            error: String::new(),
        },
    );
    manager.download_review = Some(DownloadReview {
        name: "Shop".into(),
        installed: "2.1".into(),
        release,
        checked: "12:00:00".into(),
        expires: Instant::now() + Duration::from_secs(300),
    });
    let (tx, rx) = mpsc::sync_channel(1);
    tx.send(Ok(Outcome::Checked(vec![(
        "Shop".into(),
        Err("This catalogue entry is incomplete or expired.".into()),
    )])))
    .unwrap();
    manager.job = Some(rx);
    manager.finish(&ctx, app.engine.clone());
    assert!(manager.feeds["Shop"].release.is_none());
    assert!(manager.download_review.is_none());
    assert!(manager.feeds["Shop"].error.contains("expired"));

    // Outcome::Scan removes obsolete feeds for plugins that were removed.
    let mut removed_scan = scan.inventory.clone();
    removed_scan.plugins[0].removed = true;
    let (tx, rx) = mpsc::sync_channel(1);
    tx.send(Ok(Outcome::Scan(Arc::new(Scan {
        maintenance: None,
        inventory: removed_scan,
        profiles: scan.profiles.clone(),
        recovery: None,
    }))))
    .unwrap();
    manager.job = Some(rx);
    manager.finish(&ctx, app.engine.clone());
    assert!(!manager.feeds.contains_key("Shop"));
}

#[test]
fn maintenance_cancel_remains_unaffected_by_download_cancel() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let ctx = egui::Context::default();
    apply(&ctx);
    let (_tx, rx) = mpsc::sync_channel(1);
    let maintenance = Arc::new(AtomicBool::new(false));
    let mut manager = Manager {
        job: Some(rx),
        progress: "Plugin maintenance in progress. Check each map in Overview.",
        maintenance_cancel: Some(maintenance.clone()),
        download_cancel: None,
        ..Default::default()
    };

    let ui_out = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.job_progress_ui(ui));
    assert!(!ui_out.named("Cancel this change").unwrap().2);
    assert!(ui_out.named("Cancel download").is_none());

    click_named(&ctx, SCREEN, "Cancel this change", &mut |ui| manager.job_progress_ui(ui));
    assert!(maintenance.load(Ordering::Relaxed));
    assert!(manager.download_cancel.is_none());
    let ui_out = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.job_progress_ui(ui));
    assert!(ui_out.named("Cancelling…").is_some_and(|button| button.2));
}

#[test]
fn reg_1222_n2_scan_again_keeps_plugin_page_and_tabs_reachable() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("hub-n2");
    app.engine.config().servers[0].folder = folder.display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    let mut broken = scan();
    Arc::get_mut(&mut broken).unwrap().inventory.plugins[0]
        .warnings
        .push("Files changed outside the Hub.".into());
    app.plugins.scan = Some(broken);
    app.plugins.selected = Some("Shop".into());
    app.plugins.drill = true;
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));

    // Clicking Scan again on a plugin's problem page followed by a failed scan never strands the user without tabs.
    click_named(&ctx, SCREEN, "Scan again", &mut |ui| {
        app.plugin_manager(ui, 0);
    });
    let (tx, rx) = mpsc::sync_channel(1);
    tx.send(Err("Could not read plugin folder.".into())).unwrap();
    app.plugins.job = Some(rx);
    app.plugins.finish(&ctx, app.engine.clone());
    let failed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        app.plugin_manager(ui, 0);
    });
    assert!(
        failed.named("Back to plugins").is_some() || failed.named("ArkAPI").is_some(),
        "failed scan trapped the page with no Back or tabs: {}",
        failed.text
    );
    assert!(failed.named("Try again").is_some(), "{}", failed.text);

    // Even if no prior scan exists while drilled in, tabs stay reachable after a failure.
    app.plugins.scan = None;
    app.plugins.job = None;
    app.plugins.drill = true;
    app.plugins.error = "Could not read plugin folder.".into();
    let no_scan = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        app.plugin_manager(ui, 0);
    });
    assert!(no_scan.named("ArkAPI").is_some(), "tabs missing with no scan: {}", no_scan.text);
}

#[test]
fn reg_1222_n3_removed_plugins_show_only_under_all() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inv = scan().inventory.clone();
    let template = inv.plugins[0].clone();
    inv.plugins.clear();
    for (name, enabled, warn, removed) in [
        ("Alpha", true, false, false),
        ("Beta", true, false, false),
        ("Gamma", true, false, false),
        ("Delta", false, false, false),
        ("Epsilon", false, false, false),
        ("Zeta", true, true, false),
        ("DinoWipe", false, false, true),
    ] {
        let mut p = template.clone();
        p.name = name.into();
        p.enabled = enabled;
        p.removed = removed;
        p.can_rollback = removed;
        p.warnings = if warn { vec!["Needs fixing".into()] } else { vec![] };
        inv.plugins.push(p);
    }

    for (filter, name) in [
        (list::Filter::On, "On"),
        (list::Filter::Off, "Off"),
        (list::Filter::Attention, "Needs attention"),
    ] {
        for show_removed in [false, true] {
            let mut manager = Manager {
                filter,
                show_removed,
                ..Default::default()
            };
            let out = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inv));
            assert!(!out.text.contains("Show removed plugins"), "{name}: {}", out.text);
            assert!(!out.text.contains("Hide removed plugins"), "{name}: {}", out.text);
            assert!(!out.text.contains("DinoWipe"), "{name}: {}", out.text);
        }
    }

    // Searching a removed plugin's name under On must say "No plugins match." even if show_removed was on.
    let mut manager = Manager {
        filter: list::Filter::On,
        show_removed: true,
        query: "DinoWipe".into(),
        ..Default::default()
    };
    let missed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inv));
    assert!(missed.text.contains("No plugins match."), "{}", missed.text);
    assert!(!missed.text.contains("Removed"), "{}", missed.text);
    assert!(!missed.text.contains("Hide removed plugins"), "{}", missed.text);

    // Under All, removed plugins still appear behind Show removed plugins and match search.
    let mut manager = Manager {
        filter: list::Filter::All,
        ..Default::default()
    };
    let all = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inv));
    assert!(all.text.contains("Show removed plugins (1)"), "{}", all.text);
    manager.query = "DinoWipe".into();
    manager.filtered = None;
    let found = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inv));
    assert!(found.text.contains("Removed plugins (1)"), "{}", found.text);
    assert!(found.named("DinoWipe, version 2.1, Removed").is_some(), "{}", found.text);
}

#[test]
fn reg_1222_f2_early_refusal_checks_again_and_keeps_the_draft() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("early-refusal");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.server(0).unwrap().win64();
    std::fs::create_dir_all(&root).unwrap();
    app.engine.live()[0].state = State::Running;
    let mut old = scan();
    let data = Arc::get_mut(&mut old).unwrap();
    data.maintenance = Some(app.engine.maintenance_plan(&root).unwrap());
    data.profiles = app.engine.plugin_profiles(&root).unwrap();
    let mut manager = Manager {
        root,
        editor: Some(Box::new(editor::Editor::sample("Shop".into()))),
        scan: Some(old.clone()),
        ..Default::default()
    };
    let review = Review::new(Action::SaveConfig {
        name: "Shop".into(),
        file: "config.json".into(),
        text: "{}".into(),
        revision: "old".into(),
    });
    manager.commit(&ctx, 0, app.engine.clone(), &old, review);
    wait_for_job(&mut manager, &ctx, &app.engine);
    assert!(manager.editor.is_some() && manager.stale, "{}", manager.error);
    assert!(
        manager.error.contains("Your edits are still here") && !manager.error.contains("Scan again first"),
        "{}",
        manager.error
    );
}

#[test]
fn reg_1222_f3_maintenance_progress_fits_next_to_cancel() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("progress");
    app.engine.config().servers[0].folder = folder.display().to_string();
    let root = app.engine.server(0).unwrap().win64();
    std::fs::create_dir_all(&root).unwrap();
    app.engine.live()[0].state = State::Running;
    let mut scan = scan();
    Arc::get_mut(&mut scan).unwrap().maintenance = Some(app.engine.maintenance_plan(&root).unwrap());
    let mut manager = Manager {
        root,
        ..Default::default()
    };
    manager.commit(
        &ctx,
        0,
        app.engine.clone(),
        &scan,
        Review::new(Action::Remove { name: "Shop".into() }),
    );
    let stopping = manager.progress;
    for (width, progress) in (520..=1000).step_by(8).flat_map(|w| [(w as f32, stopping), (w as f32, RESTARTING)]) {
        manager.progress = progress;
        let mut required = 0.;
        let page = draw_headless(&ctx, egui::vec2(width, 400.), vec![], &mut |ui| {
            required = ui
                .painter()
                .layout_no_wrap(progress.into(), egui::TextStyle::Body.resolve(ui.style()), MUTED)
                .size()
                .x;
            manager.toolbar(ui, &scan);
        });
        let label = page.nodes.iter().find(|n| n.0 == egui::accesskit::Role::Label).unwrap().3.unwrap();
        assert!(
            required <= label.width() + 1.,
            "{progress} needs {required} at {width}, got {}",
            label.width()
        );
    }
    wait_for_job(&mut manager, &ctx, &app.engine);
}

/// The whole app is drawn, so the rail and the page list take their real room.
#[test]
fn reg_1222_f3_whole_progress_text_shows_in_real_windows() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("progress-windows");
    app.engine.config().servers[0].folder = folder.display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    app.plugins.scan = Some(scan());
    app.plugins.selected = Some("Shop".into());
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));
    let (_tx, rx) = mpsc::sync_channel(1);
    app.plugins.job = Some(rx);
    app.plugins.maintenance_cancel = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    assert_eq!(STOPPING, "Warning players, then stopping the servers");
    assert_eq!(RESTARTING, "Starting the servers and checking plugins");
    for width in [1000., 1160., 1280., 1328.] {
        for (rail_wide, drill) in [(false, false), (false, true), (true, false), (true, true)] {
            app.engine.config().rail_wide = rail_wide;
            app.plugins.drill = drill;
            for (progress, button) in [(STOPPING, "Cancel this change"), (RESTARTING, "Stop here")] {
                app.plugins.progress = progress;
                let mut required = 0.;
                let mut draw = || {
                    draw_headless(&ctx, egui::vec2(width, 800.), vec![], &mut |ui| {
                        let font = egui::TextStyle::Body.resolve(ui.style());
                        required = ui.painter().layout_no_wrap(progress.into(), font, MUTED).size().x;
                        app.draw(ui);
                    })
                };
                // The rail takes a moment to slide open.
                for _ in 0..20 {
                    draw();
                }
                let page = draw();
                let at = format!("{progress} at {width}, rail_wide={rail_wide}, drill={drill}");
                let cancel = page.named(button).unwrap_or_else(|| panic!("{at}: {}", page.text)).3.unwrap();
                let beside = page
                    .nodes
                    .iter()
                    .filter(|n| n.0 == egui::accesskit::Role::Label)
                    .filter_map(|n| n.3);
                let label = beside
                    .filter(|r| r.right() <= cancel.left() && (r.center().y - cancel.center().y).abs() < 4.)
                    .max_by(|a, b| a.right().total_cmp(&b.right()))
                    .expect(&at);
                assert!(required <= label.width() + 1., "{at} needs {required}, got {}", label.width());
                assert!(page.text.contains(progress), "{at}: {}", page.text);
                assert!(cancel.right() <= width - 23., "{at}: {cancel:?}");
            }
        }
    }
}

#[test]
fn reg_1222_f5_cancellation_is_a_notice_and_refusals_can_be_dismissed() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut app = test_app(&ctx);
    let folder = crate::paths::TestDir::new("cancelled");
    app.engine.config().servers[0].folder = folder.display().to_string();
    app.screenshot = None;
    app.plugins.root = app.view_of(0).unwrap().win64();
    std::fs::create_dir_all(&app.plugins.root).unwrap();
    app.plugins.api_version = app.view_of(0).unwrap().api_version.clone();
    app.plugins.scan = Some(scan());
    assert!(app.open_server_at(0, Some((crate::ui::Page::ServerApi, LIST))));
    let (send, rx) = mpsc::sync_channel(1);
    let message = "Cancelled. No plugin was changed and the Hub did not stop any server.";
    send.send(Err(message.into())).unwrap();
    app.plugins.maintenance_cancel = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
    app.plugins.job = Some(rx);
    wait_for_job(&mut app.plugins, &ctx, &app.engine);
    assert_eq!(app.plugins.notice, message);
    assert!(app.plugins.error.is_empty());
    app.plugins.notice.clear();
    app.plugins.error = "Refused.".into();
    click_named(&ctx, SCREEN, "Dismiss", &mut |ui| {
        app.plugin_manager(ui, 0);
    });
    assert!(app.plugins.error.is_empty());
}

#[test]
fn reg_1222_f5_removed_header_sits_next_to_the_first_backup() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inv = scan().inventory.clone();
    inv.plugins[0].removed = true;
    inv.plugins[0].enabled = false;
    let mut manager = Manager {
        show_removed: true,
        ..Default::default()
    };
    let page = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inv));
    let header = page.named("Hide removed plugins (1)").unwrap().3.unwrap();
    let row = page.named("Shop, version 2.1, Removed").unwrap().3.unwrap();
    assert!(row.top() - header.bottom() < 30., "{header:?}, {row:?}");
}

/// Scrolls the whole list a step at a time. No step may leave a hole, and the last row must come fully into view.
#[test]
fn reg_1222_f5_a_long_list_scrolls_without_holes() {
    let size = egui::vec2(900., 540.);
    let mut inventory = scan().inventory.clone();
    let template = inventory.plugins[0].clone();
    inventory.plugins = (0..200)
        .map(|i| {
            let mut p = template.clone();
            p.name = format!("Shop{i:03}");
            p.removed = i >= 170;
            p.enabled = !p.removed;
            p
        })
        .collect();
    for (show_removed, query, last) in [
        (false, "", "Show removed plugins (30)"),
        (true, "", "Shop199, version 2.1, Removed"),
        (false, "Shop1", "Shop199, version 2.1, Removed"),
    ] {
        let ctx = egui::Context::default();
        apply(&ctx);
        let mut manager = Manager {
            show_removed,
            query: query.into(),
            ..Default::default()
        };
        let mut show = |events| draw_headless(&ctx, size, events, &mut |ui| manager.installed(ui, &inventory));
        show(vec![egui::Event::PointerMoved(egui::pos2(400., 400.))]);
        let mut seen = std::collections::BTreeSet::new();
        let mut reached = false;
        for _ in 0..1500 {
            let page = show(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                source: egui::MouseWheelSource::Wheel,
                delta: egui::vec2(0., -37.),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            }]);
            let mut rows: Vec<_> = page
                .nodes
                .iter()
                .filter(|n| n.1.starts_with("Shop") && n.1.contains(", version") || n.1.contains("removed plugins ("))
                .map(|n| (n.3.unwrap(), n.1.clone()))
                .collect();
            rows.sort_by(|a, b| a.0.top().total_cmp(&b.0.top()));
            for pair in rows.windows(2) {
                let gap = pair[1].0.top() - pair[0].0.bottom();
                // While searching, the heading above the removed plugins is plain text and not in this list.
                let heading = pair[0].1.ends_with("On") && pair[1].1.ends_with("Removed");
                assert!((0. ..if heading { 80. } else { 40. }).contains(&gap), "{gap} between {pair:?}");
            }
            let bottom = rows.last().unwrap();
            assert!(bottom.0.bottom() > size.y - 60., "a hole under {bottom:?}");
            seen.extend(rows.iter().map(|r| r.1.clone()));
            reached = page.named(last).is_some_and(|n| n.3.unwrap().bottom() <= size.y);
            if reached {
                break;
            }
        }
        assert!(reached, "{last} never came fully into view");
        let expected = if query.is_empty() {
            171 + if show_removed { 30 } else { 0 }
        } else {
            100
        };
        assert_eq!(seen.len(), expected, "{show_removed} {query:?}");
    }
}

/// F3 and Shift+F3 step through every row, and each one ends up on screen, the removed ones below their heading too.
#[test]
fn reg_1222_f5_the_keyboard_walk_keeps_each_row_on_screen() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let size = egui::vec2(900., 540.);
    let mut inventory = scan().inventory.clone();
    let template = inventory.plugins[0].clone();
    inventory.plugins = (0..200)
        .map(|i| {
            let mut p = template.clone();
            p.name = format!("Shop{i:03}");
            p.removed = i >= 170;
            p.enabled = !p.removed;
            p
        })
        .collect();
    let mut manager = Manager {
        show_removed: true,
        ..Default::default()
    };
    draw_headless(&ctx, size, vec![], &mut |ui| manager.installed(ui, &inventory));
    for modifiers in [egui::Modifiers::NONE, egui::Modifiers::SHIFT] {
        for _ in 0..205 {
            draw_headless(&ctx, size, key(egui::Key::F3, modifiers), &mut |ui| {
                manager.installed(ui, &inventory)
            });
            let page = draw_headless(&ctx, size, vec![], &mut |ui| manager.installed(ui, &inventory));
            let name = manager.selected.clone().unwrap();
            let state = if name.as_str() >= "Shop170" { "Removed" } else { "On" };
            let row = page
                .named(&format!("{name}, version 2.1, {state}"))
                .unwrap_or_else(|| panic!("{name} is off screen"));
            let rect = row.3.unwrap();
            assert!(rect.top() > 0. && rect.bottom() <= size.y, "{name}: {rect:?}");
        }
    }
}

#[test]
fn reg_1222_n5_progress_and_cancel_fit_at_520_and_992() {
    use std::sync::atomic::AtomicBool;
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();

    // At 992 px Cancel stays on the toolbar's row. At 720 px the whole text needs a row of its own, and Cancel goes with it.
    for width in [992., 720.] {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut manager = Manager {
            job: Some(rx),
            progress: "Warning players, then stopping the servers. You can watch each one in Overview.",
            maintenance_cancel: Some(Arc::new(AtomicBool::new(false))),
            ..Default::default()
        };
        let out = draw_headless(&ctx, egui::vec2(width, 400.), vec![], &mut |ui| {
            manager.toolbar(ui, &scan);
        });
        let add = out.named("Add plugin").unwrap().3.unwrap();
        let cancel = out.named("Cancel this change").unwrap().3.unwrap();
        let label = out
            .nodes
            .iter()
            .find(|n| n.0 == egui::accesskit::Role::Label)
            .and_then(|n| n.3)
            .expect("progress label");
        assert_eq!(
            (cancel.center().y - add.center().y).abs() < 4.0,
            width == 992.,
            "Cancel is on the wrong row at {width} px: add={add:?} cancel={cancel:?}"
        );
        assert!(
            (label.center().y - cancel.center().y).abs() < 4.0,
            "Label and Cancel on different rows at {width} px: label={label:?} cancel={cancel:?}"
        );
        assert!(cancel.right() <= width + 1.0, "Cancel overflowed at {width} px: {cancel:?}");
    }

    // At 520 px without cancel, progress drops to its own full-width row so it is not squeezed to a few characters.
    {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut manager = Manager {
            job: Some(rx),
            progress: "Checking plugin folders…",
            ..Default::default()
        };
        let out = draw_headless(&ctx, egui::vec2(520., 400.), vec![], &mut |ui| {
            manager.toolbar(ui, &scan);
        });
        let add = out.named("Add plugin").unwrap().3.unwrap();
        let label = out
            .nodes
            .iter()
            .find(|n| n.0 == egui::accesskit::Role::Label)
            .and_then(|n| n.3)
            .expect("progress label");
        assert!(
            label.top() >= add.bottom(),
            "progress stayed squeezed on row 1 at 520 px: add={add:?} label={label:?}"
        );
        assert!(label.width() >= 150.0, "progress text still too narrow at 520 px: {label:?}");
    }

    // At 520 px with cancel, both progress text and Cancel share row 2 without dropping Cancel onto row 3.
    {
        let (_tx, rx) = mpsc::sync_channel(1);
        let mut manager = Manager {
            job: Some(rx),
            progress: "Warning players, then stopping the servers. You can watch each one in Overview.",
            maintenance_cancel: Some(Arc::new(AtomicBool::new(false))),
            ..Default::default()
        };
        let out = draw_headless(&ctx, egui::vec2(520., 400.), vec![], &mut |ui| {
            manager.toolbar(ui, &scan);
        });
        let add = out.named("Add plugin").unwrap().3.unwrap();
        let cancel = out.named("Cancel this change").unwrap().3.unwrap();
        let label = out
            .nodes
            .iter()
            .find(|n| n.0 == egui::accesskit::Role::Label)
            .and_then(|n| n.3)
            .expect("progress label");
        assert!(
            cancel.top() >= add.bottom(),
            "expected row 2 at 520 px: add={add:?} cancel={cancel:?}"
        );
        assert!(
            (label.center().y - cancel.center().y).abs() < 4.0,
            "Label and Cancel split across rows at 520 px: label={label:?} cancel={cancel:?}"
        );
        assert!(
            label.width() >= 200.0,
            "progress text too narrow beside Cancel at 520 px: {label:?}"
        );
        assert!(cancel.right() <= 521.0, "Cancel overflowed 520 px: {cancel:?}");
    }
}
