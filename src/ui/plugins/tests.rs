use super::*;
use crate::ui::tests::{click_named, draw_headless, test_app};

const SCREEN: egui::Vec2 = egui::vec2(1120., 1300.);

#[test]
fn a_report_never_survives_a_stopped_or_replaced_run() {
    let ctx = egui::Context::default();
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
        manager.observe(&ctx, next, server.clone());
        assert!(manager.reports.is_empty() && manager.reading.is_none());
    }
}

#[test]
fn loader_problems_and_crash_markers_are_visible_without_disabling_repairs() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let mut manager = Manager {
        filter: Filter::Attention,
        ..Default::default()
    };
    manager.reports.insert("Shop".into(), "Failed");
    let report = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(report.named("Shop, version 2.1, Managed, On, Failed").is_some());
    assert!(!report.named("Turn off").unwrap().2);
    manager.reset_reports();
    inventory.plugins[0].crash_marker = true;
    let crash = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(crash.named("Shop, version 2.1, Managed, On, Check log").is_some());
    assert!(!crash.named("More for Shop").unwrap().2);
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
                min_api_version: "2.11".into(),
                dependencies: vec![],
                files: vec![],
                size: 123,
            },
            path: PathBuf::from(format!("{}.zip", p.name)),
            source: None,
            download: None,
        })
        .collect();
    let mut manager = Manager {
        review: Some(Review::batch(archives)),
        data_ready: true,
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
    assert!(frame.text.contains("2 plugins, 246 B expanded") && frame.text.contains("stay off"));
    assert!(frame.named("Confirm change").unwrap().2);
    manager.review.as_mut().unwrap().additional[1].trusted = true;
    assert!(!draw(&mut manager).named("Confirm change").unwrap().2);
    manager.checks.pinned.insert("Shop".into(), "2.1".into());
    let held = draw(&mut manager);
    assert!(held.text.contains("Unpin") && held.named("Confirm change").unwrap().2);
    assert!(!manager.writing && manager.job.is_none());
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
        time: "12:30".into(),
    })
}

#[test]
fn the_inventory_keeps_writes_out_of_selection_and_review() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut manager = Manager::default();
    click_named(&ctx, SCREEN, "Turn off", &mut |ui| manager.installed(ui, &scan.inventory));
    assert!(matches!(
        manager.review.as_ref().map(|r| &r.action),
        Some(Action::SetEnabled { enabled: false, .. })
    ));
    assert!(manager.job.is_none());
    assert!(scan.inventory.plugins[0].enabled);
    assert!(!manager.ready());
}

#[test]
fn compact_library_drills_into_the_selection_and_back_without_mutations() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut manager = Manager::default();
    let compact = egui::vec2(490., 550.);
    let mut show = |ui: &mut Ui| manager.installed(ui, &scan.inventory);
    click_named(&ctx, compact, "Shop, version 2.1, Managed, On", &mut show);
    let details = draw_headless(&ctx, compact, vec![], &mut show);
    assert!(details.named("Back to library").is_some());
    assert!(details.named("Turn off").is_some());
    click_named(&ctx, compact, "Back to library", &mut show);
    let list = draw_headless(&ctx, compact, vec![], &mut show);
    assert!(list.named("Find a plugin").is_some());
    assert!(list.named("Turn off").is_none());
    assert!(manager.job.is_none() && manager.review.is_none());
}

#[test]
fn a_zip_needs_specific_trust_and_a_recovery_decision() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let scan = scan();
    let archive = Box::new(Archive {
        package: Package {
            name: "Shop".into(),
            version: "2.2".into(),
            sha256: "a".repeat(64),
            min_api_version: "2.11".into(),
            dependencies: vec![],
            files: vec!["Shop.dll".into()],
            size: 99,
        },
        path: PathBuf::from("Shop.zip"),
        source: None,
        download: None,
    });
    let mut manager = Manager {
        review: Some(Review::archive(archive)),
        ..Default::default()
    };
    let draw = |manager: &mut Manager| {
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
        })
    };
    let first = draw(&mut manager);
    assert!(first.text.contains("Unverified origin"));
    assert!(first.named("Confirm change").unwrap().2);
    manager.review.as_mut().unwrap().trusted = true;
    assert!(draw(&mut manager).named("Confirm change").unwrap().2);
    manager.data_ready = true;
    assert!(!draw(&mut manager).named("Confirm change").unwrap().2);
    manager.review.as_mut().unwrap().archive.as_mut().unwrap().package.version = "2.01".into();
    let older = draw(&mut manager);
    assert!(older.text.contains("Downgrade"));
    assert!(older.named("Confirm change").unwrap().2);
    manager.review.as_mut().unwrap().downgrade = true;
    assert!(!draw(&mut manager).named("Confirm change").unwrap().2);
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
    assert!(draw(&mut manager).named("Confirm change").unwrap().2);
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
    manager.review.as_mut().unwrap().expires = Instant::now();
    assert!(draw(&mut manager).named("Confirm change").unwrap().2);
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
fn essential_plugins_keep_their_enablement_and_no_feed_is_not_current() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].essential = true;
    let mut manager = Manager::default();
    let first = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(first.named("Turn off").unwrap().2);
    assert!(first.named("Settings").is_some() && first.named("More for Shop").is_some());
    assert!(first.named("Remove plugin").is_none());
    click_named(&ctx, SCREEN, "More for Shop", &mut |ui| manager.installed(ui, &inventory));
    let menu = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(menu.named("Update from ZIP").is_some());
    click_named(&ctx, SCREEN, "Details", &mut |ui| manager.installed(ui, &inventory));
    let detail = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(detail.named("Remove plugin").unwrap().2);
    inventory.plugins[0].name = "NoVerifiedFeedFixture".into();
    let updates = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.updates(ui, &inventory));
    assert!(updates.text.contains("No verified feed"));
    assert!(updates.named("Check for updates").unwrap().2);
    assert!(manager.job.is_none());
}

