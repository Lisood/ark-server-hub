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
        time: "12:30".into(),
    })
}

#[test]
fn a_removed_plugin_offers_export_and_a_separate_cleanup_that_deletes_nothing() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let scan = scan();
    let mut p = scan.inventory.plugins[0].clone();
    let mut manager = Manager {
        detail: 2,
        ..Default::default()
    };
    // An installed plugin has no retained data to export or clean up.
    let installed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(installed.named("Export retained data").is_none());
    p.removed = true;
    p.enabled = false;
    p.can_rollback = true;
    let removed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(!removed.named("Export retained data").unwrap().2);
    assert!(!removed.named("Review cleanup").unwrap().2);
    assert!(removed.named("Confirm change").is_none());
    assert!(removed.text.contains("Nothing is deleted"));
    assert!(manager.job.is_none() && manager.review.is_none() && !manager.writing);
    // A running task or open review holds export back too.
    manager.stale = true;
    let busy = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.details(ui, &scan.inventory, &p));
    assert!(busy.named("Export retained data").unwrap().2);
    assert!(busy.named("Review cleanup").unwrap().2);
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
            changelog: None,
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
    assert!(older.text.contains("Possible downgrade of"));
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

#[test]
fn details_separate_installed_enabled_and_observed_load_states_and_show_unknowns() {
    let ctx = egui::Context::default();
    apply(&ctx);
    let mut inventory = scan().inventory.clone();
    inventory.plugins[0].changelog_file = Some("CHANGELOG.md".into());
    let mut manager = Manager {
        run_state: State::Running,
        run_mode: ApiMode::Loader,
        use_server_api: true,
        drill: true,
        detail: 0,
        filtered: Some(vec![0].into()),
        selected: Some("Shop".into()),
        ..Default::default()
    };

    // Running under ArkAPI without attributable loader log: observed load and last working stay unknown.
    let unknown = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(unknown.text.contains("Installed state: Installed (managed, v2.1)"));
    assert!(unknown.text.contains("Enabled state: Enabled for ArkAPI starts"));
    assert!(unknown.text.contains("Unknown (missing or ambiguous loader evidence)"));
    assert!(unknown
        .text
        .contains("Last known working version: Unknown (no verified loader pass recorded)"));
    assert!(unknown.named("Measure data size").is_some());
    assert!(unknown.named("Read CHANGELOG.md").is_some());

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
    assert!(verified.text.contains("Observed loaded (verified from this run’s ArkAPI log)"));
    assert!(verified
        .text
        .contains("Last known working version: v2.0 (verified loaded 2026-12-19 10:00:00)"));
    assert!(verified.text.contains("Folder total:"));
    assert!(verified.text.contains("Local data and settings:"));
    assert!(verified.text.contains("Fixed shop balance sync"));

    // Crash marker keeps observed load unknown/check-log even if a Loaded line exists.
    inventory.plugins[0].crash_marker = true;
    let crashed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(crashed.text.contains("OffsetCrash.json is present; check the ArkAPI log"));
    assert!(!crashed.text.contains("Observed loaded (verified"));

    // Bypassed run reports Bypassed instead of Loaded or Unknown.
    manager.run_mode = ApiMode::Bypassed;
    let bypassed = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.installed(ui, &inventory));
    assert!(bypassed.text.contains("Bypassed (started without ArkAPI for this run)"));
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
    assert!(with_notes.text.contains("Package changelog (CHANGELOG.md)"));
    assert!(with_notes.text.contains("v2.2: added safe migration check"));

    manager.review.as_mut().unwrap().archive.as_mut().unwrap().package.changelog = None;
    let without_notes = draw_headless(&ctx, SCREEN, vec![], &mut |ui| {
        manager.review_ui(ui, 0, app.engine.clone(), &scan, true)
    });
    assert!(without_notes.text.contains("Package changelog: None included in this ZIP."));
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

    let updates = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.updates(ui, &scan.inventory));
    assert!(!updates.named("Review download").unwrap().2);
    assert!(updates.named("Download and review").is_none());

    click_named(&ctx, SCREEN, "Review download", &mut |ui| manager.updates(ui, &scan.inventory));
    assert!(manager.download_review.is_some());
    assert!(manager.job.is_none() && manager.review.is_none() && !manager.writing);

    let review = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.download_review_ui(ui, &scan, true));
    assert!(review.text.contains(&format!("Reviewed source: {}", release.reviewed_source)));
    assert!(review.text.contains(&format!("Release changes: {}", release.release_changes)));
    assert!(review.text.contains(&format!("Dependency impact: {}", release.dependency_impact)));
    assert!(review.text.contains(&format!("Migration risk: {}", release.migration_risk)));
    assert!(review
        .text
        .contains(&format!("Package size: {}", crate::process::format_bytes(release.size))));
    assert!(review.text.contains("Expected SHA-256"));
    assert!(review.text.contains(&release.sha256));
    assert!(review.text.contains(&format!("Review expires: {}", release.expiry_label())));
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

    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let progress = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.job_progress_ui(ui));
    assert!(!progress.named("Cancel download").unwrap().2);
    assert!(progress.named("Cancel maintenance").is_none());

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
    assert!(stage2.text.contains(&format!("Approved release from {}", release.url)));
    assert!(stage2.text.contains(&format!("Reviewed source: {}", release.reviewed_source)));
    assert!(stage2.text.contains(&format!("Migration risk: {}", release.migration_risk)));
    assert!(stage2.named("Confirm change").unwrap().2);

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
    let updates = draw_headless(&ctx, SCREEN, vec![], &mut |ui| manager.updates(ui, &scan.inventory));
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
        time: "12:31".into(),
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
    assert!(!ui_out.named("Cancel maintenance").unwrap().2);
    assert!(ui_out.named("Cancel download").is_none());

    click_named(&ctx, SCREEN, "Cancel maintenance", &mut |ui| manager.job_progress_ui(ui));
    assert!(maintenance.load(Ordering::Relaxed));
    assert!(manager.download_cancel.is_none());
}