#[test]
fn removed_plugins_can_be_unpinned_before_reinstalling() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    let plugin = &mut inventory.plugins[0];
    plugin.removed = true;
    let mut manager = Manager::default();
    manager.checks.pinned.insert(plugin.name.clone(), plugin.version.clone());
    let label = format!("Unpin removed {} v{}", plugin.name, plugin.version);
    click_named(&ctx, SCREEN, &label, &mut |ui| manager.updates(ui, &inventory));
    assert!(manager.checks.pinned.is_empty() && manager.save_checks);
}

#[test]
fn stale_proposal_can_be_discarded_while_manual_changes_block_applying_it() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].staged.push("config.json".into());
    inventory.plugins[0].warnings.push("Version changed".into());
    let mut manager = Manager::default();
    click_named(&ctx, SCREEN, "Staged settings", &mut |ui| manager.updates(ui, &inventory));
    let page = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(!page.named("Discard staged config.json").unwrap().2);
    assert!(page.named("Review local files").unwrap().2);
}

#[test]
fn staged_shortcut_reopens_the_correct_plugin_and_blocks_switching() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].staged.push("config.json".into());
    let mut manager = Manager {
        tab: 1,
        query: "no match".into(),
        filter: Filter::Off,
        ..Default::default()
    };
    click_named(&ctx, SCREEN, "Staged settings", &mut |ui| manager.updates(ui, &inventory));
    assert_eq!((manager.tab, manager.detail, manager.drill), (0, 1, true));
    assert_eq!(manager.selected.as_deref(), Some("Shop"));
    assert!(manager.job.is_none() && manager.review.is_none());
    let mut show = |ui: &mut Ui| manager.installed(ui, &inventory);
    click_named(&ctx, SCREEN, "Back to library", &mut show);
    let page = draw_headless(&ctx, SCREEN, vec![], &mut show);
    assert!(page.named("Turn off").unwrap().2);
    assert!(!page.named("Settings").unwrap().2);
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
    assert!(start.named("Shop199, version 1.2, Managed, On").is_none());
    let event = egui::Event::Key {
        key: egui::Key::F3,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    };
    draw_headless(&ctx, size, vec![event], &mut show);
    let end = draw_headless(&ctx, size, vec![], &mut show);
    let rect = end.named("Shop199, version 1.2, Managed, On").unwrap().3.unwrap();
    assert!(rect.top() > 0. && rect.bottom() <= size.y);
    assert!(end.named("Shop0, version 1.2, Managed, On").is_none());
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
    inventory.plugins.push(Plugin {
        name: "Tasks".into(),
        ..Default::default()
    });
    let mut manager = Manager::default();
    let key = |key, modifiers| {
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
    };
    let draw = |manager: &mut Manager, events| draw_headless(&ctx, SCREEN, events, &mut |ui| manager.installed(ui, &inventory));
    draw(&mut manager, vec![]);
    draw(&mut manager, key(egui::Key::F3, egui::Modifiers::NONE));
    assert_eq!(manager.selected.as_deref(), Some("Tasks"));
    draw(&mut manager, key(egui::Key::F, egui::Modifiers::COMMAND));
    draw(&mut manager, vec![egui::Event::Text("shop".into())]);
    assert_eq!(manager.query, "shop");
    assert_eq!(manager.selected.as_deref(), Some("Shop"));
    assert!(manager.job.is_none() && manager.review.is_none());
}

#[test]
fn recovery_keeps_the_package_only_option_and_checks_publisher_evidence() {
    let ctx = egui::Context::default();
    let app = test_app(&ctx);
    let mut scan = scan();
    let p = &mut Arc::get_mut(&mut scan).unwrap().inventory.plugins[0];
    p.can_rollback = true;
    p.rollback_binaries = true;
    let mut manager = Manager {
        detail: 2,
        drill: true,
        filtered: Some(vec![0].into()),
        selected: Some("Shop".into()),
        ..Default::default()
    };
    let first = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &scan.inventory));
    assert!(first.named("Restore snapshot").is_some());
    click_named(&ctx, SCREEN, "Restore package only", &mut |ui| {
        manager.installed(ui, &scan.inventory)
    });
    let review = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(review.named("Confirm change").unwrap().2);
    assert!(matches!(
        manager.review.as_ref().map(|r| &r.action),
        Some(Action::RollbackBinaries {
            compatibility_confirmed: false,
            ..
        })
    ));
}

#[test]
fn a_group_change_needs_every_plugin_confirmed() {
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
    let draw = |m: &mut Manager| draw_headless(&ctx, SCREEN, vec![], &mut |ui| m.review_ui(ui, 0, app.engine.clone(), &scan, true));
    manager.review.as_mut().unwrap().accepted.insert("Shop".into());
    assert!(draw(&mut manager).named("Confirm change").unwrap().2);
    manager.review.as_mut().unwrap().accepted.insert("Rewards".into());
    assert!(!draw(&mut manager).named("Confirm change").unwrap().2);
    assert!(manager.job.is_none());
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
    assert_eq!(labels, ["Installed plugins", "Plugin updates", "Plugin history", "ArkAPI"]);
    app.screenshot = None;
    for (index, tab) in [(0, 1), (1, 2), (0, 3), (1, 0)] {
        assert!(app.open_server_at(index, Some((Page::ServerApi, tab))));
        draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
            assert_eq!(app.plugin_manager(ui, index), tab != 3);
        });
        assert_eq!(app.plugins.tab, tab);
        assert_eq!(app.plugins.profile, app.engine.config().servers[index].endpoint);
        assert!(app.plugins.job.is_none());
    }
}
